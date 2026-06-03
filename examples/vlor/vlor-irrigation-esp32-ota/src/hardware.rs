//! 硬件控制模块

use esp_hal::gpio::{AnyPin, Output, OutputConfig};
use log::info;

/// 硬件控制器
#[derive(Debug)]
pub struct HardwareController {
    led_pin: Output<'static>,
    switch_pin: Output<'static>,
    logical_state: bool,  // Track the logical state internally
}

impl HardwareController {
    /// 创建新的硬件控制器
    pub fn new(led_pin: AnyPin<'static>, switch_pin: AnyPin<'static>) -> Self {
        // Initialize with OFF state (false)
        let mut controller = Self {
            led_pin: Output::new(led_pin, esp_hal::gpio::Level::High, OutputConfig::default()), // LED off initially
            switch_pin: Output::new(
                switch_pin,
                esp_hal::gpio::Level::Low,
                OutputConfig::default(),
            ), // Switch off initially
            logical_state: false, // Start with OFF state
        };
        // Actually set the initial pin states to match the logical state
        controller.set_state(false);
        controller
    }

    /// 设置硬件状态
    pub fn set_state(&mut self, state: bool) {
        if state {
            self.led_pin.set_low();
            self.switch_pin.set_high();
        } else {
            self.led_pin.set_high();
            self.switch_pin.set_low();
        }
        
        // Update internal logical state
        self.logical_state = state;

        info!("硬件状态: {}", if state { "ON" } else { "OFF" });
    }

    /// 获取当前状态
    pub fn get_state(&self) -> bool {
        self.logical_state
    }

    /// 切换状态
    pub fn toggle(&mut self) -> bool {
        let new_state = !self.logical_state;
        self.set_state(new_state);
        new_state
    }
    
    /// Set LED state only, without changing switch state
    pub fn set_led_state(&mut self, led_on: bool) {
        if led_on {
            self.led_pin.set_low(); // Turn LED on
        } else {
            self.led_pin.set_high(); // Turn LED off
        }
        
        info!("LED状态: {}", if led_on { "ON" } else { "OFF" });
    }
}