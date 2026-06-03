# ESP-HAL LCD_CAM 模块详解

## 概述

LCD_CAM 是 ESP32-S3 的多功能并行接口外设，支持三种工作模式：
- **Camera 模式**：接收并行视频数据（DVP 接口）
- **DPI/RGB 模式**：发送数据到 LCD 显示屏
- **I8080 模式**：发送命令+数据到 LCD

本文档重点关注 **Camera 模式**，这是 OV2640 摄像头驱动的核心。

---

## 1. 模块结构

```
esp-hal/src/lcd_cam/
├── mod.rs              # 主模块：LcdCam 组合结构、时钟计算、中断处理
├── cam.rs              # Camera 模块：接收并行视频数据 (DVP 8/16-bit)
└── lcd/
    ├── mod.rs          # LCD 子模块：ClockMode, Polarity, Phase, DelayMode
    ├── dpi.rs          # DPI/RGB 模式
    └── i8080.rs        # I8080/MOTO6800 模式
```

### 核心类型层次

```
LcdCam<'d, Dm>
├── lcd: Lcd<'d, Dm>
│   ├── Dpi<'d, Dm>      -> DpiTransfer<'d, BUF, Dm>
│   └── I8080<'d, Dm>    -> I8080Transfer<'d, BUF, Dm>
└── cam: Cam<'d>
    └── Camera<'d>       -> CameraTransfer<'d, BUF>
```

---

## 2. Camera 模式工作原理

### 2.1 关键信号

| 信号 | 方向 | 作用 |
|------|------|------|
| MCLK | 输出 | 主模式时钟（仅主模式） |
| PCLK | 输入 | 像素时钟，每个 PCLK 边沿采样数据 |
| VSYNC | 输入 | 垂直同步，标记帧的开始 |
| HSYNC | 输入 | 水平同步，标记行的开始 |
| HENABLE (DE) | 输入 | 数据有效使能 |
| DATA[0:15] | 输入 | 像素数据总线（8-bit 或 16-bit） |

### 2.2 数据流图

```
  OV2640 摄像头
      |
      | DVP (8-bit/16-bit)
      | PCLK + DATA[0:7] + VSYNC + HSYNC + HENABLE
      v
+-----------------+
|   LCD_CAM CAM   |
|   并行->串行    |
|   异步 RX FIFO  |
+--------+--------+
         |
         v
+-----------------+
|     GDMA RX     |
|   描述符链      |
|   -> DRAM/PSRAM |
+--------+--------+
         |
         v
  +-------------------+
  |  DmaRxStreamBuf   |
  |  peek/consume API |
  +--------+----------+
           |
           v
     用户缓冲区复制
```

---

## 3. DMA 传输的启动和停止

### 3.1 启动序列 (`Camera::receive`)

```rust
pub fn receive<BUF: DmaRxBuffer>(
    mut self,
    mut buf: DmaRxStreamBuf,
) -> Result<CameraTransfer<'d, BUF>, (DmaError, Self, BUF)> {
    // 步骤 1: 复位 Camera 控制单元和异步 RX FIFO
    self.regs().cam_ctrl1().modify(|_, w| w.cam_reset().set_bit());
    self.regs().cam_ctrl1().modify(|_, w| w.cam_reset().clear_bit());
    self.regs().cam_ctrl1().modify(|_, w| w.cam_afifo_reset().set_bit());
    self.regs().cam_ctrl1().modify(|_, w| w.cam_afifo_reset().clear_bit());

    // 步骤 2: 准备并启动 DMA
    unsafe {
        self.rx_channel
            .prepare_transfer(DmaPeripheral::LcdCam, &mut buf)
            .and_then(|_| self.rx_channel.start_transfer())
    };

    // 步骤 3: 启动 Camera 监听 DVP 数据流
    self.regs().cam_ctrl().modify(|_, w| {
        w.cam_stop_en().set_bit();  // 关键：当 DMA 停止时自动停止 Camera
        w.cam_update().set_bit()
    });
    self.regs().cam_ctrl1().modify(|_, w| w.cam_start().set_bit());

    // 步骤 4: 返回传输所有权
    Ok(CameraTransfer {
        camera: ManuallyDrop::new(self),
        buffer_view: ManuallyDrop::new(buf.into_view()),
    })
}
```

### 3.2 停止机制

Camera 模块有**三种停止方式**：

#### 方式 1: `CAM_STOP_EN` 自动停止（默认）

在 `receive()` 中设置了 `cam_stop_en().set_bit()`：

> 当 GDMA 停止清空其异步 RX FIFO 时，Camera 会自动停止。

这通常发生在 **DMA 描述符耗尽** 时。

#### 方式 2: 手动调用 `stop()`

```rust
pub fn stop(mut self) -> (Camera<'d>, BUF::Final) {
    self.stop_peripherals();    // 停止 LCD_CAM + DMA
    let (camera, view) = self.release();
    (camera, BUF::from_view(view))
}
```

#### 方式 3: `Drop` 隐式停止

当 `CameraTransfer` 被丢弃时自动调用 `stop_peripherals()`。

---

## 4. CameraTransfer 的生命周期

```
                    +-------------------+
                    |  Camera::receive  |
                    +--------+----------+
                             |
                             v
                +------------------------+
                |   CameraTransfer       |
                |  - ManuallyDrop<Camera>|
                |  - ManuallyDrop<View>  |
                +--+-----+-----+---------+
                   |     |     |
          is_done()|     |     |stop()
                   |     |     v
                   |     |  +----------------+
                   |     |  | stop_periph's  |
                   |     |  | return Camera  |
                   |     |  +----------------+
                   |     |
                   |     |wait()
                   |     v
                   |  +------------------+
                   |  | while !is_done() |
                   |  | stop_transfer()  |
                   |  | check has_error  |
                   |  +------------------+
                   |
                   v
           +----------------+
           | Drop::drop()   |
           | stop_periph's  |
           +----------------+
```

### 关键方法

| 方法 | 行为 | 返回值 |
|------|------|--------|
| `is_done()` | 检查 `cam_start` 位是否清除 | `bool` |
| `stop()` | 立即停止，返回外设和缓冲区 | `(Camera, BUF::Final)` |
| `wait()` | 阻塞等待完成，检查结果 | `(Result<(), DmaError>, Camera, BUF::Final)` |
| `Deref/DerefMut` | 访问底层缓冲区视图 | `&BUF::View` / `&mut BUF::View` |

---

## 5. 核心 API 详解

### 5.1 `peek_until_eof()`

```rust
pub fn peek_until_eof(&self) -> (&[u8], bool)
```

**返回值**：`(数据切片, 是否遇到 EOF)`

**行为**：
- 从当前读取位置开始，返回最长的连续可用数据切片
- 遍历描述符链，在以下情况停止：
  1. 描述符的 `owner` 仍为 DMA（数据尚未写入）
  2. `stop_at_eof=true` 且描述符的 `suc_eof` 标志被设置
  3. 描述符的 `len < size`（DMA 未写满整个缓冲区，表示连续中断）

**关键实现**：

```rust
fn peek_internal(&self, stop_at_eof: bool) -> (&[u8], bool) {
    // 特殊情况：只有一个描述符
    if descriptors.len() == 1 {
        if last_descriptor.owner() == Owner::Dma {
            return (&[], false);  // 无数据
        }
        return (&buf[..], last_descriptor.flags.suc_eof());
    }

    let mut found_eof = false;
    for desc in descriptors {
        if desc.owner() == Owner::Dma { break; }  // DMA 仍在写入
        number_of_contiguous_bytes += desc.len();

        if stop_at_eof && desc.flags.suc_eof() {  // 遇到 EOF
            found_eof = true;
            break;
        }
        if desc.len() < desc.size() { break; }    // 未写满，连续中断
    }
    // ...
}
```

### 5.2 `consume(n)`

```rust
pub fn consume(&mut self, n: usize) -> usize
```

**行为**：
- 消费前 `n` 字节可用数据
- 将完全消费的描述符**归还给 DMA**（设置 `owner = Dma`，重置 `len = 0`，清除 `suc_eof`）
- 将归还的描述符**重新链接到描述符链末尾**，形成循环流

**关键实现**：

```rust
pub fn consume(&mut self, n: usize) -> usize {
    loop {
        let desc = &mut self.buf.descriptors[self.descriptor_idx];

        if desc.owner() == Owner::Dma {
            break;  // 仍在 DMA 手中，无法读取
        }

        let remaining = desc.len() - self.descriptor_offset;
        if n < remaining {
            self.descriptor_offset += n;
            break;  // 部分消费
        }

        // 完全消费：归还描述符
        desc.set_owner(Owner::Dma);
        desc.set_suc_eof(false);
        desc.set_length(0);
        desc.next = null_mut();  // 断开与下一个的连接

        // 重新链接到链尾
        let prev_idx = (self.descriptor_idx - 1) % descriptors.len();
        self.buf.descriptors[prev_idx].next = desc;

        self.descriptor_idx += 1;  // 前进
        self.descriptor_offset = 0;
    }
}
```

### 5.3 `is_done()` (CameraTransfer)

```rust
pub fn is_done(&self) -> bool {
    // 检查 cam_start 位是否清除
    self.camera.regs().cam_ctrl1().read().cam_start().bit_is_clear()
}
```

**重要注释**（来自源码）：

> 这个外设并没有真正的"完成"概念。只要摄像头（或任何假装是摄像头的设备）发送数据，DMA 就会接收。`is_done` 的实现是一种**主观判断**。
>
> 启动传输时设置了 `CAM_STOP_EN` 位，告诉 LCD_CAM 当 DMA 停止清空其异步 RX FIFO 时自行停止。这通常是因为 **DMA 描述符耗尽**，但也可能有其他原因。

---

## 6. 描述符循环流

```
   [DESC A] --> [DESC B] --> [DESC C] --> [DESC D] --> NULL
     ^                                      |
     |          consume() 重新链接          |
     +--------------------------------------+

状态演进:
  DMA 写入: A(full)->B(full)->C(DMA)->D(DMA)->NULL
  消费A后:  B(full)->C(full)->D(DMA)->A(empty)->NULL
  消费B后:  C(full)->D(DMA)->A(empty)->B(empty)->NULL
  ...
```

### 6.1 描述符数量计算

对于 `DmaRxStreamBuf`：
```rust
// chunk_size 必须 <= 4095
// 描述符数量 = buffer_size / chunk_size
let buf = dma_rx_stream_buffer!(32000, 1000);  // 32个描述符，每块1000字节
```

**较小的 chunk 值** = 更低的延迟但更多的中断开销

---

## 7. DMA 停止的可能原因

### 7.1 描述符耗尽（最常见）

当所有 DMA 描述符都被 CPU 消费后，没有可用的描述符供 DMA 写入数据：

- 触发 `DmaRxInterrupt::DescriptorEmpty` 中断
- DMA 停止写入
- `CAM_STOP_EN` 导致 Camera 也停止

### 7.2 描述符错误 (`DescriptorError`)

可能原因：
- 描述符或缓冲区不在有效的 RAM 区域（不在 DRAM 或 PSRAM）
- 地址/大小对齐不正确（PSRAM 需要 16/32/64 字节对齐）
- 描述符的 `owner` 位检查失败

### 7.3 手动停止

调用 `transfer.stop()` 或 `transfer.wait()` 时主动停止。

### 7.4 Drop 隐式停止

`CameraTransfer` 被丢弃时自动停止外设。

### 7.5 EOF 模式相关

- 如果 `eof_mode` 设置为 `EofMode::ByteLen(n)`，DMA 在接收 `n+1` 字节后触发 `SUC_EOF`
- 如果使用 `EofMode::VsyncSignal`，VSYNC 脉冲触发 EOF

---

## 8. 常见问题和陷阱

### 8.1 缓冲区必须在 DRAM 中

**ESP32-S3 的 LCD_CAM DMA 无法直接从 PSRAM 读取描述符链**。必须使用 `#[unsafe(link_section = ".dram2_uninit")]` 将缓冲区放置在内部 DRAM。

### 8.2 初始帧不稳定

OV2640 在刚开始输出时，前几帧可能不完整。必须跳过初始帧：

```rust
if self.skip_initial_frames {
    for _ in 0..2 {
        // 跳过前2帧
        loop {
            let (data, eof) = transfer.peek_until_eof();
            if data.is_empty() {
                if transfer.is_done() {
                    return Err("DMA stopped while skipping frames");
                }
                Timer::after(Duration::from_millis(1)).await;
                continue;
            }
            let len = data.len();
            transfer.consume(len);
            if eof {
                break;
            }
        }
    }
    self.skip_initial_frames = false;
}
```

### 8.3 `peek_until_eof` vs `peek`

- `peek()` 忽略 EOF，返回最长连续可用数据
- `peek_until_eof()` 在遇到 `suc_eof` 时停止，并返回 `bool` 表示是否遇到 EOF

对于 JPEG 帧捕获，**必须使用 `peek_until_eof()`** 来检测帧边界。

### 8.4 `is_done()` 不等于 "传输完成"

Camera 的 `is_done()` 仅检查 `cam_start` 位。由于 `CAM_STOP_EN` 机制，当 DMA 描述符耗尽时 Camera 会停止，但这**不是**传统意义上的"传输完成"。

### 8.5 `wait()` 可能永远阻塞

如果 `eof_mode` 配置不当或摄像头不输出数据，`wait()` 中的 `while !self.is_done()` 可能永远循环。建议使用超时机制。

### 8.6 `CAM_STOP_EN` 的行为

设置 `CAM_STOP_EN` 后，Camera 在 DMA 停止时自动停止。但如果需要**连续流式传输**（不频繁启停 DMA），这种模式可能不合适。此时应该：

1. 使用足够大的缓冲区/描述符链
2. 快速 `consume()` 释放描述符
3. 在描述符耗尽前重启 DMA

### 8.7 中断共享问题

LCD 和 Camera **共享中断寄存器**，需要临界区保护。

### 8.8 时钟配置

`calculate_clkm` 使用 Farey 序列计算最佳分频器。如果频率太低会返回 `ClockError::FrequencyTooLow`。

---

## 9. 最佳实践

### 9.1 使用 CameraCapture 包装器

保持 `CameraTransfer` 存活，不频繁启停 DMA：

```rust
pub struct CameraCapture<'d> {
    transfer: Option<esp_hal::lcd_cam::cam::CameraTransfer<'d, DmaRxStreamBuf>>,
}

impl<'d> CameraCapture<'d> {
    pub fn start(camera: Camera<'d>, dma_rx_buf: DmaRxStreamBuf) -> Result<Self, ...> {
        match camera.receive(dma_rx_buf) {
            Ok(transfer) => Ok(Self { transfer: Some(transfer) }),
            Err((e, cam, buf)) => Err((e, cam, buf)),
        }
    }

    pub fn restart(&mut self, camera: Camera<'d>, dma_rx_buf: DmaRxStreamBuf) -> Result<(), ...> {
        match camera.receive(dma_rx_buf) {
            Ok(transfer) => {
                self.transfer = Some(transfer);
                Ok(())
            }
            Err((e, cam, buf)) => Err((e, cam, buf)),
        }
    }
}
```

### 9.2 双缓冲 (Ping-Pong Buffer)

```rust
// DMA 写 A 时，处理 B；下一帧交换
static mut FRAME_BUF_A: [u8; FRAME_BUF_SIZE] = [0u8; FRAME_BUF_SIZE];
static mut FRAME_BUF_B: [u8; FRAME_BUF_SIZE] = [0u8; FRAME_BUF_SIZE];

// 选择当前写缓冲区
let write_buf_ptr = if self.use_buf_a {
    unsafe { core::ptr::addr_of_mut!(FRAME_BUF_A).cast::<u8>() }
} else {
    unsafe { core::ptr::addr_of_mut!(FRAME_BUF_B).cast::<u8>() }
};

// 写入后返回刚写入的缓冲区
let frame_data = unsafe { core::slice::from_raw_parts(write_buf_ptr, frame_len) };

// 交换缓冲区（下次写入另一个）
self.use_buf_a = !self.use_buf_a;
```

### 9.3 流式帧捕获

```rust
pub async fn capture_frame_only(
    &mut self,
    capture: &mut CameraCapture<'d>,
) -> Result<(u64, &'static [u8]), &'static str> {
    let transfer = capture.transfer_mut().ok_or("Transfer not available")?;

    // 跳过初始不稳定帧
    if self.skip_initial_frames {
        // ... 跳过 2 帧
    }

    // 收集完整帧
    let mut frame_len: usize = 0;
    loop {
        let (data, eof) = transfer.peek_until_eof();
        if data.is_empty() {
            if transfer.is_done() {
                return Err("DMA stopped");
            }
            Timer::after(Duration::from_millis(1)).await;
            continue;
        }

        // 复制到用户缓冲区
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), write_buf_ptr.add(frame_len), len) };
        frame_len += len;
        transfer.consume(len);

        if eof {
            break;  // 帧结束
        }
    }

    // 过滤空帧
    if frame_len == 0 {
        return Err("Empty frame");
    }

    // 返回刚写入的缓冲区
    let frame_data = unsafe { core::slice::from_raw_parts(write_buf_ptr, frame_len) };
    self.use_buf_a = !self.use_buf_a;  // 交换缓冲区

    Ok((timestamp, frame_data))
}
```

---

## 10. 错误恢复流程

### 10.1 完整的恢复步骤

```
错误检测 (连续 N 次失败)
  → 停止旧 DMA: transfer.stop()
  → 软件复位: 写 0x12 = 0x80
  → 等待复位完成: 50ms
  → 重放完整寄存器序列: SECOND_BLOCK
  → 重新配置分辨率: apply_resolution()
  → 重新配置 JPEG 质量: apply_jpeg_quality()
  → 触发 JPEG 输出: 写 0x12 = 0x40
  → 等待相机稳定: 200ms
  → 重启 DMA: camera_capture.restart()
  → 等待 VSYNC 对齐: 300ms
  → 重置错误计数: consecutive_errors = 0
  → 恢复正常捕获

总恢复时间: ~700-800ms
```

### 10.2 关键注意事项

1. **软件复位后所有寄存器恢复默认值**，必须重放完整初始化序列
2. **复位后需要跳过初始不稳定帧**（设置 `skip_initial_frames = true`）
3. **DMA 重启后需要等待 VSYNC 信号对齐帧边界**
4. **双缓冲区状态需要在重启后保持**（不需要重置）

---

## 11. 常见问题排查

### 11.1 "DMA stopped while skipping frames"

**原因**：
- 摄像头未输出数据
- DMA 描述符耗尽
- VSYNC 信号未连接或配置错误

**解决方案**：
1. 检查摄像头是否已正确配置为 JPEG 模式
2. 增加复位后的等待时间
3. 确保重放完整寄存器序列

### 11.2 DMA 超时

**原因**：
- 摄像头停止输出
- 描述符链断裂

**解决方案**：
1. 检查 `peek_until_eof()` 返回的数据长度
2. 增加超时阈值
3. 验证描述符链完整性

### 11.3 空帧或无效数据

**原因**：
- 双缓冲逻辑错误
- 相机模式配置错误（RGB 而非 JPEG）

**解决方案**：
1. 确保返回刚写入的缓冲区，而不是另一个
2. 验证 JPEG 模式已启用（写 0xD3 = 0x02 和 0x12 = 0x40）

---

## 12. 性能优化建议

1. **调整 chunk_size**：较大的 chunk（如 1000-2000 字节）减少中断开销，但增加延迟
2. **使用双缓冲**：DMA 写 A 时处理 B，避免拷贝
3. **快速 consume()**：尽快释放描述符供 DMA 重用
4. **降低 XCLK 频率**：如果 DMA 经常超时，尝试降低到 20MHz 或 16MHz
5. **检查电源稳定性**：OV2640 对电源噪声敏感，增加去耦电容

---

## 参考资源

- ESP32-S3 技术参考手册：Chapter 13 LCD_CAM Controller
- esp-hal 官方示例：`lcd_cam_ov2640.rs`
- OV2640 数据手册
- DVP 接口规范
