//! BLE配网模块 - 基于你提供的可运行代码

use core::str::from_utf8;
use embassy_futures::select::Either;


use embassy_time::{Duration, Timer};
use esp_alloc as _;
use esp_backtrace as _;
use esp_radio::ble::controller::BleConnector;
use log::info;
use trouble_host::prelude::*;

use crate::config::{DeviceState, GLOBAL_STATE, USER_TOKEN, WIFI_CREDENTIALS};



#[gatt_server]
pub struct WifiConfigServer {
    wifi_service: WifiConfigService,
}

#[gatt_service(uuid = "4a980000-1cc4-e7c1-c757-f1267dd021e8")]
struct WifiConfigService {
    #[characteristic(uuid = "4a980001-1cc4-e7c1-c757-f1267dd021e8", write)]
    ssid: heapless::Vec<u8, 32>,
    #[characteristic(uuid = "4a980002-1cc4-e7c1-c757-f1267dd021e8", write)]
    password: heapless::Vec<u8, 64>,
    #[characteristic(uuid = "4a980003-1cc4-e7c1-c757-f1267dd021e8", write)]
    token: heapless::Vec<u8, 128>,
    #[characteristic(uuid = "4a980004-1cc4-e7c1-c757-f1267dd021e8", write)]
    submit: u8,
}



/// BLE配网任务
pub async fn ble_provisioning_task(
    bluetooth: esp_hal::peripherals::BT<'_>,
) -> Result<(), &'static str> {
    info!("开始BLE配网");

    // Get hardware controller to control the LED
    let mut hardware_guard = crate::config::HARDWARE.lock().await;
    let hardware_controller = hardware_guard.as_mut().unwrap();

    let connector = BleConnector::new(bluetooth, Default::default()).unwrap();
    let controller: ExternalController<_, 1> = ExternalController::new(connector);

    // Generate unique BLE address based on device's MAC address to ensure uniqueness
    let mac = esp_hal::efuse::Efuse::mac_address();
    let unique_address = [
        0xFF, 0x88, mac[3], // Use parts of the MAC address to ensure uniqueness
        mac[4], mac[5], 0x44,
    ];
    let address: Address = Address::random(unique_address);
    info!("BLE地址: {:?}", address);

    // Store the BLE address for use in MQTT messages
    *crate::config::BLE_ADDRESS.lock().await = Some(unique_address);

    let mut resources: HostResources<DefaultPacketPool, 1, 2> = HostResources::new();
    let stack = trouble_host::new(controller, &mut resources).set_random_address(address);
    let Host {
        mut peripheral,
        mut runner,
        ..
    } = stack.build();

    let server = WifiConfigServer::new_with_config(GapConfig::Peripheral(PeripheralConfig {
        name: "VLOR-ESP32-WiFi",
        appearance: &appearance::power_device::GENERIC_POWER_DEVICE,
    }))?;

    // 运行BLE
    let result = embassy_futures::select::select(
        async {
            loop {
                if let Err(e) = runner.run().await {
                    info!("BLE错误: {:?}", e);
                    Timer::after_secs(1).await;
                }
            }
        },
        async {
            let mut provisioning_finished = false;
            while !provisioning_finished {
                info!("正在广播BLE...");

                // Start advertising
                let mut advertiser_data = [0; 31];
                let len = AdStructure::encode_slice(
                    &[
                        AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
                        AdStructure::CompleteLocalName("VLOR-WiFi-Setup".as_bytes()),
                    ],
                    &mut advertiser_data[..],
                )
                .unwrap();

                let advertiser = peripheral
                    .advertise(
                        &Default::default(),
                        Advertisement::ConnectableScannableUndirected {
                            adv_data: &advertiser_data[..len],
                            scan_data: &[],
                        },
                    )
                    .await
                    .unwrap();

                info!("等待连接...");
                
                // Wait for connection with continuous LED blinking
                // Use embassy's select to handle connection and LED blinking
                let conn = {
                    match embassy_futures::select::select(
                        advertiser.accept(),
                        async {
                            // LED blinking loop
                            loop {
                                hardware_controller.set_led_state(true);  // Turn LED on
                                Timer::after(Duration::from_millis(100)).await;
                                hardware_controller.set_led_state(false); // Turn LED off
                                Timer::after(Duration::from_millis(400)).await; // Shorter off period for faster blinking
                            }
                        }
                    ).await {
                        Either::First(connection) => connection.unwrap(),
                        Either::Second(_) => unreachable!(), // The LED task should never complete
                    }
                };
                
                // Turn off LED once connected
                hardware_controller.set_led_state(false);

                let conn = conn.with_attribute_server(&server).unwrap();
                info!("已连接!");

                // 处理连接
                let wifi_service = &server.wifi_service;
                let mut credentials_received = false;
                let mut ssid_received = false;
                let mut password_received = false;
                let mut token_received = false;

                // During connection handling, continue blinking LED
                loop {
                    // Use embassy's select to handle both BLE events and LED blinking
                    let event_result = embassy_futures::select::select(
                        conn.next(),
                        async {
                            // Brief LED flash to indicate activity
                            hardware_controller.set_led_state(true);
                            Timer::after(Duration::from_millis(300)).await;
                            hardware_controller.set_led_state(false);
                            Timer::after(Duration::from_millis(700)).await;
                        }
                    ).await;

                    match event_result {
                        Either::First(ble_event) => {
                            match ble_event {
                                GattConnectionEvent::Disconnected { reason } => {
                                    info!("断开连接: {:?}", reason);
                                    break;
                                }
                                GattConnectionEvent::Gatt { event } => {
                                    match &event {
                                        GattEvent::Write(event) => {
                                            if event.handle() == wifi_service.ssid.handle {
                                                if let Ok(ssid) = from_utf8(event.data()) {
                                                    info!("收到SSID: {}", ssid);
                                                    let mut credentials = WIFI_CREDENTIALS.lock().await;
                                                    if let Some((ref mut stored_ssid, _)) = *credentials {
                                                        if !ssid_received {
                                                            stored_ssid.clear();
                                                            ssid_received = true;
                                                        }
                                                        stored_ssid.push_str(ssid).unwrap();
                                                    } else {
                                                        ssid_received = true;
                                                        let mut new_ssid = heapless::String::new();
                                                        new_ssid.push_str(ssid).unwrap();
                                                        let new_pass = heapless::String::new();
                                                        *credentials = Some((new_ssid, new_pass));
                                                    }
                                                }
                                            } else if event.handle() == wifi_service.password.handle {
                                                if let Ok(password) = from_utf8(event.data()) {
                                                    info!("收到密码");
                                                    let mut credentials = WIFI_CREDENTIALS.lock().await;
                                                    if let Some((_, ref mut stored_pass)) = *credentials {
                                                        if !password_received {
                                                            stored_pass.clear();
                                                            password_received = true;
                                                        }
                                                        stored_pass.push_str(password).unwrap();
                                                    }
                                                }
                                            } else if event.handle() == wifi_service.token.handle {
                                                if let Ok(token) = from_utf8(event.data()) {
                                                    info!("收到token");
                                                    info!("token: {}", token);
                                                    let mut user_token = USER_TOKEN.lock().await;
                                                    if let Some(ref mut stored_token) = *user_token {
                                                        if !token_received {
                                                            stored_token.clear();
                                                            token_received = true;
                                                        }
                                                        stored_token.push_str(token).unwrap();
                                                    } else {
                                                        token_received = true;
                                                        let mut new_token = heapless::String::new();
                                                        new_token.push_str(token).unwrap();
                                                        *user_token = Some(new_token);
                                                    }
                                                }
                                            } else if event.handle() == wifi_service.submit.handle {
                                                if event.data()[0] == 1 {
                                                    info!("收到提交指令");

                                                    // 验证凭据
                                                    let credentials = WIFI_CREDENTIALS.lock().await;
                                                    if let Some((ref ssid, ref password)) = *credentials {
                                                        if !ssid.is_empty()
                                                            && !password.is_empty()
                                                            && check_user_token().await
                                                        {
                                                            info!("WiFi凭据有效，准备连接WiFi");

                                                            // 设置标志表示凭据是从BLE接收到的，需要保存到Flash
                                                            *crate::config::JUST_RECEIVED_CREDENTIALS_FROM_BLE
                                                                .lock()
                                                                .await = true;
                                                            info!("WiFi凭据已接收，将由主任务保存到Flash");

                                                            *GLOBAL_STATE.lock().await =
                                                                DeviceState::WiFiConnecting;
                                                            info!("已设置WiFiConnecting状态");
                                                            // 设置标志以退出循环
                                                            credentials_received = true;
                                                            ()
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        _ => {
                                            info!("处理BLE事件");
                                        }
                                    }
                                    if let Ok(reply) = event.accept() {
                                        info!("发送BLE回复");
                                        let _ = reply.send().await;
                                    }
                                }
                                _ => {
                                    info!("处理BLE连接");
                                }
                            }
                        }
                        Either::Second(_) => {
                            // LED blink completed, continue to process events
                        }
                    }
                    
                    info!("正在处理BLE连接");

                    if credentials_received {
                        info!("配网完成");
                        provisioning_finished = true;
                        break;
                    }
                }

                // 如果配网完成，退出整个BLE任务
                if provisioning_finished {
                    info!("BLE配网任务完成，退出");
                    break;
                }

                Timer::after_secs(1).await;
            }
        },
    )
    .await;

    // Release hardware guard before returning
    drop(hardware_guard);

    match result {
        Either::First(_) => info!("任务1先完成"),
        Either::Second(_) => info!("任务2先完成"),
    }

    info!("BLE已关闭");

    Ok(())
}

pub async fn check_user_token() -> bool {
    let user_token = USER_TOKEN.lock().await;
    if let Some(ref token) = *user_token {
        if !token.is_empty() {
            return true;
        }
    }
    false
}