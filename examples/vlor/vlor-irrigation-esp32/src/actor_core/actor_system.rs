//! Actor 模型基础设施
//!
//! 定义 Actor trait 和系统运行框架

use heapless::Vec as HVec;

use crate::actor_core::events::{EventBus, EventPayload, Priority, SystemEvent, MAX_RAW_PAYLOAD_SIZE};
use crate::actor_core::topics::{Subscriber, Topic};
use embassy_executor::Spawner;
use log::{error, info};

/// Actor trait - 所有模块必须实现此 trait
///
/// Actor 原则：
/// 1. 每个 Actor 独立运行在自己的任务中
/// 2. Actor 之间通过消息传递通信，不共享状态
/// 3. 每个 Actor 有明确的职责范围
/// 4. Actor 只响应订阅的 Topic，不处理无关消息
pub trait Actor: Sized + 'static {
    /// Actor 名称（用于调试日志）
    const NAME: &'static str;

    /// Actor 运行逻辑 - 在独立任务中无限循环处理事件
    ///
    /// # Arguments
    /// * `event_bus` - 全局 EventBus 单例引用
    /// * `spawner` - Embassy 任务调度器，用于派生子任务
    ///
    /// # Returns
    /// * `Ok(())` - 启动成功
    /// * `Err(&'static str)` - 启动失败原因
    fn run(self, event_bus: &'static EventBus, spawner: Spawner) -> Result<(), &'static str>;
}

/// Actor 启动器 - 用于启动和管理不同类型的 Actor
pub struct ActorSystem {
    spawner: Spawner,
    event_bus: &'static EventBus,
}

impl ActorSystem {
    /// 创建新的 Actor 系统
    ///
    /// # Arguments
    /// * `spawner` - Embassy 任务调度器
    /// * `event_bus` - 已初始化的 EventBus 单例
    pub fn new(spawner: Spawner, event_bus: &'static EventBus) -> Self {
        Self { spawner, event_bus }
    }

    /// 启动一个 Actor
    ///
    /// # Arguments
    /// * `actor` - 实现 Actor trait 的具体实例
    ///
    /// # Returns
    /// * `Ok(())` - 启动成功
    /// * `Err(&'static str)` - 启动失败原因
    pub async fn spawn<A: Actor>(&self, actor: A) -> Result<(), &'static str> {
        let name = A::NAME;
        info!("[ActorSystem] Spawning Actor: {}", name);

        if let Err(e) = actor.run(self.event_bus, self.spawner.clone()) {
            error!("[ActorSystem] Actor {} failed to start: {}", name, e);

            // 发送系统错误事件（高优先级）
            let error_event = SystemEvent {
                topic: Topic::SystemState,
                source: Subscriber::StateMachineActor,
                priority: Priority::Critical,
                payload: EventPayload::Raw({
                    let mut v: HVec<u8, MAX_RAW_PAYLOAD_SIZE> = HVec::new();
                    let _ = v.extend_from_slice(alloc::format!("Actor {} error: {}", name, e).as_bytes());
                    v
                }),
                callback_id: None,
            };
            self.event_bus.publish(Topic::SystemState, error_event).await;
            return Err(e);
        }

        info!("[ActorSystem] Actor {} started successfully", name);
        Ok(())
    }
}

// ========== 状态机配置 ==========

/// 状态机行为配置
#[derive(Debug, Clone, Copy)]
pub struct StateMachineConfig {
    /// 是否自动重连（默认开启）
    pub auto_reconnect: bool,
    /// 重连基础延迟（秒），实际使用指数退避
    pub reconnect_base_delay_secs: u32,
    /// 重连最大延迟（秒）
    pub reconnect_max_delay_secs: u32,
    /// 稳定连接判定时间（秒），超过此时间重置退避计数器
    pub stable_connection_threshold_secs: u32,
}

impl Default for StateMachineConfig {
    fn default() -> Self {
        Self {
            auto_reconnect: true,
            reconnect_base_delay_secs: 1,
            reconnect_max_delay_secs: 60,
            stable_connection_threshold_secs: 300, // 5 分钟
        }
    }
}

impl StateMachineConfig {
    /// 计算指数退避延迟
    #[inline]
    pub fn calculate_backoff(&self, attempts: u32, is_stable: bool) -> u32 {
        if is_stable {
            return self.reconnect_base_delay_secs;
        }

        // 2^(attempts-1) * base, capped at max
        let delay = self
            .reconnect_base_delay_secs
            .saturating_mul(1 << attempts.min(6));
        delay.min(self.reconnect_max_delay_secs)
    }
}
