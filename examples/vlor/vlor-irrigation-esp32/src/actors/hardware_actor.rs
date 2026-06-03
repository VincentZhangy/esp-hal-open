//! Hardware Actor - GPIO 控制模块

use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::gpio::{AnyPin, Level, Output, OutputConfig};
use heapless::Vec as HVec;
use log::{debug, info, warn};

use crate::actor_core::actor_system::Actor;
use crate::actor_core::events::{
    EventBus, EventPayload, Priority, SystemEvent, MAX_RAW_PAYLOAD_SIZE,
};
use crate::actor_core::topics::{Subscriber, Topic};
// ========== Actor 定义 ==========

pub struct HardwareActor {
    led_pin: Output<'static>,
    switch_pin: Output<'static>,
    receiver: crate::actor_core::events::EventReceiver,
    logical_state: bool,
}

impl HardwareActor {
    #[inline]
    pub fn new(
        led_pin: AnyPin<'static>,
        switch_pin: AnyPin<'static>,
        receiver: crate::actor_core::events::EventReceiver,
    ) -> Self {
        let led_pin = Output::new(led_pin, Level::High, OutputConfig::default());
        let switch_pin = Output::new(switch_pin, Level::Low, OutputConfig::default());

        Self {
            led_pin,
            switch_pin,
            receiver,
            logical_state: false,
        }
    }

    #[inline]
    fn set_output(&mut self, state: bool) {
        if state {
            self.led_pin.set_low();
            self.switch_pin.set_high();
        } else {
            self.led_pin.set_high();
            self.switch_pin.set_low();
        }
        self.logical_state = state;
        info!(
            "[HardwareActor] Output set to: {}",
            if state { "ON" } else { "OFF" }
        );
    }

    /// 🔑 修正：直接操作引脚，不移动所有权
    #[inline]
    fn set_led(&mut self, on: bool) {
        if on {
            self.led_pin.set_low();
        } else {
            self.led_pin.set_high();
        }
    }

    #[inline]
    fn toggle(&mut self) -> bool {
        let new_state = !self.logical_state;
        self.set_output(new_state);
        new_state
    }
}

impl Actor for HardwareActor {
    const NAME: &'static str = "HardwareActor";

    fn run(mut self, event_bus: &'static EventBus, spawner: Spawner) -> Result<(), &'static str> {
        info!("[HardwareActor] Starting...");

        self.set_output(false);

        spawner.spawn(hardware_actor_task(self, event_bus).unwrap());

        Ok(())
    }
}

// ========== 主任务入口 ==========

#[embassy_executor::task]
async fn hardware_actor_task(mut actor: HardwareActor, event_bus: &'static EventBus) {
    info!("[HardwareActor] Running event loop");

    // 广播初始状态
    notify_hardware_status(event_bus, actor.logical_state).await;

    // 🔑 LED 闪烁状态跟踪（用于配网/OTA 等模式）
    let mut led_blink_enabled = false;
    let mut led_state = false;
    let _last_blink_at = Instant::now();
    let mut blink_interval = Duration::from_millis(500); // 默认 500ms

    loop {
        // 🔑 使用 select 返回 Either，直接 match 处理
        match select(
            // 分支 1: 接收 EventBus 消息
            actor.receiver.recv(),
            // 分支 2: LED 闪烁定时器
            async {
                if led_blink_enabled {
                    Timer::after(blink_interval).await;
                } else {
                    Timer::after(Duration::from_secs(60)).await;
                }
            },
        )
        .await
        {
            // ===================================
            // 分支 1: EventBus 事件处理
            // ===================================
            Either::First(event) => {
                debug!(
                    "[HardwareActor] Event: topic={:?}, source={:?}",
                    event.topic, event.source
                );

                match event.topic {
                    // === 硬件控制指令 ===
                    Topic::HardwareControl => {
                        if let EventPayload::Raw(cmd) = event.payload {
                            if cmd.is_empty() {
                                continue;
                            }

                            match cmd[0] {
                                0x01 => {
                                    if !actor.logical_state {
                                        actor.set_output(true);
                                        notify_hardware_status(event_bus, true).await;
                                    }
                                }
                                0x00 => {
                                    if actor.logical_state {
                                        actor.set_output(false);
                                        notify_hardware_status(event_bus, false).await;
                                    }
                                }
                                0x02 => {
                                    let new_state = actor.toggle();
                                    notify_hardware_status(event_bus, new_state).await;
                                }
                                0x03 => {
                                    // 仅设置 LED
                                    let led_on = cmd.get(1) == Some(&1);
                                    actor.set_led(led_on);
                                    led_blink_enabled = false; // 手动设置后停止自动闪烁
                                }
                                _ => {
                                    warn!("[HardwareActor] Unknown command: 0x{:02x}", cmd[0]);
                                }
                            }
                        }
                    }

                    // === 响应模式切换策略 ===
                    Topic::DeviceMode => {
                        if let EventPayload::ModeChanged { policy, to, .. } = event.payload {
                            info!(
                                "[HardwareActor] ModeChanged: {:?}, policy.led={:?}",
                                to, policy.led_pattern
                            );

                            match policy.led_pattern {
                                crate::actor_core::events::LedPattern::Steady => {
                                    led_blink_enabled = false;
                                    actor.set_led(true); // 正常模式 LED 常亮
                                }
                                crate::actor_core::events::LedPattern::FastBlink => {
                                    led_blink_enabled = true;
                                    blink_interval = Duration::from_millis(200); // 快闪 200ms
                                    led_state = false;
                                }
                                crate::actor_core::events::LedPattern::SlowBlink => {
                                    led_blink_enabled = true;
                                    blink_interval = Duration::from_millis(1000); // 慢闪 1s
                                    led_state = false;
                                }
                                crate::actor_core::events::LedPattern::Off => {
                                    led_blink_enabled = false;
                                    actor.set_led(false);
                                }
                            }
                        }
                    }

                    // === 忽略其他 ===
                    _ => {
                        debug!("[HardwareActor] Ignored topic: {:?}", event.topic);
                    }
                }
            }

            // ===================================
            // 分支 2: LED 闪烁逻辑（非阻塞）
            // ===================================
            Either::Second(_) => {
                // 只有启用闪烁时才执行
                if led_blink_enabled {
                    // 🔑 切换 LED 状态
                    led_state = !led_state;
                    actor.set_led(led_state);

                    debug!("[HardwareActor] LED blink: {}", led_state);
                }
                // else: 未启用闪烁，不执行任何操作，直接继续循环
            }
        }
    }
}

// ========== 辅助函数 ==========

async fn notify_hardware_status(event_bus: &'static EventBus, state: bool) {
    let event = SystemEvent {
        topic: Topic::HardwareStatus,
        source: Subscriber::HardwareActor,
        priority: Priority::Normal,
        payload: EventPayload::Raw({
            let mut v: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = HVec::new();
            let _ = v.push(if state { 1u8 } else { 0u8 });
            v
        }),
        callback_id: None,
    };
    event_bus.publish(Topic::HardwareStatus, event).await;
}

// ========== 外部调用辅助函数 ==========

#[inline]
pub async fn request_on(event_bus: &'static EventBus) {
    send_command(event_bus, &[0x01]).await;
}

#[inline]
pub async fn request_off(event_bus: &'static EventBus) {
    send_command(event_bus, &[0x00]).await;
}

#[inline]
pub async fn request_toggle(event_bus: &'static EventBus) {
    send_command(event_bus, &[0x02]).await;
}

#[inline]
pub async fn request_led(event_bus: &'static EventBus, on: bool) {
    send_command(event_bus, &[0x03, if on { 1 } else { 0 }]).await;
}

async fn send_command(event_bus: &'static EventBus, cmd: &[u8]) {
    let mut payload: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = HVec::new();
    let _ = payload.extend_from_slice(cmd);

    let event = SystemEvent {
        topic: Topic::HardwareControl,
        source: Subscriber::StateMachineActor,
        priority: Priority::High,
        payload: EventPayload::Raw(payload),
        callback_id: None,
    };
    event_bus.publish(Topic::HardwareControl, event).await;
}
