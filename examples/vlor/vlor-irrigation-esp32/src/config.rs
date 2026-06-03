//! 配置常量

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use esp_hal::{efuse};

/// BLE 地址（由 BleActor 初始化时设置）
pub static BLE_ADDRESS: Mutex<CriticalSectionRawMutex, Option<[u8; 6]>> = Mutex::new(None);

/// 用户 Token（由 BLE 配网或启动时从 Flash 加载）
pub static USER_TOKEN: Mutex<CriticalSectionRawMutex, Option<String>> = Mutex::new(None);

/// 设备 ID
// pub const DEVICE_ID: &str = "esp32c3_001";

/// 默认 MQTT 配置
pub const MQTT_BROKER: &str = env!("MQTT_BROKER");
pub const MQTT_PORT: u16 = 1883;

pub const MQTT_USERNAME: &str = env!("MQTT_USERNAME");
pub const MQTT_PASSWORD: &str = env!("MQTT_PASSWORD");

pub const WEB_SOCKET_HOST: &str = env!("WEB_SOCKET_HOST");
pub const WEB_SOCKET_PORT: &str = env!("WEB_SOCKET_PORT");
pub const WEB_SOCKET_PATH: &str = env!("WEB_SOCKET_PATH");

pub fn get_web_socket_port() -> u16 {
    WEB_SOCKET_PORT.parse::<u16>().unwrap()
}

/// HTTP API 配置（用于上传摄像头帧）
pub const HTTP_API_HOST: &str = env!("HTTP_API_HOST");
// Note: This is parsed at runtime in get_http_api_port() to avoid const evaluation issues
pub const HTTP_API_PORT_STR: &str = env!("HTTP_API_PORT");
pub const HTTP_API_PATH: &str = env!("HTTP_API_PATH");

/// Get HTTP API port as u16 (runtime parsing)
pub fn get_http_api_port() -> u16 {
    HTTP_API_PORT_STR.parse::<u16>().unwrap()
}

/// MQTT 主题前缀
pub const TOPIC_CTL_PREFIX: &str = "val/ctl/";
pub const TOPIC_STA_PREFIX: &str = "val/sta/";
pub const TOPIC_SENSOR_PREFIX: &str = "val/sensor/";
pub const TOPIC_HEART_PREFIX: &str = "dvc/heart/";
pub const TOPIC_PONG_PREFIX: &str = "dvc/pong/";
pub const TOPIC_MOTOR_CTL_PREFIX: &str = "val/motor_ctl/";

pub const TOPIC_REG_PREFIX: &str = "dvc/reg";

/// 获取芯片类型字符串（用于设备注册）
pub fn get_chip_type() -> &'static str {
    #[cfg(feature = "esp32s3")]
    {
        "esp32s3"
    }
    #[cfg(feature = "esp32c3")]
    {
        "esp32c3"
    }
    #[cfg(feature = "esp32c6")]
    {
        "esp32c6"
    }
    #[cfg(feature = "esp32c2")]
    {
        "esp32c2"
    }
    #[cfg(feature = "esp32h2")]
    {
        "esp32h2"
    }
    #[cfg(feature = "esp32")]
    {
        "esp32"
    }
    #[cfg(not(any(
        feature = "esp32s3",
        feature = "esp32c3",
        feature = "esp32c6",
        feature = "esp32c2",
        feature = "esp32h2",
        feature = "esp32",
    )))]
    {
        "unknown"
    }
}

/// 获取设备 ID（基于 MAC 地址）
pub fn get_device_id() -> String {
    let mac = efuse::base_mac_address();
    let bytes = mac.as_bytes();
    format!("{}_{:02x}{:02x}{:02x}", get_chip_type(), bytes[3], bytes[4], bytes[5])
}

/// 生成设备名称：vlor-{type}-{6位随机字母数字}
pub fn generate_device_name(rng: impl Fn() -> u8) -> String {
    let chip_type = get_chip_type();
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut suffix = [0u8; 6];
    for b in &mut suffix {
        *b = CHARS[(rng() as usize) % CHARS.len()];
    }
    // SAFETY: CHARS contains only ASCII, suffix contains only characters from CHARS
    format!(
        "vlor-{}-{}",
        chip_type,
        core::str::from_utf8(&suffix).unwrap()
    )
}

#[inline]
pub fn get_static_device_id() -> &'static str {
    // 使用 Box 在 heap 上分配，这样可以在 PSRAM 上
    let device_id = get_device_id();
    // 或者一行
    Box::leak(device_id.into_boxed_str())
}

/// 获取 BLE 地址字符串（格式：XX:XX:XX:XX:XX:XX）
pub async fn get_ble_address_string() -> String {
    let addr = BLE_ADDRESS.lock().await;
    if let Some(addr) = *addr {
        format!(
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            addr[0], addr[1], addr[2], addr[3], addr[4], addr[5]
        )
    } else {
        "unknown".to_string()
    }
}

/// 获取用户 Token 字符串
pub async fn get_token_string() -> String {
    let token = USER_TOKEN.lock().await;
    if let Some(ref token) = *token {
        token.clone()
    } else {
        String::new()
    }
}
