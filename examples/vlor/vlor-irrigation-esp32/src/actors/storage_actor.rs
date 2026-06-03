//! Storage Actor - 存储读写服务（请求 - 响应模式）
//!
//! 职责：
//! 1. 只响应 Topic::StorageRequest，不订阅无关消息
//! 2. 通过 callback_id 匹配请求/响应
//! 3. 封装 Flash/NVS 操作，提供类型安全接口
//! 4. 不主动发布事件，只响应请求

use embassy_executor::Spawner;
use esp_storage::FlashStorage;
use log::{debug, error, info, warn};

use crate::actor_core::actor_system::Actor;
use crate::actor_core::events;
use crate::actor_core::events::{
    EventBus, EventPayload, Priority, StorageError, StorageOp, SystemEvent, WifiCredentials,
};
use heapless::String as HString;
use crate::actor_core::topics::{Subscriber, Topic};
use crate::storage;

/// Storage Actor 结构体
pub struct StorageActor {
    flash: FlashStorage<'static>,
    receiver: events::EventReceiver,
}

impl StorageActor {
    #[inline]
    pub fn new(
        flash: FlashStorage<'static>,
        receiver: events::EventReceiver,
    ) -> Self {
        Self { flash, receiver }
    }
}

impl Actor for StorageActor {
    const NAME: &'static str = "StorageActor";

    fn run(self, event_bus: &'static EventBus, spawner: Spawner) -> Result<(), &'static str> {
        info!("[StorageActor] Starting...");

        spawner.spawn(storage_task(self, event_bus).unwrap());

        Ok(())
    }
}

#[embassy_executor::task]
async fn storage_task(mut actor: StorageActor, event_bus: &'static EventBus) {
    info!("[StorageActor] Running request loop");

    loop {
        let event = actor.receiver.recv().await;

        // 🔑 只处理 StorageRequest 主题
        if event.topic != Topic::StorageRequest {
            debug!("[StorageActor] Ignored topic: {:?}", event.topic);
            continue;
        }

        // 解析请求载荷
        if let EventPayload::StorageReq {
            key,
            op,
            wifi_credentials,
        } = event.payload
        {
            debug!("[StorageActor] Request: op={:?} key={}", op, key);

            // 执行存储操作
            let result = match op {
                StorageOp::Read => match key {
                    "wifi_creds" => read_wifi_credentials(&mut actor.flash).await,
                    _ => Err(StorageError::NotFound),
                },
                StorageOp::Write => match key {
                    "wifi_creds" => {
                        let result = if let Some(wifi_credentials) = wifi_credentials {
                            write_wifi_credentials(&mut actor.flash, wifi_credentials).await
                        } else {
                            Err(StorageError::NotFound)
                        };
                        result
                    }
                    _ => Err(StorageError::InvalidKey),
                },
                StorageOp::Delete => match key {
                    "wifi_creds" => delete_wifi_credentials(&mut actor.flash).await,
                    _ => Err(StorageError::InvalidKey),
                },
            };

            // 通过 callback_id 返回响应给请求者
            let response = SystemEvent {
                topic: Topic::StorageResponse,
                source: Subscriber::StorageActor,
                priority: Priority::High,
                payload: EventPayload::StorageRsp { key, result },
                callback_id: event.callback_id, // 关键：原样返回，用于匹配请求
            };

            // 同时走两条响应路径：
            // 1. publish → Topic 订阅者（WifiActor 的 EventReceiver）
            // 2. reply   → RESPONSE_CHANNELS（request_op / save_wifi_credentials 的等待者）
            if let Err(e) = actor.send_response(event_bus, &response).await {
                warn!(
                    "[StorageActor] Failed to send response to {:?}: {:?}",
                    event.source, e
                );
            }
        }
    }
}

impl StorageActor {
    /// 发送响应：同时走两条路径
    ///
    /// 1. `publish()` → Topic 订阅者（WifiActor 的 EventReceiver 通过 callback_id 过滤）
    /// 2. `reply()`   → RESPONSE_CHANNELS（request_op / save_wifi_credentials 等待的通道）
    async fn send_response(
        &self,
        event_bus: &'static EventBus,
        response: &SystemEvent,
    ) -> Result<(), &'static str> {
        info!("[StorageActor] Sending response (topic={:?}, cb_id={:?})", response.topic, response.callback_id);

        // 路径1：发布到 Topic，订阅者通过 EventReceiver 接收
        event_bus.publish(response.topic, response.clone()).await;

        // 路径2：发送到 RESPONSE_CHANNELS，供 request_op / save_wifi_credentials 等待
        if let Some(cb_id) = response.callback_id {
            if let Err(_) = event_bus.reply(cb_id, response.payload.clone()).await {
                warn!("[StorageActor] reply() failed for cb_id={}", cb_id);
            }
        }

        Ok(())
    }
}

// ========== Flash 操作封装 ==========

/// 读取 WiFi 凭据
async fn read_wifi_credentials(
    flash: &mut FlashStorage<'static>,
) -> Result<Option<WifiCredentials>, StorageError> {
    debug!("[StorageActor] Reading wifi_creds from flash");

    let wifi_result = storage::flash_kv::load_wifi(flash).await;

    match wifi_result {
        Ok(Some((ssid, password, token))) => {
            Ok(Some(WifiCredentials {
                ssid: HString::try_from(ssid.as_str()).unwrap_or_default(),
                password: HString::try_from(password.as_str()).unwrap_or_default(),
                token: HString::try_from(token.as_str()).unwrap_or_default(),
            }))
        }
        Ok(None) => {
            debug!("[StorageActor] No wifi_creds found");
            Err(StorageError::NotFound)
        }
        Err(e) => {
            error!("[StorageActor] Failed to load wifi_creds: {}", e);
            Err(StorageError::NotInitialized)
        }
    }
}

/// 写入 WiFi 凭据
async fn write_wifi_credentials(
    flash: &mut FlashStorage<'static>,
    wifi_credentials: WifiCredentials,
) -> Result<Option<WifiCredentials>, StorageError> {
    debug!("[StorageActor] Writing wifi_credentials to flash");

    storage::flash_kv::save_wifi(
        flash,
        wifi_credentials.ssid.as_str(),
        wifi_credentials.password.as_str(),
        wifi_credentials.token.as_str(),
    )
    .await
    .map_err(|e| {
        error!("[StorageActor] Flash write failed: {}", e);
        StorageError::WriteFailed
    })?;

    Ok(None) // 写入成功，无返回值
}

/// 删除 WiFi 凭据
async fn delete_wifi_credentials(
    flash: &mut FlashStorage<'static>,
) -> Result<Option<WifiCredentials>, StorageError> {
    debug!("[StorageActor] Deleting wifi_creds");

    storage::flash_kv::delete_wifi(flash)
        .await
        .map_err(|e| {
            error!("[StorageActor] Flash delete failed: {}", e);
            StorageError::WriteFailed
        })?;

    Ok(None)
}

// ========== 辅助函数（供其他模块调用）==========

/// 外部调用：通过 EventBus 请求读取配置
///
/// # Example
/// ```
/// let result: Result<Option<Vec<u8>>, RequestError> =
///     storage_request_read(event_bus, "wifi_creds", 2).await;
/// ```
pub async fn request_read(
    event_bus: &'static EventBus,
    caller: Subscriber,
    key: &'static str,
    timeout_secs: u32,
) -> Result<Option<WifiCredentials>, events::RequestError> {
    request_op(event_bus, caller, key, StorageOp::Read, None, timeout_secs).await
}

/// 外部调用：通过 EventBus 请求写入配置
pub async fn request_write(
    event_bus: &'static EventBus,
    caller: Subscriber,
    key: &'static str,
    wifi_credentials: WifiCredentials,
    timeout_secs: u32,
) -> Result<(), events::RequestError> {
    let result = request_op(
        event_bus,
        caller,
        key,
        StorageOp::Write,
        Some(wifi_credentials),
        timeout_secs,
    )
    .await?;
    // 写入成功时结果为 None
    if result.is_some() {
        Err(events::RequestError::InvalidResponse)
    } else {
        Ok(())
    }
}

/// 通用请求函数（内部使用）
async fn request_op(
    event_bus: &'static EventBus,
    caller: Subscriber,
    key: &'static str,
    op: StorageOp,
    wifi_credentials: Option<WifiCredentials>,
    timeout_secs: u32,
) -> Result<Option<WifiCredentials>, events::RequestError> {
    use embassy_time::{Duration, with_timeout};

    // 生成唯一 callback_id
    static CALLBACK_ID: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
    let cb_id = CALLBACK_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed);

    // 构建请求
    let request = SystemEvent {
        topic: Topic::StorageRequest,
        source: caller,
        priority: Priority::High,
        payload: EventPayload::StorageReq {
            key,
            op,
            wifi_credentials,
        },
        callback_id: Some(cb_id),
    };

    // 发送请求（点对点）
    event_bus
        .send_to(Subscriber::StorageActor, request)
        .await
        .map_err(|_| events::RequestError::TargetNotReady)?;

    // 等待响应（通过专属响应通道）
    let receiver = EventBus::get_response_receiver(cb_id);
    let response = with_timeout(Duration::from_secs(timeout_secs as u64), async {
        loop {
            let event = receiver.receive().await;
            if event.topic == Topic::StorageResponse && event.callback_id == Some(cb_id) {
                if let EventPayload::StorageRsp { result, .. } = event.payload {
                    return result;
                }
            }
        }
    })
    .await;

    match response {
        Ok(Ok(val)) => Ok(val),
        Ok(Err(e)) => Err(match e {
            StorageError::NotFound => events::RequestError::InvalidResponse,
            _ => events::RequestError::InvalidResponse,
        }),
        Err(_) => Err(events::RequestError::Timeout),
    }
}
