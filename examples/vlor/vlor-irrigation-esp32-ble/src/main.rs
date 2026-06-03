//! 最简单的 BLE Wi-Fi 配网

#![no_std]
#![no_main]

use core::str::from_utf8;
use embassy_executor::Spawner;
use embassy_time::Timer;
use esp_alloc as _;
use esp_backtrace as _;
use esp_hal::{
    clock::CpuClock,
    interrupt::software::SoftwareInterruptControl,
    timer::timg::TimerGroup,
};
use esp_radio::ble::controller::BleConnector;
use log::info;
use trouble_host::prelude::*;

esp_bootloader_esp_idf::esp_app_desc!();

#[gatt_server]
struct WifiConfigServer {
    wifi_service: WifiConfigService,
}

#[gatt_service(uuid = "4a980000-1cc4-e7c1-c757-f1267dd021e8")]
struct WifiConfigService {
    #[characteristic(uuid = "4a980001-1cc4-e7c1-c757-f1267dd021e8", write)]
    ssid: heapless::Vec<u8, 32>,
    #[characteristic(uuid = "4a980002-1cc4-e7c1-c757-f1267dd021e8", write)]
    password: heapless::Vec<u8, 64>,
    #[characteristic(uuid = "4a980003-1cc4-e7c1-c757-f1267dd021e8", write)]
    submit: u8,
}

#[esp_rtos::main]
async fn main(_s: Spawner) {
    esp_println::logger::init_logger_from_env();
    info!("Simple BLE Wi-Fi Provisioning");

    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    esp_alloc::heap_allocator!(size: 64 * 1024);

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    let sw_int = SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    esp_rtos::start(timg0.timer0, sw_int.software_interrupt0);

    // 初始化 BLE
    let bluetooth = peripherals.BT;
    let connector = BleConnector::new(bluetooth, Default::default()).unwrap();
    let controller: ExternalController<_, 1> = ExternalController::new(connector);

    let address: Address = Address::random([0xFF, 0x88, 0x77, 0x66, 0x55, 0x44]);
    info!("BLE Address: {:?}", address);

    // 明确指定所有泛型参数
    let mut resources: HostResources<DefaultPacketPool, 1, 2> = HostResources::new();
    let stack = trouble_host::new(controller, &mut resources).set_random_address(address);
    let Host { mut peripheral, mut runner, .. } = stack.build();

    let server = WifiConfigServer::new_with_config(GapConfig::Peripheral(PeripheralConfig {
        name: "VLOR-ESP32-WiFi",
        appearance: &appearance::power_device::GENERIC_POWER_DEVICE,
    })).unwrap();

    // 直接在一个 async 块中处理所有逻辑
    let _ = embassy_futures::join::join(
        async {
            loop {
                if let Err(e) = runner.run().await {
                    info!("BLE error: {:?}", e);
                    Timer::after_secs(1).await;
                }
            }
        },
        async {
            loop {
                info!("Advertising...");

                // 广告
                let mut advertiser_data = [0; 31];
                let len = AdStructure::encode_slice(
                    &[
                        AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
                        AdStructure::CompleteLocalName("VLOR-WiFi-Setup".as_bytes()),
                    ],
                    &mut advertiser_data[..],
                ).unwrap();

                let advertiser = peripheral.advertise(
                    &Default::default(),
                    Advertisement::ConnectableScannableUndirected {
                        adv_data: &advertiser_data[..len],
                        scan_data: &[],
                    },
                ).await.unwrap();

                info!("Waiting for connection...");
                let conn = advertiser.accept().await.unwrap().with_attribute_server(&server).unwrap();
                info!("Connected!");

                // 处理连接
                let wifi_service = &server.wifi_service;

                loop {
                    match conn.next().await {
                        GattConnectionEvent::Disconnected { reason } => {
                            info!("Disconnected: {:?}", reason);
                            break;
                        }
                        GattConnectionEvent::Gatt { event } => {
                            match &event {
                                GattEvent::Write(event) => {
                                    if event.handle() == wifi_service.ssid.handle {
                                        if let Ok(ssid) = from_utf8(event.data()) {
                                            info!("Got SSID: {}", ssid);
                                        }
                                    } else if event.handle() == wifi_service.password.handle {
                                        if let Ok(password) = from_utf8(event.data()) {
                                            info!("Got Password: {}", password);
                                        }
                                    }
                                }
                                _ => {}
                            }
                            if let Ok(reply) = event.accept() {
                                let _ = reply.send().await;
                            }
                        }
                        _ => {}
                    }
                }

                Timer::after_secs(1).await;
            }
        }
    ).await;
}