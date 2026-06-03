//! StateMachine Actor - 全局决策层（只决策，不执行）
//!
//! 职责：
//! 1. 维护 DeviceMode（设备级工作模式）
//! 2. 监听触发事件，决策模式切换
//! 3. 广播模式策略，协调各 Actor
//! 4. ❌ 不直接调用其他 Actor 的方法
//! 5. ❌ 不管理模块内部状态流转
//!
//! 订阅的 Topic:
//! - Topic::ButtonEvent: 用户交互触发
//! - Topic::SystemState: 启动/看门狗/电量
//! - Topic::WifiStatus: 网络异常时降级
//! - Topic::MqttStatus: MQTT 连接状态
//! - Topic::MqttCommand: 云端远程指令
//!
//! 发布的 Topic:
//! - Topic::DeviceMode: 模式切换通知（携带策略）
//! - Topic::SystemState: 系统生命周期事件
//! - Topic::StorageRequest: 读取配置请求（启动时）

use embassy_executor::Spawner;
use embassy_time::{Duration, Instant};
use heapless::Vec as HVec;
use log::{debug, error, info, warn};

use crate::actor_core::actor_system::{Actor, StateMachineConfig};
use crate::actor_core::events::{
    ButtonEventType, DeviceMode, EventBus, EventPayload, Priority,
    RequestError, StorageError, StorageOp, SystemEvent, MAX_RAW_PAYLOAD_SIZE,
};
use crate::actor_core::topics::{Subscriber, Topic};
// ========== Actor 定义 ==========

/// StateMachine Actor 结构体
pub struct StateMachineActor {
    config: StateMachineConfig,
    receiver: crate::actor_core::events::EventReceiver,
}

impl StateMachineActor {
    #[inline]
    pub fn new(
        config: StateMachineConfig,
        receiver: crate::actor_core::events::EventReceiver,
    ) -> Self {
        Self { config, receiver }
    }
}

impl Actor for StateMachineActor {
    const NAME: &'static str = "StateMachine";

    fn run(self, event_bus: &'static EventBus, spawner: Spawner) -> Result<(), &'static str> {
        info!("[StateMachine] Starting...");

        spawner.spawn(state_machine_task(self, event_bus).unwrap());

        Ok(())
    }
}

// ========== 主任务入口 ==========

#[embassy_executor::task]
async fn state_machine_task(sm: StateMachineActor, event_bus: &'static EventBus) {
    debug!("[StateMachine] Initializing event loop");

    let mut current_mode = DeviceMode::Booting;
    let boot_start = Instant::now();
    const BOOT_TIMEOUT_SECS: u64 = 30;

    info!("[StateMachine] Initial mode: {:?}", current_mode);

    // 🔑 启动时检查 WiFi 配置（通过 StorageActor 请求 - 响应）
    let has_wifi_config = check_wifi_config_exists(event_bus).await;

    if has_wifi_config {
        info!("[StateMachine] WiFi config found, entering Normal mode");
        transition_to(event_bus, &mut current_mode, DeviceMode::Normal).await;
    } else {
        info!("[StateMachine] No WiFi config, entering Provisioning mode");
        transition_to(event_bus, &mut current_mode, DeviceMode::Provisioning).await;
    }

    info!("[StateMachine] Running event loop, mode={:?}", current_mode);

    loop {
        let event = sm.receiver.recv().await;
        debug!(
            "[StateMachine] Event: topic={:?}, source={:?}",
            event.topic, event.source
        );

        if let Some(target_mode) =
            decide_next_mode(current_mode, &event, boot_start, BOOT_TIMEOUT_SECS)
        {
            if target_mode != current_mode {
                info!(
                    "[StateMachine] Mode transition: {:?} → {:?}",
                    current_mode, target_mode
                );
                transition_to(event_bus, &mut current_mode, target_mode).await;
            }
        }
    }
}

// ========== 模式决策引擎（纯函数）==========

#[inline]
fn decide_next_mode(
    current: DeviceMode,
    event: &SystemEvent,
    boot_start: Instant,
    boot_timeout_secs: u64,
) -> Option<DeviceMode> {
    match (current, event.topic, &event.payload) {
        // === 用户交互：长按切换配网模式 ===
        (
            _,
            Topic::ButtonEvent,
            EventPayload::ButtonEvent {
                event: ButtonEventType::LongPress,
                ..
            },
        ) => Some(match current {
            DeviceMode::Normal => DeviceMode::Provisioning,
            DeviceMode::Provisioning => DeviceMode::Normal,
            _ => current,
        }),

        // === 启动超时 ===
        (DeviceMode::Booting, Topic::SystemState, _) => {
            if boot_start.elapsed() > Duration::from_secs(boot_timeout_secs) {
                Some(DeviceMode::Normal)
            } else {
                None
            }
        }

        // === 低电量：强制低功耗 ===
        (_, Topic::SystemState, EventPayload::Raw(data)) if data.contains(&0x01) => {
            warn!("[StateMachine] Low battery detected");
            Some(DeviceMode::LowPower)
        }

        // === 云端指令 ===
        (_, Topic::MqttCommand, EventPayload::Raw(cmd)) => handle_remote_command(cmd),

        // === BLE 配网状态 ===
        (
            _,
            Topic::BleStatus,
            EventPayload::BleStatus {
                advertising: _advertising,
                connected: _connected,
                peer_address: _peer_address,
                is_save_wifi,
            },
        ) => {
            if *is_save_wifi {
                Some(DeviceMode::Normal)
            } else {
                None
            }
        }

        // === 默认：不切换 ===
        _ => None,
    }
}

// ========== 模式切换执行 ==========

async fn transition_to(event_bus: &'static EventBus, current: &mut DeviceMode, target: DeviceMode) {
    let policy = target.policy();

    let mode_event = SystemEvent {
        topic: Topic::DeviceMode,
        source: Subscriber::StateMachineActor,
        priority: Priority::High,
        payload: EventPayload::ModeChanged {
            from: *current,
            to: target,
            policy,
        },
        callback_id: None,
    };
    event_bus.publish(Topic::DeviceMode, mode_event).await;

    *current = target;
    event_bus.set_device_mode(target).await;

    info!(
        "[StateMachine] Transition complete: mode={:?}, policy={:?}",
        target, policy
    );
}

// ========== 配置检查（请求 - 响应模式）==========

/// 🔑 通过 StorageActor 请求 - 响应模式检查 WiFi 配置是否存在
///
/// # Arguments
/// * `event_bus` - 全局 EventBus
///
/// # Returns
/// * `true` - 配置存在，可尝试连接
/// * `false` - 无配置，需进入配网模式
async fn check_wifi_config_exists(event_bus: &'static EventBus) -> bool {
    info!("[StateMachine] Checking WiFi config from StorageActor...");

    // 生成唯一 callback_id（用于匹配请求/响应）
    static CALLBACK_ID: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
    let cb_id = CALLBACK_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed);

    // 构建存储读取请求
    let request = SystemEvent {
        topic: Topic::StorageRequest,
        source: Subscriber::StateMachineActor,
        priority: Priority::High,
        payload: EventPayload::StorageReq {
            key: "wifi_creds",
            op: StorageOp::Read,
            wifi_credentials: None,
        },
        callback_id: Some(cb_id),
    };

    // 🔑 发送请求到 StorageActor（点对点）
    if let Err(e) = event_bus.send_to(Subscriber::StorageActor, request).await {
        error!("[StateMachine] Failed to send storage request: {:?}", e);
        return false;
    }

    // 🔑 等待响应（带超时）
    match wait_for_storage_response(cb_id, Duration::from_secs(2)).await {
        Ok(true) => {
            info!("[StateMachine] WiFi config found");
            true
        }
        Ok(false) => {
            info!("[StateMachine] WiFi config not found");
            false
        }
        Err(e) => {
            error!("[StateMachine] Storage request failed: {:?}", e);
            false
        }
    }
}

/// 等待 StorageActor 响应（v3：使用全局响应通道）
///
/// v3 变更：使用全局 RESPONSE_CHANNELS，通过 get_response_receiver 获取 receiver
async fn wait_for_storage_response(
    callback_id: u8,
    timeout: Duration,
) -> Result<bool, RequestError> {
    use embassy_time::with_timeout;

    // 获取响应通道 receiver
    let receiver = EventBus::get_response_receiver(callback_id);

    let result = with_timeout(timeout, async {
        let event = receiver.receive().await;

        if event.topic == Topic::StorageResponse && event.callback_id == Some(callback_id) {
            if let EventPayload::StorageRsp { key: _, result } = event.payload {
                match result {
                    Ok(Some(_)) => return Ok(true),
                    Ok(None) => return Ok(false),
                    Err(StorageError::NotFound) => return Ok(false),
                    Err(_) => return Err(RequestError::InvalidResponse),
                }
            }
        }
        Err(RequestError::InvalidResponse)
    })
    .await;

    match result {
        Ok(Ok(found)) => Ok(found),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(RequestError::Timeout),
    }
}

// ========== 云端指令处理 ==========

#[inline]
fn handle_remote_command(cmd: &HVec<u8, MAX_RAW_PAYLOAD_SIZE>) -> Option<DeviceMode> {
    if cmd.is_empty() {
        return None;
    }

    match cmd[0] {
        0x01 => Some(DeviceMode::Provisioning),
        0x02 => Some(DeviceMode::LowPower),
        0x03 => Some(DeviceMode::Normal),
        0xFE => Some(DeviceMode::SafeMode),
        _ => {
            warn!("[StateMachine] Unknown remote command: 0x{:02x}", cmd[0]);
            None
        }
    }
}

// ========== 辅助函数 ==========

#[allow(dead_code)]
#[inline]
fn format_transition(from: DeviceMode, to: DeviceMode) -> alloc::string::String {
    alloc::format!("Mode: {:?} → {:?}", from, to)
}

// ========== 单元测试 ==========

#[cfg(test)]
mod tests {
    use super::*;
    use embassy_time::Instant;

    #[test]
    fn test_decide_next_mode_button_long_press() {
        let boot_start = Instant::now();

        let event = SystemEvent {
            topic: Topic::ButtonEvent,
            source: Subscriber::ButtonActor,
            priority: Priority::High,
            payload: EventPayload::ButtonEvent {
                button_id: 0,
                event: ButtonEventType::LongPress,
            },
            callback_id: None,
        };

        assert_eq!(
            decide_next_mode(DeviceMode::Normal, &event, boot_start, 30),
            Some(DeviceMode::Provisioning)
        );
        assert_eq!(
            decide_next_mode(DeviceMode::Provisioning, &event, boot_start, 30),
            Some(DeviceMode::Normal)
        );
    }

    #[test]
    fn test_decide_next_mode_low_battery() {
        let boot_start = Instant::now();
        let mut data: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = HVec::new();
        data.push(0x01).unwrap();

        let event = SystemEvent {
            topic: Topic::SystemState,
            source: Subscriber::WatchdogActor,
            priority: Priority::Critical,
            payload: EventPayload::Raw(data),
            callback_id: None,
        };

        assert_eq!(
            decide_next_mode(DeviceMode::Normal, &event, boot_start, 30),
            Some(DeviceMode::LowPower)
        );
    }

    #[test]
    fn test_decide_next_mode_remote_command() {
        let boot_start = Instant::now();

        let mut cmd: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = HVec::new();
        cmd.push(0x01).unwrap();

        let event = SystemEvent {
            topic: Topic::MqttCommand,
            source: Subscriber::MqttActor,
            priority: Priority::High,
            payload: EventPayload::Raw(cmd),
            callback_id: None,
        };

        assert_eq!(
            decide_next_mode(DeviceMode::Normal, &event, boot_start, 30),
            Some(DeviceMode::Provisioning)
        );
    }

    #[test]
    fn test_decide_next_mode_wifi_disconnect() {
        let boot_start = Instant::now();

        let event = SystemEvent {
            topic: Topic::WifiStatus,
            source: Subscriber::WifiActor,
            priority: Priority::High,
            payload: EventPayload::WifiStatus {
                connected: false,
                ip: None,
                reason: None,
            },
            callback_id: None,
        };

        assert_eq!(
            decide_next_mode(DeviceMode::Normal, &event, boot_start, 30),
            None
        );
    }
}
