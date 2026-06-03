# Actor 模型架构重构说明

## 架构概述

本次重构采用 **Actor 模型 + 事件总线** 架构，解决了原有代码的所有问题：

### 核心组件

```
┌─────────────────────────────────────────────────────────────┐
│                      EventBus (事件总线)                     │
│           所有 Actor 通过消息传递通信，不共享状态                │
└─────────────────────────────────────────────────────────────┘
                              ▲
                              │
        ┌─────────────────────┼─────────────────────┐
        │                     │                     │
┌───────┴────────┐   ┌────────┴────────┐   ┌──────┴───────┐
│  StateMachine  │   │     WiFi        │   │    MQTT      │
│    Actor       │◄──┤     Actor       │◄──┤    Actor     │
│  (状态协调者)   │   │  (网络连接)      │   │  (消息通信)   │
└────────────────┘   └─────────────────┘   └──────────────┘
        ▲
        │
┌───────┴────────┐   ┌────────────────┐   ┌──────────────┐
│     BLE        │   │    Button      │   │   Sensor     │
│    Actor       │   │    Actor       │   │   Actor      │
│  (配网管理)     │   │  (用户输入)     │   │ (数据采集)    │
└────────────────┘   └────────────────┘   └──────────────┘
```

## 解决的问题

### 1. ✅ 全局状态与共享变量泛滥
**问题**: 大量使用 static 加锁的全局变量
**解决**: 
- 移除了 `GLOBAL_STATE`, `WIFI_CREDENTIALS`, `USER_TOKEN` 等全局变量
- 状态由 `StateMachineActor` 维护
- 各 Actor 通过事件总线通信，不直接访问共享状态

### 2. ✅ 状态机与业务逻辑耦合过紧
**问题**: 主函数中的 loop 包含庞大的状态机
**解决**:
- 状态机作为独立 Actor (`StateMachineActor`)
- 每个功能模块是独立的 Actor
- 新增功能只需创建新 Actor，无需修改现有代码

### 3. ✅ 资源管理混乱
**问题**: 外设通过 Option::take() 移出，错误时无法恢复
**解决**:
- 每个 Actor 管理自己的外设资源
- 资源生命周期清晰
- 错误通过事件通知，不会丢失资源

### 4. ✅ 错误处理脆弱
**问题**: 错误仅记录字符串，恢复策略简单
**解决**:
- 定义 `SystemError` 枚举类型
- 不同错误类型有不同恢复策略
- 错误通过事件总线传播，可被多个 Actor 处理

### 5. ✅ 任务间通信缺失
**问题**: 模块间通过轮询全局状态协调
**解决**:
- 事件驱动架构
- 模块间通过 `SystemEvent` 直接通信
- 无需轮询，CPU 效率更高

### 6. ✅ 代码冗余与硬编码
**问题**: 重复逻辑，硬编码
**解决**:
- 凭据加载/保存逻辑统一在 Storage 模块
- 配置集中管理
- 遵循 DRY 原则

### 7. ✅ 阻塞式操作
**问题**: BLE 配网阻塞整个状态机
**解决**:
- 每个 Actor 在独立任务中运行
- 异步消息传递
- 一个 Actor 阻塞不影响其他 Actor

### 8. ✅ 缺乏模块化抽象
**问题**: 模块间没有统一接口
**解决**:
- 所有模块实现 `Actor` trait
- 统一的启动和管理接口
- 易于添加新模块

## 事件类型

```rust
enum SystemEvent {
    // BLE 相关
    BleProvisioningStarted,
    BleProvisioningComplete(WifiCredentials),
    BleProvisioningFailed(String),
    
    // WiFi 相关
    WifiConnecting,
    WifiConnected(IpAddress),
    WifiDisconnected,
    WifiConnectionFailed(String),
    
    // MQTT 相关
    MqttConnecting,
    MqttConnected,
    MqttDisconnected,
    MqttConnectionFailed(String),
    
    // 按钮事件
    ButtonPressed(ButtonEvent),
    
    // 传感器数据
    SensorDataReady(f32, f32),
    
    // 硬件控制
    HardwareStateChanged(bool),
    
    // 系统状态
    SystemError(SystemError),
}
```

## 使用示例

### 创建新 Actor

```rust
use crate::actor::Actor;
use crate::events::{EventBus, EventSender, SystemEvent};

pub struct MyActor {
    // Actor 状态
}

impl Actor for MyActor {
    const NAME: &'static str = "MyActor";
    
    fn run(self, event_bus: &'static EventBus, spawner: Spawner) -> Result<(), &'static str> {
        let event_sender = event_bus.sender();
        
        // 在独立任务中运行
        embassy_executor::task::spawn(async move {
            // Actor 逻辑
            loop {
                // 处理事件
                event_sender.send(SystemEvent::...).await;
            }
        });
        
        Ok(())
    }
}
```

### 发送事件

```rust
event_sender.send(SystemEvent::HardwareStateChanged(true)).await;
```

### 监听事件

```rust
let mut receiver = event_bus.receiver();
loop {
    let event = receiver.recv().await;
    match event {
        SystemEvent::WifiConnected(ip) => { /* 处理 */ }
        _ => { /* 其他事件 */ }
    }
}
```

## 迁移指南

### 保留的旧代码
为了平滑迁移，保留了以下旧模块（用于兼容）：
- `ble.rs` - 旧的 BLE 代码
- `mqtt.rs` - 旧的 MQTT 代码
- `sensor.rs` - 旧的传感器代码
- `wifi_mqtt.rs` - 旧的 WiFi 代码

### 新的 Actor 模块
- `ble_actor.rs` - 新的 BLE Actor
- `mqtt_actor.rs` - 新的 MQTT Actor
- `sensor_actor.rs` - 新的传感器 Actor
- `wifi_actor.rs` - 新的 WiFi Actor
- `button_actor.rs` - 新的按钮 Actor
- `state_machine.rs` - 状态机 Actor

### 逐步迁移步骤
1. 确保新 Actor 模块工作正常
2. 测试所有功能（BLE 配网、WiFi连接、MQTT 通信）
3. 移除旧代码模块
4. 更新依赖和导入

## 性能优势

1. **无锁设计**: 事件总线使用无锁通道，减少竞争
2. **按需唤醒**: Actor 只在有事件时激活，降低功耗
3. **并行处理**: 多个 Actor 可同时运行，提高响应速度
4. **内存效率**: 每个 Actor 管理自己的内存，避免泄漏

## 后续优化建议

1. **持久化**: 将 StateMachine 状态保存到 Flash，支持断电恢复
2. **监控**: 添加 Actor 健康监控任务
3. **日志**: 增强事件总线的日志记录，便于调试
4. **测试**: 为每个 Actor 编写单元测试
5. **文档**: 完善每个 Actor 的 API 文档
