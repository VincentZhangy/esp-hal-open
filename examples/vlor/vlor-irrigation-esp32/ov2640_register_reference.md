# OV2640 寄存器完整配置指南

> 基于 OmniVision OV2640 官方数据手册整理  
> 适用于 ESP32 摄像头驱动开发

---

## 目录

1. [OV2640 概述](#ov2640-概述)
2. [寄存器 Bank 系统](#寄存器-bank-系统)
3. [Bank 0 寄存器详解](#bank-0-寄存器详解)
4. [Bank 1 寄存器详解](#bank-1-寄存器详解)
5. [JPEG 输出配置](#jpeg-输出配置)
6. [分辨率配置表](#分辨率配置表)
7. [常用配置示例](#常用配置示例)
8. [故障排查](#故障排查)

---

## OV2640 概述

### 主要特性

| 特性 | 规格 |
|------|------|
| **传感器类型** | CMOS UXGA (1600x1200) |
| **输出格式** | JPEG, YUV422, RGB565, RAW RGB, Grayscale |
| **最大分辨率** | UXGA (1600×1200) @ 15fps |
| **接口** | SCCB (兼容 I2C), DVP 并行数据接口 |
| **嵌入式功能** | AEC, AGC, AWB, BLC, 50/60Hz 闪烁抑制 |
| **图像质量** | 可编程量化因子，支持 Huffman 编码 |
| **工作电压** | 2.5V - 3.0V |

### 支持的分辨率

| 名称 | 分辨率 | 宽高比 |
|------|--------|--------|
| QQVGA | 160×120 | 4:3 |
| QVGA | 320×240 | 4:3 |
| CIF | 352×288 | 11:9 |
| VGA | 640×480 | 4:3 |
| SVGA | 800×600 | 4:3 |
| XGA | 1024×768 | 4:3 |
| SXGA | 1280×1024 | 5:4 |
| UXGA | 1600×1200 | 4:3 |

---

## 寄存器 Bank 系统

OV2640 使用 **Bank 切换机制** 访问不同组的寄存器：

```rust
// 切换到 Bank 0
write_register(0xFF, 0x00);

// 切换到 Bank 1
write_register(0xFF, 0x01);
```

### Bank 选择寄存器

| 地址 | 名称 | 描述 |
|------|------|------|
| **0xFF** | BANK_SEL | Bank 选择寄存器<br>`0x00` = Bank 0 (通用控制)<br>`0x01` = Bank 1 (图像处理) |

**重要**：每次访问寄存器前必须确保在正确的 Bank！

---

## Bank 0 寄存器详解

### 增益和信号处理控制

#### 0x00 - GAIN0 (增益控制低 8 位)
```
Bit 7:0 - 手动增益值低 8 位
```

#### 0x01 - COM1 (通用控制 1)
```
Bit 7:4 - 保留
Bit 3   - CCIR656 使能
Bit 2   - 保留
Bit 1   - 垂直镜像
Bit 0   - 水平镜像
```

#### 0x03 - COM3 (通用控制 3)
```
Bit 7   - 睡眠模式使能
Bit 6   - 交换输出数据顺序
Bit 5   - 三态 MCU 输出
Bit 4   - 保留
Bit 3   - 启用 Bar 图案
Bit 2   - 启用彩色条图案
Bit 1   - 启用测试模式
Bit 0   - 保留
```

#### 0x04 - COM4 (PLL 控制)
```
Bit 7:4 - PLL 倍增系数
Bit 3:0 - 保留
```

#### 0x05 - AEC (自动曝光控制高 8 位)
```
Bit 7:0 - AEC 值高 8 位
```

#### 0x06 - CLKRC (时钟率控制)
```
Bit 7   - 外部时钟使能 (0=内部 PLL, 1=外部时钟)
Bit 6:0 - 时钟分频系数
        默认值：0x80 (使用内部 PLL)
```

#### 0x07 - COM7 (分辨率和输出格式控制) ⭐⭐⭐
```
Bit 7:6 - 输出格式选择
          00 = YUV 模式
          01 = RAW RGB 模式
          10 = JPEG 模式 ← 重要!
          11 = Grayscale 模式

Bit 5   - 分辨率位 2
Bit 4   - 保留
Bit 3   - 启用 50Hz 检测
Bit 2   - 启用 60Hz 检测
Bit 1   - 保留
Bit 0   - 分辨率位 1

推荐值:
- 0x40 = JPEG 模式 (VGA/CIF)
- 0x44 = JPEG 模式 + 50/60Hz 检测
```

#### 0x08 - COM8 (自动增益/曝光控制)
```
Bit 7   - AGC 使能
Bit 6   - AEC 使能
Bit 5   - 快速模式使能
Bit 4   - 粗/细 AEC 使能
Bit 3   - 步长控制
Bit 2:0 - 保留
```

#### 0x09 - COM9 (自动增益天花板)
```
Bit 7:4 - 最高增益设置
Bit 3:0 - 保留
```

#### 0x0A - PIDH (产品 ID 高字节)
```
固定值：0x26 (OV2640)
```

#### 0x0B - PIDL (产品 ID 低字节)
```
固定值：0x42 (OV2640)
```

#### 0x0D - COM11 (夜间模式控制)
```
Bit 7:4 - 保留
Bit 3   - 曝光量调整
Bit 2   - 自动帧率控制
Bit 1   - 自动帧率上限
Bit 0   - 保留
```

### 模拟和数字控制

#### 0x0E - REG0E (模拟控制)
```
Bit 7:0 - 模拟电路控制
默认值：0x41
```

#### 0x0F - HOUTSIZE / 0x10 - VOUTSIZE (输出尺寸)
```
用于设置输出窗口的水平和垂直尺寸
通常由分辨率配置自动设置
```

#### 0x11 - REG11 (数字视频控制)
```
Bit 7:4 - 保留
Bit 3   - 行同步极性
Bit 2   - 场同步极性
Bit 1   - 像素时钟极性
Bit 0   - 数据使能极性
```

#### 0x12 - COM7 (主模式控制) ⭐⭐⭐
```
Bit 7   - SCCB 复位
Bit 6   - 传感器复位
Bit 5   - 功率-down 模式
Bit 4   - 保留
Bit 3   - 跳过模式
Bit 2   - 缩放模式
Bit 1   - 保留
Bit 0   - 颜色插值使能

注意：此寄存器与 0x07 配合使用
```

#### 0x13 - COM10 (时序控制)
```
Bit 7   - HREF 极性
Bit 6   - HSYNC 极性
Bit 5   - VSYNC 极性
Bit 4   - PCLK 极性
Bit 3   - 保留
Bit 2   - 三态 VSYNC
Bit 1   - PCLK 在非输出期间禁止
Bit 0   - 保留
```

### 窗口和缩放控制

#### 0x17 - HSTART (水平起始位置高 8 位)
#### 0x18 - VSTART (垂直起始位置高 8 位)
#### 0x19 - HEND (水平结束位置高 8 位)
#### 0x1A - VEND (垂直结束位置高 8 位)

这些寄存器定义传感器的读出窗口，决定分辨率。

#### 0x1B - COM12 (输出控制)
```
Bit 7   - 保留
Bit 6   - 直流耦合
Bit 5   - 保留
Bit 4   - 保留
Bit 3   - 保留
Bit 2   - 保留
Bit 1   - 保留
Bit 0   - 保留
```

### 自动曝光控制 (AEC)

#### 0x24 - AECMSB (AEC 最大值高 8 位)
#### 0x25 - AECHM (AEC 中间值高 8 位)
#### 0x26 - COM5 (AEC 带限控制)
#### 0x27 - COM6 (AEC 带宽控制)

### 自动增益控制 (AGC)

#### 0x28 - AGCMAX (AGC 最大值)
#### 0x29 - AWBC1-30 - AWBC7 (白平衡控制)

### 特殊效果控制

#### 0x33 - ADCTL (特殊效果控制)
```
Bit 7:4 - 保留
Bit 3   - 黑白模式使能
Bit 2   - 负片效果使能
Bit 1   - 水彩效果使能
Bit 0   - 特殊效果使能
```

#### 0x34 - REG34 (时钟控制)
#### 0x35 - BD50ST (50Hz 带限检测值)
#### 0x36 - BD60ST (60Hz 带限检测值)

### 输出格式控制

#### 0x37 - REG37 (输出数据格式)
```
Bit 7:6 - 输出数据位宽
          00 = 8-bit
          01 = 10-bit
          10 = 12-bit
          11 = 保留
```

#### 0x3C - R_BYPASS (旁路控制)
```
Bit 7   - 旁路 DSP
Bit 6   - 保留
Bit 5   - 保留
Bit 4   - 保留
Bit 3   - 保留
Bit 2   - 保留
Bit 1   - 保留
Bit 0   - 保留
```

### 预分频和缩放

#### 0x3D - PRE_SHIFT (预分频移位)
#### 0x3E - PRE_R_SHIFT (红色通道预分频)
#### 0x3F - PRE_G_SHIFT (绿色通道预分频)
#### 0x40 - PRE_B_SHIFT (蓝色通道预分频)

### 帧率控制

#### 0x42 - MS_SP (主从模式控制)
#### 0x43 - SS_ID (子 ID 设置)
#### 0x44 - SS_LEN (子长度设置)

### 数据偏移和增益

#### 0x48 - CTRLI (控制反相)
#### 0x49 - CTRLJ (控制 J)
#### 0x4A - CTRLK (控制 K)
#### 0x4B - CTRLL (控制 L)

### 帧计数器

#### 0x4C - FRAME_CNT1
#### 0x4D - FRAME_CNT2

---

## Bank 1 寄存器详解

切换到 Bank 1：`write_register(0xFF, 0x01)`

### 图像处理控制

#### 0x01 - IMAGE_MODE (图像模式控制) ⭐⭐⭐
```
Bit 7   - 保留
Bit 6   - 保留
Bit 5   - 保留
Bit 4   - 保留
Bit 3   - 灰度模式使能
Bit 2   - YUV 输出使能
Bit 1   - RGB 输出使能
Bit 0   - RAW 输出使能

推荐值:
- 0x00 = 正常彩色输出
```

#### 0x02 - RESET (软件复位)
```
Bit 7   - 软件复位
Bit 6:0 - 保留

写入 0x80 执行软件复位
```

#### 0x03 - MC_BIST (内建自测试)
#### 0x04 - MC_FRAMES (多帧控制)
#### 0x05 - MC_CTRL (多帧控制)

### 输出来回路径控制

#### 0x06 - INNEPH (内部 NEPH 控制)
#### 0x07 - INNEXP (内部 NEXP 控制)

### 自动白平衡 (AWB)

#### 0x08 - MANUAWB_R (手动白平衡红色增益)
#### 0x09 - MANUAWB_B (手动白平衡蓝色增益)
#### 0x0A - DELAY_PIXEL (延迟像素)
#### 0x0B - DELAY_LINE (延迟行)

### 边缘和锐度控制

#### 0x0C - EDGE_STR (边缘强度)
#### 0x0D - EDGE_THR (边缘阈值)
#### 0x0E - EDGE_UP_LMT (边缘上限)
#### 0x0F - EDGE_LO_LMT (边缘下限)

### 矩阵控制

#### 0x10 - MATRIX_COEF_1-12 (矩阵系数 1-12)

### 色彩饱和度控制

#### 0x13 - SATURATION (饱和度控制)
```
Bit 7   - 饱和度使能
Bit 6:0 - 饱和度级别
```

### 亮度控制

#### 0x14 - BRIGHTNESS (亮度控制)
```
Bit 7   - 符号位 (0=正，1=负)
Bit 6:0 - 亮度值
```

### 对比度控制

#### 0x15 - CONTRAST (对比度控制)
```
Bit 7   - 符号位
Bit 6:0 - 对比度值
```

### UV 平均值和锐度

#### 0x16 - UV_AVERAGE (UV 平均值)
#### 0x17 - SHARPNESS (锐度控制)

### JPEG 压缩控制 ⭐⭐⭐

#### 0x35 - JPEG_CTRL (JPEG 控制)
```
Bit 7:4 - 保留
Bit 3   - DC 表选择
Bit 2   - AC 表选择
Bit 1   - 量化表选择
Bit 0   - JPEG 使能
```

#### 0x36 - HSIZE8 (水平尺寸位 8)
#### 0x37 - VSIZE8 (垂直尺寸位 8)

#### 0x38 - SIZEL (尺寸低 8 位)
#### 0x39 - HSIZE8_2 (水平尺寸扩展)
#### 0x3A - VSIZE8_2 (垂直尺寸扩展)

#### 0x3C - R_BYPASS (DSP 旁路)
```
Bit 7   - DSP 旁路使能
Bit 6:0 - 保留
```

#### 0x3D - R_DLY_SUB (延迟子采样)
#### 0x3E - R_DLY_LINE (延迟行采样)

### 图像质量量化 ⭐⭐⭐

#### 0x44 - QUANTIZER (量化因子) ⭐⭐⭐
```
Bit 6:0 - JPEG 量化因子 (0-63)

推荐值:
- 0x05-0x0A (5-10)  = 高质量
- 0x0A-0x10 (10-16) = 中等质量 ← 推荐
- 0x10-0x18 (16-24) = 低质量
- 0x18-0x20 (24-32) = 非常低质量

值越小 = 质量越高 = 文件越大
```

#### 0x45 - RE_QUANTIZER (重新量化因子)

### 输出控制

#### 0x46 - TEST_PATTERN (测试图案)
```
Bit 7:4 - 保留
Bit 3:0 - 测试图案选择
          0x0 = 无测试图案
          0x1 = 彩色条
          0x2 = 黑白渐变
          0x3 = 单色
```

#### 0x47 - MANUAL_GAIN (手动增益)

### 动态范围控制

#### 0x48 - DYN_RANGE (动态范围)
#### 0x49 - DYN_OFFSET (动态偏移)

### 帧率控制

#### 0x4A - FRAME_RATE (帧率控制)
#### 0x4B - TOTAL_FRAME (总帧数)

### 图像格式控制 ⭐⭐⭐

#### 0xD3 - IMAGE_FORMAT (图像格式控制) ⭐⭐⭐
```
Bit 7:2 - 保留
Bit 1   - JPEG 编码器使能 ← 关键!
Bit 0   - 原始数据使能

推荐值:
- 0x02 = JPEG 编码器使能
- 0x00 = 禁用 JPEG
```

#### 0xD7 - IMAGE_MODE2 (图像模式 2)
#### 0xD9 - SUB_SAMPLE (子采样)
#### 0xDA - CAMP (钳位电平)
#### 0xDF - CROP_EN (裁剪使能)

#### 0xE0 - CISPOL (CIS 极性)
```
Bit 7:0 - CIS 极性控制
默认值：0x14
```

#### 0xE1 - SCALE_CTRL_1 (缩放控制 1)
#### 0xE5 - SCALE_CTRL_2 (缩放控制 2)

#### 0xEB - ZOOM_SPEED (变焦速度)

### 窗口控制

#### 0xE8 - WIN_X_START (窗口 X 起始)
#### 0xE9 - WIN_Y_START (窗口 Y 起始)
#### 0xEA - WIN_X_END (窗口 X 结束)
#### 0xFB - WIN_Y_END (窗口 Y 结束)

---

## JPEG 输出配置

### 完整的 JPEG 配置流程

```rust
fn configure_ov2640_for_jpeg(sccb: &mut Sccb) -> Result<(), Error> {
    // ========== 步骤 1: 软件复位 ==========
    sccb.write(0xFF, 0x01)?;  // 切换到 Bank 1
    sccb.write(0x02, 0x80)?;  // 软件复位
    delay_ms(10);
    
    // ========== 步骤 2: 初始化基本配置 ==========
    // 写入 SECOND_BLOCK 中的所有寄存器
    for (reg, val) in INIT_SEQUENCE {
        sccb.write(reg, val)?;
    }
    
    // ========== 步骤 3: 配置 JPEG 模式 ==========
    // 切换到 Bank 1
    sccb.write(0xFF, 0x01)?;
    
    // 使能 JPEG 编码器
    sccb.write(0xD3, 0x02)?;  // IMAGE_FORMAT: JPEG enable
    
    // 设置 JPEG 质量 (量化因子)
    sccb.write(0x44, 0x0A)?;  // QUANTIZER: quality=10
    
    // 切换回 Bank 0
    sccb.write(0xFF, 0x00)?;
    
    // 选择 JPEG 输出模式
    sccb.write(0x12, 0x40)?;  // COM7: JPEG mode
    
    // ========== 步骤 4: 配置分辨率 (以 VGA 为例) ==========
    sccb.write(0x17, 0x11)?;  // HSTART
    sccb.write(0x18, 0x43)?;  // VSTART
    sccb.write(0x32, 0x00)?;  // 格式控制
    
    Ok(())
}
```

### 关键寄存器配置表

| 寄存器 | Bank | 值 | 说明 |
|--------|------|-----|------|
| **0xFF** | - | 0x01 | 切换到 Bank 1 |
| **0xD3** | 1 | 0x02 | 使能 JPEG 编码器 ⭐ |
| **0x44** | 1 | 0x0A | JPEG 量化因子 (质量) ⭐ |
| **0xFF** | - | 0x00 | 切换回 Bank 0 |
| **0x12** | 0 | 0x40 | JPEG 输出模式 ⭐ |
| **0x17** | 0 | 0x11 | 水平起始 (VGA) |
| **0x18** | 0 | 0x43 | 垂直起始 (VGA) |

### JPEG 质量与文件大小对比

| 量化因子 | 0x44 值 | VGA 典型大小 | 画质评级 | 推荐用途 |
|---------|--------|-------------|---------|---------|
| 5 | 0x05 | 40-60 KB | ★★★★★ | 重要证据保存 |
| 8 | 0x08 | 25-40 KB | ★★★★☆ | 高质量监控 |
| 10 | 0x0A | 15-25 KB | ★★★☆☆ | 日常使用 ← |
| 12 | 0x0C | 12-18 KB | ★★★☆☆ | 标准监控 |
| 16 | 0x10 | 8-12 KB | ★★☆☆☆ | 网络受限 |
| 20 | 0x14 | 5-8 KB | ★☆☆☆☆ | 极低带宽 |
| 32 | 0x20 | 2-5 KB | ☆☆☆☆☆ | 缩略图 |

---

## 分辨率配置表

### 完整分辨率配置序列

```rust
const RESOLUTION_CONFIGS: &[ResolutionConfig] = &[
    // QQVGA: 160x120
    ResolutionConfig {
        regs: &[
            (0xFF, 0x01),
            (0x12, 0x40),  // JPEG 模式
            (0x17, 0x11), (0x18, 0x43),
            (0x32, 0x00),
        ],
    },
    // QVGA: 320x240
    ResolutionConfig {
        regs: &[
            (0xFF, 0x01),
            (0x12, 0x40),
            (0x17, 0x22), (0x18, 0x86),
            (0x32, 0x00),
        ],
    },
    // VGA: 640x480 (默认)
    ResolutionConfig {
        regs: &[
            (0xFF, 0x01),
            (0x12, 0x40),
            (0x17, 0x44), (0x18, 0x0C),
            (0x32, 0x00),
        ],
    },
];
```

### 各分辨率详细参数

| 分辨率 | HSTART | VSTART | HEND | VEND | 寄存器配置 |
|--------|--------|--------|------|------|-----------|
| QQVGA | 0x11 | 0x43 | - | - | (0x17,0x11), (0x18,0x43) |
| QVGA | 0x22 | 0x86 | - | - | (0x17,0x22), (0x18,0x86) |
| CIF | 0x11 | 0x03 | - | - | (0x17,0x11), (0x18,0x03) |
| VGA | 0x44 | 0x0C | - | - | (0x17,0x44), (0x18,0x0C) |
| SVGA | 0x60 | 0x10 | - | - | (0x17,0x60), (0x18,0x10) |
| XGA | 0x00 | 0x00 | - | - | (0x17,0x00), (0x18,0x00) |
| UXGA | 0x00 | 0x00 | - | - | 全分辨率 |

---

## 常用配置示例

### 示例 1: 最小化 JPEG 配置 (VGA)

```rust
const MINIMAL_JPEG_INIT: &[(u8, u8)] = &[
    // Bank 1
    (0xFF, 0x01),
    (0x02, 0x80),  // 软件复位
    (0xD3, 0x02),  // JPEG 使能
    (0x44, 0x0A),  // 量化因子=10
    
    // Bank 0
    (0xFF, 0x00),
    (0x12, 0x40),  // JPEG 模式
    (0x17, 0x44),  // VGA HSTART
    (0x18, 0x0C),  // VGA VSTART
    (0x32, 0x00),  // 格式控制
];
```

### 示例 2: 高质量监控配置

```rust
const HIGH_QUALITY_CONFIG: &[(u8, u8)] = &[
    // Bank 1
    (0xFF, 0x01),
    (0x02, 0x80),  // 复位
    (0xD3, 0x02),  // JPEG 使能
    (0x44, 0x06),  // 高质量 (quant=6)
    (0x14, 0x18),  // 增加亮度
    (0x15, 0x28),  // 增加对比度
    (0x13, 0x40),  // 增加饱和度
    
    // Bank 0
    (0xFF, 0x00),
    (0x12, 0x40),  // JPEG 模式
    (0x0D, 0x87),  // 夜间模式
    (0x33, 0x80),  // 特殊效果关闭
];
```

### 示例 3: 低功耗配置 (QVGA, 低帧率)

```rust
const LOW_POWER_CONFIG: &[(u8, u8)] = &[
    // Bank 1
    (0xFF, 0x01),
    (0x02, 0x80),
    (0xD3, 0x02),
    (0x44, 0x14),  // 低质量 (quant=20)
    (0x4A, 0x08),  // 降低帧率
    
    // Bank 0
    (0xFF, 0x00),
    (0x12, 0x40),
    (0x17, 0x22),  // QVGA
    (0x18, 0x86),
    (0x06, 0xC8),  // 降低时钟频率
];
```

### 示例 4: 夜视模式配置

```rust
const NIGHT_VISION_CONFIG: &[(u8, u8)] = &[
    // Bank 1
    (0xFF, 0x01),
    (0x02, 0x80),
    (0xD3, 0x02),
    (0x44, 0x08),
    (0x14, 0x28),  // 提高亮度
    (0x15, 0x38),  // 提高对比度
    
    // Bank 0
    (0xFF, 0x00),
    (0x12, 0x40),
    (0x0D, 0xF7),  // 启用夜间模式
    (0x33, 0x00),  // 关闭特殊效果
    (0x3C, 0x00),  // 禁用旁路
];
```

---

## 故障排查

### 问题 1: 输出不是 JPEG 格式

**症状**: 数据不以 `FF D8` 开头

**检查清单**:
- [ ] 确认 `0x12 = 0x40` (Bank 0)
- [ ] 确认 `0xD3 = 0x02` (Bank 1)
- [ ] 确认 `0x44` 在 5-32 范围内
- [ ] 检查 Bank 切换是否正确

**解决方法**:
```rust
// 强制重新配置 JPEG 模式
sccb.write(0xFF, 0x01)?;
sccb.write(0xD3, 0x02)?;  // JPEG enable
sccb.write(0x44, 0x0A)?;  // Quality
sccb.write(0xFF, 0x00)?;
sccb.write(0x12, 0x40)?;  // JPEG mode
```

### 问题 2: 图像有条纹或噪点

**可能原因**:
- 电源不稳定
- 时钟频率过高
- 信号干扰

**解决方法**:
```rust
// 降低时钟频率
sccb.write(0x06, 0xC0)?;  // 降低 CLKRC

// 增加增益限制
sccb.write(0x09, 0x40)?;  // 限制最大增益
```

### 问题 3: 图像过暗或过亮

**调整曝光和增益**:
```rust
// Bank 0
sccb.write(0xFF, 0x00)?;
sccb.write(0x08, 0x6F)?;  // 启用 AGC+AEC
sccb.write(0x09, 0x40)?;  // 增益上限

// Bank 1 - 调整亮度
sccb.write(0xFF, 0x01)?;
sccb.write(0x14, 0x10)?;  // 亮度 +16
```

### 问题 4: 颜色异常

**检查白平衡**:
```rust
// 启用自动白平衡
sccb.write(0xFF, 0x01)?;
sccb.write(0x08, 0x00)?;  // 自动 AWB
sccb.write(0x13, 0x40)?;  // 正常饱和度

// 或设置手动白平衡
sccb.write(0x08, 0x20)?;  // 手动 R 增益
sccb.write(0x09, 0x20)?;  // 手动 B 增益
```

### 问题 5: 无法检测到传感器

**检查步骤**:
```rust
// 读取 PID
let pidh = sccb.read(0x0A)?;  // 应该返回 0x26
let pidl = sccb.read(0x0B)?;  // 应该返回 0x42

if pidh != 0x26 || pidl != 0x42 {
    println!("OV2640 not detected!");
}
```

---

## 附录

### A. 寄存器速查表

| 地址 | 名称 | Bank | 默认值 | 说明 |
|------|------|------|--------|------|
| 0x00 | GAIN0 | 0 | 0x00 | 增益低 8 位 |
| 0x07 | COM7 | 0 | 0x00 | 输出格式 |
| 0x0A | PIDH | 0 | 0x26 | 产品 ID 高 |
| 0x0B | PIDL | 0 | 0x42 | 产品 ID 低 |
| 0x12 | COM7 | 0 | 0x80 | 主模式 |
| 0x17 | HSTART | 0 | 0x11 | 水平起始 |
| 0x18 | VSTART | 0 | 0x43 | 垂直起始 |
| 0x44 | QUANTIZER | 1 | 0x10 | JPEG 质量 |
| 0xD3 | IMAGE_FORMAT | 1 | 0x00 | JPEG 使能 |
| 0xFF | BANK_SEL | - | 0x00 | Bank 选择 |

### B. 推荐的上电顺序

```
1. 电源稳定 (2.5V-3.0V)
2. 等待 10ms
3. SCCB/I2C 初始化
4. 读取 PID (验证连接)
5. 软件复位
6. 写入初始化序列
7. 配置 JPEG 模式
8. 设置分辨率
9. 启动 DMA/数据捕获
```

### C. 参考资料

- OV2640 Datasheet v2.3 - OmniVision Technologies
- OV2640 Application Note
- ESP32 Camera Driver Examples
- Arduino OV2640 Library

---

**文档版本**: 1.0  
**最后更新**: 2026-03-26  
**适用型号**: OV2640 (所有封装变体)
