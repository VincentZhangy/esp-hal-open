//! 存储模块 - 用于保存和加载WiFi凭证使用NVS分区存储

use alloc::string::{String, ToString};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embedded_storage::ReadStorage;
use embedded_storage::Storage;
use log::info;
use esp_bootloader_esp_idf::partitions;
use esp_storage::FlashStorage;

// 存储区域定义 - 使用NVS分区存储WiFi凭证
const MAX_SSID_SIZE: usize = 128; // Max size for SSID
const MAX_PASSWORD_SIZE: usize = 128; // Max size for password
const MAX_TOKEN_SIZE: usize = 256; // Max size for token (up to 256 bytes)
const NVS_PARTITION_NAME: &str = "nvs";

// Global storage instance - using a simpler approach
static STORAGE_MUTEX: Mutex<CriticalSectionRawMutex, ()> = Mutex::new(());

// For NVS partition approach, we'll use fixed offsets within the NVS partition
const SSID_OFFSET: u32 = 0x0000; // Start of NVS partition
const PASSWORD_OFFSET: u32 = 0x0100; // 256 bytes offset for password
const TOKEN_OFFSET: u32 = 0x0200; // 512 bytes offset for token

/// 保存WiFi凭证到NVS分区存储 (with flash peripheral)
pub async fn save_wifi_credentials_with_flash(
    flash: &mut FlashStorage<'_>,
    ssid: &str,
    password: &str,
    token: &str,
) -> Result<(), &'static str> {
    info!("保存WiFi凭证到NVS分区存储");

    // Validate lengths
    if ssid.len() > MAX_SSID_SIZE - 16 {
        return Err("SSID too long");
    }
    if password.len() > MAX_PASSWORD_SIZE - 16 {
        return Err("Password too long");
    }
    if token.len() > MAX_TOKEN_SIZE - 16 {
        return Err("Token too long");
    }

    // Create buffers with appropriate sizes
    let mut ssid_data = [0u8; MAX_SSID_SIZE];
    let ssid_len = ssid.len();
    ssid_data[0..4].copy_from_slice(&(ssid_len as u32).to_le_bytes());
    ssid_data[4..4 + ssid_len].copy_from_slice(ssid.as_bytes());

    let mut password_data = [0u8; MAX_PASSWORD_SIZE];
    let password_len = password.len();
    password_data[0..4].copy_from_slice(&(password_len as u32).to_le_bytes());
    password_data[4..4 + password_len].copy_from_slice(password.as_bytes());

    let mut token_data = [0u8; MAX_TOKEN_SIZE];
    let token_len = token.len();
    token_data[0..4].copy_from_slice(&(token_len as u32).to_le_bytes());
    token_data[4..4 + token_len].copy_from_slice(token.as_bytes());

    // Acquire mutex to ensure exclusive access
    let _guard = STORAGE_MUTEX.lock().await;

    // Find the NVS partition in the partition table
    let mut pt_mem = [0u8; partitions::PARTITION_TABLE_MAX_LEN];
    let pt = partitions::read_partition_table(flash, &mut pt_mem)
        .map_err(|_| "Failed to read partition table")?;

    // Find the NVS partition
    let nvs_partition = pt
        .find_partition(partitions::PartitionType::Data(
            partitions::DataPartitionSubType::Nvs,
        ))
        .map_err(|_| "NVS partition not found")?
        .ok_or("NVS partition not found")?;

    let mut nvs_storage = nvs_partition.as_embedded_storage(flash);

    // Write to NVS partition
    // Write SSID
    nvs_storage.write(SSID_OFFSET, &ssid_data).map_err(|e| {
        info!("NVS write error for SSID: {:?}", e);
        "NVS write error"
    })?;

    // Write password
    nvs_storage
        .write(PASSWORD_OFFSET, &password_data)
        .map_err(|e| {
            info!("NVS write error for password: {:?}", e);
            "NVS write error"
        })?;

    // Write token
    nvs_storage.write(TOKEN_OFFSET, &token_data).map_err(|e| {
        info!("NVS write error for token: {:?}", e);
        "NVS write error"
    })?;

    info!("WiFi凭证保存成功到NVS分区");
    Ok(())
}

/// 从NVS分区存储加载WiFi凭证 (with flash peripheral)
pub async fn load_wifi_credentials_with_flash(
    flash: &mut FlashStorage<'_>,
) -> Result<Option<(String, String, String)>, &'static str> {
    info!("从NVS分区存储加载WiFi凭证");

    let _guard = STORAGE_MUTEX.lock().await;

    // Find the NVS partition in the partition table
    let mut pt_mem = [0u8; partitions::PARTITION_TABLE_MAX_LEN];
    let pt = partitions::read_partition_table(flash, &mut pt_mem)
        .map_err(|_| "Failed to read partition table")?;

    // Find the NVS partition
    let nvs_partition = pt
        .find_partition(partitions::PartitionType::Data(
            partitions::DataPartitionSubType::Nvs,
        ))
        .map_err(|_| "NVS partition not found")?
        .ok_or("NVS partition not found")?;

    let mut nvs_storage = nvs_partition.as_embedded_storage(flash);

    // Read SSID
    let mut ssid_data = [0u8; MAX_SSID_SIZE];
    nvs_storage.read(SSID_OFFSET, &mut ssid_data).map_err(|e| {
        info!("NVS read error for SSID: {:?}", e);
        "NVS read error"
    })?;

    // Read password
    let mut password_data = [0u8; MAX_PASSWORD_SIZE];
    nvs_storage
        .read(PASSWORD_OFFSET, &mut password_data)
        .map_err(|e| {
            info!("NVS read error for password: {:?}", e);
            "NVS read error"
        })?;

    // Read token
    let mut token_data = [0u8; MAX_TOKEN_SIZE];
    nvs_storage
        .read(TOKEN_OFFSET, &mut token_data)
        .map_err(|e| {
            info!("NVS read error for token: {:?}", e);
            "NVS read error"
        })?;

    // Parse SSID
    let ssid_len_bytes = &ssid_data[0..4];
    let ssid_len = u32::from_le_bytes([
        ssid_len_bytes[0],
        ssid_len_bytes[1],
        ssid_len_bytes[2],
        ssid_len_bytes[3],
    ]) as usize;
    if ssid_len == 0 || ssid_len > MAX_SSID_SIZE - 4 {
        info!("未找到有效的SSID数据");
        return Ok(None);
    }
    let ssid_bytes = &ssid_data[4..4 + ssid_len];
    let ssid = core::str::from_utf8(ssid_bytes)
        .map_err(|_| "Invalid SSID UTF-8")?
        .to_string();

    // Parse password
    let password_len_bytes = &password_data[0..4];
    let password_len = u32::from_le_bytes([
        password_len_bytes[0],
        password_len_bytes[1],
        password_len_bytes[2],
        password_len_bytes[3],
    ]) as usize;
    if password_len == 0 || password_len > MAX_PASSWORD_SIZE - 4 {
        info!("未找到有效的密码数据");
        return Ok(None);
    }
    let password_bytes = &password_data[4..4 + password_len];
    let password = core::str::from_utf8(password_bytes)
        .map_err(|_| "Invalid password UTF-8")?
        .to_string();

    // Parse token
    let token_len_bytes = &token_data[0..4];
    let token_len = u32::from_le_bytes([
        token_len_bytes[0],
        token_len_bytes[1],
        token_len_bytes[2],
        token_len_bytes[3],
    ]) as usize;
    if token_len == 0 || token_len > MAX_TOKEN_SIZE - 4 {
        info!("未找到有效的Token数据");
        return Ok(None);
    }
    let token_bytes = &token_data[4..4 + token_len];
    let token = core::str::from_utf8(token_bytes)
        .map_err(|_| "Invalid token UTF-8")?
        .to_string();

    if !ssid.is_empty() && !password.is_empty() && !token.is_empty() {
        info!("找到保存的WiFi凭证");
        Ok(Some((ssid, password, token)))
    } else {
        info!("未找到有效的WiFi凭证");
        Ok(None)
    }
}

/// 清除NVS分区存储的WiFi凭证 (with flash peripheral)
pub async fn clear_wifi_credentials_with_flash(flash: &mut FlashStorage<'_>) {
    info!("清除NVS分区存储的WiFi凭证");

    let _guard = STORAGE_MUTEX.lock().await;

    // Find the NVS partition in the partition table
    let mut pt_mem = [0u8; partitions::PARTITION_TABLE_MAX_LEN];
    let pt = partitions::read_partition_table(flash, &mut pt_mem)
        .map_err(|_| "Failed to read partition table")
        .unwrap();

    // Find the NVS partition
    let nvs_partition = pt
        .find_partition(partitions::PartitionType::Data(
            partitions::DataPartitionSubType::Nvs,
        ))
        .map_err(|_| "NVS partition not found")
        .unwrap()
        .ok_or("NVS partition not found")
        .unwrap();

    let mut nvs_storage = nvs_partition.as_embedded_storage(flash);

    // Clear with zeros
    let clear_ssid_data = [0u8; MAX_SSID_SIZE];
    let clear_password_data = [0u8; MAX_PASSWORD_SIZE];
    let clear_token_data = [0u8; MAX_TOKEN_SIZE];

    // Clear SSID
    if let Err(e) = nvs_storage.write(SSID_OFFSET, &clear_ssid_data) {
        info!("NVS clear error for SSID: {:?}", e);
    }

    // Clear password
    if let Err(e) = nvs_storage.write(PASSWORD_OFFSET, &clear_password_data) {
        info!("NVS clear error for password: {:?}", e);
    }

    // Clear token
    if let Err(e) = nvs_storage.write(TOKEN_OFFSET, &clear_token_data) {
        info!("NVS clear error for token: {:?}", e);
    }

    info!("WiFi凭证已从NVS分区清除");
}


// For ESP32 systems, we need to handle global access differently
// Since embassy tasks require static lifetimes, we'll use a different approach

// We'll use a flag-based approach that works with the reset mechanism
// Since software reset clears RAM, we need to clear credentials before the reset
static mut GLOBAL_FLASH_PTR: Option<*mut esp_storage::FlashStorage<'static>> = None;
static mut FLASH_INITIALIZED: bool = false;
static FLASH_MUTEX: Mutex<CriticalSectionRawMutex, ()> = Mutex::new(());

/// Initialize global flash storage access
pub async fn init_global_flash_access(flash: &mut esp_storage::FlashStorage<'static>) {
    let _guard = FLASH_MUTEX.lock().await;
    unsafe {
        if !FLASH_INITIALIZED {
            GLOBAL_FLASH_PTR = Some(flash as *mut _);
            FLASH_INITIALIZED = true;
        }
    }
}

/// Clear WiFi credentials globally using the stored flash storage
pub async fn clear_wifi_credentials_globally() {
    let _guard = FLASH_MUTEX.lock().await;
    unsafe {
        if let Some(flash_ptr) = GLOBAL_FLASH_PTR {
            let flash_ref = &mut *flash_ptr;
            clear_wifi_credentials_with_flash(flash_ref).await;
        }
    }
}