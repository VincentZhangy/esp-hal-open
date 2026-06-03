//! Button Actor - 纯事件发布模块
//!
//! 职责（单一）：
//! 1. 监控 GPIO 按钮输入
//! 2. 检测长按/短按/双击事件（带消抖）
//! 3. 通过 Topic::ButtonEvent 发布事件
//! 4. ❌ 不处理业务逻辑，不操作硬件，不直接调用存储
//!
//! 发布的 Topic:
//! - Topic::ButtonEvent: 按钮事件（ShortPress/LongPress/DoubleClick）
//!
//! 订阅的 Topic:
//! - 无（ButtonActor 是纯生产者）

use embassy_executor::Spawner;
use embassy_time::{Duration, Instant, Timer};
use esp_hal::gpio::{AnyPin, Input, InputConfig, Pull};
use log::{debug, info};

use crate::actor_core::actor_system::Actor;
use crate::actor_core::events::{ButtonEventType, EventBus, EventPayload, Priority, SystemEvent};
use crate::actor_core::topics::{Subscriber, Topic};
// ========== 按钮检测配置 ==========

/// 消抖时间：过滤机械抖动
const DEBOUNCE_DURATION: Duration = Duration::from_millis(50);

/// 短按判定：按下时间短于此值视为无效
const MIN_PRESS_DURATION: Duration = Duration::from_millis(30);

/// 长按判定阈值
const LONG_PRESS_DURATION: Duration = Duration::from_millis(2000);

/// 双击判定：两次按下间隔小于此值视为双击
const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(300);

// ========== Actor 定义 ==========

/// Button Actor 结构体
///
/// 核心原则：
/// - 只负责检测物理按钮事件
/// - 事件通过 Topic::ButtonEvent 发布
/// - 业务逻辑（切换开关/清除配置）由其他 Actor 处理
pub struct ButtonActor {
    pin: AnyPin<'static>,
    button_id: u8, // 支持多按钮扩展
}

impl ButtonActor {
    /// 创建新实例
    ///
    /// # Arguments
    /// * `pin` - 按钮连接的 GPIO 引脚
    /// * `button_id` - 按钮标识（支持多按钮系统）
    #[inline]
    pub fn new(pin: AnyPin<'static>, button_id: u8) -> Self {
        Self { pin, button_id }
    }
}

impl Actor for ButtonActor {
    const NAME: &'static str = "ButtonActor";

    fn run(self, event_bus: &'static EventBus, spawner: Spawner) -> Result<(), &'static str> {
        info!(
            "[ButtonActor] Starting (pin={:?}, id={})",
            self.pin, self.button_id
        );

        spawner.spawn(button_monitor_task(self.pin, self.button_id, event_bus).unwrap());

        Ok(())
    }
}

// ========== 主任务：按钮监控 ==========

#[embassy_executor::task]
async fn button_monitor_task(pin: AnyPin<'static>, button_id: u8, event_bus: &'static EventBus) {
    info!("[ButtonActor] Monitoring button...");

    // 初始化 GPIO 输入（上拉，低电平有效）
    let input_config = InputConfig::default().with_pull(Pull::Up);
    let input = Input::new(pin, input_config);

    // 状态跟踪
    let mut press_start: Option<Instant> = None; // 按下开始时间
    let mut last_release: Option<Instant> = None; // 上次释放时间（用于双击检测）
    let mut pending_short_press: bool = false; // 待确认的短按（防双击误判）

    loop {
        let now = Instant::now();
        let is_pressed = input.is_low(); // 低电平 = 按下

        if is_pressed {
            // ========== 按下状态 ==========
            if press_start.is_none() {
                // 首次检测到按下：记录时间 + 消抖
                press_start = Some(now);
                pending_short_press = false;

                // 消抖等待：确认不是机械抖动
                Timer::after(DEBOUNCE_DURATION).await;

                // 消抖后再次确认
                if !input.is_low() {
                    press_start = None; // 抖动，忽略
                    continue;
                }

                debug!("[ButtonActor] Button pressed (debounced)");
            }
            // else: 持续按下中，等待释放
        } else {
            // ========== 释放状态 ==========
            if let Some(start) = press_start.take() {
                let press_duration = now - start;

                // 过滤过短的按下（可能是抖动残留）
                if press_duration < MIN_PRESS_DURATION {
                    debug!("[ButtonActor] Press too short, ignored");
                    continue;
                }

                // 检查双击：如果上次释放很近，且之前有待确认的短按
                if let Some(last_rel) = last_release {
                    if now - last_rel <= DOUBLE_CLICK_INTERVAL && pending_short_press {
                        // ✅ 双击确认：取消待处理的短按，发布双击事件
                        pending_short_press = false;
                        debug!("[ButtonActor] Double click detected!");

                        publish_button_event(event_bus, button_id, ButtonEventType::DoubleClick)
                            .await;

                        last_release = Some(now);
                        continue;
                    }
                }

                // 判定长按/短按
                if press_duration >= LONG_PRESS_DURATION {
                    // 长按事件
                    info!(
                        "[ButtonActor] Long press detected: {}ms",
                        press_duration.as_millis()
                    );

                    publish_button_event(event_bus, button_id, ButtonEventType::LongPress).await;

                    // 长按后重置双击状态
                    pending_short_press = false;
                } else {
                    // 短按事件：先标记为待确认，等待可能的双击
                    debug!(
                        "[ButtonActor] Short press detected: {}ms (pending)",
                        press_duration.as_millis()
                    );

                    pending_short_press = true;

                    // 延迟发布：等待双击窗口
                    Timer::after(DOUBLE_CLICK_INTERVAL).await;

                    // 如果期间没有双击，确认发布短按
                    if pending_short_press {
                        info!("[ButtonActor] Short press confirmed");

                        publish_button_event(event_bus, button_id, ButtonEventType::Pressed).await;

                        pending_short_press = false;
                    }
                }

                // 记录释放时间（用于下次双击检测）
                last_release = Some(now);
            }
        }

        // 主循环延迟：平衡响应速度与 CPU 占用
        Timer::after(Duration::from_millis(10)).await;
    }
}

// ========== 事件发布 ==========

/// 发布按钮事件到 EventBus
///
/// # Arguments
/// * `event_bus` - 全局 EventBus
/// * `button_id` - 按钮标识
/// * `event_type` - 事件类型（Pressed/LongPress/DoubleClick）
#[inline]
async fn publish_button_event(
    event_bus: &'static EventBus,
    button_id: u8,
    event_type: ButtonEventType,
) {
    let event = SystemEvent {
        topic: Topic::ButtonEvent,
        source: Subscriber::ButtonActor,
        priority: Priority::High, // 用户交互，高优先级
        payload: EventPayload::ButtonEvent {
            button_id,
            event: event_type,
        },
        callback_id: None,
    };

    event_bus.publish(Topic::ButtonEvent, event).await;
    debug!(
        "[ButtonActor] Published {:?} (id={})",
        event_type, button_id
    );
}

// ========== 辅助函数（供测试/调试）==========

/// 获取按钮当前状态（调试用）
#[allow(dead_code)]
#[inline]
pub fn is_pressed(_pin: &AnyPin<'_>) -> bool {
    // 注意：实际使用时应传入 Input 引用，此处简化
    false
}

/// 格式化按钮事件（日志用）
#[allow(dead_code)]
#[inline]
pub fn format_event(button_id: u8, event: ButtonEventType) -> alloc::string::String {
    match event {
        ButtonEventType::Pressed => alloc::format!("Btn{}:Press", button_id),
        ButtonEventType::LongPress => alloc::format!("Btn{}:LongPress", button_id),
        ButtonEventType::DoubleClick => {
            alloc::format!("Btn{}:DoubleClick", button_id)
        }
        ButtonEventType::Released => alloc::format!("Btn{}:Release", button_id),
    }
}
