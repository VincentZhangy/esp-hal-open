//! Embassy MQTT 客户端示例
//!
//! 使用通用MQTT客户端模块连接和通信

#![no_std]
#![no_main]
extern crate alloc;

use core::net::Ipv4Addr;

use embassy_executor::Spawner;
use embassy_net::{Config, Runner, StackResources, tcp::TcpSocket};
use embassy_time::{Duration, Timer};
use embedded_io_async::Write;
use esp_alloc as _;
use esp_backtrace as _;
use esp_hal::{
    clock::CpuClock,
    interrupt::software::SoftwareInterruptControl,
    ram,
    rng::Rng,
    timer::timg::TimerGroup,
};
use esp_println::{print, println};
use esp_radio::wifi::{
    ModeConfig,
    WifiController,
    WifiDevice,
    WifiEvent,
    WifiStationState,
    sta::StationConfig,
};

// 导入MQTT客户端模块
mod mqtt_client;
use mqtt_client::*;

// 导入格式化工具
mod simple_fmt;
use simple_fmt::FmtError;

esp_bootloader_esp_idf::esp_app_desc!();

// 简化静态分配宏
macro_rules! static_cell {
    ($t:ty, $val:expr) => {{
        static CELL: static_cell::StaticCell<$t> = static_cell::StaticCell::new();
        CELL.init($val)
    }};
}

// 配置信息（使用环境变量）
const SSID: &str = env!("SSID");
const PASSWORD: &str = env!("PASSWORD");
const MQTT_BROKER: &str = env!("MQTT_BROKER");
const MQTT_PORT: u16 = 1883;
const MQTT_USERNAME: &str = env!("MQTT_USERNAME");
const MQTT_PASSWORD: &str = env!("MQTT_PASSWORD");
const TOPIC_PUBLISH: &str = "esp32c3/test/pub";
const TOPIC_SUBSCRIBE: &str = "esp32c3/test/sub";

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    esp_println::logger::init_logger_from_env();
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    // 内存分配器
    esp_alloc::heap_allocator!(#[ram(reclaimed)] size: 64 * 1024);
    esp_alloc::heap_allocator!(size: 36 * 1024);

    // 系统初始化
    let timg0 = TimerGroup::new(peripherals.TIMG0);
    let sw_int = SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    esp_rtos::start(timg0.timer0, sw_int.software_interrupt0);

    // WiFi初始化
    let (controller, interfaces) =
        esp_radio::wifi::new(peripherals.WIFI, Default::default()).unwrap();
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
    spawner.spawn(wifi_connect(controller)).ok();
    spawner.spawn(net_runner(runner)).ok();

    println!("等待网络连接...");

    // 等待网络就绪
    let mut wifi_wait_count = 0;
    while !stack.is_link_up() {
        wifi_wait_count += 1;
        if wifi_wait_count > 20 {
            println!("WiFi连接超时");
        }
        Timer::after(Duration::from_millis(500)).await;
    }

    println!("等待IP地址...");
    let mut ip_wait_count = 0;
    loop {
        if let Some(config) = stack.config_v4() {
            println!("IP地址: {}", config.address);
            break;
        }
        ip_wait_count += 1;
        if ip_wait_count > 20 {
            println!("获取IP地址超时");
        }
        Timer::after(Duration::from_millis(500)).await;
    }

    println!("开始MQTT示例...");

    // 启动MQTT任务
    spawner.spawn(mqtt_robust_task(stack)).ok();

    // 主循环保持运行
    loop {
        Timer::after(Duration::from_secs(1)).await;
    }
}


#[embassy_executor::task]
async fn mqtt_robust_task(stack: embassy_net::Stack<'static>) {
    println!("=== 增强版 MQTT 任务启动 ===");

    loop {
        println!("[ROBUST] 尝试建立连接...");

        match mqtt_robust_worker(&stack).await {
            Ok(duration) => {
                println!("[ROBUST] 会话持续了 {:?}", duration);
            }
            Err(e) => {
                println!("[ROBUST] 会话错误: {:?}", e);
            }
        }

        println!("[ROBUST] 等待 3 秒后重试...");
        Timer::after(Duration::from_secs(3)).await;
    }
}

async fn mqtt_robust_worker(stack: &embassy_net::Stack<'static>) -> Result<Duration, MqttError> {
    let start_time = embassy_time::Instant::now();

    // 1. 建立基础连接（复用 simple 版本的逻辑）
    let mut rx_buffer = [0u8; 1024];
    let mut tx_buffer = [0u8; 512];
    let mut socket = TcpSocket::new(*stack, &mut rx_buffer, &mut tx_buffer);

    let server_ip: Ipv4Addr = MQTT_BROKER.parse()
        .map_err(|_| MqttError::NetworkError)?;

    socket.connect((server_ip, MQTT_PORT)).await
        .map_err(|_| MqttError::NetworkError)?;

    // 2. 使用简单配置
    let config = MqttConfig::new("esp32c3_mqtt_client")
        .with_username(MQTT_USERNAME)
        .with_password(MQTT_PASSWORD)
        .with_keep_alive(30)  // 较短的 keepalive
        .with_clean_session(true);

    let mut client = MqttClient::new(socket, config);

    // 3. 连接
    client.connect().await?;
    println!("[ROBUST] 连接成功");

    // 4. 订阅主题（简单的）
    println!("[ROBUST] 订阅主题...");
    if let Err(e) = client.subscribe(TOPIC_SUBSCRIBE, QoS::AtMostOnce).await {
        println!("[ROBUST] 订阅失败但继续: {:?}", e);
        // 订阅失败不一定断开连接
    }

    // 5. 简化的主循环
    let mut message_count = 0;
    let mut last_publish = embassy_time::Instant::now();
    let mut last_ping = embassy_time::Instant::now();

    // 专用接收缓冲区（避免冲突）
    let mut receive_buf = [0u8; 512];

    loop {
        let now = embassy_time::Instant::now();

        // 5.1 心跳检查（每 10 秒）
        if now - last_ping >= Duration::from_secs(10) {
            println!("[ROBUST] 发送心跳...");
            match client.keep_alive().await {
                Ok(_) => {
                    last_ping = now;
                    println!("[ROBUST] 心跳成功");
                }
                Err(e) => {
                    println!("[ROBUST] 心跳失败: {:?}", e);
                    return Ok(start_time.elapsed());
                }
            }
        }

        // 5.2 接收消息（非阻塞，短时间等待）
        match embassy_time::with_timeout(
            Duration::from_millis(50),  // 很短的时间
            client.receive(&mut receive_buf)
        ).await {
            Ok(Ok(Some(message))) => {
                println!("[ROBUST] 收到消息: {} => {:?}", message.topic, str::from_utf8(message.payload));
                // 简单处理，不清空缓冲区（由下一次接收覆盖）
            }
            Ok(Err(e)) => {
                println!("[ROBUST] 接收错误: {:?}", e);
                return Ok(start_time.elapsed());
            }
            _ => {
                // 超时或没有消息，正常
            }
        }

        // 5.3 发布消息（每 15 秒）
        if now - last_publish >= Duration::from_secs(15) {
            message_count += 1;

            // 使用最简单的消息，避免格式化问题
            let message = fmt_static!(32, "Msg #{}", message_count).ok().unwrap();
            println!("[ROBUST] 发布: {:?}", core::str::from_utf8(message));

            match client.publish(
                TOPIC_PUBLISH,
                message,
                QoS::AtMostOnce,  // 最低 QoS，避免阻塞
                false,
            ).await {
                Ok(_) => {
                    last_publish = now;
                    println!("[ROBUST] 发布成功");
                }
                Err(e) => {
                    println!("[ROBUST] 发布失败: {:?}", e);
                    // 发布失败不一定断开，继续尝试
                }
            }
        }

        // 5.4 短暂休眠
        Timer::after(Duration::from_millis(20)).await;
    }
}

/// WiFi连接任务
#[embassy_executor::task]
async fn wifi_connect(mut controller: WifiController<'static>) {
    println!("启动WiFi连接");

    loop {
        match esp_radio::wifi::station_state() {
            WifiStationState::Connected => {
                controller
                    .wait_for_event(WifiEvent::StationDisconnected)
                    .await;
                Timer::after(Duration::from_millis(5000)).await
            }
            _ => {}
        }

        if !matches!(controller.is_started(), Ok(true)) {
            let station_config = ModeConfig::Station(
                StationConfig::default()
                    .with_ssid(SSID.into())
                    .with_password(PASSWORD.into()),
            );
            controller.set_config(&station_config).unwrap();
            controller.start_async().await.unwrap();
        }

        match controller.connect_async().await {
            Ok(_) => println!("WiFi连接成功"),
            Err(e) => {
                println!("WiFi连接失败: {:?}", e);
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
