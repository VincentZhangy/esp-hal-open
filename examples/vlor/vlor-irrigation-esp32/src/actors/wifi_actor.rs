//! WiFi Actor - 自治管理连接状态（指数退避重连版）
//!
//! 职责：
//! 1. 响应 DeviceMode 策略（开/关/扫描）
//! 2. 内部管理连接/断开/重连细节（指数退避）
//! 3. 仅广播"最终状态"（不广播重连过程）
//! 4. 稳定连接后重置退避计数器

#![allow(dead_code)] // esp_radio API 可能变化

use core::sync::atomic::{AtomicBool, Ordering};

use crate::actor_core::actor_system::Actor;
use crate::actor_core::events::{EventBus, EventPayload, Priority, RadioState, StorageOp, SystemEvent, WifiCredentials};
use crate::actor_core::topics::{Subscriber, Topic};
use embassy_executor::Spawner;
use embassy_futures::select::{select, Either};
use embassy_net::{Stack, StackResources};
use embassy_time::{Duration, Instant, Timer};
use esp_radio::wifi::scan::ScanConfig;
use esp_radio::wifi::{
    Config, ControllerConfig, Interface, WifiController, sta::StationConfig,
};
use log::{debug, error, info, warn};
use static_cell::StaticCell;
// ========== 静态资源 ==========

/// 网络栈资源（全局单例）
/// 增加到 10 个槽位以支持：WebSocket、MQTT、HTTP、DNS 等并发 socket 连接
static NET_RESOURCES: StaticCell<StackResources<10>> = StaticCell::new();

/// 网络栈引用（供其他模块访问）
pub static GLOBAL_STACK: StaticCell<Stack<'static>> = StaticCell::new();
pub static STACK_INITED: AtomicBool = AtomicBool::new(false);
pub static mut STACK_REF: Option<&'static Stack<'static>> = None;

// ========== Actor 定义 ==========

/// WiFi Actor 结构体
pub struct WifiActor {
    wifi_peripheral: esp_hal::peripherals::WIFI<'static>,
    receiver: crate::actor_core::events::EventReceiver,
}

impl WifiActor {
    #[inline]
    pub fn new(
        wifi_peripheral: esp_hal::peripherals::WIFI<'static>,
        receiver: crate::actor_core::events::EventReceiver,
    ) -> Self {
        Self {
            wifi_peripheral,
            receiver,
        }
    }
}

impl Actor for WifiActor {
    const NAME: &'static str = "WifiActor";

    fn run(self, event_bus: &'static EventBus, spawner: Spawner) -> Result<(), &'static str> {
        info!("[WifiActor] Starting...");

        spawner
            .spawn(wifi_actor_task(
                self.wifi_peripheral,
                self.receiver,
                event_bus,
            ).unwrap());

        Ok(())
    }
}

// ========== 凭据请求状态 ==========

/// 等待凭据响应时的挂起状态
struct PendingCredentials {
    callback_id: u8,
}

impl PendingCredentials {
    fn try_complete(&mut self, event: &SystemEvent) -> Option<Result<WifiCredentials, &'static str>> {
        warn!("[WifiActor] Trying to complete pending credentials request");
        if event.topic == Topic::StorageResponse && event.callback_id == Some(self.callback_id) {
            if let EventPayload::StorageRsp { key, result } = &event.payload {
                if *key == "wifi_creds" {
                    return Some(match result {
                        Ok(Some(creds)) => Ok(creds.clone()),
                        Ok(None) => Err("WiFi credentials not found in storage"),
                        Err(_) => Err("Storage read error"),
                    });
                }
            }
        }
        None
    }
}

// ========== 主任务入口 ==========

#[embassy_executor::task]
async fn wifi_actor_task(
    wifi_peripheral: esp_hal::peripherals::WIFI<'static>,
    receiver: crate::actor_core::events::EventReceiver,
    event_bus: &'static EventBus,
) {
    info!("[WifiActor] Initializing...");

    // 状态跟踪
    let mut wifi_enabled = false; // 初始为 false，收到 DeviceMode::Normal 后才启用
    let mut reconnect_attempts: u32 = 0;
    let mut last_connected_at: Option<Instant> = None;
    let mut controller: Option<WifiController<'static>> = None;
    let mut stack: Option<Stack<'static>> = None;

    // 凭据请求状态
    let mut pending_credentials: Option<PendingCredentials> = None;

    // 重连配置
    const BASE_DELAY_SECS: u32 = 1;
    const MAX_DELAY_SECS: u32 = 60;
    const STABLE_THRESHOLD: Duration = Duration::from_secs(300);

    // 初始化底层驱动（只执行一次）
    match init_wifi_driver(wifi_peripheral, event_bus).await {
        Ok((ctrl, net_stack)) => {
            controller = Some(ctrl);
            stack = Some(net_stack);
        }
        Err(e) => {
            error!("[WifiActor] Driver init failed: {}", e);
            notify_wifi_status(event_bus, false, None, Some(0xFF)).await;
        }
    }

    info!("[WifiActor] Entering main loop");

    loop {
        match select(receiver.recv(), Timer::after(Duration::from_secs(2))).await {
            // ===================================
            // 分支1：EventBus 事件
            // ===================================
            Either::First(event) => {
                debug!(
                    "[WifiActor] Event: topic={:?}, source={:?}",
                    event.topic, event.source
                );

                // 优先检查是否是凭据响应
                if let Some(pending) = &mut pending_credentials {
                    if let Some(result) = pending.try_complete(&event) {
                        pending_credentials = None;
                        match result {
                            Ok(creds) => {
                                info!("[WifiActor] Received credentials for: {}", creds.ssid);
                                if let (Some(ctrl), Some(s)) = (&mut controller, &stack) {
                                    if do_connect_with_creds(ctrl, s, &creds, event_bus).await.is_ok() {
                                        reconnect_attempts = 0;
                                        last_connected_at = Some(Instant::now());
                                    }
                                }
                            }
                            Err(e) => {
                                error!("[WifiActor] Failed to load credentials: {}", e);
                                notify_wifi_status(event_bus, false, None, None).await;
                            }
                        }
                        continue;
                    }
                }

                match event.topic {
                    Topic::DeviceMode => {
                        if let EventPayload::ModeChanged {
                            policy, to, from, ..
                        } = event.payload
                        {
                            info!(
                                "[WifiActor] ModeChanged: {:?} -> {:?}, policy.wifi={:?}",
                                from, to, policy.wifi
                            );

                            handle_mode_policy(
                                policy.wifi,
                                &mut wifi_enabled,
                                &mut controller,
                                &mut stack,
                                &mut pending_credentials,
                                event_bus,
                            )
                            .await;
                        }
                    }
                    Topic::WifiControl => {
                        if let EventPayload::Raw(cmd) = event.payload {
                            handle_control_command(
                                cmd.as_slice(),
                                &mut reconnect_attempts,
                                &mut controller,
                                &mut pending_credentials,
                                &mut stack,
                                event_bus,
                            )
                            .await;
                        }
                    }
                    Topic::StorageResponse => {
                        debug!("[WifiActor] Ignored storage response (not waiting for credentials)");
                    }
                    _ => {
                        debug!("[WifiActor] Ignored topic: {:?}", event.topic);
                    }
                }
            }

            // ===================================
            // 分支2：连接监控 + 自动重连
            // ===================================
            Either::Second(_) => {
                // 只有在 WiFi 已启用且控制器存在时才检查连接
                if !wifi_enabled || controller.is_none() {
                    continue;
                }

                let is_connected = check_connection_status(&stack);

                if !is_connected {
                    // 断开状态，尝试重连
                    notify_wifi_status(event_bus, false, None, None).await;

                    let is_stable = last_connected_at
                        .map(|since| Instant::now() - since >= STABLE_THRESHOLD)
                        .unwrap_or(false);

                    let delay = calculate_backoff(
                        reconnect_attempts,
                        is_stable,
                        BASE_DELAY_SECS,
                        MAX_DELAY_SECS,
                    );

                    debug!(
                        "[WifiActor] Reconnect attempt #{} in {}s (stable={})",
                        reconnect_attempts + 1,
                        delay,
                        is_stable
                    );

                    Timer::after(Duration::from_secs(delay as u64)).await;

                    reconnect_attempts = reconnect_attempts.saturating_add(1);

                    // 请求凭据并连接
                    if pending_credentials.is_none() {
                        request_credentials_and_connect(
                            &mut controller,
                            &mut stack,
                            &mut pending_credentials,
                            event_bus,
                        )
                        .await;
                    }
                } else {
                    // 已连接，检查是否稳定
                    if let Some(since) = last_connected_at {
                        if Instant::now() - since >= STABLE_THRESHOLD {
                            if reconnect_attempts > 0 {
                                debug!("[WifiActor] Connection stable, resetting reconnect counter");
                                reconnect_attempts = 0;
                            }
                        }
                    }
                }
            }
        }
    }
}

// ========== 驱动初始化 ==========

async fn init_wifi_driver(
    wifi_peripheral: esp_hal::peripherals::WIFI<'static>,
    _event_bus: &'static EventBus,
) -> Result<(WifiController<'static>, Stack<'static>), &'static str> {
    info!("[WifiActor] Initializing WiFi driver...");

    let controller = WifiController::new(wifi_peripheral, ControllerConfig::default())
        .map_err(|_| "esp_radio init failed")?;

    let wifi_interface = Interface::station();

    let config = embassy_net::Config::dhcpv4(Default::default());

    let rng = esp_hal::rng::Rng::new();
    let seed = (rng.random() as u64) << 32 | rng.random() as u64;

    let (stack, runner) = embassy_net::new(
        wifi_interface,
        config,
        NET_RESOURCES.init(StackResources::<10>::new()),
        seed,
    );

    unsafe {
        let spawner = Spawner::for_current_executor().await;
        spawner.spawn(net_runner_task(runner).unwrap());
    }

    info!("[WifiActor] WiFi driver initialized");
    Ok((controller, stack))
}

#[embassy_executor::task]
async fn net_runner_task(mut runner: embassy_net::Runner<'static, Interface>) {
    runner.run().await
}

// ========== 模式策略处理 ==========

async fn handle_mode_policy(
    target_state: RadioState,
    wifi_enabled: &mut bool,
    controller: &mut Option<WifiController<'static>>,
    stack: &mut Option<Stack<'static>>,
    pending_credentials: &mut Option<PendingCredentials>,
    event_bus: &'static EventBus,
) {
    match target_state {
        RadioState::On => {
            if !*wifi_enabled {
                info!("[WifiActor] Policy: enabling WiFi");
                *wifi_enabled = true;

                // 启用 WiFi 后立即尝试连接
                request_credentials_and_connect(controller, stack, pending_credentials, event_bus).await;
            }
        }

        RadioState::Off => {
            if *wifi_enabled {
                info!("[WifiActor] Policy: disabling WiFi");
                *wifi_enabled = false;

                if let Some(ctrl) = controller {
                    let _ = ctrl.disconnect_async().await;
                    // In esp-radio 0.18, stop_async() was removed.
                    // Dropping the controller stops it automatically.
                }

                notify_wifi_status(event_bus, false, None, None).await;
            }
        }

        RadioState::ScanOnly => {
            info!("[WifiActor] Policy: scan only");
            if let Some(ctrl) = controller {
                let scan_config = ScanConfig::default();
                match ctrl.scan_async(&scan_config).await {
                    Ok(ap_list) => {
                        info!("[WifiActor] Scan found {} APs", ap_list.len());
                    }
                    Err(e) => {
                        warn!("[WifiActor] Scan failed: {:?}", e);
                    }
                }
            }
        }
    }
}

// ========== 控制命令处理 ==========

async fn handle_control_command(
    cmd: &[u8],
    reconnect_attempts: &mut u32,
    controller: &mut Option<WifiController<'static>>,
    pending_credentials: &mut Option<PendingCredentials>,
    stack: &mut Option<Stack<'static>>,
    event_bus: &'static EventBus,
) {
    if cmd.is_empty() {
        return;
    }

    match cmd[0] {
        0x01 => {
            info!("[WifiActor] Control: manual reconnect");
            *reconnect_attempts = 0;
            request_credentials_and_connect(controller, stack, pending_credentials, event_bus).await;
        }
        0x02 => {
            info!("[WifiActor] Control: force disconnect");
            if let Some(ctrl) = controller {
                let _ = ctrl.disconnect_async().await;
                notify_wifi_status(event_bus, false, None, None).await;
            }
        }
        0x03 => {
            info!("[WifiActor] Control: load credentials and connect");
            *reconnect_attempts = 0;
            request_credentials_and_connect(controller, stack, pending_credentials, event_bus).await;
        }
        _ => {
            warn!("[WifiActor] Unknown control command: 0x{:02x}", cmd[0]);
        }
    }
}

// ========== 连接辅助函数 ==========

/// 请求凭据并准备连接（非阻塞）
async fn request_credentials_and_connect(
    controller: &mut Option<WifiController<'static>>,
    stack: &mut Option<Stack<'static>>,
    pending_credentials: &mut Option<PendingCredentials>,
    event_bus: &'static EventBus,
) {
    // 如果已经在等待凭据，不重复请求
    if pending_credentials.is_some() {
        return;
    }

    // 确保控制器和栈存在
    if controller.is_none() || stack.is_none() {
        error!("[WifiActor] Controller or stack not initialized");
        return;
    }

    match request_wifi_credentials(event_bus).await {
        Ok(cb_id) => {
            *pending_credentials = Some(PendingCredentials { callback_id: cb_id });
            debug!("[WifiActor] Requested credentials (callback_id={})", cb_id);
        }
        Err(e) => {
            error!("[WifiActor] Failed to send credential request: {}", e);
        }
    }
}

/// 使用已知凭据执行连接
async fn do_connect_with_creds(
    controller: &mut WifiController<'_>,
    stack: &Stack<'static>,
    creds: &WifiCredentials,
    event_bus: &'static EventBus,
) -> Result<(), &'static str> {
    info!("[WifiActor] Connecting to: {}", creds.ssid);

    // In esp-radio 0.18, is_started() and start_async() were removed.
    // set_config() implicitly starts the controller as needed.
    // If already connected, disconnect first.
    if controller.is_connected() {
        debug!("[WifiActor] Already connected, disconnecting first");
        let _ = controller.disconnect_async().await;
    }

    // 1. Configure Station
    let station_config = Config::Station(
        StationConfig::default()
            .with_ssid(creds.ssid.as_str())
            .with_password(creds.password.as_str().into()),
    );

    controller
        .set_config(&station_config)
        .map_err(|_| "Failed to set config")?;

    // 2. Execute connection (controller is implicitly started by set_config)
    controller
        .connect_async()
        .await
        .map_err(|_| "Connect async failed")?;

    // 3. Poll for DHCP completion (up to 15s, checking every 500ms)
    let dhcp_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(config) = stack.config_v4() {
            let ip = config.address.address();
            info!("[WifiActor] Connected with IP: {}", ip);

            register_global_stack(stack);
            notify_wifi_status(event_bus, true, Some(ip), None).await;
            return Ok(());
        }
        if Instant::now() >= dhcp_deadline {
            break;
        }
        Timer::after(Duration::from_millis(500)).await;
    }

    warn!("[WifiActor] DHCP timeout after 15s, disconnecting");
    let _ = controller.disconnect_async().await;
    Err("DHCP timeout")
}

/// 发起 WiFi 凭据请求（非阻塞）
async fn request_wifi_credentials(event_bus: &'static EventBus) -> Result<u8, &'static str> {
    info!("[WifiActor] Requesting WiFi credentials");
    static CALLBACK_ID: core::sync::atomic::AtomicU8 =
        core::sync::atomic::AtomicU8::new(0);
    let cb_id = CALLBACK_ID.fetch_add(1, Ordering::Relaxed);

    let request = SystemEvent {
        topic: Topic::StorageRequest,
        source: Subscriber::WifiActor,
        priority: Priority::High,
        payload: EventPayload::StorageReq {
            key: "wifi_creds",
            op: StorageOp::Read,
            wifi_credentials: None,
        },
        callback_id: Some(cb_id),
    };

    event_bus
        .send_to(Subscriber::StorageActor, request)
        .await
        .map_err(|_| "Failed to send storage request")?;

    Ok(cb_id)
}

// ========== 状态监控与通知 ==========

/// 公开的 WiFi 连接状态检查（供其他 Actor 使用）
pub fn is_wifi_connected() -> bool {
    unsafe {
        STACK_REF
            .and_then(|s| {
                if s.is_link_up() && s.is_config_up() {
                    Some(true)
                } else {
                    None
                }
            })
            .unwrap_or(false)
    }
}

/// 检查当前连接状态
#[inline]
fn check_connection_status(stack: &Option<Stack<'static>>) -> bool {
    stack
        .as_ref()
        .map(|s| s.is_link_up() && s.is_config_up())
        .unwrap_or(false)
}

/// 获取当前 IP 地址
#[inline]
fn get_ip_address(stack: &Stack<'static>) -> Option<embassy_net::Ipv4Address> {
    stack.config_v4().map(|c| c.address.address())
}

/// 广播 Wi-Fi 状态变化
async fn notify_wifi_status(
    event_bus: &'static EventBus,
    connected: bool,
    ip: Option<embassy_net::Ipv4Address>,
    reason: Option<u8>,
) {
    let event = SystemEvent {
        topic: Topic::WifiStatus,
        source: Subscriber::WifiActor,
        priority: Priority::High,
        payload: EventPayload::WifiStatus {
            connected,
            ip,
            reason,
        },
        callback_id: None,
    };
    event_bus.publish(Topic::WifiStatus, event).await;
}

/// 注册全局栈引用并标记为就绪
#[inline]
fn register_global_stack(stack: &Stack<'static>) {
    let stack_ref: &'static _ = GLOBAL_STACK.init(stack.clone());
    unsafe { STACK_REF = Some(stack_ref) };
    STACK_INITED.store(true, Ordering::SeqCst);
    info!("[WifiActor] Global stack registered and marked as ready");
}

// ========== 指数退避算法 ==========

#[inline]
fn calculate_backoff(attempts: u32, is_stable: bool, base: u32, max: u32) -> u32 {
    if is_stable {
        return base;
    }
    let delay = base.saturating_mul(1 << attempts.min(6));
    delay.min(max)
}
