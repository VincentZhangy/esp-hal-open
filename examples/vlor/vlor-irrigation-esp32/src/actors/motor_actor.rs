//! Motor Actor - 直流电机控制模块（支持 L298N PWM 调速）
//!
//! 功能：
//! 1. 控制两个直流电机（左轮、右轮）
//! 2. 支持正反转和 PWM 速度控制
//! 3. 通过 MQTT 消息接收控制指令
//! 4. **支持不接 EN 使能引脚配置**（仅方向控制，全速运行）
//!
//! L298N 硬件连接说明：
//!
//! ### 模式 1：带 EN 使能引脚（支持 PWM 调速）
//! - 每个电机需要 3 个 GPIO 引脚：
//!   * IN1/IN3 - 方向控制 1
//!   * IN2/IN4 - 方向控制 2
//!   * ENA/ENB - PWM 速度控制
//! - 左电机：GPIO21 (IN1), GPIO22 (IN2), GPIO23 (ENA)
//! - 右电机：GPIO14 (IN3), GPIO19 (IN4), GPIO25 (ENB)
//! - **注意**：L298N 上的 ENA/ENB 跳线帽必须拔掉，用杜邦线连接到 ESP32
//!
//! ### 模式 2：不带 EN 使能引脚（全速运行）
//! - 每个电机需要 2 个 GPIO 引脚：
//!   * IN1/IN3 - 方向控制 1
//!   * IN2/IN4 - 方向控制 2
//! - 左电机：GPIO21 (IN1), GPIO22 (IN2)
//! - 右电机：GPIO14 (IN3), GPIO19 (IN4)
//! - **注意**：L298N 上的 ENA/ENB 跳线帽必须保留（使能常通）
//! - 此模式下电机只能全速运行或停止，不支持调速

use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_time::{Duration, Timer};
use esp_hal::gpio::{AnyPin, Level, Output, OutputConfig};
use heapless::Vec as HVec;
use log::{debug, info, warn};

use crate::actor_core::actor_system::Actor;
use crate::actor_core::events::{
    EventBus, EventPayload, Priority, SystemEvent, MAX_RAW_PAYLOAD_SIZE,
};
use crate::actor_core::topics::{Subscriber, Topic};

// ========== 电机方向定义 ==========

/// 电机旋转方向
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MotorDirection {
    Forward = 0,   // 正转
    Backward = 1,  // 反转
    Stop = 2,      // 停止
}

impl MotorDirection {
    pub fn from_u8(value: u8) -> Self {
        match value {
            0 => MotorDirection::Forward,
            1 => MotorDirection::Backward,
            _ => MotorDirection::Stop,
        }
    }
}

/// 电机控制命令
#[derive(Debug, Clone, Copy)]
pub struct MotorCommand {
    pub motor_id: u8,        // 0=左轮，1=右轮
    pub direction: MotorDirection,
    pub speed: u8,           // 速度 0-100 (百分比)
}

// ========== Actor 定义 ==========

pub struct MotorActor {
    left_motor: L298NMotor,
    right_motor: L298NMotor,
    receiver: crate::actor_core::events::EventReceiver,
    left_speed: u8,
    right_speed: u8,
    left_direction: MotorDirection,
    right_direction: MotorDirection,
}

impl MotorActor {
    /// 创建新的 MotorActor（使用 L298N 带 PWM 调速）
    ///
    /// # Arguments
    /// * `left_in1_pin` - 左电机 IN1 引脚（方向控制 1）
    /// * `left_in2_pin` - 左电机 IN2 引脚（方向控制 2）
    /// * `left_ena_pin` - 左电机 ENA 引脚（PWM 速度控制）
    /// * `right_in3_pin` - 右电机 IN3 引脚（方向控制 1）
    /// * `right_in4_pin` - 右电机 IN4 引脚（方向控制 2）
    /// * `right_enb_pin` - 右电机 ENB 引脚（PWM 速度控制）
    /// * `receiver` - 事件接收者
    #[inline]
    pub fn new(
        left_in1_pin: AnyPin<'static>,
        left_in2_pin: AnyPin<'static>,
        left_ena_pin: AnyPin<'static>,
        right_in3_pin: AnyPin<'static>,
        right_in4_pin: AnyPin<'static>,
        right_enb_pin: AnyPin<'static>,
        receiver: crate::actor_core::events::EventReceiver,
    ) -> Self {
        // 创建左电机驱动器
        let left_motor = L298NMotor::new(
            left_in1_pin,
            left_in2_pin,
            left_ena_pin,
        );

        // 创建右电机驱动器
        let right_motor = L298NMotor::new(
            right_in3_pin,
            right_in4_pin,
            right_enb_pin,
        );

        Self {
            left_motor,
            right_motor,
            receiver,
            left_speed: 0,
            right_speed: 0,
            left_direction: MotorDirection::Stop,
            right_direction: MotorDirection::Stop,
        }
    }

    /// 创建新的 MotorActor（不带 EN 使能引脚，全速运行）
    ///
    /// # Arguments
    /// * `left_in1_pin` - 左电机 IN1 引脚（方向控制 1）
    /// * `left_in2_pin` - 左电机 IN2 引脚（方向控制 2）
    /// * `right_in3_pin` - 右电机 IN3 引脚（方向控制 1）
    /// * `right_in4_pin` - 右电机 IN4 引脚（方向控制 2）
    /// * `receiver` - 事件接收者
    ///
    /// # 注意
    /// 此模式下 EN 引脚需要在硬件上接高电平（保留跳线帽）
    /// 电机只能全速运行或停止，不支持调速
    #[inline]
    pub fn new_without_en(
        left_in1_pin: AnyPin<'static>,
        left_in2_pin: AnyPin<'static>,
        right_in3_pin: AnyPin<'static>,
        right_in4_pin: AnyPin<'static>,
        receiver: crate::actor_core::events::EventReceiver,
    ) -> Self {
        // 创建左电机驱动器（不带 EN）
        let left_motor = L298NMotor::new_without_en(
            left_in1_pin,
            left_in2_pin,
        );

        // 创建右电机驱动器（不带 EN）
        let right_motor = L298NMotor::new_without_en(
            right_in3_pin,
            right_in4_pin,
        );

        Self {
            left_motor,
            right_motor,
            receiver,
            left_speed: 0,
            right_speed: 0,
            left_direction: MotorDirection::Stop,
            right_direction: MotorDirection::Stop,
        }
    }

    /// 设置左轮电机状态
    #[inline]
    fn set_left_motor(&mut self, direction: MotorDirection, speed: u8) {
        self.left_direction = direction;
        self.left_speed = speed.clamp(0, 100);
        self.left_motor.set_state(direction, self.left_speed);
        info!(
            "[MotorActor] Left motor: {:?} @ {}%",
            direction, self.left_speed
        );
    }

    /// 设置右轮电机状态
    #[inline]
    fn set_right_motor(&mut self, direction: MotorDirection, speed: u8) {
        self.right_direction = direction;
        self.right_speed = speed.clamp(0, 100);
        self.right_motor.set_state(direction, self.right_speed);
        info!(
            "[MotorActor] Right motor: {:?} @ {}%",
            direction, self.right_speed
        );
    }

    /// 处理电机控制命令
    fn handle_motor_command(&mut self, cmd: &MotorCommand) {
        match cmd.motor_id {
            0 => self.set_left_motor(cmd.direction, cmd.speed),
            1 => self.set_right_motor(cmd.direction, cmd.speed),
            _ => warn!("[MotorActor] Unknown motor ID: {}", cmd.motor_id),
        }
    }

    /// 停止所有电机
    #[inline]
    fn stop_all(&mut self) {
        self.set_left_motor(MotorDirection::Stop, 0);
        self.set_right_motor(MotorDirection::Stop, 0);
    }

    /// 前进
    #[inline]
    fn move_forward(&mut self, speed: u8) {
        self.set_left_motor(MotorDirection::Forward, speed);
        self.set_right_motor(MotorDirection::Forward, speed);
    }

    /// 后退
    #[inline]
    fn move_backward(&mut self, speed: u8) {
        self.set_left_motor(MotorDirection::Backward, speed);
        self.set_right_motor(MotorDirection::Backward, speed);
    }

    /// 左转（右轮前进，左轮停止）
    #[inline]
    fn turn_left(&mut self, speed: u8) {
        self.set_left_motor(MotorDirection::Stop, 0);
        self.set_right_motor(MotorDirection::Forward, speed);
    }

    /// 右转（左轮前进，右轮停止）
    #[inline]
    fn turn_right(&mut self, speed: u8) {
        self.set_left_motor(MotorDirection::Forward, speed);
        self.set_right_motor(MotorDirection::Stop, 0);
    }
}

impl Actor for MotorActor {
    const NAME: &'static str = "MotorActor";

    fn run(mut self, event_bus: &'static EventBus, spawner: Spawner) -> Result<(), &'static str> {
        info!("[MotorActor] Starting with PWM speed control...");

        // 初始状态：停止所有电机
        self.stop_all();

        spawner.spawn(motor_actor_task(self, event_bus).unwrap());

        Ok(())
    }
}

// 全局 EventBus 引用用于通知
// #[unsafe(link_section = ".ext_ram.bss")]
#[unsafe(link_section = ".psram.bss")]
static mut EVENT_BUS_REF: Option<&'static EventBus> = None;

/// 通知电机状态变化
async fn notify_motor_status(motor_id: u8, direction: MotorDirection, speed: u8) {
    unsafe {
        if let Some(event_bus) = EVENT_BUS_REF {
            let event = SystemEvent {
                topic: Topic::MotorStatus,
                source: Subscriber::MotorActor,
                priority: Priority::Normal,
                payload: EventPayload::MotorStatus {
                    motor_id,
                    direction,
                    speed,
                },
                callback_id: None,
            };
            event_bus.publish(Topic::MotorStatus, event).await;
        }
    }
}

// ========== 主任务入口 ==========

#[embassy_executor::task]
async fn motor_actor_task(mut actor: MotorActor, event_bus: &'static EventBus) {
    // 保存全局引用
    unsafe {
        EVENT_BUS_REF = Some(event_bus);
    }

    info!("[MotorActor] Running event loop with PWM control");

    // 广播初始状态
    notify_motor_status(0, MotorDirection::Stop, 0).await;
    notify_motor_status(1, MotorDirection::Stop, 0).await;

    loop {
        // 使用 select 返回 Either，直接 match 处理
        match select(
            // 分支 1: 接收 EventBus 消息
            actor.receiver.recv(),
            // 分支 2: 空闲定时器（防止任务饥饿）
            async {
                Timer::after(Duration::from_secs(60)).await;
            },
        )
        .await
        {
            // ===================================
            // 分支 1: EventBus 事件处理
            // ===================================
            Either::First(event) => {
                debug!(
                    "[MotorActor] Event: topic={:?}, source={:?}",
                    event.topic, event.source
                );

                match event.topic {
                    // === 电机控制指令 ===
                    Topic::MotorControl => {
                        if let EventPayload::Raw(cmd) = event.payload {
                            if cmd.is_empty() {
                                continue;
                            }

                            // 解析命令格式：[command_id, params...]
                            // command_id: 0x01=单电机控制，0x02=双电机同步，0x03=特殊动作
                            match cmd[0] {
                                0x01 => {
                                    // 单电机控制：[0x01, motor_id, direction, speed]
                                    if cmd.len() >= 4 {
                                        let motor_id = cmd[1];
                                        let direction = MotorDirection::from_u8(cmd[2]);
                                        let speed = cmd[3].clamp(0, 100);
                                        
                                        let motor_cmd = MotorCommand {
                                            motor_id,
                                            direction,
                                            speed,
                                        };
                                        actor.handle_motor_command(&motor_cmd);
                                        notify_motor_status(motor_id, direction, speed).await;
                                    }
                                }
                                0x02 => {
                                    // 双电机同步控制：[0x02, left_dir, right_dir, speed]
                                    if cmd.len() >= 4 {
                                        let left_dir = MotorDirection::from_u8(cmd[1]);
                                        let right_dir = MotorDirection::from_u8(cmd[2]);
                                        let speed = cmd[3].clamp(0, 100);
                                        
                                        actor.set_left_motor(left_dir, speed);
                                        actor.set_right_motor(right_dir, speed);
                                    }
                                }
                                0x03 => {
                                    // 特殊动作：[0x03, action, speed]
                                    // action: 0=停止，1=前进，2=后退，3=左转，4=右转
                                    if cmd.len() >= 3 {
                                        let action = cmd[1];
                                        let speed = cmd[2].clamp(0, 100);
                                        
                                        match action {
                                            0 => actor.stop_all(),
                                            1 => actor.move_forward(speed),
                                            2 => actor.move_backward(speed),
                                            3 => actor.turn_left(speed),
                                            4 => actor.turn_right(speed),
                                            _ => warn!("[MotorActor] Unknown action: {}", action),
                                        }
                                    }
                                }
                                _ => {
                                    warn!("[MotorActor] Unknown command: 0x{:02x}", cmd[0]);
                                }
                            }
                        }
                    }

                    // === 响应模式切换策略 ===
                    Topic::DeviceMode => {
                        if let EventPayload::ModeChanged { to, .. } = event.payload {
                            info!("[MotorActor] ModeChanged: {:?}", to);
                            
                            // 在特定模式下停止电机（如低功耗、安全模式）
                            match to {
                                crate::actor_core::events::DeviceMode::LowPower
                                | crate::actor_core::events::DeviceMode::SafeMode
                                | crate::actor_core::events::DeviceMode::OtaUpdating => {
                                    actor.stop_all();
                                }
                                _ => {
                                    // 其他模式保持当前状态
                                }
                            }
                        }
                    }

                    // === 忽略其他 ===
                    _ => {
                        debug!("[MotorActor] Ignored topic: {:?}", event.topic);
                    }
                }
            }

            // ===================================
            // 分支 2: 空闲超时（仅用于日志）
            // ===================================
            Either::Second(_) => {
                debug!("[MotorActor] Idle timeout - motors state: L={:?}@{}%, R={:?}@{}%",
                    actor.left_direction, actor.left_speed,
                    actor.right_direction, actor.right_speed
                );
            }
        }
    }
}

// ========== 外部调用辅助函数 ==========

/// 发送单电机控制命令
pub async fn control_motor(
    event_bus: &'static EventBus,
    motor_id: u8,
    direction: MotorDirection,
    speed: u8,
) {
    let cmd = [0x01, motor_id, direction as u8, speed.clamp(0, 100)];
    send_command(event_bus, &cmd).await;
}

/// 发送双电机同步控制命令
pub async fn control_motors_sync(
    event_bus: &'static EventBus,
    left_direction: MotorDirection,
    right_direction: MotorDirection,
    speed: u8,
) {
    let cmd = [
        0x02,
        left_direction as u8,
        right_direction as u8,
        speed.clamp(0, 100),
    ];
    send_command(event_bus, &cmd).await;
}

/// 发送特殊动作命令
pub async fn special_action(
    event_bus: &'static EventBus,
    action: u8,
    speed: u8,
) {
    let cmd = [0x03, action, speed.clamp(0, 100)];
    send_command(event_bus, &cmd).await;
}

/// 停止所有电机
pub async fn stop_all_motors(event_bus: &'static EventBus) {
    special_action(event_bus, 0, 0).await;
}

/// 前进
pub async fn move_forward(event_bus: &'static EventBus, speed: u8) {
    special_action(event_bus, 1, speed).await;
}

/// 后退
pub async fn move_backward(event_bus: &'static EventBus, speed: u8) {
    special_action(event_bus, 2, speed).await;
}

/// 左转
pub async fn turn_left(event_bus: &'static EventBus, speed: u8) {
    special_action(event_bus, 3, speed).await;
}

/// 右转
pub async fn turn_right(event_bus: &'static EventBus, speed: u8) {
    special_action(event_bus, 4, speed).await;
}

async fn send_command(event_bus: &'static EventBus, cmd: &[u8]) {
    let mut payload: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = HVec::new();
    let _ = payload.extend_from_slice(cmd);

    let event = SystemEvent {
        topic: Topic::MotorControl,
        source: Subscriber::StateMachineActor,
        priority: Priority::High,
        payload: EventPayload::Raw(payload),
        callback_id: None,
    };
    event_bus.publish(Topic::MotorControl, event).await;
}

// ========== L298N 电机驱动器底层实现 ==========

/// L298N H 桥直流电机驱动器
/// 
/// 支持两种配置模式：
/// 1. **带 EN 使能引脚**：支持 PWM 调速
///    - in1_pin: 方向控制 1
///    - in2_pin: 方向控制 2
///    - en_pin: PWM 速度控制（可选）
/// 
/// 2. **不带 EN 使能引脚**：全速运行或停止
///    - in1_pin: 方向控制 1
///    - in2_pin: 方向控制 2
///    - EN 引脚在硬件上接高电平（通过跳线帽）
/// 
/// 控制逻辑：
/// - 正转：IN1=高，IN2=低
/// - 反转：IN1=低，IN2=高
/// - 停止：IN1=低，IN2=低
/// - EN 引脚：有则输出 PWM/高低，无则恒高（硬件连接）
struct L298NMotor {
    in1: Output<'static>,
    in2: Output<'static>,
    en: Option<Output<'static>>,
    duty_cycle: u8,
}

impl L298NMotor {
    /// 创建新的 L298N 电机驱动器（带 EN 使能引脚，支持 PWM 调速）
    /// 
    /// # Arguments
    /// * `in1_pin` - IN1 方向控制引脚
    /// * `in2_pin` - IN2 方向控制引脚
    /// * `en_pin` - EN 使能引脚（PWM 速度控制）
    pub fn new(
        in1_pin: AnyPin<'static>,
        in2_pin: AnyPin<'static>,
        en_pin: AnyPin<'static>,
    ) -> Self {
        let in1 = Output::new(in1_pin, Level::Low, OutputConfig::default());
        let in2 = Output::new(in2_pin, Level::Low, OutputConfig::default());
        let en = Output::new(en_pin, Level::Low, OutputConfig::default());

        Self {
            in1,
            in2,
            en: Some(en),
            duty_cycle: 0,
        }
    }

    /// 创建新的 L298N 电机驱动器（不带 EN 使能引脚，全速运行）
    /// 
    /// # Arguments
    /// * `in1_pin` - IN1 方向控制引脚
    /// * `in2_pin` - IN2 方向控制引脚
    /// 
    /// # 注意
    /// 此模式下 EN 引脚需要在硬件上接高电平（保留跳线帽）
    /// 电机只能全速运行或停止，不支持调速
    pub fn new_without_en(
        in1_pin: AnyPin<'static>,
        in2_pin: AnyPin<'static>,
    ) -> Self {
        let in1 = Output::new(in1_pin, Level::Low, OutputConfig::default());
        let in2 = Output::new(in2_pin, Level::Low, OutputConfig::default());

        Self {
            in1,
            in2,
            en: None,
            duty_cycle: 0,
        }
    }

    /// 设置电机状态
    pub fn set_state(&mut self, direction: MotorDirection, speed_percent: u8) {
        self.duty_cycle = speed_percent.clamp(0, 100);

        match direction {
            MotorDirection::Forward => {
                // 正转：IN1=高，IN2=低
                self.in1.set_high();
                self.in2.set_low();
                // EN 引脚控制（如果有）
                if let Some(ref mut en) = self.en {
                    if self.duty_cycle == 100 {
                        en.set_high();
                    } else if self.duty_cycle == 0 {
                        en.set_low();
                    }
                    // 否则需要软件 PWM 或硬件 PWM 来控制 en 引脚
                }
            }
            MotorDirection::Backward => {
                // 反转：IN1=低，IN2=高
                self.in1.set_low();
                self.in2.set_high();
                // EN 引脚控制（如果有）
                if let Some(ref mut en) = self.en {
                    if self.duty_cycle == 100 {
                        en.set_high();
                    } else if self.duty_cycle == 0 {
                        en.set_low();
                    }
                }
            }
            MotorDirection::Stop => {
                // 停止：两脚都低，EN=0（如果有 EN 引脚）
                self.in1.set_low();
                self.in2.set_low();
                if let Some(ref mut en) = self.en {
                    en.set_low();
                }
            }
        }
    }

    /// 更新 PWM 占空比（由软件 PWM 任务调用）
    /// 
    /// # 注意
    /// 如果不接 EN 引脚（en=None），此方法无效
    pub fn update_pwm(&mut self, is_high: bool) {
        if let Some(ref mut en) = self.en {
            if is_high {
                en.set_high();
            } else {
                en.set_low();
            }
        }
    }
}
