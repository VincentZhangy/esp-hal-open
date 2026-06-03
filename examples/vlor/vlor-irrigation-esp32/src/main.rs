#![no_std]
#![no_main]
#![feature(allocator_api)]
extern crate alloc;

use core::sync::atomic::Ordering;

use embassy_executor::Spawner;
use embassy_time::{Duration, Timer};
use esp_alloc as _;
use esp_backtrace as _;
use esp_hal::{
    dma_rx_stream_buffer,
    gpio::AnyPin,
    i2c::master::{Config, I2c},
    interrupt::software::SoftwareInterruptControl,
    rtc_cntl::Rtc,
    time::Rate,
    timer::timg::TimerGroup,
};
use log::{info, warn};

use crate::{
    actor_core::{
        actor_system::{ActorSystem, StateMachineConfig},
        events::init_event_bus,
        state_machine,
        topics::{Subscriber, Topic},
    },
    actors::{
        ble_actor, button_actor, camera_actor, hardware_actor, motor_actor, mqtt_actor,
        sensor_actor, storage_actor, watchdog_actor, websocket_actor, wifi_actor,
    },
};

mod actor_core;
mod config;
mod mqtt_client;
mod storage;
mod websocket_client;

pub mod actors;
mod camera;

esp_bootloader_esp_idf::esp_app_desc!();

/// 系统入口
#[esp_rtos::main]
async fn main(spawner: Spawner) {
    esp_println::logger::init_logger_from_env();

    // ==================== 硬件初始化 ====================
    info!("=== 系统启动 ===");
    info!("Actor 模型架构 v2.0");

    let config = esp_hal::Config::default();
    let peripherals = esp_hal::init(config);

    // 先初始化内部 DRAM heap
    // WiFi + BLE 协议栈 + 任务栈都需要内部 DRAM
    // 96KB 是平衡点：足够运行 WiFi + BLE，又不会导致链接失败
    esp_alloc::heap_allocator!(size: 96 * 1024);
    info!("Internal heap initialized: 96KB");

    // 初始化 PSRAM 并将更多内存添加到 heap
    // PSRAM 模式通过运行时配置指定（ESP32-S3 支持自动检测）
    let psram_config = esp_hal::psram::PsramConfig {
        ..Default::default()
    };
    let psram = esp_hal::psram::Psram::new(peripherals.PSRAM, psram_config);
    let (psram_start, psram_size) = psram.raw_parts();
    
    if psram_size > 0 {
        info!("PSRAM detected: {} bytes at {:p}", psram_size, psram_start);
        unsafe {
            esp_alloc::HEAP.add_region(esp_alloc::HeapRegion::new(
                psram_start,
                psram_size,
                esp_alloc::MemoryCapability::External.into(),
            ));
        }
        info!("Total heap includes PSRAM");
    } else {
        warn!("No PSRAM detected");
    }

    // 系统定时器初始化
    let timg0 = TimerGroup::new(peripherals.TIMG0);
    let sw_int = SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    esp_rtos::start(timg0.timer0, sw_int.software_interrupt0);

    // 启动看门狗监控任务需要的
    let rtc = Rtc::new(peripherals.LPWR);
    let mut rwdt = rtc.rwdt;

    // 配置看门狗，避免启动阶段误触发复位
    rwdt.set_timeout(
        esp_hal::rtc_cntl::RwdtStage::Stage0,
        esp_hal::time::Duration::from_secs(10),
    );
    rwdt.set_timeout(
        esp_hal::rtc_cntl::RwdtStage::Stage1,
        esp_hal::time::Duration::from_secs(10),
    );
    rwdt.set_timeout(
        esp_hal::rtc_cntl::RwdtStage::Stage2,
        esp_hal::time::Duration::from_secs(10),
    );
    rwdt.set_timeout(
        esp_hal::rtc_cntl::RwdtStage::Stage3,
        esp_hal::time::Duration::from_secs(10),
    );

    // ==================== 硬件控制器初始化 ====================
    // let led_pin: AnyPin<'_> = peripherals.GPIO38.into();
    let led_pin: AnyPin<'_> = peripherals.GPIO48.into();
    let switch_pin: AnyPin<'_> = peripherals.GPIO45.into();
    let button_pin: AnyPin<'_> = peripherals.GPIO20.into();

    // 电机控制引脚（使用 L298N 带 PWM 调速）
    // 选择与摄像头不冲突的引脚
    // 左电机：GPIO1 (IN1), GPIO2 (IN2), GPIO3 (ENA)
    let left_motor_in1 = peripherals.GPIO1.into();
    let left_motor_in2 = peripherals.GPIO2.into();
    let left_motor_ena = peripherals.GPIO0.into();
    // 右电机：GPIO41 (IN3), GPIO42 (IN4), GPIO45 (ENB)
    let right_motor_in3 = peripherals.GPIO4.into();
    let right_motor_in4 = peripherals.GPIO5.into();
    let right_motor_enb = peripherals.GPIO6.into();

    // 注意：当前实现使用纯 GPIO 输出，如需硬件 PWM 调速，需要使用 LEDC 外设
    // 或者使用软件 PWM 实现（待添加）

    // 初始化I2C for SHT40传感器
    // Configure the SDA and SCL pins after creating the I2C instance
    let sda = peripherals.GPIO36;
    let scl = peripherals.GPIO37;
    // const DEVICE_ADDR: u8 = 0x44;
    let i2c = I2c::new(
        peripherals.I2C1,
        Config::default().with_frequency(Rate::from_hz(20_000)),
    )
    .unwrap()
    .with_sda(sda)
    .with_scl(scl)
    .into_async();

    // 启动I2C传感器监控任务 (在MQTT连接后启动传感器任务)
    // Pass the I2C instance and spawner to the monitor task
    // spawner.spawn(i2c_monitor_task(i2c, spawner)).unwrap();

    // Use StaticCell to create a static instance of flash storage
    // This ensures the flash storage lives for the entire program duration
    let mut flash_storage = esp_storage::FlashStorage::new(peripherals.FLASH);

    // Load user token from flash at startup (for MQTT registration)
    if let Ok(Some((_, _, token))) = crate::storage::flash_kv::load_wifi(&mut flash_storage).await {
        info!("[Main] Loaded token from flash: {} bytes", token.len());
        *crate::config::USER_TOKEN.lock().await = Some(token);
    } else {
        info!("[Main] No token found in flash (will be set by BLE provisioning)");
    }

    // ==================== 启动 Actor ====================
    info!("启动 Actor 系统...");
    let event_bus = init_event_bus();

    // 订阅
    let storage_receiver = event_bus
        .subscribe(
            Subscriber::StorageActor,
            &[Topic::StorageRequest], // 只收存储请求
        )
        .await
        .expect("Failed to subscribe StorageActor");
    let ble_receiver = event_bus
        .subscribe(
            Subscriber::BleActor,
            &[Topic::BleControl, Topic::DeviceMode, Topic::StorageResponse],
        )
        .await
        .expect("无法订阅BLE Actor");
    let wifi_receiver = event_bus
        .subscribe(
            Subscriber::WifiActor,
            &[
                Topic::DeviceMode,
                Topic::WifiControl,
                Topic::StorageRequest,
                Topic::StorageResponse,
            ], // 只收这两类
        )
        .await
        .expect("Failed to subscribe WifiActor");
    // let state_machine_subscriber =
    // event_bus.subscribe(Subscriber::StateMachineActor).expect("无法订阅状态机 Actor");
    let state_machine_subscriber = event_bus
        .subscribe(
            Subscriber::StateMachineActor,
            &[
                Topic::StorageResponse,
                Topic::ButtonEvent,
                Topic::SystemState,
                Topic::MqttCommand,
                Topic::MqttStatus,
                Topic::BleStatus,
            ],
        )
        .await
        .expect("无法订阅状态机 Actor");

    let actor_system = ActorSystem::new(spawner.clone(), event_bus);

    // 🔑 关键：等待电源稳定后再启动 WiFi 等高功耗模块
    info!("等待系统稳定...");
    Timer::after(Duration::from_millis(500)).await;

    // 1. 启动按钮 Actor（最早启动，响应用户输入）
    let button_actor = button_actor::ButtonActor::new(button_pin, 0);
    actor_system
        .spawn(button_actor)
        .await
        .expect("无法启动按钮 Actor");

    // 2. 启动storage Actor
    let storage_actor = storage_actor::StorageActor::new(flash_storage, storage_receiver);
    actor_system
        .spawn(storage_actor)
        .await
        .expect("无法启动存储 Actor");

    // 获取 BT 外设
    info!("[Main] About to initialize BLE...");
    info!(
        "[Main] Free heap before BLE init: {}",
        esp_alloc::HEAP.free()
    );
    let bt_peripheral = peripherals.BT;

    // 启动 BLE Actor
    let ble_actor = ble_actor::BleActor::new(bt_peripheral, ble_receiver);
    info!("[Main] BLE Actor created");
    actor_system
        .spawn(ble_actor)
        .await
        .expect("无法启动 BLE Actor");
    info!("[Main] BLE Actor spawned successfully");
    info!(
        "[Main] Free heap after BLE init: {}",
        esp_alloc::HEAP.free()
    );

    // 获取 WiFi 外设
    let wifi_peripheral = peripherals.WIFI;

    // 启动 WiFi Actor
    let wifi_actor = wifi_actor::WifiActor::new(wifi_peripheral, wifi_receiver);
    actor_system
        .spawn(wifi_actor)
        .await
        .expect("无法启动 WiFi Actor");

    // ========== 启动 HardwareActor ==========
    let hardware_receiver = event_bus
        .subscribe(
            Subscriber::HardwareActor,
            &[Topic::HardwareControl, Topic::DeviceMode], // 只收这两类
        )
        .await
        .expect("Failed to subscribe HardwareActor");
    let hardware_actor = hardware_actor::HardwareActor::new(led_pin, switch_pin, hardware_receiver);
    ActorSystem::new(spawner, event_bus)
        .spawn(hardware_actor)
        .await
        .expect("Failed to spawn HardwareActor");

    // ========== 启动 WatchdogActor ==========
    let watchdog_receiver = event_bus
        .subscribe(
            Subscriber::WatchdogActor,
            &[
                Topic::SystemState,
                Topic::DeviceMode,
                Topic::MqttStatus,
                Topic::WifiStatus,
            ],
        )
        .await
        .expect("Failed to subscribe WatchdogActor");

    let watchdog_actor = watchdog_actor::WatchdogActor::new(rwdt, watchdog_receiver);
    ActorSystem::new(spawner, event_bus)
        .spawn(watchdog_actor)
        .await
        .expect("Failed to spawn WatchdogActor");

    // ========== 启动 WebSocketActor ==========
    let websocket_receiver = event_bus
        .subscribe(
            Subscriber::WebSocketActor,
            &[Topic::CameraData, Topic::DeviceMode],
        )
        .await
        .expect("Failed to subscribe WebSocketActor");

    // WebSocketActor 需要等待网络栈就绪
    // 它将在网络栈可用后自动开始工作

    let sensor_receiver = event_bus
        .subscribe(
            Subscriber::SensorActor,
            &[Topic::SensorData], // 只收传感器数据
        )
        .await
        .expect("Failed to subscribe SensorActor");

    // TODO: sensor_id 目前写死的0
    let sensor_actor = sensor_actor::SensorActor::new(i2c, sensor_receiver, 0);
    actor_system
        .spawn(sensor_actor)
        .await
        .expect("无法启动传感器 Actor");

    // ========== 启动 MotorActor ==========
    let motor_receiver = event_bus
        .subscribe(
            Subscriber::MotorActor,
            &[Topic::MotorControl, Topic::DeviceMode], // 只收这两类
        )
        .await
        .expect("Failed to subscribe MotorActor");

    let motor_actor = motor_actor::MotorActor::new(
        left_motor_in1,
        left_motor_in2,
        left_motor_ena,
        right_motor_in3,
        right_motor_in4,
        right_motor_enb,
        motor_receiver,
    );
    actor_system
        .spawn(motor_actor)
        .await
        .expect("无法启动电机 Actor");

    info!("[Main] Initializing camera...");

    // ========= 引脚定义（参考 qa-test/lcd_cam_ov2640.rs）=========
    // 创建 DMA 缓冲区
    // 【关键修复】增大描述符数量：32KB 缓冲区，512 字节/chunk = 64 个描述符
    // 更多的描述符可以防止 DMA 在相机稳定前就耗尽描述符
    // chunk_size 减小到 512 可以降低延迟，更快释放描述符给 DMA 重用
    let dma_rx_buf = dma_rx_stream_buffer!(32 * 1024, 1024);

    let cam_siod = peripherals.GPIO17;
    let cam_sioc = peripherals.GPIO18;
    let cam_xclk = peripherals.GPIO40;
    let cam_vsync = peripherals.GPIO21;
    let cam_href = peripherals.GPIO38;
    let cam_pclk = peripherals.GPIO11;
    let cam_data0 = peripherals.GPIO13;
    let cam_data1 = peripherals.GPIO47;
    let cam_data2 = peripherals.GPIO14;
    let cam_data3 = peripherals.GPIO3;
    let cam_data4 = peripherals.GPIO12;
    let cam_data5 = peripherals.GPIO42;
    let cam_data6 = peripherals.GPIO41;
    let cam_data7 = peripherals.GPIO39;

    // 现在配置 LCD_CAM Camera（在 SCCB 通信完成后）
    // 这样引脚可以被正确配置用于摄像头数据采集
    let cam_config = esp_hal::lcd_cam::cam::Config::default().with_frequency(Rate::from_mhz(20));

    let lcd_cam = esp_hal::lcd_cam::LcdCam::new(peripherals.LCD_CAM);
    let camera = esp_hal::lcd_cam::cam::Camera::new(lcd_cam.cam, peripherals.DMA_CH0, cam_config)
        .unwrap()
        .with_master_clock(cam_xclk)
        .with_pixel_clock(cam_pclk)
        .with_vsync(cam_vsync)
        .with_h_enable(cam_href)
        .with_data0(cam_data0)
        .with_data1(cam_data1)
        .with_data2(cam_data2)
        .with_data3(cam_data3)
        .with_data4(cam_data4)
        .with_data5(cam_data5)
        .with_data6(cam_data6)
        .with_data7(cam_data7);

    info!("[Main] LCD_CAM Camera configured");

    // ========= 延时 =========
    let delay = esp_hal::delay::Delay::new();
    delay.delay_millis(500);

    let i2c = I2c::new(peripherals.I2C0, Config::default())
        .unwrap()
        .with_sda(cam_siod)
        .with_scl(cam_sioc);

    let mut sccb = camera::sccb::Sccb::new(i2c);

    // ========= PROBE with retry =========
    info!("[Main] Probing OV2640...");
    let camera_initialized = {
        let mut initialized = false;
        const MAX_RETRIES: u32 = 3;

        for attempt in 1..=MAX_RETRIES {
            match sccb.probe(camera::ov2640::OV2640_ADDR) {
                Ok(_) => {
                    info!(
                        "[Main] OV2640 detected (attempt {}/{}), initializing...",
                        attempt, MAX_RETRIES
                    );
                    // ========= 初始化寄存器（关键！用完整版） =========
                    match camera::ov2640::init_ov2640(&mut sccb, &delay) {
                        Ok(_) => {
                            info!("[Main] OV2640 initialized successfully");
                            initialized = true;
                            break;
                        }
                        Err(e) => {
                            warn!(
                                "[Main] OV2640 init failed (attempt {}/{}): {}",
                                attempt, MAX_RETRIES, e
                            );
                        }
                    }
                }
                Err(e) => {
                    warn!(
                        "[Main] OV2640 probe failed (attempt {}/{}): {}",
                        attempt, MAX_RETRIES, e
                    );
                }
            }

            if attempt < MAX_RETRIES {
                warn!("[Main] Retrying in 500ms...");
                delay.delay_millis(500);
            }
        }

        initialized
    };

    // ========= CameraActor (可选启动) =========
    if camera_initialized {
        let camera_receiver = event_bus
            .subscribe(
                Subscriber::CameraActor,
                &[
                    Topic::DeviceMode,
                    Topic::CameraControl,
                    Topic::WsBackpressure,
                    Topic::MqttStatus,
                ],
            )
            .await
            .unwrap();

        // Ov2640 会在 capture_frame 时使用 steal() 复用已配置的 LCD_CAM 和 DMA
        let camera_actor =
            camera_actor::CameraActor::new(sccb, camera, camera_receiver, dma_rx_buf, 0).await;

        actor_system.spawn(camera_actor).await.unwrap();
        info!("[Main] CameraActor started");
    } else {
        warn!("[Main] System will continue without camera functionality");
    }

    // 启动状态机 Actor（核心协调者）
    let state_machine_config = StateMachineConfig::default();
    let state_machine =
        state_machine::StateMachineActor::new(state_machine_config, state_machine_subscriber);
    actor_system
        .spawn(state_machine)
        .await
        .expect("无法启动状态机 Actor");

    // mqtt 等待网络栈就绪
    while !wifi_actor::STACK_INITED.load(Ordering::SeqCst) {
        Timer::after(Duration::from_millis(10)).await;
    }

    let stack = unsafe { wifi_actor::STACK_REF.expect("Global stack not initialized") };

    let mqtt_receiver = event_bus
        .subscribe(
            Subscriber::MqttActor,
            &[Topic::DeviceMode, Topic::SensorData],
        )
        .await
        .expect("Failed to subscribe Mqtt Actor!");

    let mqtt_actor = mqtt_actor::MqttActor::new(*stack, mqtt_receiver);
    ActorSystem::new(spawner, event_bus)
        .spawn(mqtt_actor)
        .await
        .expect("Failed to spawn MqttActor");

    // 启动 WebSocketActor（使用相同的网络栈）
    let device_id = crate::config::get_static_device_id();
    let ws_config = crate::websocket_client::WebSocketConfig {
        device_id,
        ..Default::default()
    };
    let websocket_actor =
        websocket_actor::WebSocketActor::new(*stack, websocket_receiver, ws_config);
    ActorSystem::new(spawner, event_bus)
        .spawn(websocket_actor)
        .await
        .expect("Failed to spawn WebSocketActor");

    info!("=== Actor 系统启动完成 ===");
    info!("系统进入运行状态");

    // ==================== 主循环 ====================
    // 主循环现在只负责监控系统健康状态
    // 具体业务逻辑由各 Actor 处理
    loop {
        // 可以在这里添加系统监控逻辑
        // 例如：内存监控、任务健康检查等
        Timer::after(Duration::from_secs(10)).await;
    }
}
