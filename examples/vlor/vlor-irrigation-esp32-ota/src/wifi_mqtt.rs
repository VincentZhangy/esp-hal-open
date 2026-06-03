//! WiFi模块
use alloc::string::String;
use embassy_executor::Spawner;
use embassy_net::{Config, Runner, StackResources};
use embassy_time::{Duration, Timer};
use log::info;
use esp_alloc as _;
use esp_backtrace as _;
use esp_hal::rng::Rng;
use esp_radio::wifi::{
    ModeConfig, WifiController, WifiDevice, WifiEvent, WifiStationState, sta::StationConfig,
};

use crate::config::{DeviceState, GLOBAL_STATE, HARDWARE, SWITCH_STATE};
use crate::mqtt;

// 简化静态分配宏
macro_rules! static_cell {
    ($t:ty, $val:expr) => {{
        static CELL: static_cell::StaticCell<$t> = static_cell::StaticCell::new();
        CELL.init($val)
    }};
}

/// WiFi任务
pub async fn wifi_task(
    spawner: Spawner,
    wifi_peripheral: esp_hal::peripherals::WIFI<'static>,
    ssid: String,
    password: String,
) -> Result<(), &'static str> {
    info!("开始WiFi任务");
    info!("SSID: {}", ssid);

    // WiFi初始化
    let (controller, interfaces) =
        esp_radio::wifi::new(wifi_peripheral, Default::default()).unwrap();
    let wifi_interface = interfaces.station;

    // 网络栈配置
    let config = Config::dhcpv4(Default::default());
    let rng = Rng::new();
    let seed = (rng.random() as u64) << 32 | rng.random() as u64;

    let (stack, runner) = embassy_net::new(
        wifi_interface,
        config,
        static_cell!(StackResources<3>, StackResources::<3>::new()),
        seed,
    );

    // 启动网络任务
    spawner
        .spawn(wifi_connect(controller, ssid, password))
        .unwrap();
    spawner.spawn(net_runner(runner)).ok();

    info!("等待网络连接...");

    // 等待网络就绪
    let mut wifi_wait_count = 0;
    while !stack.is_link_up() {
        wifi_wait_count += 1;
        if wifi_wait_count > 30 {
            info!("WiFi连接超时");
            // return Err("WiFi连接超时");
            Timer::after(Duration::from_millis(3000)).await;
        }
        Timer::after(Duration::from_millis(1000)).await;
    }

    info!("等待IP地址...");
    let mut ip_wait_count = 0;
    loop {
        if let Some(config) = stack.config_v4() {
            info!("IP地址: {}", config.address);
            break;
        }
        ip_wait_count += 1;
        if ip_wait_count > 20 {
            info!("获取IP地址超时");
            Timer::after(Duration::from_millis(3000)).await;
            // return Err("获取IP地址超时");
        }
        Timer::after(Duration::from_millis(500)).await;
    }

    info!("WiFi连接成功");
    *GLOBAL_STATE.lock().await = DeviceState::WiFiConnected;

    // 启动MQTT任务
    spawner.spawn(mqtt::mqtt_task(stack)).unwrap();

    // 主循环保持运行并监控连接状态
    loop {
        // 检查全局状态,如果需要退出则返回
        let current_state = *GLOBAL_STATE.lock().await;
        match current_state {
            DeviceState::Error(_) => {
                info!("检测到错误状态，退出WiFi任务");
                return Ok(());
            }
            DeviceState::WiFiConnecting => {
                // If we're in WiFi connecting state, continue the loop
                // This allows the wifi_connect task to handle reconnection
                info!("WiFi连接中...");
            }
            _ => {
                // 继续运行
            }
        }
        Timer::after(Duration::from_secs(1)).await;
    }
}

/// WiFi连接任务
#[embassy_executor::task]
async fn wifi_connect(mut controller: WifiController<'static>, ssid: String, password: String) {
    info!("启动WiFi连接");

    loop {
        match esp_radio::wifi::station_state() {
            WifiStationState::Connected => {
                info!("WiFi已连接");
                // Wait for disconnection event
                controller
                    .wait_for_event(WifiEvent::StationDisconnected)
                    .await;
                info!("WiFi断开连接");
                // Update state to show disconnection
                *GLOBAL_STATE.lock().await = DeviceState::WiFiConnecting;
                
                // Turn off the switch when WiFi is lost
                let mut hardware = HARDWARE.lock().await;
                if let Some(ref mut hw) = *hardware {
                    hw.set_state(false);
                }
                drop(hardware);
                *SWITCH_STATE.lock().await = false;
                
                Timer::after(Duration::from_millis(1000)).await; // Brief delay before reconnection attempt
            }
            _ => {}
        }

        if !matches!(controller.is_started(), Ok(true)) {
            info!("配置WiFi连接: SSID={}", ssid);
            let station_config = ModeConfig::Station(
                StationConfig::default()
                    .with_ssid(ssid.clone().into())
                    .with_password(password.clone().into()),
            );
            if let Err(e) = controller.set_config(&station_config) {
                info!("WiFi配置失败: {:?}", e);
                // 更新全局状态以反映错误
                *GLOBAL_STATE.lock().await = DeviceState::Error("WiFi配置失败");
                Timer::after(Duration::from_millis(5000)).await;
                continue;
            }
            if let Err(e) = controller.start_async().await {
                info!("WiFi启动失败: {:?}", e);
                // 更新全局状态以反映错误
                *GLOBAL_STATE.lock().await = DeviceState::Error("WiFi启动失败");
                Timer::after(Duration::from_millis(5000)).await;
                continue;
            }
        }

        match controller.connect_async().await {
            Ok(_) => {
                info!("WiFi连接成功");
                *GLOBAL_STATE.lock().await = DeviceState::WiFiConnected;
                // 连接成功后不需要做任何事情，因为主任务会检测到网络状态
            }
            Err(e) => {
                info!("WiFi连接失败: {:?}", e);
                // Update state to show we're still trying to connect
                *GLOBAL_STATE.lock().await = DeviceState::WiFiConnecting;
                Timer::after(Duration::from_millis(5000)).await
            }
        }
    }
}

/// 网络运行任务
#[embassy_executor::task]
async fn net_runner(mut runner: Runner<'static, WifiDevice<'static>>) {
    runner.run().await
}