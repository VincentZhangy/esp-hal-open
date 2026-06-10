//! MQTT Actor - 生产就绪增强版（最终修复）
//! 特性：
//! ✓ 长连接复用 + 自动重连（指数退避）
//! ✓ 心跳保活 + 连接状态通知
//! ✓ 响应 DeviceMode 策略控制（可保持断开状态）
//! ✓ publish 错误日志 + 缓存数据重发
//! ✓ 非阻塞 select + 超时保护
//! ✓ 修复所有权与生命周期隐患
//! ✓ 检查订阅失败并触发重连
//! ✓ 主动关闭失效 socket
//! ✓ 移除多余循环延迟
//! ✓ 增强错误处理与日志
//! ✓ 支持电机控制命令转发

use alloc::{format, string::{String, ToString}, vec::Vec};
use core::str::from_utf8;
use core::sync::atomic::{AtomicBool, Ordering};
use heapless::Vec as HVec;

use embassy_executor::Spawner;
use embassy_futures::select::{Either3, select3};
use embassy_net::{Stack, tcp::TcpSocket};
use embassy_time::{Duration, Instant, Timer};
use log::*;

use crate::{
    actor_core::{actor_system::Actor, events::*, topics::*},
    config::*,
    mqtt_client::{MqttClient, MqttConfig, QoS},
};

// ========== 静态缓冲区（使用 static mut，通过 unsafe 复用）==========
// 注意：这些缓冲区占用宝贵的 DRAM，如需更大缓冲区请考虑放到 PSRAM
const RX_BUF_SIZE: usize = 1024; // 从 2048 减小到 1024，节省 1KB DRAM
const TX_BUF_SIZE: usize = 512; // 从 1024 减小到 512，节省 0.5KB DRAM
// #[unsafe(link_section = ".ext_ram.bss")]
#[unsafe(link_section = ".psram.bss")]
static mut RX_BUF: [u8; RX_BUF_SIZE] = [0; RX_BUF_SIZE];
// #[unsafe(link_section = ".ext_ram.bss")]
#[unsafe(link_section = ".psram.bss")]
static mut TX_BUF: [u8; TX_BUF_SIZE] = [0; TX_BUF_SIZE];

/// MQTT 连接状态（供其他 Actor 查询，如 WS 重连前检查）
pub static MQTT_CONNECTED: AtomicBool = AtomicBool::new(false);

// ========== 常量定义 ==========
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const HEARTBEAT_TIMER_SAFETY: Duration = Duration::from_secs(15);
const STABLE_THRESHOLD: Duration = Duration::from_secs(300);
const RECEIVE_BUF_SIZE: usize = 1024; // MQTT 消息接收缓冲区

// ========== Actor 定义 ==========
pub struct MqttActor {
    stack: Stack<'static>,
    receiver: EventReceiver,
}

impl MqttActor {
    pub fn new(stack: Stack<'static>, receiver: EventReceiver) -> Self {
        Self { stack, receiver }
    }
}

impl Actor for MqttActor {
    const NAME: &'static str = "MqttActor";

    fn run(self, event_bus: &'static EventBus, spawner: Spawner) -> Result<(), &'static str> {
        spawner.spawn(mqtt_actor_task(self.stack, self.receiver, event_bus).unwrap());

        Ok(())
    }
}

// ========== 主任务 ==========
#[embassy_executor::task]
async fn mqtt_actor_task(
    stack: Stack<'static>,
    receiver: EventReceiver,
    event_bus: &'static EventBus,
) {
    info!("[MqttActor] started");

    let device_id = get_device_id();
    let ctl_topic = build_topic(TOPIC_CTL_PREFIX, &device_id);
    let sta_topic = build_topic(TOPIC_STA_PREFIX, &device_id);
    let sensor_topic = build_topic(TOPIC_SENSOR_PREFIX, &device_id);
    let heart_topic = build_topic(TOPIC_HEART_PREFIX, &device_id);
    let pong_topic = build_topic(TOPIC_PONG_PREFIX, &device_id);
    let motor_topic = build_topic(TOPIC_MOTOR_CTL_PREFIX, &device_id);

    // 连接状态
    let mut client: Option<MqttClient<TcpSocket<'static>>> = None;
    let mut reconnect_attempts: u32 = 0;
    let mut connected_since: Option<Instant> = None;

    // 是否允许建立连接（由策略控制）
    let mut allow_connect = true;

    // 业务缓存（断线重发用）
    let mut cached_sensor: Option<(f32, f32)> = None;
    let mut cached_switch: bool = false;

    // 心跳保活跟踪
    let mut last_activity = Instant::now();

    // 标志位：请求断开连接（由事件触发）
    let mut disconnect_requested = false;

    // 初始等待 Wi-Fi 就绪（非阻塞）
    if !is_wifi_ready(&stack) {
        Timer::after(Duration::from_secs(2)).await;
    }

    loop {
        // ========================
        // 1. 处理断开请求（来自事件）
        // ========================
        if disconnect_requested {
            if let Some(c) = client.as_mut() {
                disconnect_client(c).await;
            }
            client = None;
            connected_since = None;
            notify_mqtt_status(event_bus, false).await;
            disconnect_requested = false;
        }

        // ========================
        // 2. 重连逻辑（仅当未连接且允许连接时）
        // ========================
        if client.is_none() && allow_connect {
            // 再次检查 Wi-Fi 就绪，避免无效重试
            if !is_wifi_ready(&stack) {
                Timer::after(Duration::from_secs(1)).await;
                continue;
            }

            // 每次重连都通过 unsafe 重新获取静态缓冲区的独占可变引用
            // 安全：前一个 socket 已 drop，没有其他并发借用
            let rx_buf = unsafe { &mut *(&raw mut RX_BUF) };
            let tx_buf = unsafe { &mut *(&raw mut TX_BUF) };
            let socket = TcpSocket::new(stack, rx_buf, tx_buf);

            match connect_mqtt(socket, &device_id).await {
                Ok(mut c) => {
                    debug!("[MQTT] connected");
                    reconnect_attempts = 0;
                    connected_since = Some(Instant::now());
                    last_activity = Instant::now();

                    // 订阅主题，若失败则立即断开重连
                    if let Err(e) =
                        subscribe_topics(&mut c, &ctl_topic, &heart_topic, &motor_topic).await
                    {
                        warn!("[MQTT] subscribe failed: {:?}, reconnecting", e);
                        // client 被 drop
                        client = None;
                        connected_since = None;
                        notify_mqtt_status(event_bus, false).await;
                        continue;
                    }

                    // 发送设备注册消息
                    if let Err(e) = publish_device_registration(&mut c, &stack, &device_id).await {
                        warn!("[MQTT] device registration failed: {:?}", e);
                        // 注册失败不视为致命错误，继续运行
                    } else {
                        info!("[MQTT] device registration sent");
                    }

                    // 重连后重发缓存数据
                    if let Some((t, h)) = cached_sensor {
                        if let Err(e) = publish_sensor(&mut c, &sensor_topic, t, h).await {
                            warn!("[MQTT] resend sensor failed: {:?}, will retry later", e);
                            // 缓存保留，下次重连继续尝试
                        } else {
                            debug!("[MQTT] resend sensor success");
                        }
                    }
                    if let Err(e) = publish_status(&mut c, &sta_topic, cached_switch).await {
                        warn!("[MQTT] resend status failed: {:?}, will retry later", e);
                    } else {
                        debug!("[MQTT] resend status success");
                    }

                    notify_mqtt_status(event_bus, true).await;
                    client = Some(c);
                }
                Err(e) => {
                    warn!("[MQTT] connect failed: {:?}", e);
                    notify_mqtt_status(event_bus, false).await;
                    reconnect_attempts = reconnect_attempts.saturating_add(1);
                    let delay = calculate_backoff(reconnect_attempts);
                    Timer::after(Duration::from_secs(delay)).await;
                    continue;
                }
            }
        }

        // 安全获取 client（若为 None 则进入下一轮循环，可能因不允许连接而等待）
        let Some(c) = client.as_mut() else {
            // 无连接且可能不允许连接，短暂等待后继续
            Timer::after(Duration::from_millis(10)).await;
            continue;
        };

        // ========================
        // 3. 稳定连接重置重连计数
        // ========================
        if let Some(since) = connected_since {
            if Instant::now() - since >= STABLE_THRESHOLD {
                reconnect_attempts = 0;
            }
        }

        // ========================
        // 4. 事件/MQTT消息/心跳三路监听（方案1：心跳独立分支）
        // ========================
        // 心跳作为 select3 的独立分支，不再依赖循环顶部检查。
        // 即使 receive() 或事件处理因 WS 流量阻塞，心跳仍能及时触发。
        let mut receive_buf = [0u8; RECEIVE_BUF_SIZE];
        let heartbeat_timer = Timer::after(HEARTBEAT_TIMER_SAFETY);

        match select3(
            receiver.recv(),
            c.receive(&mut receive_buf),
            heartbeat_timer,
        )
        .await
        {
            // ===== 心跳定时器触发（方案1：独立分支） =====
            Either3::Third(_) => {
                if Instant::now() - last_activity >= HEARTBEAT_INTERVAL {
                    match c.keep_alive().await {
                        Ok(_) => {
                            last_activity = Instant::now();
                            debug!("[MQTT] keep-alive OK (select3 timer branch)");
                            notify_mqtt_status(event_bus, true).await;
                        }
                        Err(e) => {
                            warn!("[MQTT] keep-alive failed: {:?}, reconnecting", e);
                            disconnect_client(c).await;
                            client = None;
                            connected_since = None;
                            notify_mqtt_status(event_bus, false).await;
                            continue;
                        }
                    }
                } else {
                    debug!("[MQTT] heartbeat timer fired but activity recent, skip ping");
                }
            }

            // ===== EventBus 事件 =====
            Either3::First(event) => match event.topic {
                Topic::DeviceMode => {
                    if let EventPayload::ModeChanged { policy, .. } = event.payload {
                        match policy.mqtt {
                            MqttState::Disconnected => {
                                info!("[MQTT] policy: disconnect");
                                allow_connect = false;
                                disconnect_requested = true;
                            }
                            MqttState::Connected => {
                                allow_connect = true;
                            }
                            _ => {}
                        }
                    }
                }

                Topic::SensorData => {
                    if let EventPayload::SensorData {
                        temperature,
                        humidity,
                        ..
                    } = event.payload
                    {
                        if let (Some(t), Some(h)) = (temperature, humidity) {
                            cached_sensor = Some((t, h));
                            if let Err(e) = publish_sensor(c, &sensor_topic, t, h).await {
                                warn!("[MQTT] publish sensor failed: {:?}", e);
                            } else {
                                last_activity = Instant::now();
                            }
                        }
                    }
                }

                Topic::HardwareControl => {
                    if let EventPayload::Raw(v) = event.payload {
                        let state = v.first() == Some(&1);
                        cached_switch = state;
                        if let Err(e) = publish_status(c, &sta_topic, state).await {
                            warn!("[MQTT] publish status failed: {:?}", e);
                        } else {
                            last_activity = Instant::now();
                        }
                    }
                }

                Topic::WifiStatus => {
                    if let EventPayload::WifiStatus { connected, .. } = event.payload {
                        if !connected {
                            warn!("[MQTT] wifi lost, disconnecting MQTT");
                            disconnect_requested = true;
                        }
                    }
                }

                _ => {}
            },

            // ===== MQTT 消息 =====
            Either3::Second(msg) => {
                last_activity = Instant::now();

                match msg {
                    Ok(Some(message)) => {
                        info!(
                            "[MQTT] recv {} => {:?}",
                            message.topic,
                            from_utf8(message.payload).unwrap_or("<invalid utf8>")
                        );

                        if message.topic == ctl_topic {
                            let payload = from_utf8(message.payload).unwrap_or("0");
                            let state = payload == "1";

                            let event = SystemEvent {
                                topic: Topic::HardwareControl,
                                source: Subscriber::MqttActor,
                                priority: Priority::High,
                                payload: EventPayload::Raw({
                                    let mut v: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = HVec::new();
                                    let _ = v.push(if state { 1 } else { 0 });
                                    v
                                }),
                                callback_id: None,
                            };
                            event_bus.publish(Topic::HardwareControl, event).await;

                            let _ = publish_status(c, &sta_topic, state).await;
                        } else if message.topic == heart_topic {
                            if let Err(e) = c
                                .publish(&pong_topic, b"pong", QoS::AtMostOnce, false)
                                .await
                            {
                                warn!("[MQTT] publish pong failed: {:?}", e);
                            }
                            notify_mqtt_status(event_bus, true).await;
                        } else if message.topic == motor_topic {
                            handle_motor_command(event_bus, message.payload).await;
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        warn!("[MQTT] receive error: {:?}, reconnecting", e);
                        disconnect_client(c).await;
                        client = None;
                        connected_since = None;
                        notify_mqtt_status(event_bus, false).await;
                    }
                }
            }
        }
    }
}

// ========== MQTT 连接（取得 socket 所有权） ==========
async fn connect_mqtt(
    socket: TcpSocket<'static>,
    device_id: &str,
) -> Result<MqttClient<TcpSocket<'static>>, MqttError> {
    info!("[MQTT] connecting to {}:{}", MQTT_BROKER, MQTT_PORT);

    let ip: core::net::Ipv4Addr = match MQTT_BROKER.parse() {
        Ok(ip) => ip,
        Err(_) => {
            error!("[MQTT] invalid broker IP: {}", MQTT_BROKER);
            return Err(MqttError::Network("Invalid broker IP"));
        }
    };

    let mut socket = socket; // 移动所有权
    if let Err(e) = socket.connect((ip, MQTT_PORT)).await {
        error!("[MQTT] TCP connect failed: {:?}", e);
        return Err(MqttError::Network("TCP connect failed"));
    }

    let config = MqttConfig::new(device_id.to_string())
        .with_username(MQTT_USERNAME)
        .with_password(MQTT_PASSWORD)
        .with_keep_alive(60)
        .with_clean_session(true);

    let mut client = MqttClient::new(socket, config);
    if let Err(e) = client.connect().await {
        error!("[MQTT] MQTT connect failed: {:?}", e);
        return Err(e.into());
    }

    Ok(client)
}

// ========== 订阅主题（失败时返回错误） ==========
async fn subscribe_topics(
    client: &mut MqttClient<TcpSocket<'static>>,
    ctl: &str,
    heart: &str,
    motor: &str,
) -> Result<(), MqttError> {
    client.subscribe(ctl, QoS::AtMostOnce).await?;
    client.subscribe(heart, QoS::AtMostOnce).await?;
    client.subscribe(motor, QoS::AtMostOnce).await?;
    Ok(())
}

// ========== 发布传感器数据 ==========
async fn publish_sensor(
    client: &mut MqttClient<TcpSocket<'static>>,
    topic: &str,
    t: f32,
    h: f32,
) -> Result<(), MqttError> {
    let msg: String = format!(r#"{{"temperature":{:.2},"humidity":{:.2}}}"#, t, h);

    client
        .publish(topic, msg.as_bytes(), QoS::AtMostOnce, false)
        .await?;
    Ok(())
}

// ========== 发布开关状态 ==========
async fn publish_status(
    client: &mut MqttClient<TcpSocket<'static>>,
    topic: &str,
    state: bool,
) -> Result<(), MqttError> {
    let msg: String = format!(r#"{{"state":"{}"}}"#, if state { "on" } else { "off" });

    client
        .publish(topic, msg.as_bytes(), QoS::AtMostOnce, false)
        .await?;
    Ok(())
}

// ========== 发送设备注册消息 ==========
async fn publish_device_registration(
    client: &mut MqttClient<TcpSocket<'static>>,
    stack: &Stack<'static>,
    device_id: &str,
) -> Result<(), MqttError> {
    let chip_type = get_chip_type();
    let device_name = generate_device_name(random_char);
    let ble_address = get_ble_address_string().await;
    let token = get_token_string().await;

    let ip_addr = stack
        .config_v4()
        .map(|c| c.address.address())
        .unwrap_or(embassy_net::Ipv4Address::UNSPECIFIED);

    let reg_message: String = format!(
        r#"{{"device_id":"{}","name":"{}","type":"{}","ip":"{}","ble_address":"{}","token":"{}"}}"#,
        device_id, device_name, chip_type, ip_addr, ble_address, token
    );

    info!(
        "[MQTT] Sending device registration: {}",
        reg_message
    );

    client
        .publish(TOPIC_REG_PREFIX, reg_message.as_bytes(), QoS::AtMostOnce, false)
        .await?;

    Ok(())
}

/// 生成单个随机字符（字母或数字），用于设备名称后缀
fn random_char() -> u8 {
    // 使用简单的线性同余生成器产生伪随机数
    // 在嵌入式环境中不要求密码学安全性
    static COUNTER: core::sync::atomic::AtomicU32 =
        core::sync::atomic::AtomicU32::new(0x12345678);
    let prev = COUNTER.fetch_update(
        core::sync::atomic::Ordering::Relaxed,
        core::sync::atomic::Ordering::Relaxed,
        |x| Some(x.wrapping_mul(6364136223846793005u64 as u32).wrapping_add(1)),
    ).unwrap_or(0);
    // 取高字节以增加变化
    ((prev >> 24) & 0xFF) as u8
}

// ========== 辅助函数：主动断开 MQTT 连接 ==========
async fn disconnect_client(client: &mut MqttClient<TcpSocket<'static>>) {
    if let Err(e) = client.disconnect().await {
        warn!("[MQTT] disconnect failed: {:?}", e);
    }
    // client 会在 drop 时关闭 socket，但主动调用 disconnect 可发送 DISCONNECT 报文
}

// ========== 辅助函数：指数退避 ==========
fn calculate_backoff(attempts: u32) -> u64 {
    const BASE: u64 = 2;
    const MAX: u64 = 60;
    // 限制 attempts 最大为 5，防止溢出，使用 saturating_pow 确保安全
    let delay = BASE.saturating_pow(attempts.min(5) as u32);
    delay.min(MAX)
}

// ========== 构建主题（若格式化失败则 panic，因为容量应足够）==========
fn build_topic(prefix: &str, device_id: &str) -> String {
    format!("{}{}", prefix, device_id)
}

fn is_wifi_ready(stack: &Stack<'static>) -> bool {
    stack.is_link_up() && stack.is_config_up()
}

async fn notify_mqtt_status(bus: &'static EventBus, connected: bool) {
    MQTT_CONNECTED.store(connected, Ordering::Relaxed);
    info!(
        "[MQTT] MQTT status: {}",
        if connected {
            "connected"
        } else {
            "disconnected"
        }
    );
    let event = SystemEvent {
        topic: Topic::MqttStatus,
        source: Subscriber::MqttActor,
        priority: Priority::High,
        payload: EventPayload::MqttStatus {
            connected,
            broker: MQTT_BROKER,
        },
        callback_id: None,
    };
    bus.publish(Topic::MqttStatus, event).await;
}

// ========== 辅助函数：处理电机控制命令 ==========
async fn handle_motor_command(event_bus: &'static EventBus, payload: &[u8]) {
    info!("[MQTT] Received motor command: {:?}", payload);

    // 解析 payload 并转发到 MotorActor
    // 支持的命令格式：
    // - "forward,50" -> 前进，50% 速度
    // - "backward,30" -> 后退，30% 速度
    // - "left,40" -> 左转，40% 速度
    // - "right,40" -> 右转，40% 速度
    // - "stop" -> 停止
    // - "motor,0,1,60" -> 单电机控制：电机 0（左），方向 1（反转），速度 60%

    if let Ok(cmd_str) = from_utf8(payload) {
        let parts: Vec<&str> = cmd_str.split(',').collect();

        if parts.is_empty() {
            warn!("[MotorCmd] Empty command");
            return;
        }

        let command = parts[0].trim().to_lowercase();
        let mqtt_cmd: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = match command.as_str() {
            "forward" => {
                let speed = parts
                    .get(1)
                    .and_then(|s| s.trim().parse::<u8>().ok())
                    .unwrap_or(80);
                let mut v: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = HVec::new();
                let _ = v.extend_from_slice(&[0x03, 1, speed]);
                v
            }
            "backward" => {
                let speed = parts
                    .get(1)
                    .and_then(|s| s.trim().parse::<u8>().ok())
                    .unwrap_or(80);
                let mut v: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = HVec::new();
                let _ = v.extend_from_slice(&[0x03, 2, speed]);
                v
            }
            "left" => {
                let speed = parts
                    .get(1)
                    .and_then(|s| s.trim().parse::<u8>().ok())
                    .unwrap_or(50);
                let mut v: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = HVec::new();
                let _ = v.extend_from_slice(&[0x03, 3, speed]);
                v
            }
            "right" => {
                let speed = parts
                    .get(1)
                    .and_then(|s| s.trim().parse::<u8>().ok())
                    .unwrap_or(50);
                let mut v: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = HVec::new();
                let _ = v.extend_from_slice(&[0x03, 4, speed]);
                v
            }
            "stop" => {
                let mut v: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = HVec::new();
                let _ = v.extend_from_slice(&[0x03, 0, 0]);
                v
            }
            "motor" => {
                // 单电机控制：motor,<motor_id>,<direction>,<speed>
                if parts.len() >= 4 {
                    let motor_id = parts[1].trim().parse::<u8>().unwrap_or(0);
                    let direction = parts[2].trim().parse::<u8>().unwrap_or(0);
                    let speed = parts[3].trim().parse::<u8>().unwrap_or(50).clamp(0, 100);
                    let mut v: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = HVec::new();
                    let _ = v.extend_from_slice(&[0x01, motor_id, direction, speed]);
                    v
                } else {
                    warn!("[MotorCmd] Invalid motor command format: {}", cmd_str);
                    return;
                }
            }
            "sync" => {
                // 双电机同步：sync,<left_dir>,<right_dir>,<speed>
                if parts.len() >= 4 {
                    let left_dir = parts[1].trim().parse::<u8>().unwrap_or(0);
                    let right_dir = parts[2].trim().parse::<u8>().unwrap_or(0);
                    let speed = parts[3].trim().parse::<u8>().unwrap_or(50).clamp(0, 100);
                    let mut v: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = HVec::new();
                    let _ = v.extend_from_slice(&[0x02, left_dir, right_dir, speed]);
                    v
                } else {
                    warn!("[MotorCmd] Invalid sync command format: {}", cmd_str);
                    return;
                }
            }
            _ => {
                warn!("[MotorCmd] Unknown command: {}", command);
                return;
            }
        };

        // 发布到 MotorActor
        let event = SystemEvent {
            topic: Topic::MotorControl,
            source: Subscriber::MqttActor,
            priority: Priority::High,
            payload: EventPayload::Raw(mqtt_cmd.clone()),
            callback_id: None,
        };
        event_bus.publish(Topic::MotorControl, event).await;
        info!("[MotorCmd] Command forwarded to MotorActor: {:?}", mqtt_cmd);
    } else {
        warn!("[MotorCmd] Invalid UTF-8 in payload");
    }
}

// ========== 增强的错误类型 ==========
#[derive(Debug)]
pub enum MqttError {
    Network(&'static str),
    Protocol(crate::mqtt_client::MqttError),
    Encode(&'static str),
}

impl From<crate::mqtt_client::MqttError> for MqttError {
    fn from(e: crate::mqtt_client::MqttError) -> Self {
        MqttError::Protocol(e)
    }
}

impl core::fmt::Display for MqttError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            MqttError::Network(msg) => write!(f, "Network error: {}", msg),
            MqttError::Protocol(e) => write!(f, "Protocol error: {:?}", e),
            MqttError::Encode(msg) => write!(f, "Encode error: {}", msg),
        }
    }
}
