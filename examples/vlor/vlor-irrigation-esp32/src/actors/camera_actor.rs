//! Camera Actor - OV2640 摄像头控制模块
//!
//! 职责：
//! 1. 响应 DeviceMode 策略（启动/暂停/关闭摄像头）
//! 2. 处理 CameraControl 请求（动态调整配置）
//! 3. 定时捕获帧，通过 Topic::CameraData 发布到 WebSocket
//! 4. 错误处理与自动恢复
//! 5. 动态帧率控制（根据 WebSocket 状态自适应降帧率）
//!
//! 订阅的 Topic:
//! - Topic::DeviceMode: 响应启停策略
//! - Topic::CameraControl: 接收配置请求
//!
//! 发布的 Topic:
//! - Topic::CameraData: 发布捕获的帧数据

extern crate alloc;

use crate::actor_core::actor_system::Actor;
use crate::actor_core::events::{
    CameraState, EventBus, EventPayload, EventReceiver, MAX_RAW_PAYLOAD_SIZE, Priority, SystemEvent,
};
use crate::actor_core::topics::{Subscriber, Topic};
use crate::camera::ov2640::{CameraCapture, Ov2640, Ov2640Config};
use crate::camera::sccb::Sccb;
use crate::websocket_client::{WebSocketState, get_ws_state};
use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::dma::DmaRxStreamBuf;
use esp_hal::lcd_cam::cam::Camera;
use heapless::Vec as HVec;
use log::{debug, error, info, warn};

// ========== Actor 定义 ==========

/// Camera Actor 结构体
pub struct CameraActor {
    ov2640: Ov2640<'static>,
    camera_capture: CameraCapture<'static>,
    receiver: EventReceiver,
    sensor_id: u8,
}

impl CameraActor {
    /// 创建新实例
    ///
    /// 【关键修复】完全按照官方示例的方式：
    /// - init_ov2640() 的 SECOND_BLOCK 完成后，相机立即开始输出帧
    /// - 官方示例在 SECOND_BLOCK 后零延迟启动 DMA
    /// - 任何 SCCB 读写都可能干扰相机输出时序
    ///
    /// 因此这里不做任何 SCCB 操作，直接启动 DMA！
    pub async fn new(
        sccb: Sccb<'static>,
        camera: Camera<'static>,
        receiver: EventReceiver,
        dma_rx_buf: DmaRxStreamBuf,
        sensor_id: u8,
    ) -> Self {
        // 【关键修复】完全不做任何 SCCB 操作！
        // 官方示例：SECOND_BLOCK 完成后立即 camera.receive()
        // 任何 SCCB 读写（包括 set_bank/read/write）都可能：
        // 1. 改变相机寄存器状态
        // 2. 干扰 I2C 总线，影响相机输出时序
        // 3. 导致相机重新开始帧输出序列

        info!(
            "[CameraActor] Starting DMA transfer immediately (following official example pattern)..."
        );

        // 注意：这里不等待、不读取寄存器、不做任何 SCCB 操作
        // 直接创建 Ov2640 实例并启动 DMA，就像官方示例一样
        let (ov2640, camera_capture) =
            match Ov2640::create_with_peripherals(sccb, camera, dma_rx_buf) {
                Ok(result) => result,
                Err(_) => panic!("Failed to create OV2640 with camera"),
            };

        let mut ov2640_ref = ov2640;
        // 标记硬件就绪，但设置 skip_initial_frames = true
        // 因为 DMA 启动时可能捕获到不完整的帧
        ov2640_ref.mark_ready();

        info!(
            "[CameraActor] DMA transfer started (following official example: zero delay after init)"
        );
        Self {
            ov2640: ov2640_ref,
            camera_capture,
            receiver,
            sensor_id,
        }
    }
}

impl Actor for CameraActor {
    const NAME: &'static str = "CameraActor";

    fn run(self, event_bus: &'static EventBus, spawner: Spawner) -> Result<(), &'static str> {
        info!("[CameraActor] Starting (id={})", self.sensor_id);

        spawner.spawn(camera_actor_task(
            self.ov2640,
            self.camera_capture,
            self.receiver,
            self.sensor_id,
            event_bus,
            spawner,
        ).unwrap());

        Ok(())
    }
}

// ========== 主任务入口 ==========

#[embassy_executor::task]
async fn camera_actor_task(
    mut ov2640: Ov2640<'static>,
    mut camera_capture: CameraCapture<'static>,
    receiver: EventReceiver,
    sensor_id: u8,
    event_bus: &'static EventBus,
    spawner: Spawner,
) {
    info!(
        "[CameraActor<OV2640>] Running capture loop (id={})",
        sensor_id
    );

    // 【关键修复】官方示例：camera.receive() 后立即进入 skip/capture 循环
    // 不做任何额外等待或延迟！DMA 已经在运行，必须立即消费数据

    // 状态跟踪
    // 【关键修复】初始化为 true！DMA 已经在运行，必须立即消费数据
    let mut capture_enabled = true;
    // 【关键修复】等待 WebSocket 就绪后再开始捕获，避免帧丢失
    let mut ws_ready = false;
    let mut current_config = Ov2640Config::default();
    let mut last_capture_at: Option<Instant> = None;
    let mut consecutive_errors: u32 = 0;
    let mut frame_counter: u32 = 0;

    // 【新增】动态帧率控制状态
    // 当 WebSocket 发送较慢时，自动跳帧以降低帧率
    let mut ws_consecutive_drops: u32 = 0; // WebSocket 连续丢帧计数
    let mut frame_skip_counter: u32 = 0; // 跳帧计数器
    #[allow(unused_assignments)]
    let mut dynamic_frame_skip: u32 = 0; // 当前需要跳过的帧数（0=每帧都发，1=每2帧发1帧，3=每4帧发1帧）

    // 【新增】MQTT 连接状态跟踪
    // MQTT 断开时降低帧率，释放资源给 MQTT 重连
    let mut mqtt_connected = true; // 默认认为 MQTT 已连接

    info!("[CameraActor] Capture enabled by default - DMA is already running");

    const MAX_ERRORS: u32 = 3;
    const ERROR_RECOVERY_DELAY: Duration = Duration::from_secs(2);
    const MAX_FPS: u64 = 2; // 方案2：硬上限 2 FPS，给 MQTT 留出带宽窗口

    loop {
        match select(receiver.recv(), Timer::after(Duration::from_millis(50))).await {
            // ===================================
            // 分支1：EventBus 消息
            // ===================================
            Either::First(event) => {
                debug!(
                    "[CameraActor] Event: topic={:?}, source={:?}",
                    event.topic, event.source
                );

                match event.topic {
                    // ===== Mode policy =====
                    Topic::DeviceMode => {
                        if let EventPayload::ModeChanged { policy, to, .. } = event.payload {
                            info!(
                                "[CameraActor] ModeChanged: {:?}, policy.camera={:?}",
                                to, policy.camera
                            );

                            match policy.camera {
                                CameraState::Active => {
                                    if !capture_enabled && ov2640.is_ready() {
                                        info!("[CameraActor] Policy: enabling capture");

                                        capture_enabled = true;
                                        // 【关键修复】当相机启用时，也标记 WebSocket 可能就绪
                                        // 真正的就绪状态由 WebSocketActor 的状态决定
                                        ws_ready = true;

                                        consecutive_errors = 0;
                                        ws_consecutive_drops = 0; // 重置丢帧计数

                                        info!(
                                            "[CameraActor] Capture ENABLED - starting frame capture"
                                        );
                                    } else if capture_enabled {
                                        debug!(
                                            "[CameraActor] Already enabled, ignoring Active event"
                                        );
                                    } else if !ov2640.is_ready() {
                                        warn!(
                                            "[CameraActor] Cannot enable capture - hardware not ready"
                                        );
                                    }
                                }

                                CameraState::Suspended | CameraState::Off => {
                                    if capture_enabled {
                                        info!("[CameraActor] Policy: disabling capture");

                                        capture_enabled = false;
                                        // 【关键修复】当相机禁用时，也重置 WebSocket 就绪状态
                                        #[allow(unused_assignments)]
                                        {
                                            ws_ready = false;
                                        }
                                    } else {
                                        debug!(
                                            "[CameraActor] Already disabled, ignoring Suspended/Off event"
                                        );
                                    }
                                }
                            }
                        } else {
                            warn!(
                                "[CameraActor] DeviceMode event with unexpected payload: {:?}",
                                event.payload
                            );
                        }
                    }

                    // ===== WebSocket 背压信号 =====
                    Topic::WsBackpressure => {
                        if let EventPayload::WsBackpressure {
                            consecutive_full,
                            suggested_skip,
                        } = event.payload
                        {
                            info!(
                                "[CameraActor] WsBackpressure: consecutive_full={}, suggested_skip={}",
                                consecutive_full, suggested_skip
                            );

                            // 根据 WebSocketActor 的建议调整跳帧策略
                            // 这里直接更新 ws_consecutive_drops 以触发已有的动态跳帧逻辑
                            ws_consecutive_drops = ws_consecutive_drops.max(consecutive_full);

                            // 动态跳帧逻辑会根据 ws_consecutive_drops 自动调整
                            info!(
                                "[CameraActor] Adjusted ws_consecutive_drops to {} for backpressure response",
                                ws_consecutive_drops
                            );
                        }
                    }

                    // ===== MQTT 状态 =====
                    Topic::MqttStatus => {
                        if let EventPayload::MqttStatus { connected, .. } = event.payload {
                            if connected != mqtt_connected {
                                if connected {
                                    info!("[CameraActor] MQTT connected, restoring frame rate");
                                    // MQTT 重连成功，重置 MQTT 相关的降帧
                                } else {
                                    warn!("[CameraActor] MQTT disconnected, reducing frame rate");
                                }
                                mqtt_connected = connected;
                            }
                        }
                    }

                    // ===== Camera config =====
                    Topic::CameraControl => {
                        if let EventPayload::CameraConfig {
                            resolution,
                            format,
                            quality,
                        } = event.payload
                        {
                            info!(
                                "[CameraActor] Config request: {:?}/{:?}/Q{}",
                                resolution, format, quality
                            );

                            let new_config = Ov2640Config {
                                resolution,

                                format,

                                jpeg_quality: quality,

                                fps_target: current_config.fps_target,
                            };

                            match ov2640.update_config(new_config) {
                                Ok(_) => {
                                    current_config = new_config;

                                    debug!("[CameraActor] Config applied");
                                }

                                Err(e) => {
                                    error!("[CameraActor] Config failed: {}", e);
                                }
                            }

                            if let Some(cb_id) = event.callback_id {
                                let response = SystemEvent {
                                    topic: Topic::CameraData,

                                    source: Subscriber::CameraActor,

                                    priority: Priority::Normal,

                                    payload: EventPayload::Raw({
                                        let mut v: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = HVec::new();

                                        let _ = v.extend_from_slice(b"CONFIG_OK");

                                        v
                                    }),

                                    callback_id: Some(cb_id),
                                };

                                let _ = event_bus.send_to(event.source, response).await;
                            }
                        }
                    }

                    _ => {
                        debug!("[CameraActor] Ignored topic: {:?}", event.topic);
                    }
                }
            }

            // ===================================
            // 分支2：捕获逻辑
            // ===================================
            Either::Second(_) => {
                // 检查是否允许捕获以及硬件是否就绪
                if !capture_enabled {
                    // 摄像头被策略禁用，等待更短时间以便快速响应启用事件
                    Timer::after(Duration::from_millis(500)).await;
                    debug!("[CameraActor] Capture disabled by policy, waiting...");
                    continue;
                }

                if !ov2640.is_ready() {
                    // 硬件未就绪，等待较长时间
                    Timer::after(Duration::from_secs(10)).await;
                    warn!("[CameraActor] Camera hardware not ready, pausing for 10s");
                    continue;
                }

                // 【关键修复】检查网络是否就绪，如果未就绪则跳过发布但仍消费 DMA 数据
                // 这避免了帧数据在 EventBus 通道中堆积
                let network_ready =
                    crate::wifi_actor::STACK_INITED.load(core::sync::atomic::Ordering::SeqCst);

                if !network_ready {
                    // 网络未就绪，消费 DMA 数据但不发布到 EventBus
                    // 这防止 DMA 缓冲区满导致后续帧丢失
                    debug!("[CameraActor] Network not ready, consuming frame without publishing");
                    match ov2640
                        .capture_frame_only(&mut camera_capture, frame_counter.wrapping_add(1))
                        .await
                    {
                        Ok(_) => {
                            // 帧已消费但不发布
                            frame_counter = frame_counter.wrapping_add(1);
                        }
                        Err(e) => {
                            debug!(
                                "[CameraActor] Frame capture failed (network not ready): {:?}",
                                e
                            );
                        }
                    }
                    continue;
                }

                // 【新增】检查 WebSocket 连接状态，实现动态帧率控制
                let ws_state = get_ws_state();
                let ws_connected = ws_state == WebSocketState::Connected;

                // 根据 WebSocket 状态调整帧率
                if !ws_connected {
                    // WebSocket 未连接，消费 DMA 数据但不发布
                    debug!(
                        "[CameraActor] WebSocket not connected (state={:?}), consuming frame without publishing",
                        ws_state
                    );
                    match ov2640
                        .capture_frame_only(&mut camera_capture, frame_counter.wrapping_add(1))
                        .await
                    {
                        Ok(_) => {
                            frame_counter = frame_counter.wrapping_add(1);
                            ws_consecutive_drops = 0; // 重置丢帧计数
                        }
                        Err(e) => {
                            debug!(
                                "[CameraActor] Frame capture failed (WS disconnected): {:?}",
                                e
                            );
                        }
                    }
                    continue;
                }

                // 【新增】动态跳帧逻辑：如果 WebSocket 发送较慢，自动降低帧率
                // 当 ws_consecutive_drops 高时，跳过更多帧
                // 阈值根据发送缓冲池容量（4 槽）调低，更快响应背压

                // 计算 WebSocket 导致的跳帧
                let ws_frame_skip = if ws_consecutive_drops > 10 {
                    5 // 严重：每 6 帧发 1 帧（严重降帧率）
                } else if ws_consecutive_drops > 5 {
                    3 // 中度：每 4 帧发 1 帧（中度降帧率）
                } else if ws_consecutive_drops > 2 {
                    1 // 轻度：每 2 帧发 1 帧（轻度降帧率）
                } else {
                    0 // 不跳帧
                };

                // MQTT 断开时的降速由 FPS 控制处理（降低实际捕获率，而非假跳帧）
                // 此处仅保留 WS 背压跳帧
                let effective_skip = ws_frame_skip;
                dynamic_frame_skip = effective_skip;

                if effective_skip > 0 {
                    // 需要跳帧
                    frame_skip_counter = frame_skip_counter.wrapping_add(1);

                    if frame_skip_counter <= effective_skip {
                        // 跳过当前帧（消费 DMA 数据但不发布）
                        debug!(
                            "[CameraActor] Dynamic frame skip: skip_counter={}, effective_skip={}, ws_skip={}",
                            frame_skip_counter, effective_skip, ws_frame_skip
                        );
                        match ov2640
                            .capture_frame_only(&mut camera_capture, frame_counter.wrapping_add(1))
                            .await
                        {
                            Ok(_) => {
                                frame_counter = frame_counter.wrapping_add(1);
                            }
                            Err(e) => {
                                debug!(
                                    "[CameraActor] Frame capture failed (dynamic skip): {:?}",
                                    e
                                );
                            }
                        }
                        continue;
                    } else {
                        // 重置跳帧计数器，允许发送下一帧
                        frame_skip_counter = 0;
                    }
                }

                // ---------- FPS 控制（MQTT 断开时自动降速 + 方案2：MAX_FPS 硬上限）----------
                if let Some(last) = last_capture_at {
                    let elapsed = Instant::now() - last;

                    let base_fps = current_config.fps_target.max(1) as u64;
                    // 方案2：无论配置如何，帧率不超过 MAX_FPS
                    let capped_fps = base_fps.min(MAX_FPS);
                    let target_interval = if mqtt_connected {
                        Duration::from_millis(1000 / capped_fps)
                    } else {
                        Duration::from_millis(2000) // 约 0.5 FPS
                    };

                    if elapsed < target_interval {
                        Timer::after(target_interval - elapsed).await;
                    }
                }

                // ---------- 捕获帧 ----------
                match ov2640
                    .capture_frame_only(&mut camera_capture, frame_counter.wrapping_add(1))
                    .await
                {
                    Ok((timestamp, frame_data)) => {
                        // ===== 【方案3+方案1】小帧检测与恢复 =====
                        //
                        // 偶发极小帧（如 3 字节）表明 camera 或 LCD_CAM 可能处于异常状态。
                        // 单纯等待 VSYNC 无法恢复，因为 OV2640 本身已进入错误输出模式。
                        // 处理策略：
                        //   1. 递增 consecutive_errors，与现有错误恢复机制统一
                        //   2. 每帧间等待 100ms 让 VSYNC 有机会完成周期
                        //   3. 达到 MAX_ERRORS(3) 后触发 handle_capture_error 执行
                        //      硬件复位（重放 SECOND_BLOCK 寄存器序列）
                        const MIN_VALID_FRAME_SIZE: usize = 100;
                        if frame_data.len() < MIN_VALID_FRAME_SIZE {
                            consecutive_errors = consecutive_errors.saturating_add(1);
                            warn!(
                                "[CameraActor] Frame #{} too small ({} bytes, consecutive_errors={}/{}), camera state error - waiting 100ms then retrying",
                                frame_counter.wrapping_add(1),
                                frame_data.len(),
                                consecutive_errors,
                                MAX_ERRORS,
                            );
                            // 等待 VSYNC 完成当前周期
                            Timer::after(Duration::from_millis(100)).await;
                            // 达到阈值时触发硬件复位（OV2640 寄存器重新初始化）
                            handle_capture_error(
                                &mut ov2640,
                                &mut camera_capture,
                                &mut capture_enabled,
                                &mut consecutive_errors,
                                event_bus,
                            )
                            .await;
                            continue;
                        }

                        // ===== 正常帧处理 =====
                        consecutive_errors = 0;
                        last_capture_at = Some(Instant::now());
                        frame_counter = frame_counter.wrapping_add(1);

                        // 过滤空帧：0 字节帧不应该发送到 WebSocket
                        if frame_data.is_empty() {
                            debug!(
                                "[CameraActor] Skipping empty frame (frame {})",
                                frame_counter
                            );
                            ws_consecutive_drops = ws_consecutive_drops.saturating_add(1);
                            continue;
                        }

                        info!(
                            "[CameraActor] Frame #{} captured: {} bytes at ts={}",
                            frame_counter,
                            frame_data.len(),
                            timestamp
                        );

                        // 【诊断】标记即将发布到 EventBus
                        debug!("[CameraActor] About to publish to EventBus...");

                        // 每帧都发布到 WebSocket（通过 EventBus）
                        publish_frame_to_websocket(
                            event_bus,
                            frame_data,
                            timestamp,
                            &current_config,
                        )
                        .await;

                        // 【诊断】标记发布完成
                        debug!("[CameraActor] EventBus publish completed");

                        // 发布成功，重置连续丢帧计数
                        ws_consecutive_drops = 0;
                    }
                    Err(e) => {
                        error!(
                            "[CameraActor] Capture failed (frame #{}): {:?}",
                            frame_counter.wrapping_add(1),
                            e
                        );
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        handle_capture_error(
                            &mut ov2640,
                            &mut camera_capture,
                            &mut capture_enabled,
                            &mut consecutive_errors,
                            event_bus,
                        )
                        .await;
                    }
                }
            }
        }
    }
}

// ========== 辅助函数 ==========

/// 发布帧数据到 WebSocket（通过 EventBus）
///
/// 零拷贝：data 是 &'static [u8]，指向双缓冲中的一个
/// EventBus clone 时仅复制引用（ptr + len），不复制数据
async fn publish_frame_to_websocket(
    event_bus: &'static EventBus,
    frame_data: &'static [u8],
    timestamp: u64,
    config: &Ov2640Config,
) {
    let ws_event = SystemEvent {
        topic: Topic::CameraData,
        source: Subscriber::CameraActor,
        priority: Priority::High,
        payload: EventPayload::CameraFrame {
            data: frame_data, // 零拷贝：仅复制引用
            timestamp,
            resolution: config.resolution,
            format: config.format,
        },
        callback_id: None,
    };
    event_bus.publish(Topic::CameraData, ws_event).await;
}

/// 处理捕获错误
async fn handle_capture_error(
    ov2640: &mut Ov2640<'static>,
    camera_capture: &mut CameraCapture<'static>,
    capture_enabled: &mut bool,
    consecutive_errors: &mut u32,
    event_bus: &'static EventBus,
) {
    const MAX_ERRORS: u32 = 3;
    const ERROR_RECOVERY_DELAY: Duration = Duration::from_secs(2);

    warn!(
        "[CameraActor] Capture failed (#{}/{}): DMA error",
        consecutive_errors, MAX_ERRORS
    );

    if *consecutive_errors >= MAX_ERRORS {
        error!("[CameraActor] Too many errors, attempting recovery");

        // 发布错误事件
        let error_event = SystemEvent {
            topic: Topic::SystemState,
            source: Subscriber::CameraActor,
            priority: Priority::High,
            payload: EventPayload::Raw({
                let mut v: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = HVec::new();
                let _ = v.extend_from_slice(b"CAMERA_ERROR");
                v
            }),
            callback_id: None,
        };
        event_bus.publish(Topic::SystemState, error_event).await;

        // 等待短暂延迟后尝试恢复
        Timer::after(ERROR_RECOVERY_DELAY).await;

        // 停止旧传输，重置硬件，重新启动新传输
        info!("[CameraActor] Stopping old DMA transfer and resetting camera hardware...");

        // 取出传输并停止（通过 &mut self 方法）
        let stop_result = camera_capture.stop_via_mut();
        if stop_result.is_none() {
            error!("[CameraActor] No active transfer to stop");
            *capture_enabled = false;
            *consecutive_errors = 0;
            suspend_camera(event_bus).await;
            return;
        }

        // 取回 Camera 和 DMA 缓冲区
        let (camera, dma_rx_buf) = stop_result.unwrap();

        match ov2640.reset_hardware().await {
            Ok(_) => {
                info!(
                    "[CameraActor] Hardware reset successful, camera reconfigured with full register sequence"
                );
                // reset_hardware 内部已经完成：
                // 1. 软件复位 [50ms]
                // 2. 重放完整寄存器序列 [SECOND_BLOCK + 延迟]
                // 3. 重新配置分辨率和 JPEG 质量
                // 4. 触发 JPEG 输出
                // 5. 等待相机稳定 [200ms]
                // 总内部延迟约 300-400ms

                info!("[CameraActor] Restarting DMA transfer...");
                match camera_capture.restart(camera, dma_rx_buf) {
                    Ok(_) => {
                        info!(
                            "[CameraActor] DMA transfer restarted, waiting for first stable frame..."
                        );
                        // 关键：等待第一个稳定帧后再允许捕获
                        // DMA 重启后需要等待 VSYNC 信号对齐帧边界
                        // 再加上 reset_hardware 已经等待了 200ms，这里再等待 300ms
                        Timer::after(Duration::from_millis(300)).await;
                        *consecutive_errors = 0;
                        info!("[CameraActor] DMA transfer restarted successfully");
                    }
                    Err(_) => {
                        error!("[CameraActor] Failed to restart DMA transfer, suspending camera");
                        *capture_enabled = false;
                        *consecutive_errors = 0;
                        suspend_camera(event_bus).await;
                    }
                }
            }
            Err(e) => {
                error!("[CameraActor] Hardware reset failed: {}", e);
                *capture_enabled = false;
                *consecutive_errors = 0;
                suspend_camera(event_bus).await;
            }
        }
    }
}

async fn suspend_camera(event_bus: &'static EventBus) {
    let pause_event = SystemEvent {
        topic: Topic::SystemState,
        source: Subscriber::CameraActor,
        priority: Priority::High,
        payload: EventPayload::Raw({
            let mut v: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = HVec::new();
            let _ = v.extend_from_slice(b"CAMERA_SUSPENDED");
            v
        }),
        callback_id: None,
    };
    event_bus.publish(Topic::SystemState, pause_event).await;
}
