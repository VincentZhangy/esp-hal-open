# Actor 模型架构 - 快速参考指南

## 核心概念速查

### 1. Actor Trait
```rust
pub trait Actor: Send + 'static {
    const NAME: &'static str;
    
    fn run(self, event_bus: &'static EventBus, spawner: Spawner) 
        -> Result<(), &'static str>;
}
```

### 2. 事件类型 (SystemEvent)

| 事件类别 | 事件名称 | 数据 | 说明 |
|---------|----------|------|------|
| BLE | BleProvisioningStarted | - | BLE 配网开始 |
| BLE | BleProvisioningComplete | WifiCredentials | 配网成功，收到凭据 |
| BLE | BleProvisioningFailed | String | 配网失败原因 |
| WiFi | WifiConnecting | - | 正在连接 WiFi |
| WiFi | WifiConnected | IpAddress | WiFi连接成功 |
| WiFi | WifiDisconnected | - | WiFi 断开 |
| WiFi | WifiConnectionFailed | String | 连接失败原因 |
| MQTT | MqttConnecting | - | 正在连接 MQTT |
| MQTT | MqttConnected | - | MQTT 连接成功 |
| MQTT | MqttDisconnected | - | MQTT 断开 |
| MQTT | MqttConnectionFailed | String | 连接失败原因 |
| 按钮 | ButtonPressed | ButtonEvent | 按钮按下（长按/短按） |
| 传感器 | SensorDataReady | (f32, f32) | 温湿度数据 |
| 硬件 | HardwareStateChanged | bool | 开关状态变化 |
| 系统 | SystemError | SystemError | 系统错误 |

### 3. 创建新 Actor 模板

```rust
use crate::actor::Actor;
use crate::events::{EventBus, EventSender, SystemEvent};
use embassy_executor::Spawner;

pub struct MyNewActor {
    // Actor 的状态字段
}

impl MyNewActor {
    pub fn new(/* 参数 */) -> Self {
        Self { /* 初始化 */ }
    }
}

impl Actor for MyNewActor {
    const NAME: &'static str = "MyNewActor";
    
    fn run(self, event_bus: &'static EventBus, spawner: Spawner) 
        -> Result<(), &'static str> 
    {
        let event_sender = event_bus.sender();
        
        // 在独立任务中运行
        embassy_executor::task::spawn(async move {
            loop {
                // 业务逻辑
                
                // 发送事件
                event_sender.send(SystemEvent::...).await;
                
                // 或监听事件
                // let mut receiver = event_bus.receiver();
                // let event = receiver.recv().await;
            }
        });
        
        Ok(())
    }
}
```

### 4. 启动 Actor

```rust
// 在 main.rs 中
let actor_system = ActorSystem::new(spawner, event_bus);

// 启动 Actor
let my_actor = MyNewActor::new(...);
actor_system.spawn(my_actor).expect("无法启动 Actor");
```

### 5. 发送事件

```rust
// 获取发送者
let sender = event_bus.sender();

// 发送事件
sender.send(SystemEvent::HardwareStateChanged(true)).await;
```

### 6. 监听事件

```rust
// 获取接收者
let mut receiver = event_bus.receiver();

// 监听事件循环
loop {
    let event = receiver.recv().await;
    match event {
        SystemEvent::WifiConnected(ip) => {
            info!("WiFi 已连接：{}", ip);
        }
        _ => {}
    }
}
```

## 各 Actor 职责

| Actor | 职责 | 触发事件 | 响应事件 |
|-------|------|---------|---------|
| **StateMachine** | 维护系统状态，协调各 Actor | 所有事件 | 状态转换，启动/停止 Actor |
| **BleActor** | BLE 配网管理 | - | BleProvisioningComplete/Failed |
| **WifiActor** | WiFi连接管理 | - | WifiConnected/Disconnected |
| **MqttActor** | MQTT 通信 | - | MqttConnected/Disconnected |
| **ButtonActor** | 按钮输入监控 | - | ButtonPressed |
| **SensorActor** | 传感器数据采集 | - | SensorDataReady |

## 典型场景实现

### 场景 1: 添加新的传感器类型

```rust
// 1. 定义新的事件类型
pub enum SystemEvent {
    // ... 现有事件 ...
    SensorDataReady(f32, f32),
    NewSensorData(NewSensorType), // 新事件
}

// 2. 创建新的 Sensor Actor
pub struct NewSensorActor {
    i2c: I2c<'static, esp_hal::Async>,
}

impl Actor for NewSensorActor {
    const NAME: &'static str = "NewSensorActor";
    
    fn run(self, event_bus: &'static EventBus, _spawner: Spawner) 
        -> Result<(), &'static str> 
    {
        let sender = event_bus.sender();
        
        embassy_executor::task::spawn(async move {
            loop {
                // 读取新传感器
                let data = read_new_sensor().await;
                
                // 发送事件
                sender.send(SystemEvent::NewSensorData(data)).await;
                
                Timer::after(Duration::from_secs(5)).await;
            }
        });
        
        Ok(())
    }
}

// 3. 在 main.rs 中启动
actor_system.spawn(NewSensorActor::new(i2c))?;
```

### 场景 2: 添加网络配置功能

```rust
// 1. 定义事件
SystemEvent::NetworkConfigChanged(NetworkConfig)

// 2. 创建 ConfigActor
pub struct ConfigActor {
    config: NetworkConfig,
}

impl Actor for ConfigActor {
    fn run(self, event_bus: &'static EventBus, _spawner: Spawner) 
        -> Result<(), &'static str> 
    {
        let mut receiver = event_bus.receiver();
        
        loop {
            match receiver.recv().await {
                SystemEvent::NetworkConfigChanged(new_config) => {
                    // 更新配置
                    self.config = new_config;
                    // 保存到 Flash
                    save_config(&self.config).await;
                }
                _ => {}
            }
        }
    }
}
```

### 场景 3: 实现看门狗喂狗

```rust
pub struct WatchdogActor {
    watchdog: Rwdt,
}

impl Actor for WatchdogActor {
    fn run(self, _event_bus: &'static EventBus, _spawner: Spawner) 
        -> Result<(), &'static str> 
    {
        embassy_executor::task::spawn(async move {
            loop {
                // 喂狗
                self.watchdog.feed();
                
                // 检查系统健康状态
                // 可以通过事件总线监听其他 Actor 的健康状态
                
                Timer::after(Duration::from_millis(1000)).await;
            }
        });
        
        Ok(())
    }
}
```

## 调试技巧

### 1. 启用详细日志

在 `.cargo/config.toml` 中添加：
```toml
[env]
RUST_LOG = "debug"
```

### 2. 监控事件总线

```rust
// 在 StateMachine 中添加日志
async fn handle_event(&mut self, event: SystemEvent, ...) {
    info!("[StateMachine] 收到事件：{:?}", event);
    // ...
}
```

### 3. 内存监控

```rust
info!("free heap: {}", esp_alloc::HEAP.free());
```

## 常见问题解答

**Q: Actor 之间如何直接通信？**  
A: 不推荐直接通信。应该通过事件总线发送事件，让目标 Actor 监听并处理。

**Q: 如何确保事件处理顺序？**  
A: 事件总线保证 FIFO 顺序。但如果需要严格的顺序处理，应该在同一个 Actor 内处理。

**Q: Actor 崩溃了怎么办？**  
A: Actor 的错误会被捕获并通过 `SystemEvent::SystemError` 广播。StateMachine 可以决定恢复策略。

**Q: 如何在运行时添加/删除 Actor？**  
A: 当前设计不支持动态添加/删除。所有 Actor 在启动时创建。如需动态管理，需要扩展 ActorSystem。

**Q: 事件总线会丢失消息吗？**  
A: 不会。事件总线使用通道，消息会被缓冲（容量 32）。但如果长时间不消费，可能会阻塞发送者。

## 性能优化建议

1. **减少事件发送频率**: 对于高频数据（如传感器），可以批量发送
2. **使用 try_send**: 非关键事件可以使用 `try_send` 避免阻塞
3. **合理设置通道大小**: 根据实际需求调整 `Channel<_, _, 32>` 的容量
4. **避免在大事件中携带大数据**: 使用引用或指针，而不是复制数据

---

最后更新：2026-03-06
