# OV2640 SCCB 硬件检查清单

## 🔴 当前症状

```
INFO - [OV2640] 0xD3 (IMAGE_FORMAT) = 0x00
ERROR - D3 verification failed! Expected 0x02, got 0x00
INFO - [OV2640] 0x12 (COM7) = 0x00
ERROR - COM7 verification failed! Expected 0x40, got 0x00
```

**所有寄存器读回都是 `0x00`** → **SCCB 通信失败**

---

## 📋 硬件检查步骤

### 1. 检查 I2C/SCCB 引脚连接

ESP32-C3 的默认 I2C 引脚：
- **GPIO 8** = SDA (cam_siod)
- **GPIO 9** = SCL (cam_sioc)

**检查方法**：
```bash
# 查看你的 main.rs 中的引脚定义
grep -A5 "cam_siod\|cam_sioc" src/main.rs
```

### 2. 检查上拉电阻

I2C/SCCB 需要上拉电阻（通常 2.2kΩ - 4.7kΩ）

**检查方法**：
- 测量 SDA 和 SCL 对 VCC 的电阻
- 应该看到 2.2kΩ-4.7kΩ
- 如果没有上拉电阻，信号会非常弱或无法通信

### 3. 测量电压电平

OV2640 通常是 **3.3V** 逻辑

**使用万用表测量**：
- SDA 空闲电压：应该接近 3.3V
- SCL 空闲电压：应该接近 3.3V
- 如果是 0V 或很低，说明有短路或上拉失效

### 4. 示波器检查（如果有条件）

**连接到 SDA 和 SCL**，应该看到：
- 清晰的方波
- 高电平 ≈ 3.3V
- 低电平 ≈ 0V
- 没有严重的过冲或振铃

**如果看到**：
- 正弦波 → 上拉电阻太大或缺失
- 幅值很低 → 设备损坏或电源问题
- 完全没有波形 → 软件配置错误或硬件断开

---

## 🔧 软件调试步骤

### 步骤 1：运行 SCCB 通信测试

烧录修改后的固件，观察以下日志：

```
[OV2640] PID (0x0A) = 0x?? (expected 0x26)
```

**如果 PID = 0xFF**：
- I2C 总线开路（断开连接）
- 上拉电阻缺失

**如果 PID = 0x00**：
- SDA 被拉低
- 设备损坏

**如果 PID = 其他值**：
- 可能是地址错误
- 或其他设备干扰

### 步骤 2：检查 Bank 切换

日志应该显示：
```
[OV2640] 0x0A in Bank 1 = 0x??
[OV2640] 0x0A in Bank 0 = 0x??
```

如果 Bank 切换后值不变，说明：
- Bank 切换失败
- 或芯片不支持该功能

### 步骤 3：检查写入响应

```
[SCCB] Wrote 0x02 to 0xD3
[SCCB] 0xD3 immediate read = 0x??
[SCCB] 0xD3 after 10ms delay = 0x??
```

**如果始终是 0x00**：
- 写入根本没有生效
- 或读取路径有问题

---

## 🛠️ 常见问题与解决方案

### 问题 1：引脚定义错误

**症状**：完全无法通信，PID = 0xFF

**解决**：
检查 `main.rs` 中的引脚定义是否正确：
```rust
let i2c = I2c::new(peripherals.I2C0, Config::default())
    .unwrap()
    .with_sda(cam_siod)  // 确认这个引脚正确
    .with_scl(cam_sioc); // 确认这个引脚正确
```

### 问题 2：缺少上拉电阻

**症状**：偶尔能通信，但不稳定

**解决**：
在 SDA 和 SCL 上各添加一个 4.7kΩ 电阻到 3.3V

### 问题 3：电源问题

**症状**：有时工作，有时不工作

**解决**：
- 检查 OV2640 的 VCC（应该是 3.3V）
- 添加去耦电容（100nF 靠近芯片）

### 问题 4：I2C 时钟过快

**症状**：写入成功但读回失败

**解决**：
在 `sccb.rs` 中降低频率：
```rust
let i2c = I2c::new(peripherals.I2C0, Config::default().with_frequency(100.kHz()))
```

### 问题 5：摄像头模块损坏

**症状**：所有尝试都失败，PID 始终异常

**解决**：
- 更换摄像头模块
- 检查排线是否松动或损坏

---

## 📊 正常 vs 异常的日志对比

### ✅ 正常的日志
```
[OV2640] PID (0x0A) = 0x26
[OV2640] Probe successful
[OV2640] 0xD3 after 20ms = 0x02
[OV2640] 0x12 after 20ms = 0x40
[OV2640] Hardware configured with VGA resolution, JPEG mode enabled
[OV2640] JPEG header check: FF D8 FF ... - ✅ Valid
```

### ❌ 异常的日志（当前）
```
[OV2640] PID (0x0A) = 0x00  ← 错误！
[OV2640] 0xD3 after 20ms = 0x00  ← 错误！
[OV2640] 0x12 after 20ms = 0x00  ← 错误！
ERROR - D3 verification failed!
ERROR - COM7 verification failed!
```

---

## 🎯 下一步行动

### 立即执行

1. **检查物理连接**
   - 重新插拔摄像头排线
   - 确认 SDA/SCL 引脚连接正确

2. **测量电压**
   - SDA/SCL 对地电压（应该≈3.3V 空闲时）
   - OV2640 VCC 电压

3. **烧录新固件**
   - 观察完整的启动日志
   - 特别注意 PID 读取结果

### 如果仍然失败

提供以下信息以便进一步诊断：
1. **完整的串口日志**（从启动开始）
2. **摄像头模块照片**（显示型号和连接）
3. **万用表测量结果**（SDA/SCL 电压）
4. **ESP32 引脚定义**（代码中的 cam_siod/cam_sioc 定义）

---

## 💡 可能的根本原因

根据当前症状（所有寄存器读回 0x00），最可能的原因是：

1. **SCCB 引脚连接错误** (概率 40%)
   - SDA/SCL 接反
   - 引脚定义与代码不符

2. **缺少上拉电阻** (概率 30%)
   - 某些摄像头模块内置上拉，但并非全部

3. **摄像头损坏** (概率 20%)
   - ESD 损坏
   - 过热损坏

4. **电源问题** (概率 10%)
   - VCC 电压不正确
   - 电流不足

---

**联系支持时请附上**：
- 完整日志
- 硬件连接照片
- 万用表测量结果（如有）
