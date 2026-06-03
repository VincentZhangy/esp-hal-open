//! SHT40传感器模块

use esp_hal::{
    i2c::master::I2c,
    Async,
};
use embassy_time::Delay;
use sht4x::{Sht4x, Precision};
use log::info;

/// SHT40传感器管理器
pub struct Sht40Sensor {
    sht40: Sht4x<I2c<'static, Async>, Delay>,
}

impl Sht40Sensor {
    /// 创建新的SHT40传感器实例
    pub fn new(i2c: I2c<'static, Async>) -> Self {
        let sht40 = Sht4x::new(i2c);
        Self { sht40 }
    }

    /// 读取温度和湿度
    pub fn read_temperature_humidity(&mut self) -> Result<(f32, f32), &'static str> {
        let mut delay = Delay;
        // Perform measurement with high precision
        match self.sht40.measure(Precision::High, &mut delay) {
            Ok(measurement) => {
                // Convert to floating point values
                let temperature = measurement.temperature_celsius().to_num::<f32>();
                let humidity = measurement.humidity_percent().to_num::<f32>();
                
                info!("SHT40读取: 温度={:.2}°C, 湿度={:.2}%", temperature, humidity);
                
                Ok((temperature, humidity))
            }
            Err(e) => {
                info!("SHT40读取错误: {:?}", e);
                Err("SHT40读取失败")
            }
        }
    }
}

// 传感器读取任务
#[embassy_executor::task]
pub async fn sensor_reading_task(
    i2c: I2c<'static, Async>,
) {
    use embassy_time::{Duration, Timer};
    use log::info;

    let mut sht40_sensor = Sht40Sensor::new(i2c);
    let mut consecutive_failures = 0;
    let mut current_interval = Duration::from_secs(1); // 初始间隔1秒

    loop {
        match sht40_sensor.read_temperature_humidity() {
            Ok((temperature, humidity)) => {
                info!("传感器读取: 温度={:.2}°C, 湿度={:.2}%", temperature, humidity);

                // 更新全局传感器数据
                {
                    let mut sensor_data = crate::config::SENSOR_DATA.lock().await;
                    *sensor_data = Some((temperature, humidity));
                }

                // 读取成功，重置失败计数
                consecutive_failures = 0;
                
                // 如果之前是长间隔且读取成功，可考虑缩短间隔
                if current_interval != Duration::from_secs(1) {
                    current_interval = Duration::from_secs(1);
                }
            }
            Err(e) => {
                consecutive_failures += 1;
                info!("传感器读取失败 {}: {}", consecutive_failures, e);

                // 根据连续失败次数调整读取间隔
                if consecutive_failures >= 100 {
                    current_interval = Duration::from_secs(60); // 失败100次后，改为60秒读取一次
                    info!("连续失败100次，调整读取间隔为60秒");
                } else if consecutive_failures >= 10 {
                    current_interval = Duration::from_secs(10); // 失败10次后，改为10秒读取一次
                    info!("连续失败10次，调整读取间隔为10秒");
                }

                // 更新全局传感器数据为None表示读取失败
                let mut sensor_data = crate::config::SENSOR_DATA.lock().await;
                *sensor_data = None;
            }
        }

        // 使用当前间隔进行延时
        Timer::after(current_interval).await;
    }
}