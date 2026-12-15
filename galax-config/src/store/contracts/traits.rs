use std::ops::{BitOr, BitOrAssign};
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::broadcast;

use galax_model::DiscoveryConfig;
use galax_model::DynamicConfig;

use super::{ConfigStoreResult, StoreError};

/// 动态配置变更维度位掩码。
///
/// # 设计原理（Why）
/// 控制面热更新仅需知道“哪些维度发生了变化”，实际重建读取的是旁边的不可变快照
/// `Arc<DynamicConfig>`。以 `u16` 位掩码替代原先携带整份实体克隆（含最大 8MB OpenAPI、
/// PEM 证书、全量 `DynamicConfig`）的 19 变体 `ConfigEvent`，彻底消除热更新事件路径的
/// 大对象拷贝与内存放大。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChangeMask(u16);

impl ChangeMask {
    pub const EMPTY: Self = Self(0);
    pub const ROUTES: Self = Self(1 << 0);
    pub const GLOBAL_PLUGINS: Self = Self(1 << 1);
    pub const SERVICES: Self = Self(1 << 2);
    pub const TLS: Self = Self(1 << 3);
    pub const MCP: Self = Self(1 << 4);
    pub const DISCOVERY: Self = Self(1 << 5);
    pub const USERS: Self = Self(1 << 6);
    pub const FULL_RELOAD: Self = Self(1 << 7);

    /// 是否无任何变更。
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// 是否包含指定变更维度。
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// 是否包含任意指定维度（按位与非零）。
    #[inline]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    /// 移除指定维度标志位（原地清除）。
    #[inline]
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    /// 返回移除指定维度标志位后的新掩码。
    #[inline]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// 汇总变更维度为可读标签串，供配置变更日志输出。
    pub fn summary(self) -> String {
        if self.is_empty() {
            return "None".to_string();
        }
        let mut dims = Vec::with_capacity(8);
        if self.contains(Self::FULL_RELOAD) {
            dims.push("FullReload");
        }
        if self.contains(Self::ROUTES) {
            dims.push("Routes");
        }
        if self.contains(Self::GLOBAL_PLUGINS) {
            dims.push("GlobalPlugins");
        }
        if self.contains(Self::SERVICES) {
            dims.push("Services");
        }
        if self.contains(Self::TLS) {
            dims.push("Tls");
        }
        if self.contains(Self::MCP) {
            dims.push("Mcp");
        }
        if self.contains(Self::DISCOVERY) {
            dims.push("Discovery");
        }
        if self.contains(Self::USERS) {
            dims.push("Users");
        }
        dims.join(", ")
    }
}

impl BitOr for ChangeMask {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for ChangeMask {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// 服务发现源增量变更详情（唯一需要消费逐条增删负载的维度）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DiscoveryDiff {
    /// 新增或发生配置变更的发现源
    pub upserted: Vec<DiscoveryConfig>,
    /// 被移除的发现源 ID 列表
    pub deleted: Vec<String>,
}

impl DiscoveryDiff {
    /// 是否无任何发现源增删变更。
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.upserted.is_empty() && self.deleted.is_empty()
    }
}

/// 配置变更推送包：将消费方所需的新版配置快照与轻量变更掩码原子绑定。
///
/// 消除消费方收到通知后再回拉 `load_config()` 造成的双重 I/O，
/// 并杜绝事件与快照版本错位导致的状态撕裂。
#[derive(Debug, Clone)]
pub struct ConfigNotification {
    /// 当前配置仓库实例内的单调递增修订号，仅用于本实例丢弃晚到通知。
    ///
    /// 该值不保证跨进程唯一，不得作为多实例共享版本号比较。
    pub local_revision: u64,
    /// 与本批变更严格对应的新版完整动态配置共享快照（零拷贝传递）。
    ///
    /// 数据面消费者必须通过 [`ConfigNotification::runtime`] 取得运行时配置快照，
    /// 不得直接读取管理面字段。
    pub config: Arc<DynamicConfig>,
    /// 变更维度位掩码
    pub mask: ChangeMask,
    /// 服务发现源增量变更明细
    pub discovery: DiscoveryDiff,
}

impl ConfigNotification {
    /// 获取与当前通知严格同版本的只读数据面配置快照。
    pub fn runtime(&self) -> Arc<galax_model::RuntimeConfig> {
        self.config.runtime_snapshot()
    }
}

/// 对象安全的配置修改闭包。
///
/// [`ConfigStore`] 需支持 `Arc<dyn ConfigStore>` 对象分发，因此修改闭包统一装箱。
/// 闭包返回 `Err` 或修改后 `config.validate()` 失败时，本次写入整体放弃不落盘。
pub type ConfigModify<'a> = Box<dyn FnOnce(&mut DynamicConfig) -> Result<()> + Send + 'a>;

/// 精简统一的动态配置仓库契约（4 核心方法）。
///
/// - 全量读：[`load_config`](Self::load_config)；
/// - 原子写：[`modify_all`](Self::modify_all)（在后端并发保护域内完成「读-改-校验-写」）；
/// - 变更订阅：[`subscribe`](Self::subscribe)（有界 `broadcast` 通道）；
/// - 优雅停机：[`shutdown`](Self::shutdown)。
#[async_trait]
pub trait ConfigStore: Send + Sync {
    /// 拉取最新的完整动态配置内容。
    async fn load_config(&self) -> ConfigStoreResult<DynamicConfig>;

    /// 在后端并发保护下执行原子的「读-改-校验-写」。
    ///
    /// 闭包返回 `Err` 或 `config.validate()` 失败时整体回滚/放弃写入，
    /// 且必须完整透传原始 [`crate::store::StoreError`] 类型链。
    async fn modify_all(&self, modify: ConfigModify<'_>) -> ConfigStoreResult<()> {
        self.modify_all_snapshot(modify).await.map(|_| ())
    }

    /// 执行原子写入并返回已持久化的新快照。
    ///
    /// 裸后端覆写本方法以省去写后二次读取；快照装饰器据此立即提交内存状态与通知。
    async fn modify_all_snapshot(
        &self,
        _modify: ConfigModify<'_>,
    ) -> ConfigStoreResult<Arc<DynamicConfig>> {
        Err(StoreError::Backend("当前配置源不支持写入操作".to_string()))
    }

    /// 订阅配置变更通知流。消费方须先调用 `subscribe()` 再调用 `load_config()` 避免漏事件。
    async fn subscribe(&self) -> ConfigStoreResult<broadcast::Receiver<ConfigNotification>>;

    /// 返回当前权威内存快照；未实现快照缓存的裸后端返回 `None`。
    ///
    /// 控制台读路径与数据面提交路径统一消费该快照，避免自建 TTL 缓存造成
    /// 写后延迟、SingleFlight 重复与多份状态漂移。
    fn snapshot(&self) -> Option<Arc<DynamicConfig>> {
        None
    }

    /// 返回当前配置仓库实例的本地修订号；不支持修订号的实现返回 0。
    ///
    /// 修订号只在单个配置仓库实例生命周期内单调递增，不保证跨实例或跨进程可比；
    /// 跨进程持久版本必须由具体后端另行提供。
    fn current_local_revision(&self) -> u64 {
        0
    }

    /// 返回当前配置仓库实例的 Prometheus 指标快照。
    ///
    /// 裸后端未定义指标时返回空集合；快照装饰器返回其独立 registry 内容。
    fn metric_families(&self) -> Vec<prometheus::proto::MetricFamily> {
        Vec::new()
    }

    /// 通知配置仓库停止后台监听或轮询任务，配合网关全局停机优雅退场。
    fn shutdown(&self) {}

    /// 后端发布的 [`ConfigNotification`] 是否已携带完整、可直接提交的新快照。
    ///
    /// File / MySQL / Nacos / etcd 后端在通知前已完成读取与解析，返回 `true` 可使快照装饰器
    /// 零重复 IO/RPC 直接提交；仅发送唤醒信号的轻量或测试后端返回 `false` 走重载流程。
    fn notification_carries_snapshot(&self) -> bool {
        false
    }
}
