//! 摄像头驱动抽象层 - 支持多型号摄像头
//!
//! 设计原则：
//! 1. 定义统一接口，不同摄像头实现相同 trait
//! 2. 异步方法，适配 Embassy 执行器
//! 3. 返回标准格式：JPEG/RGB565 + 分辨率 + 时间戳

use alloc::vec::Vec;
use crate::camera::sccb::Sccb;

/// 摄像头分辨率枚举
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CameraResolution {
    QQVGA = 0,   // 160x120
    QVGA = 1,    // 320x240
    VGA = 2,     // 640x480
    SVGA = 3,    // 800x600
    XGA = 4,     // 1024x768
    UXGA = 5,    // 1600x1200
}

impl CameraResolution {
    #[inline]
    pub const fn width(&self) -> u16 {
        match self {
            Self::QQVGA => 160,
            Self::QVGA => 320,
            Self::VGA => 640,
            Self::SVGA => 800,
            Self::XGA => 1024,
            Self::UXGA => 1600,
        }
    }

    #[inline]
    pub const fn height(&self) -> u16 {
        match self {
            Self::QQVGA => 120,
            Self::QVGA => 240,
            Self::VGA => 480,
            Self::SVGA => 600,
            Self::XGA => 768,
            Self::UXGA => 1200,
        }
    }
}

/// 输出格式枚举
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum OutputFormat {
    JPEG = 0,      // JPEG 编码（推荐，体积小）
    RGB565 = 1,    // 16-bit RGB
    GRAYSCALE = 2, // 8-bit 灰度
    YUV422 = 3,    // YUV 4:2:2
}

/// 摄像头帧数据
#[derive(Debug, Clone)]
pub struct CameraFrame {
    /// JPEG/RGB 数据
    pub data: Vec<u8>,  // 64KB max for UXGA JPEG
    // pub data: HVec<u8, 65535>,  // 64KB max for UXGA JPEG
    /// 捕获时间戳（毫秒）
    pub timestamp: u64,
    /// 实际分辨率
    pub resolution: CameraResolution,
    /// 输出格式
    pub format: OutputFormat,
    /// 帧序号（用于去重/排序）
    pub frame_id: u32,
}

/// 摄像头配置
#[derive(Debug, Clone, Copy)]
pub struct CameraConfig {
    pub resolution: CameraResolution,
    pub format: OutputFormat,
    pub jpeg_quality: u8,  // 0-63, 越小质量越高
    pub fps_target: u8,    // 目标帧率（0=最大）
}

impl Default for CameraConfig {
    fn default() -> Self {
        Self {
            resolution: CameraResolution::QVGA,
            format: OutputFormat::JPEG,
            jpeg_quality: 10,
            fps_target: 10,
        }
    }
}

/// 摄像头驱动 trait - 所有摄像头必须实现
#[allow(async_fn_in_trait)]
pub trait CameraDriver: Send + 'static {
    /// 摄像头型号标识
    const MODEL: &'static str;

    /// I2C/SCCB 地址
    const I2C_ADDRESS: u8;

    /// 初始化摄像头
    ///
    /// # Arguments
    /// * `sccb` - SCCB/I2C 接口引用
    /// * `config` - 初始配置
    ///
    /// # Returns
    /// * `Ok(Self)` - 初始化成功
    /// * `Err(&'static str)` - 初始化失败原因
    async fn init<'a>(
        sccb: Sccb<'a>,
        config: CameraConfig,
    ) -> Result<Self, &'static str>
    where
        Self: Sized;

    /// 应用新配置（动态调整分辨率/质量等）
    async fn apply_config(&mut self, config: CameraConfig) -> Result<(), &'static str>;

    /// 捕获一帧图像
    ///
    /// # Returns
    /// * `Ok(CameraFrame)` - 捕获成功
    /// * `Err(&'static str)` - 捕获失败原因
    async fn capture_frame(&mut self) -> Result<CameraFrame, &'static str>;

    /// 获取当前配置
    fn current_config(&self) -> CameraConfig;

    /// 检查摄像头是否就绪
    fn is_ready(&self) -> bool;
}

/// 摄像头错误类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraError {
    NotInitialized,
    I2cError,
    DmaTimeout,
    BufferOverflow,
    ConfigFailed,
    CaptureFailed,
    UnsupportedResolution,
    UnsupportedFormat,
}