//! OV2640 摄像头驱动 - 完整实现
//!
//! 基于官方示例，适配 Embassy async 架构

use crate::camera::sccb::Sccb;
use crate::camera::traits::{CameraResolution, OutputFormat};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::dma::DmaRxStreamBuf;
use esp_hal::lcd_cam::cam::Camera;
use log::{debug, error, info, warn};
// ========== OV2640 常量定义 ==========

/// OV2640 I2C/SCCB 地址
pub const OV2640_ADDR: u8 = 0x30;

/// 产品 ID 寄存器
pub const PID_REG: u8 = 0x0A;
pub const VER_REG: u8 = 0x0B;

/// 预期 PID/VER 值
pub const OV2640_PID: u8 = 0x26;
pub const OV2640_VER: u8 = 0x42;

// 双缓冲帧缓冲区（Ping-Pong Buffer）【关键】
// DMA 写 A 时，WS 发 B；下一帧交换，完全并行无阻塞
// 使用内部 DRAM（ESP32-S3 LCD_CAM DMA 无法访问 PSRAM）
// 32KB 足以容纳 VGA (640x480) JPEG 帧（典型 10-25KB）
const FRAME_BUF_SIZE: usize = 32 * 1024;

#[unsafe(link_section = ".dram2_uninit")]
static mut FRAME_BUF_A: [u8; FRAME_BUF_SIZE] = [0u8; FRAME_BUF_SIZE];

#[unsafe(link_section = ".dram2_uninit")]
static mut FRAME_BUF_B: [u8; FRAME_BUF_SIZE] = [0u8; FRAME_BUF_SIZE];

/// 分辨率配置表
#[derive(Debug, Clone, Copy)]
pub struct ResolutionConfig {
    pub width: u16,
    pub height: u16,
    pub regs: &'static [(u8, u8)],
}

const RESOLUTION_CONFIGS: &[ResolutionConfig] = &[
    // QQVGA: 160x120
    ResolutionConfig {
        width: 160,
        height: 120,
        regs: &[
            (0xFF, 0x01),
            (0xD3, 0x10), // 🔑 JPEG enable (Bank 1, bit 4 = JPEG output enable)
            (0x17, 0x11),
            (0x18, 0x43),
            (0x32, 0x00),
            (0xFF, 0x00),
            (0x12, 0x40), // 🔑 COM7: JPEG mode (Bank 0)
        ],
    },
    // QVGA: 320x240
    ResolutionConfig {
        width: 320,
        height: 240,
        regs: &[
            (0xFF, 0x01),
            (0xD3, 0x10), // 🔑 JPEG enable (Bank 1, bit 4 = JPEG output enable)
            (0x17, 0x22),
            (0x18, 0x86),
            (0x32, 0x00),
            (0xFF, 0x00),
            (0x12, 0x40), // 🔑 COM7: JPEG mode (Bank 0)
        ],
    },
    // VGA: 640x480 (默认)
    ResolutionConfig {
        width: 640,
        height: 480,
        regs: &[
            (0xFF, 0x01),
            (0xD3, 0x10), // 🔑 JPEG enable (Bank 1, bit 4 = JPEG output enable)
            (0x17, 0x44),
            (0x18, 0x0C),
            (0x32, 0x00),
            (0xFF, 0x00),
            (0x12, 0x40), // 🔑 COM7: JPEG mode (Bank 0)
        ],
    },
];

/// 摄像头配置
#[derive(Debug, Clone, Copy)]
pub struct Ov2640Config {
    pub resolution: CameraResolution,
    pub format: OutputFormat,
    pub jpeg_quality: u8, // 10-63, 越小质量越高
    pub fps_target: u8,   // 目标帧率（0=最大）
}

impl Default for Ov2640Config {
    fn default() -> Self {
        Self {
            resolution: CameraResolution::QQVGA,
            format: OutputFormat::JPEG,
            jpeg_quality: 20,
            fps_target: 2,
        }
    }
}

/// OV2640 摄像头驱动
pub struct Ov2640<'d> {
    /// SCCB 接口（配置用）
    sccb: Sccb<'d>,

    /// 当前配置
    config: Ov2640Config,

    /// 帧计数器
    frame_id: u32,

    /// 是否就绪
    ready: bool,

    /// 是否需要跳过初始不稳定帧（仅第一次初始化后为 true）
    skip_initial_frames: bool,

    /// 双缓冲切换标志（true=写 A 读 B, false=写 B 读 A）
    use_buf_a: bool,
}

/// 封装 Camera 和 DMA 资源的捕获器
/// 按照 lcd_cam_ov2640 官方示例模式：每次捕获都重新创建 transfer
pub struct CameraCapture<'d> {
    camera: Option<Camera<'d>>,
    dma_rx_buf: Option<DmaRxStreamBuf>,
}

impl<'d> CameraCapture<'d> {
    /// 从 Camera 和 DMA 缓冲区创建（不立即启动传输）
    pub fn new(camera: Camera<'d>, dma_rx_buf: DmaRxStreamBuf) -> Self {
        Self {
            camera: Some(camera),
            dma_rx_buf: Some(dma_rx_buf),
        }
    }

    /// 启动一次新的传输（按照 lcd_cam_ov2640 官方示例模式）
    /// 每次捕获帧时都调用此方法创建新的 transfer
    pub fn start_transfer(
        &mut self,
    ) -> Result<
        esp_hal::lcd_cam::cam::CameraTransfer<'d, DmaRxStreamBuf>,
        (esp_hal::dma::DmaError, Camera<'d>, DmaRxStreamBuf),
    > {
        let camera = self
            .camera
            .take()
            .ok_or_else(|| panic!("CameraCapture: camera not available"))?;
        let dma_rx_buf = self
            .dma_rx_buf
            .take()
            .ok_or_else(|| panic!("CameraCapture: dma_rx_buf not available"))?;

        camera.receive(dma_rx_buf)
    }

    /// 停止传输并返回 Camera 和 DMA 缓冲区
    /// 按照 lcd_cam_ov2640 官方示例模式：transfer.stop() 返回 (camera, dma_rx_buf)
    pub fn return_resources(&mut self, camera: Camera<'d>, dma_rx_buf: DmaRxStreamBuf) {
        self.camera = Some(camera);
        self.dma_rx_buf = Some(dma_rx_buf);
    }

    /// 停止传输并取回 Camera 和 DMA 缓冲区（用于错误恢复）
    pub fn stop(self) -> (Camera<'d>, DmaRxStreamBuf) {
        let camera = self.camera.expect("CameraCapture: camera not available");
        let dma_rx_buf = self
            .dma_rx_buf
            .expect("CameraCapture: dma_rx_buf not available");
        (camera, dma_rx_buf)
    }

    /// 停止传输并取回资源（通过可变引用，用于错误恢复）
    pub fn stop_via_mut(&mut self) -> Option<(Camera<'d>, DmaRxStreamBuf)> {
        let camera = self.camera.take()?;
        let dma_rx_buf = self.dma_rx_buf.take()?;
        Some((camera, dma_rx_buf))
    }

    /// 重建传输（用于错误恢复后重新启动 DMA）
    ///
    /// 注意：重启后 DMA 需要等待 VSYNC 信号对齐帧边界
    /// 调用方应在 restart 后等待一段时间（至少 100ms）再开始捕获
    pub fn restart(
        &mut self,
        camera: Camera<'d>,
        dma_rx_buf: DmaRxStreamBuf,
    ) -> Result<(), (esp_hal::dma::DmaError, Camera<'d>, DmaRxStreamBuf)> {
        self.camera = Some(camera);
        self.dma_rx_buf = Some(dma_rx_buf);
        Ok(())
    }
}

impl<'d> Ov2640<'d> {
    /// 修正：遵循官方示例的正确初始化顺序
    ///
    /// 关键流程：
    /// 1. 先创建 SCCB（I2C）实例
    /// 2. Probe 摄像头（在创建 LCD_CAM 之前）
    /// 3. 初始化寄存器
    /// 4. 最后配置 LCD_CAM 和 DMA
    #[allow(clippy::too_many_arguments)]
    pub fn create_with_peripherals(
        sccb: Sccb<'d>,
        camera: Camera<'d>,
        dma_rx_buf: DmaRxStreamBuf,
    ) -> Result<(Self, CameraCapture<'d>), (Camera<'d>, DmaRxStreamBuf)> {
        let capture = CameraCapture::new(camera, dma_rx_buf);

        let ov2640 = Self {
            sccb,
            config: Ov2640Config::default(),
            frame_id: 0,
            ready: false,
            skip_initial_frames: true,
            use_buf_a: true,
        };
        Ok((ov2640, capture))
    }

    /// 🔑 新增：仅使用 SCCB probe 摄像头（不依赖 LCD_CAM）
    #[inline]
    pub fn probe_only(sccb: &mut Sccb<'d>) -> Result<bool, &'static str> {
        match sccb.probe(OV2640_ADDR) {
            Ok(_) => {
                info!("[OV2640] Probe successful");
                Ok(true)
            }
            Err(e) => {
                error!("[OV2640] Probe failed: {:?}", e);
                Err("Device not found")
            }
        }
    }

    /// 探测摄像头是否存在
    #[inline]
    pub fn probe(&mut self) -> Result<bool, &'static str> {
        match self.sccb.probe(OV2640_ADDR) {
            Ok(_) => {
                info!("[OV2640] Detected");
                Ok(true)
            }
            Err(_) => Err("Device not found"),
        }
    }

    /// 配置硬件采集（应用初始分辨率）
    ///
    /// 注意：寄存器已经在 main.rs 的 init_ov2640() 中完成初始化
    /// 此函数仅做 PID 验证和确保 JPEG 模式启用
    pub async fn setup_hardware(&mut self) -> Result<(), &'static str> {
        info!("[OV2640] setup_hardware called - verifying state");

        // 诊断：测试 SCCB 通信（PID 寄存器在 Bank 1）
        self.sccb
            .set_bank(OV2640_ADDR, 0x01)
            .map_err(|_| "Bank switch failed")?;
        let pid = self.sccb.read(OV2640_ADDR, 0x0A).unwrap_or(0xFF);
        self.sccb
            .set_bank(OV2640_ADDR, 0x00)
            .map_err(|_| "Bank switch failed")?;
        info!("[OV2640] PID (0x0A) = 0x{:02X} (expected 0x26)", pid);

        if pid != OV2640_PID {
            error!(
                "[OV2640] PID mismatch! Got 0x{:02X}, expected 0x{:02X}",
                pid, OV2640_PID
            );
            error!("[OV2640] Check SCCB wiring and pull-up resistors!");
            return Err("SCCB communication failed - cannot read PID");
        }

        // 确保 JPEG 模式启用（不验证读回，遵循官方示例的做法）
        info!("[OV2640] Ensuring JPEG mode is enabled...");

        self.sccb
            .set_bank(OV2640_ADDR, 0x01)
            .map_err(|_| "Bank switch to 0x01 failed")?;

        self.sccb
            .write(OV2640_ADDR, 0xD3, 0x10) // Image Format: JPEG (bit 4 = JPEG output enable)
            .map_err(|_| "JPEG config write failed")?;

        self.sccb
            .set_bank(OV2640_ADDR, 0x00)
            .map_err(|_| "Bank switch to 0x00 failed")?;

        self.sccb
            .write(OV2640_ADDR, 0x12, 0x40) // COM7: JPEG mode
            .map_err(|_| "COM7 config failed")?;

        // 应用 JPEG 质量配置
        self.apply_jpeg_quality(self.config.jpeg_quality)?;

        self.ready = true;
        self.skip_initial_frames = true;
        info!(
            "[OV2640] Hardware configured with {:?} resolution, JPEG mode enabled",
            self.config.resolution
        );
        Ok(())
    }

    /// 应用分辨率配置
    fn apply_resolution(&mut self, resolution: CameraResolution) -> Result<(), &'static str> {
        let config = match resolution {
            CameraResolution::QQVGA => &RESOLUTION_CONFIGS[0],
            CameraResolution::QVGA => &RESOLUTION_CONFIGS[1],
            CameraResolution::VGA => &RESOLUTION_CONFIGS[2],
            _ => return Err("Unsupported resolution"),
        };

        self.sccb
            .write_regs(OV2640_ADDR, config.regs, None)
            .map_err(|_| "Resolution config failed")?;

        // 🔑 关键修复：分辨率设置后，再次确保 JPEG 模式启用
        self.sccb
            .set_bank(OV2640_ADDR, 0x01)
            .map_err(|_| "Bank switch failed")?;

        self.sccb
            .write(OV2640_ADDR, 0xD3, 0x10) // JPEG enable (bit 4 = JPEG output enable)
            .map_err(|_| "JPEG config failed")?;

        self.sccb
            .set_bank(OV2640_ADDR, 0x00)
            .map_err(|_| "Bank switch failed")?;

        self.sccb
            .write(OV2640_ADDR, 0x12, 0x40) // COM7: JPEG mode
            .map_err(|_| "COM7 config failed")?;

        debug!(
            "[OV2640] Resolution set: {}x{}, JPEG mode confirmed",
            config.width, config.height
        );
        Ok(())
    }

    /// 应用 JPEG 质量配置
    fn apply_jpeg_quality(&mut self, quality: u8) -> Result<(), &'static str> {
        let qval = quality.min(63);

        // Bank 1: 设置 JPEG 质量和使能
        self.sccb
            .set_bank(OV2640_ADDR, 0x01)
            .map_err(|_| "Bank switch failed")?;

        self.sccb
            .write(OV2640_ADDR, 0x44, qval)
            .map_err(|_| "Quality config failed")?;

        self.sccb
            .write(OV2640_ADDR, 0xD3, 0x10) // JPEG enable (bit 4 = JPEG output enable)
            .map_err(|_| "JPEG enable failed")?;

        // Bank 0: 确保 JPEG 模式
        self.sccb
            .set_bank(OV2640_ADDR, 0x00)
            .map_err(|_| "Bank switch failed")?;

        self.sccb
            .write(OV2640_ADDR, 0x12, 0x40) // COM7: JPEG mode
            .map_err(|_| "COM7 config failed")?;

        debug!("[OV2640] JPEG quality set: {}", qval);

        Ok(())
    }

    /// 仅捕获帧数据（用于 WebSocket 推送和异步 HTTP 上传）
    ///
    /// 按照 lcd_cam_ov2640 官方示例模式：
    /// - 每次捕获都创建新的 transfer
    /// - 捕获完成后调用 transfer.stop() 返回 camera 和 dma_rx_buf
    /// - 使用双缓冲（Ping-Pong Buffer）实现零拷贝
    ///
    /// # 返回
    /// * `Ok((timestamp, frame_data))` - 成功时的时间戳和帧数据（&'static [u8]）
    /// * `Err(&'static str)` - 错误信息
    pub async fn capture_frame_only(
        &mut self,
        capture: &mut CameraCapture<'d>,
        _frame_id: u32,
    ) -> Result<(u64, &'static [u8]), &'static str> {
        // 按照 lcd_cam_ov2640 模式：每次捕获都创建新的 transfer
        let mut transfer = capture
            .start_transfer()
            .map_err(|_| "Failed to start camera transfer")?;

        // 选择当前写缓冲区（双缓冲）
        let write_buf_ptr = if self.use_buf_a {
            unsafe { core::ptr::addr_of_mut!(FRAME_BUF_A).cast::<u8>() }
        } else {
            unsafe { core::ptr::addr_of_mut!(FRAME_BUF_B).cast::<u8>() }
        };

        // 仅在第一次初始化后跳过前 2 帧不稳定帧
        // 【关键修复】DMA 可能在相机稳定前就停止（CAM_STOP_EN），这不是致命错误
        if self.skip_initial_frames {
            let mut skipped_count: u32 = 0;
            // 【关键修复】添加跳过超时，防止永远等不到数据
            let mut skip_timeout = 0u32;
            const SKIP_TIMEOUT_MAX: u32 = 100; // 10 秒超时 (100 * 100ms)

            for _ in 0..2 {
                loop {
                    // 【关键修复】检查跳过超时
                    if skip_timeout >= SKIP_TIMEOUT_MAX {
                        error!(
                            "[OV2640] Timeout skipping initial frames, only skipped {}",
                            skipped_count
                        );
                        // 停止 transfer 并返回资源
                        let (camera, dma_rx_buf) = transfer.stop();
                        capture.return_resources(camera, dma_rx_buf);
                        return Err("Timeout skipping initial frames - camera not outputting data");
                    }

                    let (data, eof) = transfer.peek_until_eof();
                    if data.is_empty() {
                        if transfer.is_done() {
                            // 【关键修复】DMA 停止不代表失败，只是相机还未开始输出
                            // 等待后重试，而不是返回错误
                            debug!(
                                "[OV2640] DMA stopped during frame skip, camera may not be outputting yet"
                            );
                            skip_timeout += 1;
                        }
                        Timer::after(Duration::from_millis(100)).await;
                        skip_timeout += 1;
                        continue;
                    }
                    let len = data.len();
                    transfer.consume(len);
                    if eof {
                        skipped_count += 1;
                        debug!("[OV2640] Skipped initial frame #{}", skipped_count);
                        break;
                    }
                }
            }
            self.skip_initial_frames = false;
            info!("[OV2640] Skipped {} initial unstable frames", skipped_count);
        }

        // ========== 收集完整帧到写缓冲区 ==========

        let mut frame_len: usize = 0;
        let mut empty_count: u32 = 0;
        const MAX_EMPTY_COUNT: u32 = 5000; // ~5 秒超时
        let mut chunk_count: u32 = 0;

        // 【关键修复】添加总超时，防止永远收不到完整帧
        let capture_start = Instant::now();
        const CAPTURE_TIMEOUT_MS: u64 = 10000; // 10 秒

        loop {
            // 【关键修复】检查总超时
            if capture_start.as_millis() > 0
                && (Instant::now().as_millis() - capture_start.as_millis()) > CAPTURE_TIMEOUT_MS
            {
                error!(
                    "[OV2640] Capture timeout: {} ms elapsed, got {} bytes in {} chunks",
                    Instant::now().as_millis() - capture_start.as_millis(),
                    frame_len,
                    chunk_count
                );
                // 停止 transfer 并返回资源
                let (camera, dma_rx_buf) = transfer.stop();
                capture.return_resources(camera, dma_rx_buf);
                return Err("Capture timeout: failed to receive complete frame");
            }

            let (data, eof) = transfer.peek_until_eof();

            if data.is_empty() {
                if transfer.is_done() {
                    debug!(
                        "[OV2640] DMA completed ({} bytes in {} chunks), camera may not be outputting yet",
                        frame_len, chunk_count
                    );
                    // 【关键修复】如果没有捕获到任何数据，不立即返回错误
                    // 这可能是因为相机还未开始输出，等待后重试
                    if frame_len == 0 {
                        debug!("[OV2640] Camera not outputting data yet, waiting...");
                        // 增加空计数以防止无限等待
                        empty_count += 100; // 模拟等待，加速超时
                    }
                }

                empty_count += 1;
                if empty_count >= MAX_EMPTY_COUNT {
                    error!(
                        "[OV2640] DMA timeout: no data for {} ms, got {} bytes in {} chunks",
                        empty_count, frame_len, chunk_count
                    );
                    // 提供更详细的错误信息
                    if frame_len == 0 {
                        error!(
                            "[OV2640] Camera may not be outputting data - check JPEG mode and VSYNC"
                        );
                        // 停止 transfer 并返回资源
                        let (camera, dma_rx_buf) = transfer.stop();
                        capture.return_resources(camera, dma_rx_buf);
                        return Err("DMA timeout: camera not outputting data (0 bytes received)");
                    } else {
                        error!("[OV2640] Partial frame received - possible VSYNC sync issue");
                        // 停止 transfer 并返回资源
                        let (camera, dma_rx_buf) = transfer.stop();
                        capture.return_resources(camera, dma_rx_buf);
                        return Err("DMA timeout: incomplete frame (VSYNC sync issue)");
                    }
                }

                if empty_count % 2000 == 0 {
                    warn!(
                        "[OV2640] Waiting for DMA data... ({} ms, {} bytes so far)",
                        empty_count, frame_len
                    );
                }

                Timer::after(Duration::from_millis(100)).await;
                continue;
            }

            empty_count = 0;
            chunk_count += 1;
            let len = data.len();

            if frame_len + len > FRAME_BUF_SIZE {
                error!(
                    "[OV2640] Frame too large: {} + {} > {} bytes",
                    frame_len, len, FRAME_BUF_SIZE
                );
                // 停止 transfer 并返回资源
                let (camera, dma_rx_buf) = transfer.stop();
                capture.return_resources(camera, dma_rx_buf);
                return Err("Frame exceeds buffer size");
            }

            // 直接复制到写缓冲区
            unsafe {
                core::ptr::copy_nonoverlapping(data.as_ptr(), write_buf_ptr.add(frame_len), len);
            }
            frame_len += len;
            transfer.consume(len);

            if eof {
                debug!(
                    "[OV2640] Frame data complete: {} bytes in {} chunks",
                    frame_len, chunk_count
                );
                break;
            }
        }

        // 【关键修复】过滤空帧
        if frame_len == 0 {
            warn!("[OV2640] Empty frame captured, returning error");
            // 停止 transfer 并返回资源
            let (camera, dma_rx_buf) = transfer.stop();
            capture.return_resources(camera, dma_rx_buf);
            return Err("Empty frame captured - camera output invalid data");
        }

        // 【关键修复】验证 JPEG SOI 标记 (FF D8)
        // 如果帧不以 JPEG SOI 开头，说明相机未处于 JPEG 模式
        let first_byte = unsafe { *write_buf_ptr };
        let second_byte = unsafe { *write_buf_ptr.add(1) };
        if frame_len < 2 || first_byte != 0xFF || second_byte != 0xD8 {
            warn!(
                "[OV2640] Invalid JPEG SOI: first bytes are {:02X} {:02X} (expected FF D8), {} bytes total",
                first_byte, second_byte, frame_len
            );
            // 停止 transfer 并返回资源
            let (camera, dma_rx_buf) = transfer.stop();
            capture.return_resources(camera, dma_rx_buf);
            return Err("Invalid JPEG: missing SOI marker (camera may not be in JPEG mode)");
        }

        // 完整帧已捕获，停止 transfer 并返回资源（按照 lcd_cam_ov2640 模式）
        debug!("[OV2640] Calling transfer.stop()...");
        let (camera, dma_rx_buf) = transfer.stop();
        debug!("[OV2640] transfer.stop() completed");
        capture.return_resources(camera, dma_rx_buf);

        // 【关键修复】返回刚写入的缓冲区（经典双缓冲）
        let frame_data: &'static [u8] =
            unsafe { core::slice::from_raw_parts(write_buf_ptr, frame_len) };

        // 交换缓冲区（下次调用时写入另一个缓冲区）
        self.use_buf_a = !self.use_buf_a;

        let timestamp = Instant::now().as_millis();

        debug!("[OV2640] Returning frame to caller");

        Ok((timestamp, frame_data))
    }

    /// 更新配置
    pub fn update_config(&mut self, config: Ov2640Config) -> Result<(), &'static str> {
        if config.resolution != self.config.resolution {
            self.apply_resolution(config.resolution)?;
        }
        if config.jpeg_quality != self.config.jpeg_quality {
            self.apply_jpeg_quality(config.jpeg_quality)?;
        }
        self.config = config;
        Ok(())
    }

    /// 检查是否就绪
    #[inline]
    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// 标记硬件就绪（用于 main.rs 已完成初始化的场景）
    pub fn mark_ready(&mut self) {
        self.ready = true;
        // 需要跳过初始不稳定帧（相机刚开始输出的帧可能不完整）
        self.skip_initial_frames = true;
        info!("[OV2640] Hardware marked as ready (initialized in main.rs)");
    }

    /// 重置硬件状态（用于错误恢复）
    ///
    /// 关键流程：
    /// 1. 软件复位（停止当前输出）
    /// 2. 等待复位完成
    /// 3. 【关键】重放完整的寄存器初始化序列（SECOND_BLOCK）
    /// 4. 重新应用分辨率配置（包含 JPEG 模式启用）
    /// 5. 重新应用 JPEG 质量配置
    /// 6. 额外触发 JPEG 输出（写 COM7 寄存器）
    pub async fn reset_hardware(&mut self) -> Result<(), &'static str> {
        info!("[OV2640] Resetting hardware");

        // 软件复位（这会停止相机输出）
        self.sccb
            .write(OV2640_ADDR, 0xFF, 0x01)
            .map_err(|_| "Bank switch failed")?;
        self.sccb
            .write(OV2640_ADDR, 0x12, 0x80) // 软件复位
            .map_err(|_| "Reset failed")?;

        // 等待复位完成
        Timer::after(Duration::from_millis(50)).await;

        // 【关键修复】软件复位后所有寄存器恢复默认值，必须重放完整初始化序列
        // 这与 init_ov2640 中的 SECOND_BLOCK 相同
        info!("[OV2640] Replaying full register initialization sequence...");
        for (reg, val) in SECOND_BLOCK {
            self.sccb
                .write(OV2640_ADDR, *reg, *val)
                .map_err(|_| "Register write failed during reset")?;

            // 特定寄存器需要额外延迟
            if *reg == 0xDD && *val == 0x7F {
                Timer::after(Duration::from_millis(10)).await;
            }
        }
        info!("[OV2640] Register initialization complete");

        // 重新应用分辨率配置（包含 JPEG 模式启用）
        self.apply_resolution(self.config.resolution)?;

        // 重新应用 JPEG 质量配置
        self.apply_jpeg_quality(self.config.jpeg_quality)?;

        // 额外触发：确保 JPEG 输出开始
        // 根据 OV2640 数据手册，写 COM7 寄存器会触发新帧输出
        self.sccb
            .set_bank(OV2640_ADDR, 0x00)
            .map_err(|_| "Bank switch failed")?;
        self.sccb
            .write(OV2640_ADDR, 0x12, 0x40) // COM7: JPEG mode（触发输出）
            .map_err(|_| "COM7 trigger failed")?;

        // 等待相机开始输出新帧（增加等待时间确保稳定）
        Timer::after(Duration::from_millis(200)).await;

        self.ready = true;
        // 关键：重置后需要跳过初始不稳定帧
        self.skip_initial_frames = true;
        info!("[OV2640] Hardware reset complete");
        Ok(())
    }

    /// 获取当前配置
    #[inline]
    pub fn get_config(&self) -> Ov2640Config {
        self.config
    }
}

pub fn init_ov2640(sccb: &mut Sccb, delay: &esp_hal::delay::Delay) -> Result<(), &'static str> {
    // 🔑 修复：完全按照官方示例 lcd_cam_ov2640.rs 的顺序
    // 官方示例就是先切换到 Bank 1，然后读 0x0A
    info!("[OV2640] Reading PID (following official example)...");
    sccb.set_bank_with_delay(OV2640_ADDR, 0x01, delay)
        .map_err(|_| "Bank switch failed")?;
    let pid = sccb.read(OV2640_ADDR, 0x0A).map_err(|_| "read pid err")?;
    info!("[OV2640] PID (Bank 1, 0x0A) = 0x{:02X}", pid);

    if pid != OV2640_PID {
        error!(
            "OV2640 PID mismatch! Got {:#02X}, expected {:#02X}",
            pid, OV2640_PID
        );
        error!("[OV2640] Check SCCB wiring and pull-up resistors!");
        return Err("PID mismatch");
    }

    // FIRST_BLOCK - 软件复位
    for (reg, value) in FIRST_BLOCK {
        sccb.write(OV2640_ADDR, *reg, *value).unwrap();
    }
    info!("OV2640 software reset");

    delay.delay_millis(10);

    // SECOND_BLOCK（完整）
    for (reg, val) in SECOND_BLOCK {
        sccb.write(OV2640_ADDR, *reg, *val).unwrap();

        if *reg == 0xDD && *val == 0x7F {
            delay.delay_millis(10);
        }
    }

    info!("OV2640 register init complete");

    Ok(())
}

const FIRST_BLOCK: &[(u8, u8)] = &[(0xFF, 0x01), (0x12, 0x80)];

const SECOND_BLOCK: &[(u8, u8)] = &[
    (0xFF, 0x00),
    (0x2C, 0xFF),
    (0x2E, 0xDF),
    (0xFF, 0x01),
    (0x3C, 0x32),
    (0x11, 0x01),
    (0x09, 0x02),
    (0x04, 0x28),
    (0x13, 0xE5),
    (0x14, 0x48),
    (0x2C, 0x0C),
    (0x33, 0x78),
    (0x3A, 0x33),
    (0x3B, 0xFB),
    (0x3E, 0x00),
    (0x43, 0x11),
    (0x16, 0x10),
    (0x39, 0x92),
    (0x35, 0xDA),
    (0x22, 0x1A),
    (0x37, 0xC3),
    (0x23, 0x00),
    (0x34, 0xC0),
    (0x06, 0x88),
    (0x07, 0xC0),
    (0x0D, 0x87),
    (0x0E, 0x41),
    (0x4C, 0x00),
    (0x4A, 0x81),
    (0x21, 0x99),
    (0x24, 0x40),
    (0x25, 0x38),
    (0x26, 0x82),
    (0x5C, 0x00),
    (0x63, 0x00),
    (0x61, 0x70),
    (0x62, 0x80),
    (0x7C, 0x05),
    (0x20, 0x80),
    (0x28, 0x30),
    (0x6C, 0x00),
    (0x6D, 0x80),
    (0x6E, 0x00),
    (0x70, 0x02),
    (0x71, 0x94),
    (0x73, 0xC1),
    (0x3D, 0x34),
    (0x5A, 0x57),
    (0x4F, 0xBB),
    (0x50, 0x9C),
    (0x12, 0x20),
    (0x17, 0x11),
    (0x18, 0x43),
    (0x19, 0x00),
    (0x1A, 0x25),
    (0x32, 0x89),
    (0x37, 0xC0),
    (0x4F, 0xCA),
    (0x50, 0xA8),
    (0x6D, 0x00),
    (0x3D, 0x38),
    (0xFF, 0x00),
    (0xE5, 0x7F),
    (0xF9, 0xC0),
    (0x41, 0x24),
    (0xE0, 0x14),
    (0x76, 0xFF),
    (0x33, 0xA0),
    (0x42, 0x20),
    (0x43, 0x18),
    (0x4C, 0x00),
    (0x87, 0x50),
    (0x88, 0x3F),
    (0xD7, 0x03),
    (0xD9, 0x10),
    (0xD3, 0x82),
    (0xC8, 0x08),
    (0xC9, 0x80),
    (0x7C, 0x00),
    (0x7D, 0x00),
    (0x7C, 0x03),
    (0x7D, 0x48),
    (0x7D, 0x48),
    (0x7C, 0x08),
    (0x7D, 0x20),
    (0x7D, 0x10),
    (0x7D, 0x0E),
    (0x90, 0x00),
    (0x91, 0x0E),
    (0x91, 0x1A),
    (0x91, 0x31),
    (0x91, 0x5A),
    (0x91, 0x69),
    (0x91, 0x75),
    (0x91, 0x7E),
    (0x91, 0x88),
    (0x91, 0x8F),
    (0x91, 0x96),
    (0x91, 0xA3),
    (0x91, 0xAF),
    (0x91, 0xC4),
    (0x91, 0xD7),
    (0x91, 0xE8),
    (0x91, 0x20),
    (0x92, 0x00),
    (0x93, 0x06),
    (0x93, 0xE3),
    (0x93, 0x05),
    (0x93, 0x05),
    (0x93, 0x00),
    (0x93, 0x04),
    (0x93, 0x00),
    (0x93, 0x00),
    (0x93, 0x00),
    (0x93, 0x00),
    (0x93, 0x00),
    (0x93, 0x00),
    (0x93, 0x00),
    (0x96, 0x00),
    (0x97, 0x08),
    (0x97, 0x19),
    (0x97, 0x02),
    (0x97, 0x0C),
    (0x97, 0x24),
    (0x97, 0x30),
    (0x97, 0x28),
    (0x97, 0x26),
    (0x97, 0x02),
    (0x97, 0x98),
    (0x97, 0x80),
    (0x97, 0x00),
    (0x97, 0x00),
    (0xA4, 0x00),
    (0xA8, 0x00),
    (0xC5, 0x11),
    (0xC6, 0x51),
    (0xBF, 0x80),
    (0xC7, 0x10),
    (0xB6, 0x66),
    (0xB8, 0xA5),
    (0xB7, 0x64),
    (0xB9, 0x7C),
    (0xB3, 0xAF),
    (0xB4, 0x97),
    (0xB5, 0xFF),
    (0xB0, 0xC5),
    (0xB1, 0x94),
    (0xB2, 0x0F),
    (0xC4, 0x5C),
    (0xC3, 0xFD),
    (0x7F, 0x00),
    (0xE5, 0x1F),
    (0xE1, 0x67),
    (0xDD, 0x7F),
    (0xDA, 0x00),
    (0xE0, 0x00),
    (0x05, 0x00),
    (0x05, 0x01),
    (0xFF, 0x01),
    (0x12, 0x40),
    (0x03, 0x0A),
    (0x32, 0x09),
    (0x17, 0x11),
    (0x18, 0x43),
    (0x19, 0x00),
    (0x1A, 0x4B),
    (0x37, 0xC0),
    (0x4F, 0xCA),
    (0x50, 0xA8),
    (0x5A, 0x23),
    (0x6D, 0x00),
    (0x3D, 0x38),
    (0x39, 0x92),
    (0x35, 0xDA),
    (0x22, 0x1A),
    (0x37, 0xC3),
    (0x23, 0x00),
    (0x34, 0xC0),
    (0x06, 0x88),
    (0x07, 0xC0),
    (0x0D, 0x87),
    (0x0E, 0x41),
    (0x42, 0x03),
    (0x4C, 0x00),
    (0xFF, 0x00),
    (0xE0, 0x04),
    (0xC0, 0x64),
    (0xC1, 0x4B),
    (0x8C, 0x00),
    (0x51, 0xC8),
    (0x52, 0x96),
    (0x53, 0x00),
    (0x54, 0x00),
    (0x55, 0x00),
    (0x57, 0x00),
    (0x86, 0x3D),
    (0x50, 0x80),
    (0x51, 0xC8),
    (0x52, 0x96),
    (0x53, 0x00),
    (0x54, 0x00),
    (0x55, 0x00),
    (0x57, 0x00),
    (0x5A, 0xA0),
    (0x5B, 0x78),
    (0x5C, 0x00),
    (0xFF, 0x01),
    (0x11, 0x00),
    (0xFF, 0x00),
    (0xD3, 0x10),
    (0x05, 0x00),
    (0xE0, 0x14),
    (0xDA, 0x12),
    (0xD7, 0x03),
    (0xE1, 0x77),
    (0xE5, 0x1F),
    (0xD9, 0x10),
    (0xDF, 0x80),
    (0x33, 0x80),
    (0x3C, 0x10),
    (0xEB, 0x30),
    (0xDD, 0x7F),
    (0xE0, 0x00),
    (0xE0, 0x14),
    (0xDA, 0x12),
    (0xD7, 0x03),
    (0xE1, 0x77),
    (0xE5, 0x1F),
    (0xD9, 0x10),
    (0xDF, 0x80),
    (0x33, 0x80),
    (0x3C, 0x10),
    (0xEB, 0x30),
    (0xDD, 0x7F),
    (0xE0, 0x00),
    (0xFF, 0x01),
    (0x14, 0x08),
    (0xFF, 0x00),
    (0x87, 0x50),
    (0x87, 0x10),
    (0xC3, 0xFD),
    (0x44, 0x0C),
];
