# Motor Actor - 直流电机控制

## 概述

MotorActor 负责控制两个直流电机（左轮和右轮），支持通过 MQTT 消息控制电机的正反转和速度。

## 硬件连接

### GPIO 引脚分配

| 电机 | 引脚 | GPIO | 功能 |
|------|------|------|------|
| 左电机 | IN1 | GPIO21 | H 桥控制 1 |
| 左电机 | IN2 | GPIO22 | H 桥控制 2 |
| 右电机 | IN3 | GPIO14 | H 桥控制 1 |
| 右电机 | IN4 | GPIO19 | H 桥控制 2 |

### H 桥驱动器连接示例（L298N）

```
ESP32-S3          L298N
─────────         ─────
GPIO21 (IN1)  →   IN1 (左电机 A)
GPIO22 (IN2)  →   IN2 (左电机 B)
GPIO14 (IN3)  →   IN3 (右电机 A)
GPIO19 (IN4)  →   IN4 (右电机 B)
GND           →   GND
5V/外部电源   →   VCC (根据驱动器要求)
```

## MQTT 控制协议

### 订阅主题

MotorActor 订阅以下 MQTT 主题（通过 MQTT Actor 转发）：
- `Topic::MotorControl` - 电机控制指令

### 控制命令格式

所有命令通过二进制 payload 发送，格式如下：

#### 1. 单电机控制 (Command ID: 0x01)

**格式**: `[0x01, motor_id, direction, speed]`

| 字节 | 含义 | 取值范围 |
|------|------|----------|
| 0 | 命令 ID | 0x01 |
| 1 | 电机 ID | 0=左轮，1=右轮 |
| 2 | 方向 | 0=正转，1=反转，其他=停止 |
| 3 | 速度 | 0-100 (百分比) |

**示例**:
```bash
# 左轮正转，50% 速度
mosquitto_pub -t "vlor/motor/control" -m "$(echo -e '\x01\x00\x00\x32')"

# 右轮反转，75% 速度
mosquitto_pub -t "vlor/motor/control" -m "$(echo -e '\x01\x01\x01\x4B')"
```

#### 2. 双电机同步控制 (Command ID: 0x02)

**格式**: `[0x02, left_dir, right_dir, speed]`

| 字节 | 含义 | 取值范围 |
|------|------|----------|
| 0 | 命令 ID | 0x02 |
| 1 | 左轮方向 | 0=正转，1=反转，其他=停止 |
| 2 | 右轮方向 | 0=正转，1=反转，其他=停止 |
| 3 | 速度 | 0-100 (百分比) |

**示例**:
```bash
# 双轮同时正转，60% 速度
mosquitto_pub -t "vlor/motor/control" -m "$(echo -e '\x02\x00\x00\x3C')"
```

#### 3. 特殊动作 (Command ID: 0x03)

**格式**: `[0x03, action, speed]`

| 字节 | 含义 | 取值范围 |
|------|------|----------|
| 0 | 命令 ID | 0x03 |
| 1 | 动作 | 0=停止，1=前进，2=后退，3=左转，4=右转 |
| 2 | 速度 | 0-100 (百分比) |

**动作说明**:
- 0: 停止所有电机
- 1: 前进（双轮正转）
- 2: 后退（双轮反转）
- 3: 左转（右轮正转，左轮停止）
- 4: 右转（左轮正转，右轮停止）

**示例**:
```bash
# 前进，80% 速度
mosquitto_pub -t "vlor/motor/control" -m "$(echo -e '\x03\x01\x50')"

# 左转，50% 速度
mosquitto_pub -t "vlor/motor/control" -m "$(echo -e '\x03\x03\x32')"

# 停止
mosquitto_pub -t "vlor/motor/control" -m "$(echo -e '\x03\x00\x00')"
```

## 使用示例

### Python 控制脚本

```python
import paho.mqtt.client as mqtt
import struct

BROKER = "192.168.1.100"
TOPIC = "vlor/motor/control"

def send_motor_command(client, command):
    """发送电机控制命令"""
    client.publish(TOPIC, bytes(command))

# 创建 MQTT 客户端
client = mqtt.Client()
client.connect(BROKER, 1883, 60)

# 单电机控制
send_motor_command(client, [0x01, 0, 0, 50])  # 左轮正转 50%
send_motor_command(client, [0x01, 1, 1, 75])  # 右轮反转 75%

# 双电机同步
send_motor_command(client, [0x02, 0, 0, 60])  # 双轮正转 60%

# 特殊动作
send_motor_command(client, [0x03, 1, 80])     # 前进 80%
send_motor_command(client, [0x03, 2, 50])     # 后退 50%
send_motor_command(client, [0x03, 3, 40])     # 左转 40%
send_motor_command(client, [0x03, 4, 40])     # 右转 40%
send_motor_command(client, [0x03, 0, 0])      # 停止

client.disconnect()
```

### Rust 控制代码

```rust
use vlor_irrigation_esp32::actors::motor_actor::{
    control_motor, 
    move_forward, 
    turn_left, 
    stop_all_motors,
    MotorDirection,
};

// 在 embassy 任务中
#[embassy_executor::task]
async fn motor_control_task(event_bus: &'static EventBus) {
    // 单电机控制
    control_motor(&event_bus, 0, MotorDirection::Forward, 50).await;
    
    // 双电机同步前进
    move_forward(&event_bus, 80).await;
    
    // 左转
    turn_left(&event_bus, 40).await;
    
    // 停止
    stop_all_motors(&event_bus).await;
}
```

## 状态反馈

MotorActor 会发布电机状态到 `Topic::MotorStatus`：

**EventPayload::MotorStatus**:
```rust
{
    motor_id: u8,         // 0=左轮，1=右轮
    direction: MotorDirection,
    speed: u8,            // 0-100
}
```

## 注意事项

1. **速度控制**: 当前实现使用纯 GPIO 输出，如需精确的速度控制，需要：
   - 使用外部 PWM 信号连接到 H 桥的 PWM 引脚
   - 或者在软件中实现 PWM（待添加）

2. **电源**: 确保电机电源与 ESP32 电源隔离，避免电流干扰

3. **保护**: 建议在 H 桥驱动器和 ESP32 之间添加光耦隔离

4. **测试**: 首次使用时，建议先低速测试，确认电机转向正确

## 故障排除

### 电机不转
- 检查电源连接
- 检查 GPIO 引脚接线
- 确认 H 桥使能引脚已启用

### 电机转向错误
- 交换同一电机的两个 GPIO 引脚
- 或者在软件中反转方向值

### 速度无法调节
- 当前实现为全速运行，需要添加 PWM 支持
- 临时方案：使用外部 PWM 发生器或具有 PWM 输入的 H 桥驱动器
