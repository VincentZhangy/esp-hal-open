//! Sensor Actor v3.2 - 简化版本，参考正常工作代码
//!
//! 修复点:
//! 1. 直接在任务中持有 Sht4x 实例
//! 2. 使用同步方式读取传感器（与正常工作版本一致）
//! 3. 保持原有的状态机和错误处理机制

use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_time::{Delay, Duration, Instant, Timer, Ticker};
use esp_hal::i2c::master::I2c;
use log::{debug, error, info, warn};
use sht4x::{Precision, Sht4x};

use crate::actor_core::actor_system::Actor;
use crate::actor_core::events::{
    EventBus, EventPayload, Priority, SensorState, SystemEvent,
};
use crate::actor_core::topics::{Subscriber, Topic};

// ========== 配置常量 ==========
const SAMPLE_INTERVAL_NORMAL: Duration = Duration::from_secs(5);
const SAMPLE_INTERVAL_LOW_POWER: Duration = Duration::from_secs(60);

const MAX_CONSECUTIVE_ERRORS: u32 = 3;
const ERROR_BACKOFF_BASE_MS: u64 = 2000;
const ERROR_BACKOFF_MAX_MS: u64 = 60000;

pub struct SensorActor {
    i2c: I2c<'static, esp_hal::Async>,
    receiver: crate::actor_core::events::EventReceiver,
    sensor_id: u8,
}

impl SensorActor {
    pub fn new(
        i2c: I2c<'static, esp_hal::Async>,
        receiver: crate::actor_core::events::EventReceiver,
        sensor_id: u8,
    ) -> Self {
        Self { i2c, receiver, sensor_id }
    }
}

impl Actor for SensorActor {
    const NAME: &'static str = "SensorActor";

    fn run(self, event_bus: &'static EventBus, spawner: Spawner) -> Result<(), &'static str> {
        info!("[SensorActor] Starting v3.2 (id={})", self.sensor_id);
        spawner.spawn(sensor_actor_task_v3_2(
            self.i2c,
            self.receiver,
            self.sensor_id,
            event_bus,
        ).unwrap());
        Ok(())
    }
}

enum SensorRunState {
    Running,
    Backoff { remaining_errors: u32 },
    Suspended,
    /// 深度暂停：传感器持续失败，停止采样直到模式切换
    DeepSuspended,
}

#[embassy_executor::task]
async fn sensor_actor_task_v3_2(
    i2c: I2c<'static, esp_hal::Async>,
    receiver: crate::actor_core::events::EventReceiver,
    sensor_id: u8,
    event_bus: &'static EventBus,
) {
    info!("[SensorActor] Entering main loop");

    // 创建传感器实例（与正常工作版本一致）
    let mut sht40_sensor = Sht4x::new(i2c);
    info!("[SensorActor] SHT4X sensor created");

    let mut state = SensorRunState::Running;
    let mut current_interval = SAMPLE_INTERVAL_NORMAL;
    let mut ticker = Ticker::every(current_interval);

    Timer::after(Duration::from_millis(500)).await;

    loop {
        let res = match &state {
            SensorRunState::Backoff { remaining_errors } => {
                let exponent = (*remaining_errors).min(5);
                let delay_ms = (ERROR_BACKOFF_BASE_MS * (1 << exponent)).min(ERROR_BACKOFF_MAX_MS);

                select(receiver.recv(), Timer::after(Duration::from_millis(delay_ms))).await
            }
            // 暂停状态下，只监听事件，不执行采样
            SensorRunState::Suspended | SensorRunState::DeepSuspended => {
                let event = receiver.recv().await;
                Either::First(event)
            }
            SensorRunState::Running => {
                select(receiver.recv(), ticker.next()).await
            }
        };

        match res {
            Either::First(event) => {
                if let Topic::DeviceMode = event.topic {
                    if let EventPayload::ModeChanged { policy, from, to, .. } = event.payload {
                        info!("[SensorActor] Mode: {:?} -> {:?} (Policy: {:?})", from, to, policy.sensor);

                        match policy.sensor {
                            SensorState::Active => {
                                // 从深度暂停恢复时，重置错误计数
                                state = SensorRunState::Running;
                                current_interval = SAMPLE_INTERVAL_NORMAL;
                                ticker = Ticker::every(current_interval);
                            }
                            SensorState::LowFreq => {
                                state = SensorRunState::Running;
                                current_interval = SAMPLE_INTERVAL_LOW_POWER;
                                ticker = Ticker::every(current_interval);
                            }
                            SensorState::Suspended => {
                                state = SensorRunState::Suspended;
                            }
                        }
                    }
                } else {
                    // 在深度暂停状态下，仍然处理其他事件（如 MQTT 消息转发）
                    // 但当前 SensorActor 只关心 DeviceMode 事件
                }
            }
            Either::Second(_) => {
                match state {
                    SensorRunState::Suspended | SensorRunState::DeepSuspended => {
                        // 在暂停状态下，不执行任何操作，等待事件唤醒
                        continue;
                    }
                    SensorRunState::Backoff { .. } => {
                        info!("[SensorActor] Backoff period ended, attempting recovery");
                        state = SensorRunState::Running;
                        ticker = Ticker::every(current_interval);
                        continue;
                    }
                    SensorRunState::Running => {
                        // 读取传感器数据（同步调用，与正常工作版本一致）
                        let mut delay = Delay;
                        match sht40_sensor.measure(Precision::High, &mut delay) {
                            Ok(measurement) => {
                                let temperature = measurement.temperature_celsius().to_num::<f32>();
                                let humidity = measurement.humidity_percent().to_num::<f32>();

                                if let SensorRunState::Backoff { .. } = state {
                                    info!("[SensorActor] Recovery successful!");
                                }
                                state = SensorRunState::Running;

                                if let Err(_e) = publish_sensor_data(event_bus, sensor_id, temperature, humidity).await {
                                    warn!("[SensorActor] Publish failed");
                                }
                                debug!("[SensorActor] Sample OK: T={:.2}, H={:.2}", temperature, humidity);
                            }
                            Err(e) => {
                                warn!("[SensorActor] Sample failed: {:?}", e);

                                match &state {
                                    SensorRunState::Running => {
                                        state = SensorRunState::Backoff { remaining_errors: 1 };
                                    }
                                    SensorRunState::Backoff { remaining_errors } => {
                                        let next_errors = remaining_errors + 1;
                                        if next_errors >= MAX_CONSECUTIVE_ERRORS {
                                            error!("[SensorActor] Critical failure threshold reached, entering deep suspend!");
                                            // 🔑 关键修复：进入深度暂停，停止无意义的重试
                                            // 这样 MQTT 等其它 Actor 可以正常工作
                                            state = SensorRunState::DeepSuspended;
                                        } else {
                                            state = SensorRunState::Backoff { remaining_errors: next_errors };
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn publish_sensor_data(
    event_bus: &'static EventBus,
    sensor_id: u8,
    temperature: f32,
    humidity: f32,
) -> Result<(), &'static str> {
    let event = SystemEvent {
        topic: Topic::SensorData,
        source: Subscriber::SensorActor,
        priority: Priority::Normal,
        payload: EventPayload::SensorData {
            sensor_id,
            temperature: Some(temperature),
            humidity: Some(humidity),
            timestamp: Instant::now().as_millis(),
        },
        callback_id: None,
    };

    event_bus.publish(Topic::SensorData, event).await;
    Ok(())
}
