//! 在 NVS 分区中存储 WiFi 凭证
//!
//! 注意：本模块直接读写 NVS 分区的原始字节，不依赖 ESP-IDF 的 NVS 库。
//! 如果你的其他代码使用了标准的 NVS API，可能会发生冲突。建议单独划分一个
//! 自定义分区（例如 "storage"）来存放这些数据，或者确保 NVS 分区没有被其他模块使用。

use alloc::string::{String, ToString};
use embedded_storage::{ReadStorage, Storage};
use esp_bootloader_esp_idf::partitions;
use esp_storage::FlashStorage;
use log::{debug, error, info};

// 存储区域大小定义
const MAX_SSID_SIZE: usize = 128; // SSID 最大长度
const MAX_PASSWORD_SIZE: usize = 128; // 密码最大长度
const MAX_TOKEN_SIZE: usize = 256; // Token 最大长度

// 以下偏移量是相对于 NVS 分区起始地址的偏移（而非 Flash 绝对地址）
const SSID_OFFSET: u32 = 0x0000; // SSID 起始偏移
const PASSWORD_OFFSET: u32 = 0x0100; // 密码起始偏移（256 字节后）
const TOKEN_OFFSET: u32 = 0x0200; // Token 起始偏移（512 字节后）

/// 保存 WiFi 凭证（SSID、密码、Token）到 NVS 分区
pub async fn save_wifi(
    flash: &mut FlashStorage<'static>,
    ssid: &str,
    password: &str,
    token: &str,
) -> Result<(), &'static str> {
    // 准备 SSID 数据：前 4 字节存储长度（小端），后面跟实际字节
    let mut ssid_data = [0u8; MAX_SSID_SIZE];
    let ssid_len = ssid.len();
    ssid_data[0..4].copy_from_slice(&(ssid_len as u32).to_le_bytes());
    ssid_data[4..4 + ssid_len].copy_from_slice(ssid.as_bytes());

    // 准备密码数据
    let mut password_data = [0u8; MAX_PASSWORD_SIZE];
    let password_len = password.len();
    password_data[0..4].copy_from_slice(&(password_len as u32).to_le_bytes());
    password_data[4..4 + password_len].copy_from_slice(password.as_bytes());

    // 准备 Token 数据
    let mut token_data = [0u8; MAX_TOKEN_SIZE];
    let token_len = token.len();
    token_data[0..4].copy_from_slice(&(token_len as u32).to_le_bytes());
    token_data[4..4 + token_len].copy_from_slice(token.as_bytes());

    // 读取分区表
    let mut pt_mem = [0u8; partitions::PARTITION_TABLE_MAX_LEN];
    let pt = partitions::read_partition_table(flash, &mut pt_mem)
        .map_err(|_| "Failed to read partition table")?;

    // 查找 NVS 分区（类型 data，子类型 nvs）
    let nvs_partition = pt
        .find_partition(partitions::PartitionType::Data(
            partitions::DataPartitionSubType::Nvs,
        ))
        .map_err(|_| "NVS partition not found")?
        .ok_or("NVS partition not found")?;

    let mut nvs_storage = nvs_partition.as_embedded_storage(flash);

    // 写入 SSID
    nvs_storage.write(SSID_OFFSET, &ssid_data).map_err(|e| {
        error!("NVS write error for SSID: {:?}", e);
        "NVS write error"
    })?;

    // 写入密码
    nvs_storage
        .write(PASSWORD_OFFSET, &password_data)
        .map_err(|e| {
            error!("NVS write error for password: {:?}", e);
            "NVS write error"
        })?;

    // 写入 Token
    nvs_storage.write(TOKEN_OFFSET, &token_data).map_err(|e| {
        error!("NVS write error for token: {:?}", e);
        "NVS write error"
    })?;

    info!("WiFi 凭证保存成功到 NVS 分区");
    Ok(())
}

/// 从 NVS 分区加载 WiFi 凭证
pub async fn load_wifi(
    flash: &mut FlashStorage<'static>,
) -> Result<Option<(String, String, String)>, &'static str> {
    debug!("从 NVS 分区加载 WiFi 凭证");

    // 读取分区表
    let mut pt_mem = [0u8; partitions::PARTITION_TABLE_MAX_LEN];
    let pt = partitions::read_partition_table(flash, &mut pt_mem)
        .map_err(|_| "Failed to read partition table")?;

    // 查找 NVS 分区
    let nvs_partition = pt
        .find_partition(partitions::PartitionType::Data(
            partitions::DataPartitionSubType::Nvs,
        ))
        .map_err(|_| "NVS partition not found")?
        .ok_or("NVS partition not found")?;

    let mut nvs_storage = nvs_partition.as_embedded_storage(flash);

    // 读取 SSID 原始数据
    let mut ssid_data = [0u8; MAX_SSID_SIZE];
    nvs_storage.read(SSID_OFFSET, &mut ssid_data).map_err(|e| {
        error!("NVS read error for SSID: {:?}", e);
        "NVS read error"
    })?;

    // 读取密码原始数据
    let mut password_data = [0u8; MAX_PASSWORD_SIZE];
    nvs_storage
        .read(PASSWORD_OFFSET, &mut password_data)
        .map_err(|e| {
            error!("NVS read error for password: {:?}", e);
            "NVS read error"
        })?;

    // 读取 Token 原始数据
    let mut token_data = [0u8; MAX_TOKEN_SIZE];
    nvs_storage
        .read(TOKEN_OFFSET, &mut token_data)
        .map_err(|e| {
            error!("NVS read error for token: {:?}", e);
            "NVS read error"
        })?;

    // 解析 SSID
    let ssid_len_bytes = &ssid_data[0..4];
    let ssid_len = u32::from_le_bytes([
        ssid_len_bytes[0],
        ssid_len_bytes[1],
        ssid_len_bytes[2],
        ssid_len_bytes[3],
    ]) as usize;
    if ssid_len == 0 || ssid_len > MAX_SSID_SIZE - 4 {
        info!("未找到有效的 SSID 数据");
        return Ok(None);
    }
    let ssid_bytes = &ssid_data[4..4 + ssid_len];
    let ssid = core::str::from_utf8(ssid_bytes)
        .map_err(|_| "Invalid SSID UTF-8")?
        .to_string();

    // 解析密码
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

    // 解析 Token
    let token_len_bytes = &token_data[0..4];
    let token_len = u32::from_le_bytes([
        token_len_bytes[0],
        token_len_bytes[1],
        token_len_bytes[2],
        token_len_bytes[3],
    ]) as usize;
    if token_len == 0 || token_len > MAX_TOKEN_SIZE - 4 {
        info!("未找到有效的 Token 数据");
        return Ok(None);
    }
    let token_bytes = &token_data[4..4 + token_len];
    let token = core::str::from_utf8(token_bytes)
        .map_err(|_| "Invalid token UTF-8")?
        .to_string();

    if !ssid.is_empty() && !password.is_empty() && !token.is_empty() {
        info!("成功加载保存的 WiFi 凭证");
        Ok(Some((ssid, password, token)))
    } else {
        info!("未找到完整的 WiFi 凭证");
        Ok(None)
    }
}

/// 清除 NVS 分区中存储的 WiFi 凭证（用零覆盖）
pub async fn delete_wifi(flash: &mut FlashStorage<'static>) -> Result<(), &'static str> {
    info!("清除 NVS 分区中的 WiFi 凭证");

    // 读取分区表
    let mut pt_mem = [0u8; partitions::PARTITION_TABLE_MAX_LEN];
    let pt = partitions::read_partition_table(flash, &mut pt_mem)
        .map_err(|_| "Failed to read partition table")?;

    // 查找 NVS 分区
    let nvs_partition = pt
        .find_partition(partitions::PartitionType::Data(
            partitions::DataPartitionSubType::Nvs,
        ))
        .map_err(|_| "NVS partition not found")?
        .ok_or("NVS partition not found")?;

    let mut nvs_storage = nvs_partition.as_embedded_storage(flash);

    // 准备全零数据
    let clear_ssid_data = [0u8; MAX_SSID_SIZE];
    let clear_password_data = [0u8; MAX_PASSWORD_SIZE];
    let clear_token_data = [0u8; MAX_TOKEN_SIZE];

    // 依次清除 SSID、密码、Token
    nvs_storage
        .write(SSID_OFFSET, &clear_ssid_data)
        .map_err(|e| {
            error!("NVS clear error for SSID: {:?}", e);
            "NVS clear error"
        })?;

    nvs_storage
        .write(PASSWORD_OFFSET, &clear_password_data)
        .map_err(|e| {
            error!("NVS clear error for password: {:?}", e);
            "NVS clear error"
        })?;

    nvs_storage
        .write(TOKEN_OFFSET, &clear_token_data)
        .map_err(|e| {
            error!("NVS clear error for token: {:?}", e);
            "NVS clear error"
        })?;

    info!("WiFi 凭证已从 NVS 分区清除");
    Ok(())
}
