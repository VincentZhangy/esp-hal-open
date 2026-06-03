//! 配置常量
use core::cell::RefCell;
use embassy_sync::blocking_mutex::CriticalSectionMutex;
use esp_storage::FlashStorage;

/// 设备ID
// pub const DEVICE_ID: &str = "esp32c3_001";

/// 默认MQTT配置
pub const MQTT_BROKER: &str = env!("MQTT_BROKER");
pub const MQTT_PORT: u16 = 1883;

pub const MQTT_USERNAME: &str = env!("MQTT_USERNAME");
pub const MQTT_PASSWORD: &str = env!("MQTT_PASSWORD");

/// MQTT主题前缀
pub const TOPIC_CTL_PREFIX: &str = "val/ctl/";
pub const TOPIC_STA_PREFIX: &str = "val/sta/";
pub const TOPIC_HEART_PREFIX: &str = "dvc/heart/";
pub const TOPIC_PONG_PREFIX: &str = "dvc/pong/";

use crate::hardware::HardwareController;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
/// 全局状态
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use esp_hal::efuse;

pub static HARDWARE: Mutex<CriticalSectionRawMutex, Option<Box<HardwareController>>> =
    Mutex::new(None);

pub fn get_device_id() -> String {
    let mac = efuse::Efuse::mac_address();
    format!("esp32c3_{:02x}{:02x}{:02x}", mac[3], mac[4], mac[5])
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DeviceState {
    Disconnected,
    BleProvisioning,
    WiFiConnecting,
    WiFiConnected,
    MQTTConnecting,
    MQTTConnected,
    Error(&'static str),
}

pub static GLOBAL_STATE: Mutex<CriticalSectionRawMutex, DeviceState> =
    Mutex::new(DeviceState::Disconnected);
pub static JUST_RECEIVED_CREDENTIALS_FROM_BLE: Mutex<CriticalSectionRawMutex, bool> =
    Mutex::new(false);
pub static SWITCH_STATE: Mutex<CriticalSectionRawMutex, bool> = Mutex::new(false);
pub static WIFI_CREDENTIALS: Mutex<
    CriticalSectionRawMutex,
    Option<(heapless::String<32>, heapless::String<64>)>,
> = Mutex::new(None);
pub static USER_TOKEN: Mutex<CriticalSectionRawMutex, Option<heapless::String<256>>> =
    Mutex::new(None);
pub static BLE_ADDRESS: Mutex<CriticalSectionRawMutex, Option<[u8; 6]>> = Mutex::new(None);

// Use a critical section based mutex for global flash storage access
pub static GLOBAL_FLASH_STORAGE: CriticalSectionMutex<RefCell<Option<FlashStorage<'static>>>> = CriticalSectionMutex::new(RefCell::new(None));

// Global sensor data storage
pub static SENSOR_DATA: Mutex<CriticalSectionRawMutex, Option<(f32, f32)>> = Mutex::new(None); // (temperature, humidity)

// Flag to indicate when MQTT is connected and sensor task can be started
pub static MQTT_CONNECTED: Mutex<CriticalSectionRawMutex, bool> = Mutex::new(false);

// OTA update request queue
pub static OTA_REQUEST: Mutex<CriticalSectionRawMutex, Option<String>> = Mutex::new(None);