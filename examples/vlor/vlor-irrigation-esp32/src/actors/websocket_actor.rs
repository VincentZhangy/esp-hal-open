//! WebSocket Actor - 通过 WebSocket 发送摄像头帧数据
//!
//! 职责：
//! 1. 维护 WebSocket 持久连接（直接管理，无中间 Channel）
//! 2. 接收 CameraData 事件，通过 WebSocket 发送帧数据
//! 3. 自动重连与错误恢复
//! 4. 心跳管理（Ping/Pong）
//!
//! 订阅的 Topic:
//! - Topic::CameraData: 接收摄像头帧数据
//! - Topic::DeviceMode: 响应启停策略
//!
//! 发布的 Topic:
//! - Topic::WifiStatus: 发布 WebSocket 连接状态
//! - Topic::WsBackpressure: 背压信号（发送跟不上时通知 CameraActor 降帧）

use crate::actor_core::actor_system::Actor;
use crate::actor_core::events::{CameraState, EventBus, EventPayload, EventReceiver};
use crate::actor_core::topics::Topic;
use crate::actors::{mqtt_actor, wifi_actor};
use crate::websocket_client::{WebSocketClient, WebSocketConfig, WebSocketError, WebSocketState, ControlEvent};
use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_net::Stack;
use embassy_time::{Duration, Instant, Timer};
use log::{debug, error, info, warn};

/// WebSocket Actor 结构体
pub struct WebSocketActor {
    stack: Stack<'static>,
    receiver: EventReceiver,
    config: WebSocketConfig,
}

impl WebSocketActor {
    /// 创建新实例
    pub fn new(stack: Stack<'static>, receiver: EventReceiver, config: WebSocketConfig) -> Self {
        Self {
            stack,
            receiver,
            config,
        }
    }

    /// 创建使用默认配置的实例
    pub fn with_default_config(stack: Stack<'static>, receiver: EventReceiver) -> Self {
        Self::new(stack, receiver, WebSocketConfig::default())
    }
}

impl Actor for WebSocketActor {
    const NAME: &'static str = "WebSocketActor";

    fn run(self, event_bus: &'static EventBus, spawner: Spawner) -> Result<(), &'static str> {
        info!("[WebSocketActor] Starting");

        spawner.spawn(websocket_actor_task(
            self.stack,
            self.receiver,
            self.config,
            event_bus,
        ).unwrap());

        Ok(())
    }
}

// ========== 主任务入口 ==========

#[embassy_executor::task]
async fn websocket_actor_task(
    stack: Stack<'static>,
    receiver: EventReceiver,
    config: WebSocketConfig,
    event_bus: &'static EventBus,
) {
    info!("[WebSocketActor] Running WebSocket actor task");

    let mut ws_enabled = false;
    let mut ws_client: Option<WebSocketClient> = None;
    let mut stack = Some(stack);

    // 心跳状态
    let mut last_ping_time = Instant::now();
    let mut pending_pong = false;
    let mut pong_deadline: Option<Instant> = None;

    // 重连状态
    let mut reconnect_delay = Duration::from_millis(config.retry_delay_ms);
    const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(10);
    let ping_interval = Duration::from_secs(config.ping_interval_secs as u64);
    const PONG_TIMEOUT: Duration = Duration::from_secs(15);

    // 背压状态
    let mut send_fail_count: u32 = 0;
    let mut backpressure_cooldown: u32 = 0;
    const BACKPRESSURE_THRESHOLD: u32 = 2;
    const BACKPRESSURE_COOLDOWN_FRAMES: u32 = 20;

    // 断开计时器
    let mut disconnected_since: Option<Instant> = None;
    const MAX_DISCONNECTED_DURATION: Duration = Duration::from_secs(30);

    // 帧统计
    let mut frame_count: u32 = 0;

    // 连接模式定时器
    const CONNECTED_TICK: Duration = Duration::from_millis(5);
    const DISCONNECTED_TICK: Duration = Duration::from_millis(500);

    'outer: loop {
        let is_connected = ws_client.as_ref().map_or(false, |c| c.is_connected());

        let tick_duration = if is_connected {
            CONNECTED_TICK
        } else {
            DISCONNECTED_TICK
        };

        match select(receiver.recv(), Timer::after(tick_duration)).await {
            // ===================================
            // 分支1：EventBus 消息
            // ===================================
            Either::First(event) => {
                debug!(
                    "[WebSocketActor] Event: topic={:?}, source={:?}",
                    event.topic, event.source
                );

                match event.topic {
                    // ===== Mode policy =====
                    Topic::DeviceMode => {
                        if let EventPayload::ModeChanged { policy, to, .. } = event.payload {
                            info!(
                                "[WebSocketActor] ModeChanged: {:?}, policy.camera={:?}",
                                to, policy.camera
                            );

                            match policy.camera {
                                CameraState::Active => {
                                    if !ws_enabled {
                                        info!("[WebSocketActor] Policy: enabling WebSocket");
                                        ws_enabled = true;
                                        send_fail_count = 0;
                                        backpressure_cooldown = 0;
                                        disconnected_since = None;
                                        reconnect_delay =
                                            Duration::from_millis(config.retry_delay_ms);

                                        // 初始化 WebSocket 客户端并连接
                                        if ws_client.is_none() {
                                            if let Some(s) = stack.take() {
                                                let mut client =
                                                    WebSocketClient::new(s, config.clone());
                                                match client.connect().await {
                                                    Ok(_) => {
                                                        info!(
                                                            "[WebSocketActor] WebSocket connected"
                                                        );
                                                        last_ping_time = Instant::now();
                                                        pending_pong = false;
                                                        pong_deadline = None;
                                                        ws_client = Some(client);
                                                    }
                                                    Err(e) => {
                                                        match e {
                                                            WebSocketError::HandshakeRejected(code) => {
                                                                error!(
                                                                    "[WebSocketActor] Server rejected handshake (HTTP {})",
                                                                    code
                                                                );
                                                                // 服务端明确拒绝，等待不会改善，使用较短重试间隔
                                                                reconnect_delay =
                                                                    Duration::from_secs(2);
                                                            }
                                                            _ => {
                                                                error!(
                                                                    "[WebSocketActor] Connect failed: {}",
                                                                    e
                                                                );
                                                            }
                                                        }
                                                        stack = Some(client.into_stack());
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                CameraState::Suspended | CameraState::Off => {
                                    if ws_enabled {
                                        info!("[WebSocketActor] Policy: disabling WebSocket");
                                        ws_enabled = false;
                                        // 断开连接
                                        if let Some(mut client) = ws_client.take() {
                                            client.disconnect();
                                            stack = Some(client.into_stack());
                                        }
                                        disconnected_since = None;
                                    }
                                }
                            }
                        }
                    }

                    // ===== Camera data =====
                    Topic::CameraData => {
                        if !ws_enabled {
                            continue;
                        }

                        if let EventPayload::CameraFrame {
                            data,
                            timestamp,
                            resolution,
                            format,
                        } = event.payload
                        {
                            debug!(
                                "[WebSocketActor] Camera frame: {}x{} {:?} {}B @ {}",
                                resolution.width(),
                                resolution.height(),
                                format,
                                data.len(),
                                timestamp
                            );

                            // 先处理服务端控制帧（ping/pong/close）
                            if let Some(ref mut client) = ws_client {
                                // 循环处理所有待处理控制帧
                                loop {
                                    match client.process_server_frames().await {
                                        Ok(Some(ControlEvent::Close(code))) => {
                                            warn!("[WebSocketActor] Server sent Close (code={}), disconnecting", code);
                                            handle_disconnect(
                                                &mut ws_client,
                                                &mut stack,
                                                &mut disconnected_since,
                                                &mut reconnect_delay,
                                                &config,
                                            );
                                            continue 'outer;
                                        }
                                        Ok(Some(ControlEvent::Pong)) => {
                                            pending_pong = false;
                                            pong_deadline = None;
                                            debug!("[WebSocketActor] Pong received, heartbeat reset");
                                        }
                                        Ok(None) => break,
                                        Err(e) => {
                                            warn!(
                                                "[WebSocketActor] process_server_frames error: {}",
                                                e
                                            );
                                            handle_disconnect(
                                                &mut ws_client,
                                                &mut stack,
                                                &mut disconnected_since,
                                                &mut reconnect_delay,
                                                &config,
                                            );
                                            continue 'outer;
                                        }
                                    }
                                }
                            }

                            // 发送帧数据
                            // 方案6：MQTT 感知的流量控制 - MQTT 断开时降低 WS 发送频率
                            if !mqtt_actor::MQTT_CONNECTED.load(core::sync::atomic::Ordering::Relaxed) {
                                // MQTT 断开，延迟发送以减少 WiFi 带宽竞争
                                Timer::after(Duration::from_millis(100)).await;
                            }

                            let frame_timeout =
                                Duration::from_secs(config.frame_send_timeout_secs as u64);
                            if let Some(ref mut client) = ws_client {
                                match client.send_frame_with_timeout(data, frame_timeout).await {
                                    Ok(_) => {
                                        send_fail_count = 0;
                                        frame_count = frame_count.wrapping_add(1);
                                        if backpressure_cooldown > 0 {
                                            backpressure_cooldown -= 1;
                                        }
                                        // 【关键修复】发送完成后立即 drain 控制帧，
                                        // 因为 send_frame_with_timeout 阻塞期间 Pong 可能已到达
                                        if pending_pong {
                                            if let Some(ref mut client) = ws_client {
                                                loop {
                                                    match client.process_server_frames().await {
                                                        Ok(Some(ControlEvent::Pong)) => {
                                                            pending_pong = false;
                                                            pong_deadline = None;
                                                            debug!("[WebSocketActor] Pong received after send, heartbeat reset");
                                                        }
                                                        Ok(Some(ControlEvent::Close(code))) => {
                                                            warn!("[WebSocketActor] Server Close after send (code={}), disconnecting", code);
                                                            handle_disconnect(
                                                                &mut ws_client,
                                                                &mut stack,
                                                                &mut disconnected_since,
                                                                &mut reconnect_delay,
                                                                &config,
                                                            );
                                                            continue 'outer;
                                                        }
                                                        Ok(None) => break,
                                                        Err(_) => break,
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        // 发送失败（超时或写错误），丢帧
                                        send_fail_count = send_fail_count.saturating_add(1);
                                        warn!(
                                            "[WebSocketActor] Send failed (#{}, backpressure): {}",
                                            send_fail_count, e
                                        );

                                        // 背压信号
                                        if send_fail_count >= BACKPRESSURE_THRESHOLD
                                            && backpressure_cooldown == 0
                                        {
                                            let skip = if send_fail_count > 10 {
                                                5
                                            } else if send_fail_count > 5 {
                                                3
                                            } else {
                                                1
                                            };

                                            let backpressure_event = crate::actor_core::events::SystemEvent {
                                                topic: Topic::WsBackpressure,
                                                source: crate::actor_core::topics::Subscriber::WebSocketActor,
                                                payload: EventPayload::WsBackpressure {
                                                    consecutive_full: send_fail_count,
                                                    suggested_skip: skip,
                                                },
                                                priority: crate::actor_core::events::Priority::High,
                                                callback_id: None,
                                            };
                                            event_bus
                                                .publish(Topic::WsBackpressure, backpressure_event)
                                                .await;

                                            warn!(
                                                "[WebSocketActor] Published backpressure: consecutive={}, skip={}",
                                                send_fail_count, skip
                                            );
                                            backpressure_cooldown = BACKPRESSURE_COOLDOWN_FRAMES;
                                        }

                                        // 连续失败过多，主动断开重连
                                        if send_fail_count >= 10 {
                                            warn!(
                                                "[WebSocketActor] Too many send failures, reconnecting"
                                            );
                                            handle_disconnect(
                                                &mut ws_client,
                                                &mut stack,
                                                &mut disconnected_since,
                                                &mut reconnect_delay,
                                                &config,
                                            );
                                        }
                                        // 发送失败也 drain 一下控制帧
                                        if let Some(ref mut client) = ws_client {
                                            if pending_pong {
                                                loop {
                                                    match client.process_server_frames().await {
                                                        Ok(Some(ControlEvent::Pong)) => {
                                                            pending_pong = false;
                                                            pong_deadline = None;
                                                            debug!("[WebSocketActor] Pong received after send failure, heartbeat reset");
                                                        }
                                                        Ok(Some(ControlEvent::Close(code))) => {
                                                            warn!("[WebSocketActor] Server Close after send failure (code={}), disconnecting", code);
                                                            handle_disconnect(
                                                                &mut ws_client,
                                                                &mut stack,
                                                                &mut disconnected_since,
                                                                &mut reconnect_delay,
                                                                &config,
                                                            );
                                                            continue 'outer;
                                                        }
                                                        Ok(None) => break,
                                                        Err(_) => break,
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }

                            // 方案3+4：发送后主动 yield，给 MQTT 任务调度窗口
                            // MQTT 断开时延长等待，让 MQTT 优先恢复连接
                            let yield_ms = if mqtt_actor::MQTT_CONNECTED.load(core::sync::atomic::Ordering::Relaxed) {
                                10  // 正常：短暂 yield
                            } else {
                                50  // MQTT 断开：更长 yield，给 MQTT 更多调度机会
                            };
                            Timer::after(Duration::from_millis(yield_ms)).await;
                        }
                    }

                    _ => {
                        debug!("[WebSocketActor] Ignored topic: {:?}", event.topic);
                    }
                }
            }

            // ===================================
            // 分支2：定时器
            // ===================================
            Either::Second(_) => {
                if is_connected {
                    // ===== 已连接模式：心跳 + 控制帧处理 =====

                    if let Some(ref mut client) = ws_client {
                        // 循环处理所有待处理控制帧
                        loop {
                            match client.process_server_frames().await {
                                Ok(Some(ControlEvent::Close(code))) => {
                                    warn!("[WebSocketActor] Server Close during tick (code={}), disconnecting", code);
                                    handle_disconnect(
                                        &mut ws_client,
                                        &mut stack,
                                        &mut disconnected_since,
                                        &mut reconnect_delay,
                                        &config,
                                    );
                                    continue 'outer;
                                }
                                Ok(Some(ControlEvent::Pong)) => {
                                    // 收到 Pong，重置心跳状态
                                    pending_pong = false;
                                    pong_deadline = None;
                                    debug!("[WebSocketActor] Pong received, heartbeat reset");
                                }
                                Ok(None) => break,
                                Err(e) => {
                                    debug!("[WebSocketActor] process_server_frames tick error: {}", e);
                                    // 短超时失败不一定是问题，忽略
                                    break;
                                }
                            }
                        }

                        // 检查 TCP 连接状态
                        let tcp_state = client.state();
                        if tcp_state == WebSocketState::Error {
                            warn!(
                                "[WebSocketActor] TCP state error during tick, disconnecting"
                            );
                            handle_disconnect(
                                &mut ws_client,
                                &mut stack,
                                &mut disconnected_since,
                                &mut reconnect_delay,
                                &config,
                            );
                            continue;
                        }

                        // 发送 Ping
                        if !pending_pong && Instant::now() - last_ping_time >= ping_interval {
                            let ping_payload = [0x01, 0x02, 0x03, 0x04];
                            if let Err(e) = client.send_ping(&ping_payload).await {
                                warn!("[WebSocketActor] Ping send failed: {}", e);
                                handle_disconnect(
                                    &mut ws_client,
                                    &mut stack,
                                    &mut disconnected_since,
                                    &mut reconnect_delay,
                                    &config,
                                );
                                continue;
                            }
                            pending_pong = true;
                            pong_deadline = Some(Instant::now() + PONG_TIMEOUT);
                            last_ping_time = Instant::now();
                            debug!("[WebSocketActor] Ping sent");
                        }

                        // 检查 Pong 超时
                        // 【关键修复】在检查超时之前先 drain 接收缓冲区，
                        // 因为发送大帧期间 Pong 可能已经到达 TCP 缓冲区但未被读取
                        if pending_pong {
                            if let Some(ref mut client) = ws_client {
                                // 循环读取直到没有更多控制帧或遇到 Close
                                loop {
                                    match client.process_server_frames().await {
                                        Ok(Some(ControlEvent::Close(code))) => {
                                            warn!("[WebSocketActor] Server Close during pong check (code={}), disconnecting", code);
                                            handle_disconnect(
                                                &mut ws_client,
                                                &mut stack,
                                                &mut disconnected_since,
                                                &mut reconnect_delay,
                                                &config,
                                            );
                                            continue 'outer;
                                        }
                                        Ok(Some(ControlEvent::Pong)) => {
                                            // 收到 Pong，清除等待状态
                                            pending_pong = false;
                                            pong_deadline = None;
                                            debug!("[WebSocketActor] Pong received during timeout check, heartbeat reset");
                                        }
                                        Ok(None) => {
                                            // 无更多控制帧，退出循环
                                            break;
                                        }
                                        Err(_) => {
                                            // 读错误（通常是超时或数据帧跳过），退出循环
                                            break;
                                        }
                                    }
                                }
                            }
                        }

                        if let Some(deadline) = pong_deadline {
                            if Instant::now() >= deadline {
                                error!("[WebSocketActor] Pong timeout, disconnecting");
                                handle_disconnect(
                                    &mut ws_client,
                                    &mut stack,
                                    &mut disconnected_since,
                                    &mut reconnect_delay,
                                    &config,
                                );
                                continue;
                            }
                        }
                    }
                } else if ws_enabled {
                    // ===== 未连接模式：尝试重连 =====

                    // 记录断开时间
                    if disconnected_since.is_none() {
                        disconnected_since = Some(Instant::now());
                    }

                    // WiFi 未连接时跳过 WS 重连，避免无效 TCP 连接尝试
                    if !wifi_actor::is_wifi_connected() {
                        continue;
                    }

                    // MQTT 未连接时跳过 WS 重连，让控制面（MQTT）优先恢复
                    // 避免 TCP 连接风暴：WS 和 MQTT 同时重连竞争 WiFi 带宽
                    if !mqtt_actor::MQTT_CONNECTED.load(core::sync::atomic::Ordering::Relaxed) {
                        continue;
                    }

                    // 尝试重连
                    if let Some(s) = stack.take() {
                        let mut client = WebSocketClient::new(s, config.clone());
                        match client.connect().await {
                            Ok(_) => {
                                info!("[WebSocketActor] Reconnected successfully");
                                last_ping_time = Instant::now();
                                pending_pong = false;
                                pong_deadline = None;
                                send_fail_count = 0;
                                backpressure_cooldown = 0;
                                disconnected_since = None;
                                reconnect_delay = Duration::from_millis(config.retry_delay_ms);
                                ws_client = Some(client);
                            }
                            Err(e) => {
                                match e {
                                    WebSocketError::HandshakeRejected(code) => {
                                        warn!(
                                            "[WebSocketActor] Reconnect rejected by server (HTTP {})",
                                            code
                                        );
                                        // 服务端拒绝，等待不会改善，使用较短重试
                                        reconnect_delay = Duration::from_secs(2);
                                    }
                                    _ => {
                                        warn!("[WebSocketActor] Reconnect failed: {}", e);
                                        // 指数退避
                                        reconnect_delay =
                                            (reconnect_delay * 2).min(MAX_RECONNECT_DELAY);
                                    }
                                }
                                stack = Some(client.into_stack());
                                info!(
                                    "[WebSocketActor] Next reconnect in {:?}",
                                    reconnect_delay
                                );
                                // 等待退避时间（含随机抖动，避免多设备同步重连）
                                let jitter_ms = (embassy_time::Instant::now().as_ticks() as u64) % 500;
                                Timer::after(reconnect_delay + Duration::from_millis(jitter_ms)).await;
                            }
                        }
                    }

                    // 断开超过 MAX_DISCONNECTED_DURATION，重建客户端
                    if let Some(since) = disconnected_since {
                        let elapsed = Instant::now() - since;
                        if elapsed >= MAX_DISCONNECTED_DURATION {
                            warn!(
                                "[WebSocketActor] Disconnected for {:?}, rebuilding client",
                                elapsed
                            );
                            if let Some(old) = ws_client.take() {
                                stack = Some(old.into_stack());
                            }
                            disconnected_since = None;
                            send_fail_count = 0;
                            backpressure_cooldown = 0;
                        }
                    }
                }
            }
        }
    }
}

/// 处理断开连接：关闭 socket，返回 stack，设置状态
fn handle_disconnect(
    ws_client: &mut Option<WebSocketClient>,
    stack: &mut Option<Stack<'static>>,
    disconnected_since: &mut Option<Instant>,
    reconnect_delay: &mut Duration,
    config: &WebSocketConfig,
) {
    if let Some(mut client) = ws_client.take() {
        client.disconnect();
        *stack = Some(client.into_stack());
    }
    *disconnected_since = Some(Instant::now());
    *reconnect_delay = Duration::from_millis(config.retry_delay_ms);
}
