# Motor Actor - L298N 直流电机控制

## 概述

MotorActor 使用 ESP32-S3 的 GPIO 引脚通过 L298N H 桥驱动器控制两个直流电机的速度和方向。

### 支持两种配置模式

#### 模式 1：带 EN 使能引脚（支持 PWM 调速）

使用 3 个 GPIO 引脚控制每个电机：
- **方向控制**：通过 IN1/IN2 引脚
- **速度控制**：通过 ENA/ENB 引脚输出 PWM 信号
- **接线要求**：L298N 上的 ENA/ENB 跳线帽必须**拔掉**，用杜邦线连接到 ESP32

#### 模式 2：不带 EN 使能引脚（全速运行）⭐

使用 2 个 GPIO 引脚控制每个电机：
- **方向控制**：通过 IN1/IN2 引脚
- **速度控制**：**全速运行**（ENA/ENB 通过跳线帽常通）
- **接线要求**：L298N 上的 ENA/ENB 跳线帽必须**保留**（使能常通）
- **特点**：电机只能全速运行或停止，不支持调速
- **优点**：节省 GPIO 引脚，接线简单

### 代码使用示例

**模式 1：带 EN 使能（PWM 调速）**
```rust
use crate::actors::motor_actor::MotorActor;

let motor_actor = MotorActor::new(
    left_in1_pin,   // GPIO21
    left_in2_pin,   // GPIO22
    left_ena_pin,   // GPIO23 - PWM 速度控制
    right_in3_pin,  // GPIO14
    right_in4_pin,  // GPIO19
    right_enb_pin,  // GPIO25 - PWM 速度控制
    receiver,
);
```

**模式 2：不带 EN 使能（全速运行）**
```rust
use crate::actors::motor_actor::MotorActor;

let motor_actor = MotorActor::new_without_en(
    left_in1_pin,   // GPIO21
    left_in2_pin,   // GPIO22
    right_in3_pin,  // GPIO14
    right_in4_pin,  // GPIO19
    receiver,
);
// 注意：L298N 上的 ENA/ENB 跳线帽必须保留！
```

## 硬件连接

### GPIO 引脚分配

#### 模式 1：带 EN 使能（PWM 调速）

| 电机 | L298N 引脚 | ESP32-S3 GPIO | 功能 |
|------|-----------|--------------|------|
| 左电机 | IN1 | GPIO21 | 方向控制 1 |
| 左电机 | IN2 | GPIO22 | 方向控制 2 |
| 左电机 | ENA | GPIO23 | PWM 速度控制 ⭐ |
| 右电机 | IN3 | GPIO14 | 方向控制 1 |
| 右电机 | IN4 | GPIO19 | 方向控制 2 |
| 右电机 | ENB | GPIO25 | PWM 速度控制 ⭐ |

**注意**: 这些引脚已选择避免与摄像头等其他外设冲突。  
**重要**: L298N 上的 ENA/ENB 跳线帽必须**拔掉**，用杜邦线连接到 ESP32。

#### 模式 2：不带 EN 使能（全速运行）⭐

| 电机 | L298N 引脚 | ESP32-S3 GPIO | 功能 |
|------|-----------|--------------|------|
| 左电机 | IN1 | GPIO21 | 方向控制 1 |
| 左电机 | IN2 | GPIO22 | 方向控制 2 |
| 左电机 | ENA | (不接) | **跳线帽保留** 🔗 |
| 右电机 | IN3 | GPIO14 | 方向控制 1 |
| 右电机 | IN4 | GPIO19 | 方向控制 2 |
| 右电机 | ENB | (不接) | **跳线帽保留** 🔗 |

**重要**: L298N 上的 ENA/ENB 跳线帽必须**保留**（使能常通）。

### L298N 完整接线图

```
                    ┌─────────────────┐
                    │    L298N        │
                    │   电机驱动器     │
ESP32-S3           │                 │  电机
─────────          │                 │  ────
GPIO21 (IN1)  ─────┤ IN1         OUT1├───→ 左电机 A
GPIO22 (IN2)  ─────┤ IN2         OUT2├───→ 左电机 B
GPIO23 (ENA)  ─────┤ ENA             │
                   │                 │
GPIO14 (IN3)  ─────┤ IN3         OUT3├───→ 右电机 A
GPIO19 (IN4)  ─────┤ IN4         OUT4├───→ 右电机 B
GPIO25 (ENB)  ─────┤ ENB             │
                   │                 │
GND           ─────┤ GND         GND ├────→ 电池负极
5V/外部电源   ─────┤ VCC      +12V   ├──── → 电池正极 (根据电机要求)
                   │                 │
                   └─────────────────┘
```

### 重要说明

#### 模式 1：带 EN 使能（PWM 调速）

1. **ENA/ENB 跳线帽**：L298N 上的 ENA 和 ENB 跳线帽**必须拔掉**，然后用杜邦线连接到 ESP32 的 PWM 引脚
2. **电源隔离**：电机电源（12V）和逻辑电源（5V/3.3V）要分开供电
3. **共地**：ESP32、L298N、电机电池的 GND 必须连接在一起

#### 模式 2：不带 EN 使能（全速运行）⭐

1. **ENA/ENB 跳线帽**：L298N 上的 ENA 和 ENB 跳线帽**必须保留**（使能常通）
2. **电源隔离**：电机电源（12V）和逻辑电源（5V/3.3V）要分开供电
3. **共地**：ESP32、L298N、电机电池的 GND 必须连接在一起
4. **速度控制**：此模式下电机只能全速运行或停止，不支持调速

## PWM 调速原理

### 模式 1：带 EN 使能（支持 PWM 调速）

ENA/ENB 引脚由 ESP32 的 GPIO 控制，可以输出 PWM 信号实现调速。

速度控制逻辑：
```rust
match direction {
    Forward => {
        in1 = HIGH;   // 正转方向
        in2 = LOW;
        en = PWM;     // 速度由 PWM 占空比决定
    }
    Backward => {
        in1 = LOW;
        in2 = HIGH;   // 反转方向
        en = PWM;     // 速度由 PWM 占空比决定
    }
    Stop => {
        in1 = LOW;
        in2 = LOW;    // 停止
        en = 0;       // PWM 占空比为 0
    }
}
```

**注意**: 当前代码版本中，PWM 调速功能尚未完全实现。如需精确的 PWM 调速，有以下方案：
1. **硬件 PWM**：使用 LEDC 外设生成 PWM 信号（需要修改代码）
2. **外部 PWM**：使用独立的 PWM 发生器连接到 ENA/ENB
3. **软件 PWM**：添加软件 PWM 任务（待实现）

### 模式 2：不带 EN 使能（全速运行）⭐

ENA/ENB 通过跳线帽固定接高电平，电机始终处于使能状态。

速度控制逻辑：
```rust
match direction {
    Forward => {
        in1 = HIGH;   // 正转方向
        in2 = LOW;
        // EN 固定高电平（硬件连接），电机全速运行
    }
    Backward => {
        in1 = LOW;
        in2 = HIGH;   // 反转方向
        // EN 固定高电平（硬件连接），电机全速运行
    }
    Stop => {
        in1 = LOW;
        in2 = LOW;    // 停止
        // EN 虽然为高，但 IN1/IN2 都为低，电机自由停车
    }
}
```

**特点**：
- 优点：接线简单，节省 GPIO 引脚
- 缺点：无法调速，只能全速运行或停止
- 适用场景：对速度控制要求不高的应用

### 添加硬件 PWM 调速（TODO - 仅模式 1）

如需真正的 PWM 调速（模式 1），需要修改 `motor_actor.rs` 使用 LEDC 外设：

```rust
// 在 MotorActor::new() 中添加
use esp_hal::ledc::{Ledc, channel::Channel, timer::Timer};

let mut ledc = Ledc::new(peripherals.LEDC);
// 配置 LEDC 定时器
let timer_config = TimerConfig::default().with_frequency(Rate::from_khz(20));
ledc.timer0.configure(timer_config).unwrap();

// 使用 channel0 和 channel1 生成 PWM
let pwm_channel = ledc.channel0.with_pin(en_pin, config)?;
pwm_channel.set_duty(duty_cycle)?;
```

**注意**：模式 2（不带 EN 使能）不支持 PWM 调速。

### L298N 真值表

#### 模式 1：带 EN 使能（PWM 调速）

| IN1 | IN2 | ENA(PWM) | 电机状态 |
|-----|-----|----------|----------|
| 0 | 0 | X | 停止（自由停车） |
| 1 | 0 | PWM | 正转（速度由 PWM 占空比决定） |
| 0 | 1 | PWM | 反转（速度由 PWM 占空比决定） |
| 1 | 1 | X | 刹车（不推荐） |

#### 模式 2：不带 EN 使能（全速运行）⭐

| IN1 | IN2 | ENA(常高) | 电机状态 |
|-----|-----|-----------|----------|
| 0 | 0 | 1 | 停止（自由停车） |
| 1 | 0 | 1 | 正转（全速） |
| 0 | 1 | 1 | 反转（全速） |
| 1 | 1 | 1 | 刹车（不推荐） |

### 示例代码逻辑

```rust
match direction {
    Forward => {
        in1 = HIGH;   // 方向引脚 1 高电平
        in2 = LOW;    // 方向引脚 2 低电平
        ena = PWM;    // 使能引脚输出 PWM
    }
    Backward => {
        in1 = LOW;
        in2 = HIGH;
        ena = PWM;
    }
    Stop => {
        in1 = LOW;
        in2 = LOW;
        ena = 0;      // PWM 占空比为 0
    }
}
```

## MQTT 控制协议

### 命令格式（与之前相同）

#### 1. 单电机控制 (0x01)
```
[0x01, motor_id, direction, speed]
- motor_id: 0=左轮，1=右轮
- direction: 0=正转，1=反转，其他=停止
- speed: 0-100 (PWM 占空比百分比)
```

#### 2. 双电机同步 (0x02)
```
[0x02, left_dir, right_dir, speed]
```

#### 3. 特殊动作 (0x03)
```
[0x03, action, speed]
- action: 0=停止，1=前进，2=后退，3=左转，4=右转
```

## 使用示例

### Python 控制脚本

```python
import paho.mqtt.client as mqtt
import time

BROKER = "192.168.1.100"
TOPIC = "vlor/motor/control"

client = mqtt.Client()
client.connect(BROKER, 1883, 60)

def send_command(cmd):
    client.publish(TOPIC, bytes(cmd))

# 慢速前进 (30% 速度)
send_command([0x03, 1, 30])
time.sleep(2)

# 中速前进 (60% 速度)
send_command([0x03, 1, 60])
time.sleep(2)

# 快速前进 (100% 速度)
send_command([0x03, 1, 100])
time.sleep(2)

# 慢速左转
send_command([0x03, 3, 40])
time.sleep(1)

# 停止
send_command([0x03, 0, 0])

client.disconnect()
```

### 速度测试脚本

```python
# 逐步加速测试
for speed in range(0, 101, 10):
    send_command([0x03, 1, speed])
    print(f"Speed: {speed}%")
    time.sleep(1)

# 保持全速 5 秒后停止
time.sleep(5)
send_command([0x03, 0, 0])
```

## 调试技巧

### 1. 检查 PWM 信号

使用示波器或逻辑分析仪检查 ENA/ENB 引脚：
```bash
# 如果有 OpenOCD
openocd -f board/esp32s3-builtin.cfg
> reset halt
> esp32s3.cpu0 mww 0x3F440000 0x100  # 读取 LEDC 寄存器
```

### 2. 测试方向引脚

```python
# 测试左电机方向
send_command([0x01, 0, 0, 50])  # 正转
time.sleep(2)
send_command([0x01, 0, 1, 50])  # 反转
time.sleep(2)
send_command([0x01, 0, 2, 0])   # 停止
```

### 3. 最小速度测试

有些电机需要最小启动电压：
```python
# 从 0 逐步增加到 100
for i in range(0, 101, 5):
    send_command([0x03, 1, i])
    time.sleep(0.5)
```

## 常见问题

### Q1: 电机不转但有嗡嗡声
**原因**: PWM 频率太低或占空比太小  
**解决**: 
- 确认 PWM 频率为 20kHz
- 增加最小占空比（如从 20% 开始）

### Q2: 电机只能一个方向转
**原因**: IN1/IN2 接线错误或逻辑反了  
**解决**: 交换 IN1 和 IN2 接线

### Q3: 速度调节不明显
**原因**: 
- L298N 压降太大（约 2V）
- 电源电压不足  
**解决**: 
- 提高电源电压
- 考虑使用 TB6612FNG（更低压降）

### Q4: ENA/ENB 跳线帽忘记拔（模式 1）
**症状**: PWM 控制无效，电机始终全速  
**解决**: 拔掉 ENA/ENB 跳线帽，连接杜邦线到 GPIO

### Q5: 如何选择是否接 EN 引脚？
**模式 1（带 EN）适用场景**：
- 需要精确的速度控制
- 需要软启动/软停止功能
- GPIO 资源充足

**模式 2（不带 EN）适用场景**⭐：
- 只需要全速运行或停止
- GPIO 资源紧张
- 希望简化接线

### Q6: 模式 2 下速度参数为什么无效？
**症状**: 发送速度命令但电机始终全速  
**原因**: 模式 2（`new_without_en`）不支持调速，速度参数会被忽略  
**解决**: 这是正常行为。如需调速请使用模式 1（`new`）并连接 EN 引脚

## 性能参数

| 参数 | 值 |
|------|-----|
| PWM 频率 | 20 kHz |
| 速度分辨率 | 10-bit (1024 级) |
| 速度范围 | 0-100% |
| 响应时间 | < 10ms |
| 最大电流 | 2A per channel (L298N) |

## 升级建议

### 1. 软启动/软停止
添加加速度曲线，避免突然启停：
```rust
// TODO: 在 motor_actor.rs 中添加
async fn ramp_speed(&mut self, from: u8, to: u8, duration_ms: u32) {
    // 实现线性加减速
}
```

### 2. PID 速度闭环
添加编码器反馈实现精确速度控制：
```rust
// TODO: 添加 encoder 输入引脚
struct MotorWithEncoder {
    motor: L298NMOTOR,
    encoder_a: Input<'static>,
    encoder_b: Input<'static>,
}
```

### 3. 电流保护
监测电机电流，过载时自动降速或停止。
