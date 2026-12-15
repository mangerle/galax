//! 配置变更检测层：变更源契约、公共事件发射器与轮询驱动。

mod emitter;
mod polling;

use async_trait::async_trait;

pub(crate) use emitter::RevisionClock;
pub use emitter::{ChangeEmitter, ChangeSubscription};
pub use polling::{PollPolicy, PollingSource, RevisionedBackend};

use crate::store::contracts::ConfigStoreResult;

/// 配置变更源契约：负责产生原始 [`ConfigChange`](crate::store::ConfigChange) 事件，
/// 不负责持久化读写。
///
/// 推送型实现（File/Nacos/etcd）与轮询型实现（[`PollingSource`]）均通过该接口
/// 接入 [`CachedConfigStore`](crate::store::CachedConfigStore)。
#[async_trait]
pub trait ConfigChangeSource: Send + Sync {
    /// 启动变更监听/轮询并返回统一的后台任务生命周期句柄。
    ///
    /// 实现须在返回前完成外部订阅注册或首轮基线探测，避免调用方随后加载初始配置
    /// 期间丢失变更事件。
    async fn start(&self, emitter: ChangeEmitter) -> ConfigStoreResult<ChangeSubscription>;
}
