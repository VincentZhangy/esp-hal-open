#![no_std]
#![no_main]
extern crate alloc;

// 模块导入
mod ble;
mod button;
mod config;
mod hardware;
mod mqtt;
mod mqtt_client;
mod ota;
mod sensor;
mod storage;
mod wifi_mqtt;

use crate::config::*;
use crate::hardware::HardwareController;
use crate::sensor::Sht40Sensor;
use crate::storage as mqtt_storage;
use alloc::boxed::Box;
use alloc::string::ToString;
use embassy_executor::Spawner;
use embassy_time::{Duration, Timer};
use esp_alloc as _;
use esp_backtrace as _;
use esp_hal::i2c::master::{Config, I2c};
use esp_hal::{
    clock::CpuClock, gpio::AnyPin, interrupt::software::SoftwareInterruptControl,
    timer::timg::TimerGroup,
};
use log::{error, info};
use static_cell::StaticCell;

esp_bootloader_esp_idf::esp_app_desc!();

#[esp_rtos::main]
async fn main(spawner: Spawner) {
    #[cfg(debug_assertions)]
    esp_println::logger::init_logger_from_env();
    #[cfg(not(debug_assertions))]
    esp_println::logger::init_logger(log::LevelFilter::Info);  // Reduced logging in release
    // 初始化硬件
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    // 内存分配器 - reduced from 100KB to 32KB to save flash space
    esp_alloc::heap_allocator!(size: 32 * 1024);

    // 系统初始化
    let timg0 = TimerGroup::new(peripherals.TIMG0);
    let sw_int = SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    esp_rtos::start(timg0.timer0, sw_int.software_interrupt0);

    // 初始化I2C for SHT40传感器
    // Configure the SDA and SCL pins after creating the I2C instance
    let sda = peripherals.GPIO6;
    let scl = peripherals.GPIO7;
    const DEVICE_ADDR: u8 = 0x44;
    let i2c = I2c::new(
        peripherals.I2C0,
        Config::default().with_frequency(esp_hal::time::Rate::from_hz(100_000)),
    )
    .unwrap()
    .with_sda(sda)
    .with_scl(scl)
    .into_async();

    // 初始化硬件控制
    let led_pin: AnyPin<'_> = peripherals.GPIO8.into();
    let switch_pin: AnyPin<'_> = peripherals.GPIO10.into();
    let button_pin: AnyPin<'_> = peripherals.GPIO9.into(); // Add button pin

    let hardware = Box::new(HardwareController::new(led_pin, switch_pin));
    {
        let mut guard = HARDWARE.lock().await;
        *guard = Some(hardware);
    }

    // 启动I2C传感器监控任务 (在MQTT连接后启动传感器任务)
    // Pass the I2C instance and spawner to the monitor task
    spawner.spawn(i2c_monitor_task(i2c, spawner)).unwrap();

    // Use StaticCell to create a static instance of flash storage
    // This ensures the flash storage lives for the entire program duration
    static FLASH_STORAGE_CELL: StaticCell<esp_storage::FlashStorage> = StaticCell::new();
    let mut flash_storage =
        FLASH_STORAGE_CELL.init(esp_storage::FlashStorage::new(peripherals.FLASH));

    // Initialize global flash storage access
    storage::init_global_flash_access(flash_storage).await;
    
    // Initialize OTA system
    let _ = ota::init_ota_system().await;
    
    // Initialize global OTA flash storage access
    ota::init_global_ota_access(flash_storage).await;

    // Initialize button handler
    let button_handler = button::ButtonHandler::new(button_pin);

    // Spawn the button handling task to run concurrently
    spawner.spawn(button::button_task(button_handler)).unwrap();

    // 初始状态：OFF
    // let mut hardware = HARDWARE.lock().await;
    // if let Some(ref mut hw) = *hardware {
    //     hw.set_state(false);
    // }
    // *SWITCH_STATE.lock().await = false;

    // 获取外设引用
    let mut bt = Some(peripherals.BT);
    let mut wifi = Some(peripherals.WIFI);

    // Reset the flag that indicates credentials were just received from BLE
    *JUST_RECEIVED_CREDENTIALS_FROM_BLE.lock().await = false;

    loop {
        #[cfg(debug_assertions)]
        info!("检查状态");
        let mut state = *GLOBAL_STATE.lock().await;
        #[cfg(debug_assertions)]
        info!("当前状态: {:?}", state);

        // 每次循环都检查是否有存储的WiFi凭据，确保断电重连时能生效
        if let Ok(Some((ssid, password, token))) =
            mqtt_storage::load_wifi_credentials_with_flash(&mut flash_storage).await
        {
            #[cfg(debug_assertions)]
            info!("发现存储的WiFi凭据");

            // 如果当前状态不是WiFi连接相关状态，尝试连接WiFi
            match state {
                DeviceState::Disconnected | DeviceState::Error(_) => {
                    #[cfg(debug_assertions)]
                    info!("准备连接WiFi使用存储的凭据");

                    state = DeviceState::WiFiConnecting;
                    {
                        let mut credentials = WIFI_CREDENTIALS.lock().await;
                        let mut ssid_str = heapless::String::new();
                        let mut password_str = heapless::String::new();
                        ssid_str.push_str(&ssid).unwrap();
                        password_str.push_str(&password).unwrap();
                        *credentials = Some((ssid_str, password_str));
                    }

                    // 更新用户token
                    {
                        let mut user_token = USER_TOKEN.lock().await;
                        let mut token_str = heapless::String::new();
                        token_str.push_str(&token).unwrap();
                        *user_token = Some(token_str);
                    }
                }
                DeviceState::WiFiConnecting
                | DeviceState::WiFiConnected
                | DeviceState::MQTTConnected => {
                    // Already in WiFi/MQTT connection state, continue as normal
                    info!("已在WiFi连接状态，继续运行");
                }
                DeviceState::BleProvisioning => {
                    // Still in BLE provisioning, continue normally
                    info!("仍在BLE配网状态，继续运行");
                }
                _ => {
                    #[cfg(debug_assertions)]
                    info!("未知状态，跳过");
                }
            }
        }

        match state {
            DeviceState::Disconnected => {
                #[cfg(debug_assertions)]
                info!("设备离线状态，开始BLE配网");
                *GLOBAL_STATE.lock().await = DeviceState::BleProvisioning;

                // 启动BLE配网（阻塞直到获得凭据）
                if let Some(bt_peripheral) = bt.take() {
                    if let Err(e) = ble::ble_provisioning_task(bt_peripheral).await {
                        error!("BLE配网失败: {}", e);
                        *GLOBAL_STATE.lock().await = DeviceState::Error(e);
                        Timer::after(Duration::from_secs(5)).await;
                    }
                    #[cfg(debug_assertions)]
                    info!("BLE配网完成");
                } else {
                    // BT peripheral was already consumed, we need to handle this case differently
                    error!("BT外设已被使用，无法启动BLE配网");
                    Timer::after(Duration::from_secs(5)).await;
                }
            }

            DeviceState::WiFiConnecting => {
                info!("开始连接WiFi...");

                // 获取WiFi凭据
                let credentials = WIFI_CREDENTIALS.lock().await;
                let (ssid, password) = match *credentials {
                    Some((ref ssid, ref password)) => (ssid.clone(), password.clone()),
                    None => {
                        error!("没有可用的WiFi凭据");
                        *GLOBAL_STATE.lock().await = DeviceState::Disconnected;
                        (heapless::String::<32>::new(), heapless::String::<64>::new())
                    }
                };

                #[cfg(debug_assertions)]
                info!("使用凭据连接: SSID={}", ssid);

                // 从USER_TOKEN获取token
                let mut user_token = USER_TOKEN.lock().await;
                let token = match *user_token {
                    Some(ref token) => token.clone(),
                    None => {
                        heapless::String::<256>::new() // 创建一个空的heapless::String
                    }
                };

                drop(user_token);
                //
                // Only save credentials to flash if they were just received from BLE
                // (not from flash loading at startup)
                let just_received_from_ble = *JUST_RECEIVED_CREDENTIALS_FROM_BLE.lock().await;
                if just_received_from_ble {
                    // This means credentials were just received from BLE, save to flash
                    if let Err(e) = mqtt_storage::save_wifi_credentials_with_flash(
                        &mut flash_storage,
                        ssid.as_str(),
                        password.as_str(),
                        token.as_str(),
                    )
                    .await
                    {
                        error!("保存WiFi凭据到Flash失败: {}", e);
                    } else {
                        #[cfg(debug_assertions)]
                        info!("WiFi凭据已保存到Flash");
                    }
                    // Reset the flag after saving
                    *JUST_RECEIVED_CREDENTIALS_FROM_BLE.lock().await = false;
                }
                // 启动WiFi和MQTT任务
                let ssid_owned = ssid.clone();
                let password_owned = password.clone();

                if let Some(wifi_peripheral) = wifi.take() {
                    #[cfg(debug_assertions)]
                    info!("调用wifi_task");
                    // 启动WiFi任务（这是一个长期运行的任务，不会返回）
                    let _ = wifi_mqtt::wifi_task(
                        spawner,
                        wifi_peripheral,
                        ssid_owned.to_string(),
                        password_owned.to_string(),
                    )
                    .await;
                    // 注意：wifi_task是一个无限循环任务，不会返回到这里
                    // 如果我们需要处理错误，应该在wifi_task内部处理
                } else {
                    error!("WiFi外设已被使用");
                    *GLOBAL_STATE.lock().await = DeviceState::Error("WiFi外设已被使用");
                }
            }

            DeviceState::WiFiConnected => {
                // WiFi已连接，等待MQTT连接
                #[cfg(debug_assertions)]
                info!("WiFi已连接，等待MQTT连接");

                // 关闭蓝牙以节省资源
                if bt.is_some() {
                    #[cfg(debug_assertions)]
                    info!("释放蓝牙资源");
                    bt = None; // 释放蓝牙资源
                }

                Timer::after(Duration::from_secs(5)).await;
            }

            DeviceState::MQTTConnected => {
                // MQTT已连接，保持运行
                // 确保蓝牙已关闭
                if bt.is_some() {
                    #[cfg(debug_assertions)]
                    info!("释放蓝牙资源");
                    bt = None; // 释放蓝牙资源
                }

                Timer::after(Duration::from_secs(10)).await;

                // 定期检查状态
                let switch_state = *SWITCH_STATE.lock().await;
                #[cfg(debug_assertions)]
                info!("当前开关状态: {}", if switch_state { "ON" } else { "OFF" });
                
                // Check for OTA update requests
                let ota_request = OTA_REQUEST.lock().await;
                if let Some(verification_code) = ota_request.as_ref() {
                    #[cfg(debug_assertions)]
                    info!("处理OTA更新请求: {}", verification_code);
                    
                    // Clone the verification code to avoid holding the lock
                    let code_to_process = verification_code.clone();
                    drop(ota_request); // Release the lock
                    
                    // Clear the OTA request
                    {
                        let mut ota_request_clear = OTA_REQUEST.lock().await;
                        *ota_request_clear = None;
                    }
                    
                    // Process OTA update using global flash storage
                    match ota::trigger_ota_update_global(&code_to_process).await {
                        Ok(_) => {
                            #[cfg(debug_assertions)]
                            info!("OTA更新启动成功");
                        }
                        Err(e) => {
                            error!("OTA更新失败: {:?}", e);
                        }
                    }
                }
            }

            DeviceState::Error(msg) => {
                error!("设备错误: {}", msg);
                Timer::after(Duration::from_secs(5)).await;

                // 尝试恢复
                // 检查是否有存储的WiFi凭据来决定恢复策略
                if let Ok(Some(_)) =
                    mqtt_storage::load_wifi_credentials_with_flash(&mut flash_storage).await
                {
                    // 如果有存储的WiFi凭据，尝试重新连接WiFi
                    *GLOBAL_STATE.lock().await = DeviceState::WiFiConnecting;
                } else {
                    // 检查 in-memory credentials as backup
                    let credentials = WIFI_CREDENTIALS.lock().await;
                    if credentials.is_some() {
                        // 如果有WiFi凭据，尝试重新连接WiFi
                        *GLOBAL_STATE.lock().await = DeviceState::WiFiConnecting;
                    } else {
                        // 如果没有WiFi凭据，回到BLE配网
                        *GLOBAL_STATE.lock().await = DeviceState::Disconnected;
                    }
                }
            }

            _ => {
                #[cfg(debug_assertions)]
                info!("未知状态，等待1秒");
                Timer::after(Duration::from_secs(1)).await;
            }
        }
    }
}

// I2C传感器监控任务 - 在MQTT连接后启动传感器任务
#[embassy_executor::task]
async fn i2c_monitor_task(i2c: esp_hal::i2c::master::I2c<'static, esp_hal::Async>, spawner: embassy_executor::Spawner) {
    use embassy_time::{Duration, Timer};
    use crate::config::MQTT_CONNECTED;

    // 等待MQTT连接标志变为true
    loop {
        let mqtt_connected = *MQTT_CONNECTED.lock().await;
        if mqtt_connected {
            // MQTT已连接，启动传感器任务
            match spawner.spawn(crate::sensor::sensor_reading_task(i2c)) {
                Ok(_) => {
                    #[cfg(debug_assertions)]
                    info!("[I2C Monitor] 传感器读取任务已启动");
                    break; // 任务已启动，退出监控循环
                }
                Err(e) => {
                    #[cfg(debug_assertions)]
                    error!("[I2C Monitor] 启动传感器任务失败: {:?}", e);
                    // 由于无法重新启动，我们退出循环并让程序继续
                    break;
                }
            }
        } else {
            // MQTT未连接，等待一段时间后再次检查
            Timer::after(Duration::from_secs(1)).await;
        }
    }
}

// 辅助函数
#[cfg(debug_assertions)]
fn error(msg: &str) {
    log::error!("[ERROR] {}", msg);
}

#[cfg(debug_assertions)]
fn info(msg: &str) {
    log::info!("[INFO] {}", msg);
}