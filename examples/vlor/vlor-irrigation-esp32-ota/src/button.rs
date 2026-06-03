//! Button handling module for long/short press detection

use embassy_executor::task;
use embassy_time::{Duration, Timer};
use esp_hal::{
    gpio::{AnyPin, Input, InputConfig, Pull},
};
use log::info;

/// Button press duration constants
const LONG_PRESS_DURATION_MS: u64 = 2000; // 2 seconds for long press
const DEBOUNCE_DURATION_MS: u64 = 50; // 50ms debounce

/// Button event types
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ButtonEvent {
    ShortPress,
    LongPress,
}

/// Button handler for detecting short and long presses
pub struct ButtonHandler {
    input_pin: Input<'static>,
    pressed_time: Option<u64>,
}

impl ButtonHandler {
    /// Create a new button handler with the given pin
    pub fn new(pin: AnyPin<'static>) -> Self {
        let input_config = InputConfig::default().with_pull(Pull::Up); // Pull-up for button
        let input_pin = Input::new(pin, input_config);

        Self {
            input_pin,
            pressed_time: None,
        }
    }

    /// Check for button events - returns Some(event) if a button event occurred
    pub async fn check_button(&mut self) -> Option<ButtonEvent> {
        // Check if button is currently pressed (low when pressed with pull-up)
        let is_pressed = self.input_pin.is_low();

        let current_time = embassy_time::Instant::now().as_millis() as u64;

        if is_pressed {
            // Button is pressed
            if self.pressed_time.is_none() {
                // First press detection - start timing
                self.pressed_time = Some(current_time);
                // Wait for debounce period to ensure stable press
                Timer::after(Duration::from_millis(DEBOUNCE_DURATION_MS)).await;
            }
        } else {
            // Button is released
            if let Some(press_start_time) = self.pressed_time {
                // Button was previously pressed, now released - calculate duration
                let press_duration = current_time - press_start_time;

                // Clear the pressed time
                self.pressed_time = None;

                if press_duration >= LONG_PRESS_DURATION_MS {
                    info!("Long press detected: {}ms", press_duration);
                    return Some(ButtonEvent::LongPress);
                } else if press_duration >= DEBOUNCE_DURATION_MS {
                    info!("Short press detected: {}ms", press_duration);
                    return Some(ButtonEvent::ShortPress);
                }
            }
        }

        None
    }

    /// Wait for a button press and return the event
    pub async fn wait_for_event(&mut self) -> ButtonEvent {
        loop {
            if let Some(event) = self.check_button().await {
                return event;
            }
            // Small delay to avoid busy waiting
            Timer::after(Duration::from_millis(10)).await;
        }
    }

}

/// Button handler task that continuously monitors button events
#[task]
pub async fn button_task(mut button_handler: ButtonHandler) {
    loop {
        if let Some(button_event) = button_handler.check_button().await {
            match button_event {
                ButtonEvent::ShortPress => {
                    info!("短按检测到，切换开关引脚状态");
                    // Toggle the switch pin state
                    {
                        let mut hardware_guard = crate::config::HARDWARE.lock().await;
                        if let Some(ref mut hardware) = *hardware_guard {
                            let new_state = hardware.toggle();
                            *crate::config::SWITCH_STATE.lock().await = new_state;
                        }
                    }
                }
                ButtonEvent::LongPress => {
                    info!("长按检测到，清除WiFi凭据并重启系统以启用蓝牙配网");
                    // Clear credentials before reset using global access
                    crate::storage::clear_wifi_credentials_globally().await;
                    // Trigger a software reset to reinitialize all peripherals including BT
                    // This allows the BT peripheral to be available for BLE provisioning again
                    esp_hal::system::software_reset();
                }
            }
        }
        // Small delay to avoid busy waiting
        Timer::after(Duration::from_millis(10)).await;
    }
}