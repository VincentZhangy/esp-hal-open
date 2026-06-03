//! MQTT模块

use alloc::string::ToString;
use core::str;
use embassy_net::{Stack, tcp::TcpSocket};
use embassy_time::{Duration, Timer};
use heapless::format;
use log::info;
use crate::config::{
    DeviceState, GLOBAL_STATE, HARDWARE, MQTT_BROKER, MQTT_PASSWORD, MQTT_PORT, MQTT_USERNAME, SWITCH_STATE,
    TOPIC_CTL_PREFIX, TOPIC_HEART_PREFIX, TOPIC_PONG_PREFIX, TOPIC_STA_PREFIX, USER_TOKEN,
    get_device_id, GLOBAL_FLASH_STORAGE,
};
use crate::mqtt_client::{MqttClient, MqttConfig, MqttError, QoS};

/// MQTT任务
#[embassy_executor::task]
pub async fn mqtt_task(stack: Stack<'static>) {
    info!("=== MQTT任务启动 ===");

    loop {
        info!("[MQTT] 尝试建立连接...");

        match mqtt_worker(&stack).await {
            Ok(duration) => {
                info!("[MQTT] 会话持续了 {:?}", duration);
            }
            Err(e) => {
                info!("[MQTT] 会话错误: {:?}", e);
            }
        }

        info!("[MQTT] 等待3秒后重试...");
        Timer::after(Duration::from_secs(3)).await;
    }
}

async fn mqtt_worker(stack: &Stack<'static>) -> Result<Duration, MqttError> {
    let start_time = embassy_time::Instant::now();

    // let mut hardware = HARDWARE.lock().await;

    // 建立TCP连接
    let mut rx_buffer = [0u8; 1024];
    let mut tx_buffer = [0u8; 512];
    let mut socket = TcpSocket::new(*stack, &mut rx_buffer, &mut tx_buffer);

    let server_ip: core::net::Ipv4Addr =
        MQTT_BROKER.parse().map_err(|_| MqttError::NetworkError)?;

    socket
        .connect((server_ip, MQTT_PORT))
        .await
        .map_err(|_| MqttError::NetworkError)?;

    let device_id_str = get_device_id();

    let config = MqttConfig::new(device_id_str)
        .with_username(MQTT_USERNAME)
        .with_password(MQTT_PASSWORD)
        .with_keep_alive(30)
        .with_clean_session(true);

    let mut client = MqttClient::new(socket, config);

    // 连接
    if let Err(e) = client.connect().await {
        info!("[MQTT] 连接失败: {:?}", e);
        
        // Turn off the switch when MQTT connection fails
        let mut hardware = HARDWARE.lock().await;
        if let Some(ref mut hw) = *hardware {
            hw.set_state(false);
        }
        drop(hardware);
        *SWITCH_STATE.lock().await = false;
        
        // Reset MQTT connected flag
        *crate::config::MQTT_CONNECTED.lock().await = false;
        
        // Update state to reflect disconnection
        *GLOBAL_STATE.lock().await = DeviceState::WiFiConnected; // Device is still WiFi connected but MQTT failed
        
        return Err(e);
    }
    info!("[MQTT] 连接成功");
    *GLOBAL_STATE.lock().await = DeviceState::MQTTConnected;
    
    // 设置MQTT连接标志，允许启动传感器任务
    *crate::config::MQTT_CONNECTED.lock().await = true;

    // 获取设备信息
    let device_id_str = get_device_id();
    let ip_addr = stack.config_v4().unwrap().address.address();
    let user_token = USER_TOKEN.lock().await;
    let token = match *user_token {
        Some(ref token) => token.clone(),
        None => {
            heapless::String::<256>::new() // 创建一个空的heapless::String
        }
    };

    info!("[MQTT] 获取设备信息: {:?}", device_id_str);

    // 获取BLE地址
    let ble_address = crate::config::BLE_ADDRESS.lock().await;
    let ble_addr_str = if let Some(addr) = *ble_address {
        format!(
            "{}:{}:{}:{}:{}:{}",
            addr[0], addr[1], addr[2], addr[3], addr[4], addr[5]
        )
        .ok()
        .unwrap()
    } else {
        heapless::String::<128>::from("unknown".parse().unwrap())
    };

    // 构建设备注册消息
    let reg_message_str = format!(512; "{{\"device_id\":\"{}\",\"name\":\"vlor-esp32c3\",\"type\":\"esp32c3\",\"ip\":\"{}\", \"token\":\"{}\", \"ble_address\":\"{}\"}}",
        &device_id_str, ip_addr, token, ble_addr_str).ok().unwrap();

    // 发送设备注册消息
    if let Err(e) = client
        .publish(
            "dvc/reg",
            reg_message_str.as_bytes(),
            QoS::AtMostOnce,
            false,
        )
        .await
    {
        info!("[MQTT] 设备注册消息发送失败: {:?}", e);
    } else {
        info!("[MQTT] 设备注册消息已发送");
    }

    // 构建主题
    let device_id_str = get_device_id();
    let ctl_topic_str = format!(32; "{}{}", TOPIC_CTL_PREFIX, &device_id_str)
        .ok()
        .unwrap();
    let ctl_topic = ctl_topic_str.as_str();
    let sta_topic_str = format!(32; "{}{}", TOPIC_STA_PREFIX, &device_id_str)
        .ok()
        .unwrap();
    let sta_topic = sta_topic_str.as_str();
    let heart_topic_str = format!(32; "{}{}", TOPIC_HEART_PREFIX, &device_id_str)
        .ok()
        .unwrap();
    let heart_topic = heart_topic_str.as_str();
    let pong_topic_str = format!(32; "{}{}", TOPIC_PONG_PREFIX, &device_id_str)
        .ok()
        .unwrap();
    let pong_topic = pong_topic_str.as_str();
    // OTA update topic
    let ota_topic_str = format!(32; "dvc/ota/{}", &device_id_str)
        .ok()
        .unwrap();
    let ota_topic = ota_topic_str.as_str();

    // 订阅心跳主题
    if let Err(e) = client.subscribe(heart_topic, QoS::AtMostOnce).await {
        info!("[MQTT] 订阅心跳主题失败: {:?}", e);
    }

    // 订阅控制主题
    info!("[MQTT] 订阅主题: {:?}", ctl_topic.to_string());
    if let Err(e) = client.subscribe(ctl_topic, QoS::AtMostOnce).await {
        info!("[MQTT] 订阅控制主题失败: {:?}", e);
    }

    // 订阅OTA更新主题
    info!("[MQTT] 订阅OTA更新主题: {:?}", ota_topic.to_string());
    if let Err(e) = client.subscribe(ota_topic, QoS::AtMostOnce).await {
        info!("[MQTT] 订阅OTA更新主题失败: {:?}", e);
    }

    // 简化的主循环
    let mut message_count = 0;
    let mut last_publish = embassy_time::Instant::now();
    let mut last_ping = embassy_time::Instant::now();

    // 专用接收缓冲区
    let mut receive_buf = [0u8; 512];

    loop {
        let now = embassy_time::Instant::now();

        // 心跳检查
        if now - last_ping >= Duration::from_secs(10) {
            info!("[MQTT] 发送心跳...");
            match client.keep_alive().await {
                Ok(_) => {
                    last_ping = now;
                    info!("[MQTT] 心跳成功");
                }
                Err(e) => {
                    info!("[MQTT] 心跳失败: {:?}", e);
                    
                    // Turn off the switch when MQTT connection is lost
                    let mut hardware = HARDWARE.lock().await;
                    if let Some(ref mut hw) = *hardware {
                        hw.set_state(false);
                    }
                    drop(hardware);
                    *SWITCH_STATE.lock().await = false;
                    
                    // Reset MQTT connected flag
                    *crate::config::MQTT_CONNECTED.lock().await = false;
                    
                    // Update state to reflect disconnection
                    *GLOBAL_STATE.lock().await = DeviceState::WiFiConnected; // Device is still WiFi connected but MQTT is lost
                    
                    return Ok(start_time.elapsed());
                }
            }
        }

        // 接收消息
        match embassy_time::with_timeout(
            Duration::from_millis(50),
            client.receive(&mut receive_buf),
        )
        .await
        {
            Ok(Ok(Some(message))) => {
                info!(
                    "[MQTT] 收到消息: {} => {:?}",
                    message.topic,
                    str::from_utf8(message.payload)
                );

                // 处理控制消息
                if message.topic == ctl_topic {
                    let mut hardware = HARDWARE.lock().await;

                    let payload = str::from_utf8(message.payload).unwrap_or("0");

                    if payload == "1" {
                        info!("[MQTT] 收到开指令");
                        if let Some(ref mut hw) = *hardware {
                            hw.set_state(true);
                        }
                        *SWITCH_STATE.lock().await = true;

                        // 读取传感器数据（使用全局存储的数据）
                        let sensor_data = *crate::config::SENSOR_DATA.lock().await;
                        
                        let message = if let Some((temperature, humidity)) = sensor_data {
                            format!(512; "{{\"state\":\"on\",\"temperature\":{:.2},\"humidity\":{:.2}}}", 
                                temperature, 
                                humidity
                            ).ok().unwrap()
                        } else {
                            format!(512; "{{\"state\":\"on\"}}").ok().unwrap()
                        };

                        if let Err(e) = client
                            .publish(&sta_topic, message.as_bytes(), QoS::AtMostOnce, false)
                            .await
                        {
                            info!("[MQTT] 发布状态失败: {:?}", e);
                        }
                    } else if payload == "0" {
                        info!("[MQTT] 收到关指令");
                        if let Some(ref mut hw) = *hardware {
                            hw.set_state(false);
                        }
                        *SWITCH_STATE.lock().await = false;

                        // 读取传感器数据（使用全局存储的数据）
                        let sensor_data = *crate::config::SENSOR_DATA.lock().await;
                        
                        let message = if let Some((temperature, humidity)) = sensor_data {
                            format!(512; "{{\"state\":\"off\",\"temperature\":{:.2},\"humidity\":{:.2}}}", 
                                temperature, 
                                humidity
                            ).ok().unwrap()
                        } else {
                            format!(512; "{{\"state\":\"off\"}}").ok().unwrap()
                        };

                        if let Err(e) = client
                            .publish(&sta_topic, message.as_bytes(), QoS::AtMostOnce, false)
                            .await
                        {
                            info!("[MQTT] 发布状态失败: {:?}", e);
                        }
                    }
                }
                // 处理心跳消息
                else if message.topic == heart_topic {
                    if message.payload == b"ping" {
                        info!("[MQTT] 收到心跳ping");

                        match client
                            .publish(&pong_topic, "pong".as_bytes(), QoS::AtMostOnce, false)
                            .await
                        {
                            Ok(_) => info!("[MQTT] 发送心跳pong成功"),
                            Err(e) => info!("[MQTT] 发送心跳pong失败: {:?}", e),
                        }
                    }
                }
                // 处理OTA更新消息
                else if message.topic == ota_topic {
                    info!("[MQTT] 收到OTA更新消息");
                    
                    // Extract verification code from payload
                    let verification_code = match str::from_utf8(message.payload) {
                        Ok(code) => code.trim(),
                        Err(_) => {
                            info!("[MQTT] OTA消息载荷不是有效UTF-8字符串");
                            continue;
                        }
                    };
                    
                    info!("[MQTT] OTA验证代码: {}", verification_code);
                    
                    // Store OTA request in shared state for processing by main loop
                    {
                        let mut ota_request = crate::config::OTA_REQUEST.lock().await;
                        *ota_request = Some(verification_code.to_string());
                    }
                    
                    // Send acknowledgment
                    let ack_message = format!(128; "{{\"status\":\"ota_request_received\",\"device_id\":\"{}\"}}", device_id_str).ok().unwrap();
                    if let Err(e) = client
                        .publish(&sta_topic, ack_message.as_bytes(), QoS::AtMostOnce, false)
                        .await
                    {
                        info!("[MQTT] 发送OTA确认消息失败: {:?}", e);
                    } else {
                        info!("[MQTT] OTA请求已确认");
                    }
                }
            }
            Ok(Err(e)) => {
                info!("[MQTT] 接收错误: {:?}", e);
                
                // Turn off the switch when MQTT connection is lost
                let mut hardware = HARDWARE.lock().await;
                if let Some(ref mut hw) = *hardware {
                    hw.set_state(false);
                }
                drop(hardware);
                *SWITCH_STATE.lock().await = false;
                
                // Reset MQTT connected flag
                *crate::config::MQTT_CONNECTED.lock().await = false;
                
                // Update state to reflect disconnection
                *GLOBAL_STATE.lock().await = DeviceState::WiFiConnected; // Device is still WiFi connected but MQTT is lost
                
                return Ok(start_time.elapsed());
            }
            _ => {}
        }

        // 定期发布状态（每5秒）
        if now - last_publish >= Duration::from_secs(5) {
            message_count += 1;

            // 读取传感器数据（使用全局存储的数据）
            let switch_state = *SWITCH_STATE.lock().await;
            
            // 读取传感器数据（在发布前获取最新数据）
            let sensor_data = *crate::config::SENSOR_DATA.lock().await;
            
            // 构建包含传感器数据的状态消息
            let message = if let Some((temperature, humidity)) = sensor_data {
                format!(512; "{{\"state\":\"{}\",\"temperature\":{:.2},\"humidity\":{:.2}}}", 
                    if switch_state { "on" } else { "off" }, 
                    temperature, 
                    humidity
                ).ok().unwrap()
            } else {
                format!(512; "{{\"state\":\"{}\"}}", 
                    if switch_state { "on" } else { "off" }
                ).ok().unwrap()
            };

            info!("[MQTT] 发布: {:?}", message);

            match client
                .publish(sta_topic, message.as_bytes(), QoS::AtMostOnce, false)
                .await
            {
                Ok(_) => {
                    last_publish = now;
                    info!("[MQTT] 发布成功");
                }
                Err(e) => {
                    info!("[MQTT] 发布失败: {:?}", e);
                }
            }
        }

        // 短暂休眠
        Timer::after(Duration::from_millis(10)).await;
    }
}