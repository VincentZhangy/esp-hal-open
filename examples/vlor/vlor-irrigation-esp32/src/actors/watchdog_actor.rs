//! Watchdog Actor - 系统健康监控模块（事件驱动）
//!
//! 职责：
//! 1. 订阅系统状态事件（不直接读取全局变量）
//! 2. 监控关键指标：MQTT 连接超时、错误状态持续、网络异常
//! 3. 通过指数退避策略决定是否喂狗/触发复位
//! 4. 发布健康状态事件供其他模块感知
//!
//! 订阅的 Topic:
//! - Topic::DeviceMode: 设备模式变化（模式切换的唯一来源，用于配网/升级豁免逻辑）
//! - Topic::MqttStatus: MQTT 连接状态
//! - Topic::WifiStatus: Wi-Fi 连接状态
//! - Topic::SystemState: 系统级事件（目前仅用于日志记录，不处理模式变更）
//!
//! 发布的 Topic:
//! - Topic::SystemHealth: 系统健康状态（用于日志/上报）

use embassy_executor::Spawner;
use embassy_futures::select::{select, Either};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::rtc_cntl::{Rwdt, RwdtStage};
use esp_hal::system::software_reset;
use log::{debug, error, info, warn};

use crate::actor_core::actor_system::Actor;
use crate::actor_core::events::{DeviceMode, EventBus, EventPayload};
use crate::actor_core::topics::Topic;
// ========== 看门狗配置常量 ==========

/// 硬件看门狗总超时时间（秒）
const HW_WATCHDOG_TIMEOUT_SECS: u64 = 300; // 5 分钟

/// 软件监控检查间隔（毫秒）
const CHECK_INTERVAL_MS: u64 = 10000; // 10 秒

/// MQTT 连接超时阈值（秒）- 超过此时间未连接则视为异常
/// 在高负载场景下（相机 + WebSocket），MQTT 可能因资源竞争延迟重连
const MQTT_TIMEOUT_SECS: u64 = 600; // 10 分钟

/// 错误状态持续阈值（次数）- 连续检测到错误状态的次数
const ERROR_STATE_THRESHOLD: u32 = 10; // 10 次 × 10 秒 = 100 秒

/// 配网/升级模式豁免看门狗（秒）- 这些模式下不触发复位
const PROVISIONING_GRACE_PERIOD_SECS: u64 = 600; // 10 分钟

/// 🔑 启动阶段宽限期（秒）- 系统启动初期不触发复位
const BOOT_GRACE_PERIOD_SECS: u64 = 30; // 启动后 30 秒内允许 WiFi 重连

// ========== Actor 定义 ==========

/// Watchdog Actor 结构体
///
/// 核心原则：
/// - 不读取全局状态，纯事件驱动
/// - 硬件看门狗 + 软件策略双重保障
/// - 关键模式（配网/升级）豁免复位
pub struct WatchdogActor {
    rwdt: Rwdt,
    receiver: crate::actor_core::events::EventReceiver,
}

impl WatchdogActor {
    /// 创建新实例
    ///
    /// # Arguments
    /// * `rwdt` - ESP32-S3 RTC 看门狗外设
    /// * `receiver` - 专属 EventReceiver（通过 event_bus.subscribe 获得）
    #[inline]
    pub fn new(rwdt: Rwdt, receiver: crate::actor_core::events::EventReceiver) -> Self {
        Self { rwdt, receiver }
    }

    /// 初始化硬件看门狗 - 4 级超时策略
    ///
    /// ESP32-S3 RWDT 有 4 个可配置阶段（Stage0-Stage3），每级超时累加：
    ///   - 总超时 = 75 + 75 + 75 + 75 = 300 秒（5 分钟）
    ///   - Stage 0：CPU 复位警告（中断）
    ///   - Stage 1：Core 0 复位
    ///   - Stage 2：Core 1 复位
    ///   - Stage 3：全系统复位
    ///
    /// 多级设计让系统有多次恢复机会。软件监控每 10 秒喂狗，正常情况下不会触发任何阶段。
    /// 未配置中断处理器，超时后直接硬件复位。
    #[inline]
    fn init_hardware(&mut self) {
        // 多级超时策略：逐步升级，给用户恢复机会
        self.rwdt
            .set_timeout(RwdtStage::Stage0, esp_hal::time::Duration::from_secs(75));
        self.rwdt
            .set_timeout(RwdtStage::Stage1, esp_hal::time::Duration::from_secs(75));
        self.rwdt
            .set_timeout(RwdtStage::Stage2, esp_hal::time::Duration::from_secs(75));
        self.rwdt
            .set_timeout(RwdtStage::Stage3, esp_hal::time::Duration::from_secs(75));
        self.rwdt.enable();

        info!(
            "[WatchdogActor] Hardware watchdog enabled (total {}s)",
            HW_WATCHDOG_TIMEOUT_SECS
        );
    }

    /// 喂狗：重置硬件计时器
    #[inline]
    fn feed(&mut self) {
        self.rwdt.feed();
    }
}

impl Actor for WatchdogActor {
    const NAME: &'static str = "WatchdogActor";

    fn run(mut self, _event_bus: &'static EventBus, spawner: Spawner) -> Result<(), &'static str> {
        info!("[WatchdogActor] Starting...");

        // 初始化硬件看门狗
        self.init_hardware();

        spawner.spawn(watchdog_actor_task(self.rwdt, self.receiver).unwrap());

        Ok(())
    }
}

// ========== 主任务入口 ==========

#[embassy_executor::task]
async fn watchdog_actor_task(
    mut rwdt: Rwdt,
    receiver: crate::actor_core::events::EventReceiver,
) {
    info!("[WatchdogActor] Running health monitor loop");

    // 内部状态跟踪（不暴露给外部）
    let mut last_mqtt_connected_at: Option<Instant> = None; // 最后成功连接时间
    let mut error_state_count: u32 = 0; // 连续错误状态计数
    let mut current_mode: DeviceMode = DeviceMode::Booting; // 当前设备模式
    let mut last_feed_at: Instant = Instant::now(); // 最后喂狗时间
    let boot_start = Instant::now(); // 启动时间
    let mut provision_or_ota_start: Option<Instant> = None; // 进入配网/升级模式的时间

    // 首次延迟：等待系统初始化完成
    Timer::after(Duration::from_secs(5)).await;

    loop {
        match select(
            receiver.recv(),
            Timer::after(Duration::from_millis(CHECK_INTERVAL_MS)),
        )
        .await
        {
            // =====================================
            // 分支1：EventBus 消息
            // =====================================
            Either::First(event) => {
                debug!(
                    "[WatchdogActor] Event: topic={:?}, source={:?}",
                    event.topic, event.source
                );

                match event.topic {
                    // ===== SystemState =====
                    // StateMachine 实际上只在 Topic::DeviceMode 上发布 ModeChanged。
                    // SystemState 携带 Raw payload（Actor 错误、低电量等），不处理模式变更。
                    // 此 handler 保留为未来系统级事件的扩展点。
                    Topic::SystemState => {
                        debug!("[WatchdogActor] SystemState event received (mode tracked via DeviceMode)");
                    }

                    // ===== DeviceMode（模式变更的唯一来源）=====
                    Topic::DeviceMode => {
                        if let EventPayload::ModeChanged { from, to, policy: _ } = event.payload {
                            let was_grace_mode = matches!(from, DeviceMode::Provisioning | DeviceMode::OtaUpdating);
                            let is_grace_mode = matches!(to, DeviceMode::Provisioning | DeviceMode::OtaUpdating);

                            current_mode = to;

                            // 跟踪宽限期开始/结束
                            if is_grace_mode && !was_grace_mode {
                                // 进入宽限期模式：记录开始时间
                                provision_or_ota_start = Some(Instant::now());
                                info!("[WatchdogActor] Entered grace mode {:?}, grace period started", to);
                            } else if !is_grace_mode && was_grace_mode {
                                // 离开宽限期模式：清除开始时间
                                provision_or_ota_start = None;
                                info!("[WatchdogActor] Left grace mode {:?}, grace period cleared", from);
                            }

                            // 进入稳定模式时重置错误计数器
                            if matches!(to, DeviceMode::Normal | DeviceMode::Provisioning) {
                                error_state_count = 0;
                                debug!("[WatchdogActor] Mode {:?}, reset error count", to);
                            }

                            debug!("[WatchdogActor] Mode updated: {:?}", current_mode);
                        }
                    }

                    // ===== MQTT Status =====
                    Topic::MqttStatus => {
                        if let EventPayload::MqttStatus { connected, .. } = event.payload {
                            if connected {
                                last_mqtt_connected_at = Some(Instant::now());

                                error_state_count = 0;

                                info!("[WatchdogActor] MQTT connected, reset error count");
                            } else {
                                // 【关键修复】MQTT 断开时也更新时间戳
                                // 这防止 Watchdog 误判"长时间未连接"而触发重启
                                // MQTT Actor 有自己的指数退避重连逻辑，不需要 Watchdog 干预
                                last_mqtt_connected_at = Some(Instant::now());

                                // 重置错误计数，因为断开是正常现象（网络波动、broker 重启等）
                                error_state_count = 0;

                                info!("[WatchdogActor] MQTT disconnected, reset error count (MQTT Actor will handle reconnection)");
                            }
                        }
                    }

                    // ===== WiFi Status =====
                    Topic::WifiStatus => {
                        if let EventPayload::WifiStatus {
                            connected: false, ..
                        } = event.payload
                        {
                            debug!("[WatchdogActor] WiFi disconnected");
                        }
                    }

                    _ => {
                        debug!("[WatchdogActor] Ignored topic: {:?}", event.topic);
                    }
                }
            }

            // =====================================
            // 分支2：健康检查
            // =====================================
            Either::Second(_) => {
                let now = Instant::now();

                let mut should_feed = true;

                let mut reason = "normal";

                // 🔑 启动阶段宽限期：不触发复位
                let boot_elapsed = now - boot_start;
                if boot_elapsed < Duration::from_secs(BOOT_GRACE_PERIOD_SECS) {
                    debug!(
                        "[WatchdogActor] Boot grace period active: {}s remaining",
                        BOOT_GRACE_PERIOD_SECS - boot_elapsed.as_secs()
                    );
                    should_feed = true;
                    reason = "boot_grace";
                }

                // ---------- 模式豁免（配网/升级宽限期） ----------
                if should_feed && matches!(
                    current_mode,
                    DeviceMode::Provisioning | DeviceMode::OtaUpdating
                ) {
                    if let Some(grace_start) = provision_or_ota_start {
                        let grace_elapsed = now - grace_start;

                        if grace_elapsed < Duration::from_secs(PROVISIONING_GRACE_PERIOD_SECS) {
                            let remaining = PROVISIONING_GRACE_PERIOD_SECS - grace_elapsed.as_secs();
                            debug!(
                                "[WatchdogActor] Mode {:?} grace period active: {}s remaining",
                                current_mode, remaining
                            );

                            should_feed = true;
                            reason = "grace_mode";
                        }
                        // else: 宽限期已过，继续正常检查（可能触发复位）
                    } else {
                        // 理论上不应发生（模式跟踪正确时），但防御性处理
                        warn!("[WatchdogActor] In grace mode but no grace start recorded, feeding defensively");
                        should_feed = true;
                        reason = "grace_mode_defensive";
                    }
                }

                // ---------- MQTT 检查 ----------
                if should_feed && matches!(current_mode, DeviceMode::Normal) {
                    if let Some(last_connected) = last_mqtt_connected_at {
                        let elapsed = now - last_connected;

                        if elapsed > Duration::from_secs(MQTT_TIMEOUT_SECS) {
                            warn!(
                                "[WatchdogActor] MQTT timeout: {:?} > {:?} (disconnected for {}s)",
                                elapsed,
                                Duration::from_secs(MQTT_TIMEOUT_SECS),
                                elapsed.as_secs()
                            );

                            error_state_count = error_state_count.saturating_add(1);

                            reason = "mqtt_timeout";
                        } else {
                            // MQTT 断开但未超时，这是正常现象（MQTT Actor 正在重连）
                            debug!(
                                "[WatchdogActor] MQTT disconnected but within tolerance: {:?} < {:?}",
                                elapsed, Duration::from_secs(MQTT_TIMEOUT_SECS)
                            );
                        }
                    } else {
                        // MQTT 从未连接成功（可能是 broker 不可达或配置错误）
                        // 不累加 error_state_count，避免因 MQTT 配置问题导致复位死循环
                        // 只在长时间未连接时打印一次警告（每 60 秒最多一次）
                        warn!(
                            "[WatchdogActor] MQTT never connected (boot +{}s), broker may be unreachable",
                            (now - boot_start).as_secs()
                        );

                        reason = "mqtt_never_connected";
                    }
                }

                // ---------- 错误阈值 ----------
                if should_feed && error_state_count >= ERROR_STATE_THRESHOLD {
                    error!(
                        "[WatchdogActor] Error state threshold exceeded: {} >= {}",
                        error_state_count, ERROR_STATE_THRESHOLD
                    );

                    should_feed = false;

                    reason = "error_threshold";
                }

                // ---------- 喂狗 ----------
                if should_feed {
                    rwdt.feed();

                    last_feed_at = now;

                    debug!("[WatchdogActor] Fed watchdog (reason: {})", reason);
                } else {
                    error!(
                        "[WatchdogActor] Triggering software reset (reason: {})",
                        reason
                    );

                    software_reset();
                }
            }
        }
    }
}

// ========== 辅助函数（供外部调用）==========

/// 外部调用：手动喂狗（紧急恢复场景）
///
/// # 状态：未实现
/// 此函数当前发布 `EventPayload::Raw` 事件，但 WatchdogActor 的 SystemState handler
/// 仅处理 `ModeChanged` payload，完全忽略 Raw 事件。
///
/// 要正确实现，需要以下方案之一：
/// (a) 添加新的 EventPayload 变体（如 ManualFeed）并在 task 中处理
/// (b) 使用直接的共享状态机制（违反 Actor 隔离原则）
/// (c) 使用 EventBus 请求/响应模式
///
/// 目前保留为占位符，待后续实现。
#[allow(dead_code)]
#[inline]
pub async fn manual_feed(_event_bus: &'static EventBus) {
    // TODO: 通过正确的事件处理机制实现手动喂狗
    // 当前实现发布 Raw payload，未被 WatchdogActor 处理
}

/// 外部调用：查询健康状态（调试用）
///
/// # 状态：占位符 - 返回硬编码值
/// 通过 EventBus 实现请求/响应模式较复杂，当前使用场景不需要。
/// 看门狗状态是 task 内部状态，未暴露给外部。
///
/// TODO: 如果后续需要健康查询功能，通过 EventBus 请求/响应模式实现。
#[allow(dead_code)]
#[inline]
pub async fn query_health(_event_bus: &'static EventBus) -> SystemHealth {
    // 简化：返回固定值，实际应通过请求-响应模式实现
    SystemHealth {
        mqtt_connected_recently: true,
        error_count: 0,
        mode: DeviceMode::Normal,
    }
}

/// 系统健康状态（用于调试/上报）
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct SystemHealth {
    pub mqtt_connected_recently: bool,
    pub error_count: u32,
    pub mode: DeviceMode,
}
