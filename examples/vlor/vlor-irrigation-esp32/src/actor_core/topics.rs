// ========== Topic 定义（按业务维度）==========

/// 事件主题 - 新增业务只需在此扩展
///
/// 分类说明：
/// - System*: 系统级事件，低频广播，多模块关心
/// - *Status: 模块状态变化，中频广播
/// - *Data: 业务数据流转，特定模块订阅
/// - *Request/*Response: 点对点请求 - 响应
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Topic {
    // === 系统状态（低频广播）===
    /// 系统生命周期：启动/休眠/重启/错误
    SystemState,
    /// 设备模式切换：Normal/Provisioning/LowPower 等
    DeviceMode,

    // === 网络状态（中频广播）===
    /// Wi-Fi 连接状态变化
    WifiStatus,
    /// MQTT 连接状态变化
    MqttStatus,
    /// BLE 广播/连接状态
    BleStatus,

    // === 业务数据（中频流转）===
    /// 传感器数据就绪（温湿度等）
    SensorData,
    /// 按钮事件（单击/长按/双击）
    ButtonEvent,
    /// MQTT 下行指令（云端→设备）
    MqttCommand,
    /// 硬件控制指令（LED/继电器等）
    HardwareControl,
    /// 硬件状态变化
    HardwareStatus,   // 硬件状态变化 ← HardwareActor

    // === 控制请求（点对点/请求响应）===
    /// 存储读写请求 → StorageActor
    StorageRequest,
    /// 存储操作结果 ← StorageActor
    StorageResponse,
    /// Wi-Fi 控制指令（手动重连等）→ WifiActor
    WifiControl,
    /// BLE 控制指令（启停广播等）→ BleActor
    BleControl,


    // === 摄像头专用 ===
    /// 摄像头控制：捕获/配置请求
    CameraControl,
    /// 摄像头帧数据就绪
    CameraData,
    /// 摄像头错误上报
    CameraError,
    /// WebSocket 背压信号（ChannelFull 频繁发生）
    WsBackpressure,

    // === 电机控制 ===
    /// 电机控制指令（左右轮速度/方向）
    MotorControl,
    /// 电机状态变化（当前速度/方向）
    MotorStatus,

    // === 预留扩展 ===
    UserDefined0,
    UserDefined1,
    UserDefined2,
    UserDefined3,
}

impl Topic {
    pub const COUNT: usize = 21;

    #[inline]
    pub const fn as_index(self) -> usize {
        self as usize
    }
}

// ========== 订阅者定义 ==========

/// Actor 枚举 - 用于标识消息来源/目标
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Subscriber {
    BleActor,
    WifiActor,
    ButtonActor,
    MqttActor,
    SensorActor,
    StorageActor,
    StateMachineActor,
    CameraActor,
    HardwareActor,
    WatchdogActor,
    MotorActor, // 新增电机控制 Actor
    WebSocketActor, // 新增 WebSocket Actor
    // 新增 Actor 时在此添加，注意不要超过 MAX_SUBSCRIBERS
}

impl Subscriber {
    pub const COUNT: usize = 20;

    #[inline]
    pub const fn as_index(self) -> usize {
        self as usize
    }
}
