# 看门狗功能说明

## 功能概述

本项目实现了基于RTC看门狗的系统监控功能，当MQTT连接异常或系统出现故障时自动复位设备。

## 主要特性

### 1. 多层次监控
- **MQTT连接监控**: 监控MQTT连接状态，超过5分钟未连接则触发复位
- **系统状态监控**: 监控设备状态机，检测错误状态并计数
- **网络连接监控**: 监控WiFi和MQTT连接过程中的异常

### 2. 智能复位策略
- 错误状态累计达到阈值时触发复位
- MQTT连接超时时触发复位
- 提供渐进式警告机制

### 3. RTC看门狗配置
- 四级超时配置（每级60秒）
- 自动喂狗机制
- 软件复位触发

## 配置参数

```rust
const WATCHDOG_TIMEOUT_SECONDS: u64 = 300;    // 5分钟MQTT连接超时
const WATCHDOG_CHECK_INTERVAL_MS: u64 = 10000; // 每10秒检查一次
const ERROR_STATE_THRESHOLD: u32 = 10;        // 错误状态计数阈值
```

## 触发条件

### 自动复位场景
1. **MQTT连接超时**: MQTT断开连接超过5分钟
2. **连续错误状态**: 系统处于错误状态超过10次检查周期
3. **网络连接异常**: WiFi/MQTT连接过程中长时间无响应

### 监控状态
- `MQTTConnected`: 正常状态，定期喂狗
- `Error(_)`: 错误状态，累计计数
- `Disconnected/BleProvisioning`: 离线状态，正常喂狗
- `WiFiConnecting/WiFiConnected/MQTTConnecting`: 连接中状态，监控超时

## 使用方法

### 启用看门狗
看门狗在主函数中自动初始化和启动：

```rust
// 在main.rs中
let rtc = Rtc::new(peripherals.LPWR);
let rwdt = rtc.rwdt;

// 启动看门狗监控任务
spawner.spawn(watchdog::watchdog_task(rwdt)).unwrap();
```

### 日志输出
看门狗会在以下情况输出日志：
- 初始化完成
- 检测到异常状态
- 触发复位前警告
- 复位执行信息

## 故障排除

### 常见问题
1. **频繁复位**: 检查MQTT服务器连接性
2. **无法连接WiFi**: 检查WiFi信号强度和凭据
3. **传感器异常**: 检查I2C连接和传感器供电

### 调试建议
- 查看串口日志中的看门狗相关信息
- 检查MQTT连接状态和网络质量
- 验证硬件连接是否稳定

## 注意事项

⚠️ **重要提醒**
- 看门狗复位会导致设备完全重启
- 复位前会尝试记录错误信息到日志
- 建议在生产环境中适当调整超时参数

## 参数调优

根据不同应用场景可调整以下参数：

```rust
// 敏感应用（快速响应）
const WATCHDOG_TIMEOUT_SECONDS: u64 = 120;    // 2分钟
const ERROR_STATE_THRESHOLD: u32 = 5;         // 5次

// 稳定应用（容忍短暂异常）
const WATCHDOG_TIMEOUT_SECONDS: u64 = 600;    // 10分钟
const ERROR_STATE_THRESHOLD: u32 = 20;        // 20次
```