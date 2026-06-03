//! 事件总线 v3 - Topic 订阅模式（零堆设计 + 异步安全）
//!
//! 设计原则：
//! 1. 按业务维度划分 Topic，避免广播风暴
//! 2. EventPayload 用 enum 避免 heap 分配
//! 3. 支持请求 - 响应模式（oneshot 通道，无竞争）
//! 4. 零堆分配（heapless::Vec + heapless::String）
//! 5. Mutex 替代 RefCell（安全并发访问）
//! 6. 全局静态通道分配（无泄漏，无重复初始化）
//! 7. 异步锁 lock().await（非 try_lock 随机失败）
//! 8. 先复制订阅列表，释放锁后再发送（减小锁粒度）

use crate::actor_core::topics::{Subscriber, Topic};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Channel, Receiver, Sender};
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, with_timeout};
use heapless::String as HString;
use heapless::Vec as HVec;
use log::{debug, warn};

use crate::camera::traits::{CameraResolution, OutputFormat};
use embassy_net::Ipv4Address;

// ========== 事件优先级 ==========

#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Eq, Ord)]
#[repr(u8)]
pub enum Priority {
    Low = 0,
    Normal = 1,
    High = 2,
    Critical = 3,
}

// ========== 设备模式与策略 ==========

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DeviceMode {
    Booting,
    Normal,
    Provisioning,
    LowPower,
    OtaUpdating,
    SafeMode,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModePolicy {
    pub wifi: RadioState,
    pub ble: RadioState,
    pub mqtt: MqttState,
    pub sensor: SensorState,
    pub camera: CameraState,
    pub led_pattern: LedPattern,
}

impl Default for ModePolicy {
    fn default() -> Self {
        Self {
            wifi: RadioState::On,
            ble: RadioState::Off,
            mqtt: MqttState::Connected,
            sensor: SensorState::Active,
            camera: CameraState::Suspended,
            led_pattern: LedPattern::Steady,
        }
    }
}

impl DeviceMode {
    #[inline]
    pub fn policy(&self) -> ModePolicy {
        match self {
            DeviceMode::Normal => ModePolicy {
                wifi: RadioState::On,
                ble: RadioState::Off,
                mqtt: MqttState::Connected,
                sensor: SensorState::Active,
                camera: CameraState::Active,
                led_pattern: LedPattern::Steady,
            },
            DeviceMode::Provisioning => ModePolicy {
                wifi: RadioState::Off,
                ble: RadioState::On,
                mqtt: MqttState::Disconnected,
                sensor: SensorState::Suspended,
                camera: CameraState::Suspended,
                led_pattern: LedPattern::FastBlink,
            },
            DeviceMode::LowPower => ModePolicy {
                wifi: RadioState::Off,
                ble: RadioState::Off,
                mqtt: MqttState::Disconnected,
                sensor: SensorState::LowFreq,
                camera: CameraState::Off,
                led_pattern: LedPattern::Off,
            },
            DeviceMode::OtaUpdating => ModePolicy {
                wifi: RadioState::On,
                ble: RadioState::Off,
                mqtt: MqttState::Disconnected,
                sensor: SensorState::Suspended,
                camera: CameraState::Off,
                led_pattern: LedPattern::SlowBlink,
            },
            _ => ModePolicy::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RadioState {
    On,
    Off,
    ScanOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MqttState {
    Connected,
    Disconnected,
    Reconnecting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensorState {
    Active,
    Suspended,
    LowFreq,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraState {
    Active,
    Suspended,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedPattern {
    Steady,
    FastBlink,
    SlowBlink,
    Off,
}

// ========== 辅助类型定义 ==========

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonEventType {
    Pressed,
    Released,
    LongPress,
    DoubleClick,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageOp {
    Read,
    Write,
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageError {
    NotFound,
    WriteFailed,
    NotInitialized,
    BufferFull,
    InvalidKey,
}

/// 最大 Raw payload 大小
/// 实际控制命令最大 4-5 字节，状态字符串最长 ~20 字节
/// 优化：从 64 减少至 32 字节，节省每个通道内存
pub const MAX_RAW_PAYLOAD_SIZE: usize = 32;

// WiFi 凭据（用于配网）— 零堆设计：heapless::String
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiCredentials {
    pub ssid: HString<32>,
    pub password: HString<64>,
    pub token: HString<128>,
}

impl WifiCredentials {
    pub fn new(
        ssid: &str,
        password: &str,
        token: &str,
    ) -> Self {
        Self {
            ssid: HString::try_from(ssid).unwrap_or_default(),
            password: HString::try_from(password).unwrap_or_default(),
            token: HString::try_from(token).unwrap_or_default(),
        }
    }
}

// ========== 事件载荷（零堆设计）==========

#[derive(Debug, Clone)]
pub enum EventPayload {
    ModeChanged {
        from: DeviceMode,
        to: DeviceMode,
        policy: ModePolicy,
    },
    WifiStatus {
        connected: bool,
        ip: Option<Ipv4Address>,
        reason: Option<u8>,
    },
    MqttStatus {
        connected: bool,
        broker: &'static str,
    },
    BleStatus {
        advertising: bool,
        connected: bool,
        peer_address: Option<[u8; 6]>,
        is_save_wifi: bool,
    },
    SensorData {
        sensor_id: u8,
        temperature: Option<f32>,
        humidity: Option<f32>,
        timestamp: u64,
    },
    ButtonEvent {
        button_id: u8,
        event: ButtonEventType,
    },
    StorageReq {
        key: &'static str,
        op: StorageOp,
        wifi_credentials: Option<WifiCredentials>,
    },
    StorageRsp {
        key: &'static str,
        result: Result<Option<WifiCredentials>, StorageError>,
    },
    CameraFrame {
        data: &'static [u8],
        timestamp: u64,
        resolution: CameraResolution,
        format: OutputFormat,
    },
    CameraConfig {
        resolution: CameraResolution,
        format: OutputFormat,
        quality: u8,
    },
    /// WebSocket 背压信号：当 ChannelFull 频繁发生时通知 CameraActor 降帧
    WsBackpressure {
        /// 连续 ChannelFull 次数
        consecutive_full: u32,
        /// 建议：0=不降帧，1=每2帧发1帧，3=每4帧发1帧
        suggested_skip: u32,
    },
    MotorStatus {
        motor_id: u8,
        direction: crate::actors::motor_actor::MotorDirection,
        speed: u8,
    },
    /// 小型二进制数据（最大 64 字节，无 heap 分配）
    Raw(HVec<u8, MAX_RAW_PAYLOAD_SIZE>),
    None,
}

// ========== SystemEvent 结构 ==========

#[derive(Debug, Clone)]
pub struct SystemEvent {
    pub topic: Topic,
    pub source: Subscriber,
    pub priority: Priority,
    pub payload: EventPayload,
    pub callback_id: Option<u8>,
}

impl SystemEvent {
    #[inline]
    pub fn new(topic: Topic, source: Subscriber, payload: EventPayload) -> Self {
        Self {
            topic,
            source,
            priority: Priority::Normal,
            payload,
            callback_id: None,
        }
    }

    #[inline]
    pub fn with_priority(mut self, priority: Priority) -> Self {
        self.priority = priority;
        self
    }

    #[inline]
    pub fn with_callback(mut self, callback_id: u8) -> Self {
        self.callback_id = Some(callback_id);
        self
    }
}

// ========== EventBus v3 实现 ==========

const MAX_SUBSCRIBERS: usize = Subscriber::COUNT;
const MAX_TOPICS: usize = Topic::COUNT;
// 极限优化：最小通道容量，Actor 应该快速消费
const SUB_CHANNEL_CAPACITY: usize = 4;
const RESPONSE_CHANNEL_CAPACITY: usize = 1;

type TopicSubscriptionTable = [HVec<Subscriber, MAX_SUBSCRIBERS>; MAX_TOPICS];
type SubscriberChannels = [Option<Sender<'static, CriticalSectionRawMutex, SystemEvent, SUB_CHANNEL_CAPACITY>>; MAX_SUBSCRIBERS];

/// 全局静态通道数组 — 替代 Box::leak
/// 优化：使用未初始化节节省运行时内存占用
static ACTOR_CHANNELS: [Channel<CriticalSectionRawMutex, SystemEvent, SUB_CHANNEL_CAPACITY>; MAX_SUBSCRIBERS] =
    [const { Channel::new() }; MAX_SUBSCRIBERS];

/// 全局静态响应通道数组 — 所有请求/响应共享（替代 Box::leak）
/// 优化：减少到 4 个并发请求槽位，足够嵌入式场景使用
static RESPONSE_CHANNELS: [Channel<
    CriticalSectionRawMutex,
    SystemEvent,
    RESPONSE_CHANNEL_CAPACITY,
>; 4] = [const { Channel::new() }; 4];

/// 事件总线 v3
///
/// 变更（相比 v2）：
/// 1. WifiCredentials 使用 heapless::String（零堆）
/// 2. 全局静态通道数组替代函数内 static（避免重复初始化）
/// 3. try_lock → lock().await（异步协作，不随机失败）
/// 4. request/response 使用 oneshot 风格（移除全局 response_routes 表）
/// 5. EventSender/Receiver 无 #[cfg] 条件编译
/// 6. request source 作为参数传入
/// 7. _broadcast_by_topic 先复制订阅列表，释放锁后再发送
pub struct EventBus {
    /// 订阅者通道表
    subscriber_channels: Mutex<CriticalSectionRawMutex, SubscriberChannels>,
    /// 订阅关系表
    subscriptions: Mutex<CriticalSectionRawMutex, TopicSubscriptionTable>,
    /// 设备模式
    device_mode: Mutex<CriticalSectionRawMutex, DeviceMode>,
}

impl EventBus {
    #[inline]
    pub const fn new() -> Self {
        Self {
            subscriber_channels: Mutex::new([const { None }; MAX_SUBSCRIBERS]),
            subscriptions: Mutex::new([const { HVec::new() }; MAX_TOPICS]),
            device_mode: Mutex::new(DeviceMode::Booting),
        }
    }

    // ========== 公共 API ==========

    /// 按 Topic 发布事件
    #[inline]
    pub async fn publish(&self, topic: Topic, event: SystemEvent) {
        debug!(
            "[EventBus] Publish topic={:?} from={:?}",
            topic, event.source
        );

        self._broadcast_by_topic(topic, &event).await;
    }

    /// 订阅特别 Topic 列表
    ///
    /// 返回该 Actor 专用的 Receiver，只接收订阅的 Topic
    ///
    /// # 重要
    /// 此方法必须在 Actor 启动前调用（系统初始化阶段）。
    /// 通道是全局静态预分配的，不支持动态 actor。
    pub async fn subscribe(&self, who: Subscriber, topics: &[Topic]) -> Option<EventReceiver> {
        let subscriber_idx = who.as_index();
        if subscriber_idx >= MAX_SUBSCRIBERS {
            warn!("[EventBus] Invalid subscriber index: {}", subscriber_idx);
            return None;
        }

        // 检查是否已注册
        {
            let channels = self.subscriber_channels.lock().await;
            if channels[subscriber_idx].is_some() {
                warn!("[EventBus] Subscriber {:?} already registered", who);
                return None;
            }
        }

        // 注册 sender（使用全局静态通道）
        {
            let mut channels = self.subscriber_channels.lock().await;
            channels[subscriber_idx] = Some(ACTOR_CHANNELS[subscriber_idx].sender());
        }

        // 注册订阅关系
        {
            let mut subs = self.subscriptions.lock().await;
            for &topic in topics {
                let topic_idx = topic.as_index();
                if topic_idx >= MAX_TOPICS {
                    warn!("[EventBus] Invalid topic index: {}", topic_idx);
                    continue;
                }
                if !subs[topic_idx].contains(&who) {
                    let _ = subs[topic_idx].push(who);
                    debug!("[EventBus] {:?} subscribed to {:?}", who, topic);
                }
            }
        }

        Some(EventReceiver(ACTOR_CHANNELS[subscriber_idx].receiver()))
    }

    /// 点对点发送：直接发给指定 Actor
    pub async fn send_to(&self, target: Subscriber, event: SystemEvent) -> Result<(), ()> {
        let idx = target.as_index();
        let channels = self.subscriber_channels.lock().await;

        if let Some(sender) = &channels[idx] {
            sender.try_send(event).map_err(|_| ())?;
            debug!("[EventBus] Direct send to {:?}", target);
            Ok(())
        } else {
            warn!("[EventBus] Target {:?} not registered", target);
            Err(())
        }
    }

    /// 请求 - 响应模式（v3：使用 oneshot 风格，无全局路由表竞争）
    ///
    /// v3 变更：
    /// - source 作为参数传入（不再硬编码 StateMachineActor）
    /// - 使用专属 oneshot 通道，每个请求独立
    ///
    /// # Arguments
    /// * `source` - 请求方（调用者自己的 Subscriber 标识）
    /// * `target` - 目标 Actor
    /// * `topic` - 请求主题
    /// * `payload` - 请求数据
    /// * `callback_id` - 唯一 ID，用于匹配响应
    /// * `timeout_secs` - 超时时间（秒）
    pub async fn request(
        &self,
        source: Subscriber,
        target: Subscriber,
        topic: Topic,
        payload: EventPayload,
        callback_id: u8,
        timeout_secs: u32,
    ) -> Result<EventPayload, RequestError> {
        // 使用 modulo 索引以适应 4 个槽位
        let idx = (callback_id % 4) as usize;
        // 清空可能残留的旧响应
        while RESPONSE_CHANNELS[idx].try_receive().is_ok() {}

        // 构建请求事件（source 正确传入）
        let request = SystemEvent {
            topic,
            source,
            priority: Priority::High,
            payload,
            callback_id: Some(callback_id),
        };

        // 发送请求
        self.send_to(target, request)
            .await
            .map_err(|_| RequestError::TargetNotReady)?;

        // 等待响应（从专属通道读取，无竞争）
        let result = with_timeout(Duration::from_secs(timeout_secs as u64), async {
            let event = RESPONSE_CHANNELS[idx].receive().await;
            Ok::<EventPayload, RequestError>(event.payload)
        })
        .await;

        match result {
            Ok(Ok(payload)) => Ok(payload),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(RequestError::Timeout),
        }
    }

    /// 辅助函数：回复请求方
    ///
    /// 使用 callback_id 路由到请求方的专属响应通道。
    /// 如果请求方未注册响应通道，返回 Err。
    pub async fn reply(
        &self,
        callback_id: u8,
        payload: EventPayload,
    ) -> Result<(), ()> {
        let idx = (callback_id % 4) as usize;
        let response = SystemEvent {
            topic: Topic::StorageResponse,
            source: Subscriber::StorageActor,
            priority: Priority::High,
            payload,
            callback_id: Some(callback_id),
        };

        RESPONSE_CHANNELS[idx]
            .try_send(response)
            .map_err(|_| ())
    }

    /// 获取响应通道 receiver（供请求方等待响应）
    ///
    /// 被请求方通过 reply() 发送响应后，调用方通过此方法获取 receiver 等待。
    /// 注意：通常不需要直接调用，request() 已封装完整流程。
    pub fn get_response_receiver(
        callback_id: u8,
    ) -> Receiver<'static, CriticalSectionRawMutex, SystemEvent, RESPONSE_CHANNEL_CAPACITY> {
        let idx = (callback_id % 4) as usize;
        RESPONSE_CHANNELS[idx].receiver()
    }

    /// 设置设备模式
    #[inline]
    pub async fn set_device_mode(&self, mode: DeviceMode) {
        let mut m = self.device_mode.lock().await;
        *m = mode;
    }

    /// 获取设备模式
    #[inline]
    pub async fn get_device_mode(&self) -> DeviceMode {
        let m = self.device_mode.lock().await;
        *m
    }

    // ========== 内部实现 ==========

    /// 按 Topic 广播给订阅者（非阻塞）
    ///
    /// v3 优化：先复制订阅列表，释放锁后再发送（减小锁粒度）
    async fn _broadcast_by_topic(&self, topic: Topic, event: &SystemEvent) {
        debug!("[EventBus] Broadcasting to {:?}", topic);
        let topic_idx = topic.as_index();
        if topic_idx >= MAX_TOPICS {
            return;
        }

        // 1. 复制订阅者列表（小数组拷贝，很快）
        let subscribers: HVec<Subscriber, MAX_SUBSCRIBERS> = {
            let subs = self.subscriptions.lock().await;
            subs[topic_idx].clone()
        };

        // 2. 获取 sender 快照
        let senders: [Option<Sender<'static, CriticalSectionRawMutex, SystemEvent, SUB_CHANNEL_CAPACITY>>; MAX_SUBSCRIBERS] = {
            let channels = self.subscriber_channels.lock().await;
            // 复制整个数组（每个元素是 Option<Sender>，Copy 类型）
            *channels
        };

        // 3. 释放锁后遍历发送
        for subscriber in subscribers.iter() {
            let idx = subscriber.as_index();
            if let Some(sender) = &senders[idx] {
                if let Err(e) = sender.try_send(event.clone()) {
                    debug!("[EventBus] Failed to send to {:?}: {:?}", subscriber, e);
                }
            }
        }
    }
}

// ========== 请求错误类型 ==========

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestError {
    TargetNotReady,
    Timeout,
    InvalidResponse,
}

// ========== 发送者/接收者封装 ==========

/// 事件接收者（始终可用，不受 feature 控制）
pub struct EventReceiver(
    Receiver<'static, CriticalSectionRawMutex, SystemEvent, SUB_CHANNEL_CAPACITY>,
);

impl EventReceiver {
    #[inline]
    pub async fn recv(&self) -> SystemEvent {
        self.0.receive().await
    }

    #[inline]
    pub fn try_recv(&self) -> Option<SystemEvent> {
        self.0.try_receive().ok()
    }
}

// ========== 全局初始化 ==========

/// 初始化 EventBus 单例（全局静态分配）
#[inline]
pub fn init_event_bus() -> &'static EventBus {
    static EVENT_BUS: EventBus = EventBus::new();
    &EVENT_BUS
}
