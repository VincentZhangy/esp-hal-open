//! BLE 配网模块 - Actor 模型重构（Topic 订阅版）
//!
//! BleActor 职责：
//! 1. 响应 DeviceMode 策略（启动/停止 BLE）
//! 2. 管理 BLE 外设 + 配网会话（内部处理重连）
//! 3. 通过 Topic::BleStatus 广播状态（不直接操作全局状态）
//! 4. 配网数据通过 StorageRequest 请求存储（请求 - 响应模式）
//!
//! 订阅的 Topic:
//! - Topic::DeviceMode: 响应模式切换策略
//! - Topic::BleControl: 接收手动控制指令
//!
//! 发布的 Topic:
//! - Topic::BleStatus: 广播 BLE 连接/广播状态
//! - Topic::StorageRequest: 请求保存配网凭据

#![allow(dead_code)] // trouble_host API 可能变化，部分代码暂不启用

use alloc::string::ToString;
use core::str::from_utf8;

use embassy_executor::Spawner;
use embassy_futures::select::Either;
use embassy_time::{Duration, Instant, Timer};
use esp_radio::ble::controller::BleConnector;
use heapless::String as HString;
use heapless::Vec as HVec;
use log::{debug, error, info, warn};
use static_cell::StaticCell;
use trouble_host::prelude::*;

use crate::actor_core::actor_system::Actor;
use crate::actor_core::events::{
    EventBus, EventPayload, EventReceiver, Priority,
    RadioState, RequestError, StorageOp, SystemEvent, WifiCredentials, MAX_RAW_PAYLOAD_SIZE,
};
use crate::actor_core::topics::{Subscriber, Topic};
// ========== GATT 服务定义 ==========

#[gatt_server]
pub struct WifiConfigServer {
    pub wifi_service: WifiConfigService,
}

#[gatt_service(uuid = "4a980000-1cc4-e7c1-c757-f1267dd021e8")]
pub struct WifiConfigService {
    #[characteristic(uuid = "4a980001-1cc4-e7c1-c757-f1267dd021e8", write, read)]
    pub ssid: HVec<u8, 32>,

    #[characteristic(uuid = "4a980002-1cc4-e7c1-c757-f1267dd021e8", write, read)]
    pub password: HVec<u8, 64>,

    #[characteristic(uuid = "4a980003-1cc4-e7c1-c757-f1267dd021e8", write, read)]
    pub token: HVec<u8, 128>,

    #[characteristic(uuid = "4a980004-1cc4-e7c1-c757-f1267dd021e8", write)]
    pub submit: u8,
}

// ========== 静态资源（单例初始化）==========

/// BLE 协议栈资源 - 全局单例，避免重复分配
/// 注意：使用 'static 生命周期，由 StaticCell 管理
#[unsafe(link_section = ".psram.bss")]
static BLE_RESOURCES: StaticCell<HostResources<DefaultPacketPool, 1, 2>> = StaticCell::new();

#[unsafe(link_section = ".psram.bss")]
static BLE_STACK: StaticCell<
    Stack<'static, ExternalController<BleConnector<'static>, 1>, DefaultPacketPool>,
> = StaticCell::new();

// ========== Actor 定义 ==========

/// BLE Actor 结构体
///
/// 职责：
/// - 响应 DeviceMode 策略（按需启停 BLE）
/// - 管理配网会话（内部处理客户端重连）
/// - 通过 EventBus 发布状态/请求存储
pub struct BleActor {
    bluetooth: esp_hal::peripherals::BT<'static>,
    receiver: EventReceiver, // 已订阅 [Topic::DeviceMode, Topic::BleControl]
}

impl BleActor {
    /// 创建新实例
    ///
    /// # Arguments
    /// * `bluetooth` - ESP32-S3 BLE 外设句柄
    /// * `receiver` - 专属 EventReceiver（通过 event_bus.subscribe 获得）
    #[inline]
    pub fn new(bluetooth: esp_hal::peripherals::BT<'static>, receiver: EventReceiver) -> Self {
        Self {
            bluetooth,
            receiver,
        }
    }
}

impl Actor for BleActor {
    const NAME: &'static str = "BleActor";

    fn run(self, event_bus: &'static EventBus, spawner: Spawner) -> Result<(), &'static str> {
        info!("[BleActor] Starting...");

        spawner.spawn(ble_actor_task(self.bluetooth, self.receiver, event_bus).unwrap());

        Ok(())
    }
}

// ========== 主任务入口 ==========

/// BLE Actor 主任务
///
/// 核心循环：
/// 1. 监听 EventBus 消息（DeviceMode/BleControl）
/// 2. 按需初始化/清理 BLE 协议栈
/// 3. 处理配网会话（内部循环处理客户端重连）
/// 4. 发布状态事件，不直接修改全局状态
#[embassy_executor::task]
async fn ble_actor_task(
    bluetooth: esp_hal::peripherals::BT<'static>,
    receiver: EventReceiver,
    event_bus: &'static EventBus,
) {
    info!("[BleActor] Initializing...");

    // 🔑 状态跟踪（内部维护，不暴露给外部）
    let mut ble_enabled = false; // 是否已初始化并启用 BLE
    let mut is_advertising = false; // 当前是否在广播
    let mut is_connected = false; // 是否有客户端连接
    let last_activity: Option<Instant> = None; // 最后活动时间（用于超时检测）

    // 广播配置常量
    const DEVICE_NAME: &str = "VLOR-WIFI-SETUP";
    const ADVERTISING_TIMEOUT: Duration = Duration::from_secs(120); // 广播超时
    const CONNECTION_IDLE_TIMEOUT: Duration = Duration::from_secs(300); // 连接空闲超时

    let mut sp = match init_ble_stack(bluetooth).await {
        Ok(sp) => {
            ble_enabled = true;
            Some(sp)
        }
        Err(e) => {
            error!("[BleActor] Failed to init BLE stack: {}", e);
            // 广播错误状态，供其他模块决策
            let error_event = SystemEvent {
                topic: Topic::SystemState,
                source: Subscriber::BleActor,
                priority: Priority::Critical,
                payload: EventPayload::Raw({
                    let mut v: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = HVec::new();
                    let _ = v.extend_from_slice(b"BLE_INIT_FAILED");
                    v
                }),
                callback_id: None,
            };
            event_bus.publish(Topic::SystemState, error_event).await;
            None
        }
    };

    info!("[BleActor] Entering main loop");

    loop {
        match embassy_futures::select::select(receiver.recv(), Timer::after(Duration::from_secs(5)))
            .await
        {
            Either::First(event) => {
                debug!(
                    "[BleActor] Received event: topic={:?}, source={:?}",
                    event.topic, event.source
                );

                match event.topic {
                    // === 响应模式切换策略（核心）===
                    Topic::DeviceMode => {
                        if let EventPayload::ModeChanged {
                            policy, to, from, ..
                        } = event.payload
                        {
                            info!(
                                "[BleActor] ModeChanged: {:?} → {:?}, policy.ble={:?}",
                                from, to, policy.ble
                            );

                            handle_mode_policy(
                                policy.ble,
                                &mut ble_enabled,
                                &mut sp,
                                event_bus,
                            )
                            .await;
                        }
                    }

                    // === 手动控制指令（调试/特殊场景）===
                    Topic::BleControl => {
                        if let EventPayload::Raw(cmd) = event.payload {
                            handle_control_command(
                                cmd.as_slice(),
                                &mut ble_enabled,
                                &mut sp,
                                event_bus,
                            )
                            .await;
                        }
                    }

                    // === 忽略无关消息 ===
                    _ => {
                        debug!("[BleActor] Ignored topic: {:?}", event.topic);
                    }
                }
            }
            Either::Second(_) => {
                let now = Instant::now();

                // 🔹 监控：广播中但长时间无连接 → 自动停止（省电）
                if is_advertising && !is_connected {
                    if let Some(last) = last_activity {
                        if now - last >= ADVERTISING_TIMEOUT {
                            warn!(
                                "[BleActor] Advertising timeout ({}s), stopping",
                                ADVERTISING_TIMEOUT.as_secs()
                            );

                            if let Some(p) = &mut sp {
                                stop_advertising(p).await;
                                is_advertising = false;
                                notify_ble_status(
                                    event_bus,
                                    ble_enabled,
                                    false,
                                    None,
                                    false,
                                )
                                .await;
                            }
                        }
                    }
                }

                // 🔹 监控：已连接但长时间无数据 → 记录日志（防僵尸连接）
                if is_connected {
                    if let Some(last) = last_activity {
                        if now - last >= CONNECTION_IDLE_TIMEOUT {
                            warn!(
                                "[BleActor] Connection idle for {}s",
                                CONNECTION_IDLE_TIMEOUT.as_secs()
                            );
                            // GATT 层通常会处理断开，这里只需更新状态
                            is_connected = false;
                            notify_ble_status(event_bus, ble_enabled, false, None, false)
                                .await;
                        }
                    }
                }
            }
        }
    }
}

// ========== 模式策略处理 ==========

/// 响应 DeviceMode 的 BLE 策略
///
/// # Arguments
/// * `target_state` - 目标射频状态（On/Off/ScanOnly）
/// * `ble_enabled` - 当前 BLE 启用状态（可变引用）
/// * `stack_ref` - 协议栈引用（可变引用）
/// * `bluetooth` - BLE 外设句柄
/// * `event_bus` - 全局 EventBus
async fn handle_mode_policy(
    target_state: RadioState,
    ble_enabled: &mut bool,
    stack_ref: &mut Option<
        Peripheral<'static, ExternalController<BleConnector<'static>, 1>, DefaultPacketPool>,
    >,
    event_bus: &'static EventBus,
) {
    match target_state {
        // === 启用 BLE（如进入配网模式）===
        RadioState::On => {
            info!("[BleActor] Policy: enabling BLE, ble_enabled: {:?}", ble_enabled);
            if *ble_enabled {
                info!("[BleActor] Policy: enabling BLE");

                // 启动广播（配网模式默认行为）
                if let Some(sp) = stack_ref {
                    if start_advertising(event_bus, sp).await.is_ok() {
                        notify_ble_status(event_bus, true, true, None, true).await;
                    }
                }
            }
        }

        // === 禁用 BLE（如退出配网/进入低功耗）===
        RadioState::Off => {
            if *ble_enabled {
                info!("[BleActor] Policy: disabling BLE");

                // 1. 停止广播
                if let Some(sp) = stack_ref {
                    stop_advertising(sp).await;
                }

                // 2. 清理资源
                // deinit_ble_stack(stack_ref).await;
                // *ble_enabled = false;

                // 3. 广播状态
                notify_ble_status(event_bus, false, false, None, false).await;
            }
        }

        // === 扫描模式（预留：用于发现附近设备）===
        RadioState::ScanOnly => {
            info!("[BleActor] Policy: scan only (not implemented)");
            // TODO: 实现主动扫描逻辑
            // 可用于：配网时扫描可用 AP，或设备发现
        }
    }
}

// ========== 控制命令处理 ==========

/// 处理手动控制指令（调试/特殊场景）
///
/// # Arguments
/// * `cmd` - 命令字节数组（第一个字节为命令码）
async fn handle_control_command(
    cmd: &[u8],
    ble_enabled: &mut bool,
    stack_ref: &mut Option<
        Peripheral<'static, ExternalController<BleConnector<'static>, 1>, DefaultPacketPool>,
    >,
    event_bus: &'static EventBus,
) {
    if cmd.is_empty() {
        return;
    }

    match cmd[0] {
        0x01 => {
            // 启动广播
            info!("[BleActor] Control: start advertising");
            if *ble_enabled {
                if let Some(sp) = stack_ref {
                    if start_advertising(event_bus, sp).await.is_ok() {
                        notify_ble_status(event_bus, true, true, None, true).await;
                    }
                }
            }
        }

        0x02 => {
            // 停止广播
            info!("[BleActor] Control: stop advertising");
            if let Some(sp) = stack_ref {
                stop_advertising(sp).await;
                notify_ble_status(event_bus, *ble_enabled, false, None, false).await;
            }
        }

        0x03 => {
            // 强制重启 BLE 栈（恢复异常状态）
            info!("[BleActor] Control: restart BLE stack");
            deinit_ble_stack(stack_ref).await;
            *ble_enabled = false;

            // match init_ble_stack(bluetooth).await {
            //     Ok(sp) => {
            //         *ble_enabled = true;
            //         *stack_ref = Some(sp);
            //         notify_ble_status(event_bus, sender, true, false, None).await;
            //     }
            //     Err(e) => {
            //         error!("[BleActor] Restart failed: {}", e);
            //     }
            // }
        }

        0x04 => {
            // 查询当前状态（调试用）
            debug!("[BleActor] Control: query status");
            notify_ble_status(
                event_bus,
                stack_ref.is_some(),
                false, // not connected
                None,
                false,
            )
            .await;
        }

        _ => {
            warn!("[BleActor] Unknown control command: 0x{:02x}", cmd[0]);
        }
    }
}

/// 初始化 BLE 协议栈
async fn init_ble_stack(
    bluetooth: esp_hal::peripherals::BT<'static>,
) -> Result<
    Peripheral<'static, ExternalController<BleConnector<'static>, 1>, DefaultPacketPool>,
    &'static str,
> {
    let connector =
        BleConnector::new(bluetooth, Default::default()).map_err(|_| "BLE init failed")?;

    let controller: ExternalController<_, 1> = ExternalController::new(connector);

    // Generate unique BLE address based on device's MAC address
    let mac = esp_hal::efuse::base_mac_address();
    let bytes = mac.as_bytes();
    let unique_address = [
        0xFF, 0x88, bytes[3], bytes[4], bytes[5], 0x44,
    ];

    // Store the BLE address for use in MQTT registration
    *crate::config::BLE_ADDRESS.lock().await = Some(unique_address);

    let address: Address = Address::random(unique_address);
    info!("[BleActor] BLE address: {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        unique_address[0], unique_address[1], unique_address[2],
        unique_address[3], unique_address[4], unique_address[5]);

    let resources = BLE_RESOURCES.init(HostResources::new());

    let stack = BLE_STACK.init(trouble_host::new(controller, resources).set_random_address(address));

    let Host {
        peripheral,
        runner,
        ..
    } = stack.build();

    let spawner = unsafe { Spawner::for_current_executor().await };

    spawner.spawn(ble_runner_task(runner).unwrap());

    Ok(peripheral)
}

/// BLE Runner 任务 - 后台处理协议栈事件
///
/// 此任务由 init_ble_stack 启动，独立运行
#[embassy_executor::task]
async fn ble_runner_task(
    mut runner: Runner<'static, ExternalController<BleConnector<'static>, 1>, DefaultPacketPool>,
) {
    if let Err(e) = runner.run().await {
        error!("[BleActor::Runner] Protocol stack error: {:?}", e);
        // 注意：不 panic，让主任务决定恢复策略
    }
}

/// 清理 BLE 协议栈资源
async fn deinit_ble_stack(
    stack_ref: &mut Option<
        Peripheral<'static, ExternalController<BleConnector<'static>, 1>, DefaultPacketPool>,
    >,
) {
    info!("[BleActor] Deinitializing BLE stack...");

    // 1. 先停止广播（如果正在广播）
    if let Some(sp) = stack_ref {
        stop_advertising(sp).await;
    }

    // 2. 清理引用
    // 注意：实际资源由 StaticCell 管理，无需显式 drop
    // 这里只需将 Option 设为 None，断开引用
    *stack_ref = None;

    info!("[BleActor] BLE stack deinitialized");
}

// ========== 广播管理 ==========

/// 开始广播
///
/// # Arguments
/// * `peripheral` - BLE 外设引用
///
/// # Returns
/// * `Ok(())` - 广播启动成功
/// * `Err(&'static str)` - 启动失败原因
async fn start_advertising(
    event_bus: &'static EventBus,
    peripheral: &mut Peripheral<'_, ExternalController<BleConnector<'_>, 1>, DefaultPacketPool>,
) -> Result<(), &'static str> {
    info!("[BleActor] Starting advertising as '{}'", "VLOR-WIFI-SETUP");

    // 1. 准备广播数据
    let mut adv_data = [0u8; 31];
    let adv_len = AdStructure::encode_slice(
        &[
            AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
            AdStructure::CompleteLocalName(b"VLOR-WIFI-SETUP"),
        ],
        &mut adv_data,
    )
    .map_err(|_| "Failed to encode advertising data")?;

    // 2. 开始广播
    let advertiser = peripheral
        .advertise(
            &Default::default(),
            Advertisement::ConnectableScannableUndirected {
                adv_data: &adv_data[..adv_len],
                scan_data: &[],
            },
        )
        .await
        .map_err(|_| "Failed to start advertising")?;

    info!("[BleActor] Advertising started, waiting for connection...");

    // 🔑 关键：等待连接并处理配网会话
    // 此函数内部处理客户端重连，阻塞直到配网成功或严重错误
    match handle_provisioning_connection(advertiser).await {
        Ok(creds) => {
            info!("[BleActor] Provisioning successful");
            // 🔑 通过请求 - 响应模式保存配置
            if save_wifi_credentials(event_bus, creds).await.is_ok() {
                info!("[BleActor] Credentials saved to storage");
            } else {
                warn!("[BleActor] Failed to save credentials");
                return Err("Failed to save credentials");
            }
            Ok(())
        }
        Err(e) => {
            error!("[BleActor] Provisioning failed: {:?}", e);
            Err("Provisioning session failed")
        }
    }
}

/// 停止广播
async fn stop_advertising(
    _peripheral: &mut Peripheral<'_, ExternalController<BleConnector<'_>, 1>, DefaultPacketPool>,
) {
    // trouble_host 当前版本：停止广播需重新调用 advertise() 或依赖超时
    // 简化处理：记录日志，实际由模式切换控制
    info!("[BleActor] Advertising stopped (by policy)");
}

// ========== 配网会话处理 ==========

/// 处理单次配网连接会话
///
/// 内部循环：
/// - 等待客户端连接
/// - 处理 GATT 读写事件
/// - 收到 submit=1 且数据完整 → 返回凭据
/// - 客户端断开但未配网 → 等待重连
/// - 严重错误 → 返回错误
///
/// # Arguments
/// * `advertiser` - 广播句柄
///
/// # Returns
/// * `Ok(WifiCredentials)` - 配网成功，返回凭据
/// * `Err(ProvisioningError)` - 配网失败原因
async fn handle_provisioning_connection(
    advertiser: Advertiser<'_, ExternalController<BleConnector<'_>, 1>, DefaultPacketPool>,
) -> Result<WifiCredentials, ProvisioningError> {
    info!("[BleActor] Waiting for client connection...");

    // 1. 等待客户端连接（阻塞直到连接或超时）
    let conn = advertiser
        .accept()
        .await
        .map_err(|_| ProvisioningError::Connection)?;

    info!("[BleActor] Client connected: {:?}", conn.peer_address());

    // 2. 创建 GATT 服务器
    let server = WifiConfigServer::new_with_config(GapConfig::Peripheral(PeripheralConfig {
        name: "VLOR-ESP32-WiFi",
        appearance: &appearance::power_device::GENERIC_POWER_DEVICE,
    }))
    .map_err(|_| ProvisioningError::GattServer)?;

    // 3. 附加 GATT 服务器到连接
    let gatt_conn = conn
        .with_attribute_server(&server)
        .map_err(|_| ProvisioningError::GattServer)?;

    // 4. 配网数据缓存（固定大小，避免 heap 分配）
    let mut ssid: HVec<u8, 32> = HVec::new();
    let mut password: HVec<u8, 64> = HVec::new();
    let mut token: HVec<u8, 128> = HVec::new();
    let mut token_first_write = true; // 标记是否是 token 的首次写入

    // 5. GATT 事件循环
    loop {
        match gatt_conn.next().await {
            // === 客户端断开 ===
            GattConnectionEvent::Disconnected { reason } => {
                info!("[BleActor] Disconnected: {:?}", reason);

                // 未配网就断开 → 允许重连
                return Err(ProvisioningError::ClientDisconnected);
            }

            // === GATT 事件（读写请求）===
            GattConnectionEvent::Gatt { event } => {
                if let GattEvent::Write(write) = &event {
                    let handle = write.handle();
                    let data = write.data();

                    // 🔹 处理 SSID 写入（覆盖模式，不是追加）
                    if handle == server.wifi_service.ssid.handle {
                        ssid.clear();
                        let _ = ssid.extend_from_slice(data);
                        if let Ok(s) = from_utf8(&ssid) {
                            debug!("[BleActor] Received SSID: {}", s);
                        }
                    }

                    // 🔹 处理密码写入
                    if handle == server.wifi_service.password.handle {
                        password.clear();
                        let _ = password.extend_from_slice(data);
                        debug!("[BleActor] Received password: {} bytes", password.len());
                    }

                    // 🔹 处理 Token 写入（追加模式，因为客户端可能分多次写入）
                    if handle == server.wifi_service.token.handle {
                        if token_first_write {
                            token.clear();
                            token_first_write = false;
                        }
                        let _ = token.extend_from_slice(data);
                        info!("[BleActor] Received token: {} bytes", token.len());
                    }

                    // 🔹 处理提交信号
                    if handle == server.wifi_service.submit.handle && data.first() == Some(&1) {
                        if !ssid.is_empty() && !password.is_empty() && !token.is_empty() {
                            info!("[BleActor] Submit received, provisioning complete!");

                            let token_str = from_utf8(&token).unwrap_or("");

                            // 转换为 HString（安全转换，失败时用空字符串）
                            let creds = WifiCredentials {
                                ssid: HString::try_from(from_utf8(&ssid).unwrap_or("")).unwrap_or_default(),
                                password: HString::try_from(from_utf8(&password).unwrap_or("")).unwrap_or_default(),
                                token: HString::try_from(token_str).unwrap_or_default(),
                            };

                            // 保存 token 到全局静态变量，供 MQTT 注册使用
                            *crate::config::USER_TOKEN.lock().await = Some(token_str.to_string());

                            return Ok(creds); // 🔑 配网成功，返回凭据
                        } else {
                            warn!("[BleActor] Submit with incomplete data");
                        }
                    }
                }

                // 🔹 回复 GATT 操作（必须回复，否则客户端会超时）
                if let Ok(reply) = event.accept() {
                    let _ = reply.send().await;
                }
            }

            // === 其他事件（忽略）===
            _ => {}
        }
    }
}

// ========== 辅助函数 ==========

/// 通过 StorageActor 保存 WiFi 凭据（请求 - 响应模式）
///
/// # Arguments
/// * `creds` - WiFi 凭据
///
/// # Returns
/// * `Ok(())` - 保存成功
/// * `Err(RequestError)` - 保存失败原因
async fn save_wifi_credentials(
    event_bus: &'static EventBus,
    creds: WifiCredentials,
) -> Result<(), RequestError> {
    use embassy_time::{Duration, with_timeout};

    // 生成唯一 callback_id
    static CALLBACK_ID: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
    let cb_id = CALLBACK_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed);

    // 构建存储请求事件
    let request = SystemEvent {
        topic: Topic::StorageRequest,
        source: Subscriber::BleActor,
        priority: Priority::High,
        payload: EventPayload::StorageReq {
            key: "wifi_creds",
            op: StorageOp::Write,
            wifi_credentials: Some(creds),
        },
        callback_id: Some(cb_id),
    };

    // 发送请求到 StorageActor（点对点）
    event_bus
        .send_to(Subscriber::StorageActor, request)
        .await
        .map_err(|_| RequestError::TargetNotReady)?;

    // 等待 StorageResponse 确认
    let receiver = EventBus::get_response_receiver(cb_id);
    let response = with_timeout(Duration::from_secs(5), async {
        loop {
            let event = receiver.receive().await;
            if event.topic == Topic::StorageResponse && event.callback_id == Some(cb_id) {
                if let EventPayload::StorageRsp { result, .. } = event.payload {
                    return result;
                }
            }
        }
    })
    .await;

    match response {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => {
            error!("[BleActor] Storage write failed: {:?}", e);
            Err(RequestError::InvalidResponse)
        }
        Err(_) => {
            error!("[BleActor] Storage write timed out");
            Err(RequestError::Timeout)
        }
    }
}

/// 广播 BLE 状态变化
///
/// # Arguments
/// * `event_bus` - 全局 EventBus
/// * _sender - 事件发送器
/// * _enabled - BLE 是否启用
/// * `advertising` - 是否正在广播
/// * `peer_addr` - 连接的客户端地址（如果有）
async fn notify_ble_status(
    event_bus: &'static EventBus,
    advertising: bool,
    _connected: bool,
    peer_addr: Option<[u8; 6]>,
    is_save_wifi: bool,
) {
    let event = SystemEvent {
        topic: Topic::BleStatus,
        source: Subscriber::BleActor,
        priority: Priority::Normal,
        payload: EventPayload::BleStatus {
            advertising,
            connected: peer_addr.is_some(),
            peer_address: peer_addr,
            is_save_wifi,
        },
        callback_id: None,
    };

    // 🔑 通过 Topic 发布，只有订阅了 BleStatus 的 Actor 会收到
    event_bus.publish(Topic::BleStatus, event).await;
}

// ========== 错误类型定义 ==========

/// 配网过程错误类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProvisioningError {
    /// 广播启动失败
    Advertising,
    /// 客户端连接失败
    Connection,
    /// GATT 服务器创建/附加失败
    GattServer,
    /// 客户端在配网完成前断开（可重试）
    ClientDisconnected,
    /// 意外断开（配网完成后）
    UnexpectedDisconnect,
    /// 数据解析/验证失败
    InvalidData,
}

impl From<Error> for ProvisioningError {
    fn from(_e: Error) -> Self {
        // 简化：所有 trouble_host 错误映射为 GattServer
        ProvisioningError::GattServer
    }
}
