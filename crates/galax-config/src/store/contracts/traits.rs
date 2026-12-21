use std::ops::{BitOr, BitOrAssign};
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::broadcast;

use galax_model::DiscoveryConfig;
use galax_model::DynamicConfig;

use super::ConfigStoreResult;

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
    /// 静态资源站点定义变更；静态站点运行时直接挂载在编译期路由载荷上，需要触发路由重建。
    pub const STATIC_SITES: Self = Self(1 << 7);
    /// 原生 L4 TCP / TLS SNI 透传路由变更（独立于 L7 路由树与 Protobuf 转码）。
    pub const L4: Self = Self(1 << 8);
    /// HTTP/JSON ↔ gRPC 自动转码服务定义变更（仅触发描述符重编与转码路由增量合入）。
    pub const GRPC_TRANSCODE: Self = Self(1 << 9);
    pub const FULL_RELOAD: Self = Self(1 << 6);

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
        if self.contains(Self::STATIC_SITES) {
            dims.push("StaticSites");
        }
        if self.contains(Self::L4) {
            dims.push("L4");
        }
        if self.contains(Self::GRPC_TRANSCODE) {
            dims.push("GrpcTranscode");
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
/// 消除消费方收到通知后再回拉配置造成的双重 I/O，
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
/// # 设计原理（Why）
/// 配置后端与运行期仓库均需支持对象分发，因此修改闭包统一装箱并约束为 `'static`。
/// 拥有型闭包允许后端把「读取旧配置 → 执行闭包 → 校验序列化 → 持久化」整体移入单个
/// 阻塞任务执行，避免在异步工作线程执行重型修改或跨多个异步阶段持有锁。
///
/// 闭包返回 `Err` 或修改后 `config.validate()` 失败时，本次写入整体放弃不落盘。
pub type ConfigModify = Box<dyn FnOnce(&mut DynamicConfig) -> Result<()> + Send + 'static>;

/// 同一配置仓库实例内单调递增的配置修订号。
///
/// 不同后端可来自服务端版本号（MySQL `version`、etcd `mod_revision`）或进程内
/// 共享时钟（File/Nacos）；调用方只做同实例内的先后比较，不保证跨实例可比。
pub type ConfigRevision = u64;

/// 带修订号的配置快照：持久化读写与变更事件统一携带，用于拒绝晚到的旧快照。
#[derive(Debug, Clone)]
pub struct VersionedConfig {
    /// 完整动态配置快照
    pub config: Arc<DynamicConfig>,
    /// 与该快照对应的后端修订号
    pub revision: ConfigRevision,
}

impl VersionedConfig {
    /// 以配置值与修订号构造版本化快照。
    pub fn new(config: DynamicConfig, revision: ConfigRevision) -> Self {
        Self {
            config: Arc::new(config),
            revision,
        }
    }

    /// 以共享配置快照与修订号构造版本化快照。
    pub fn from_arc(config: Arc<DynamicConfig>, revision: ConfigRevision) -> Self {
        Self { config, revision }
    }
}

impl std::ops::Deref for VersionedConfig {
    type Target = DynamicConfig;

    fn deref(&self) -> &Self::Target {
        &self.config
    }
}

/// 持久化后端发布的配置变更信号。
///
/// # 设计原理（Why）
/// 快照事件携带后端修订号，供快照装饰器丢弃晚到的旧快照，避免外部旧事件覆盖
/// 初始加载或本地写入的新状态：
/// - [`ConfigChange::Snapshot`] 携带已解析校验的完整快照及修订号；
/// - [`ConfigChange::Invalidated`] 仅发送失效信号，由装饰器回读后端最新配置。
#[derive(Debug, Clone)]
pub enum ConfigChange {
    /// 后端已完成读取与解析，直接携带最新完整动态配置快照与修订号。
    Snapshot {
        config: Arc<DynamicConfig>,
        revision: ConfigRevision,
    },
    /// 配置可能已变化，需重新调用 [`ConfigBackend::load_config`] 获取最新内容。
    Invalidated,
}

impl ConfigChange {
    /// 以完整配置值与修订号构造快照变更事件，避免调用方手写 `Arc::new`。
    pub fn snapshot(config: DynamicConfig, revision: ConfigRevision) -> Self {
        Self::Snapshot {
            config: Arc::new(config),
            revision,
        }
    }
}

/// 动态配置持久化后端核心契约（仅持久化读写）。
///
/// - 全量读：[`load_config`](Self::load_config)；
/// - 原子写：[`modify_all`](Self::modify_all)（在后端并发保护域内完成「读-改-校验-写」并返回持久化快照）。
///
/// 变更检测由独立的 [`ConfigChangeSource`](crate::store::ConfigChangeSource) 承担，
/// 内存权威快照、本地修订号、指标与细粒度通知由 [`ConfigRuntime`]（`CachedConfigStore`）统一提供。
#[async_trait]
pub trait ConfigBackend: Send + Sync {
    /// 拉取最新的完整动态配置内容及其修订号。
    async fn load_config(&self) -> ConfigStoreResult<VersionedConfig>;

    /// 在后端并发保护下执行原子的「读-改-校验-写」，并返回已持久化的新快照及修订号。
    ///
    /// 闭包返回 `Err` 或 `config.validate()` 失败时整体回滚/放弃写入，
    /// 且必须完整透传原始 [`StoreError`] 类型链。
    async fn modify_all(&self, modify: ConfigModify) -> ConfigStoreResult<VersionedConfig>;
}

/// 配置仓库只读视图。
///
/// # 设计原理（Why）
/// 数据面运行态、可观测性与控制台只读列表仅需消费共享快照、修订号与指标，
/// 不应被迫依赖写入能力。将只读能力独立为 [`ConfigView`]，读写能力统一的
/// [`ConfigRuntime`] 以本特型为父特型，消费方按最小权限选择 `Arc<dyn ConfigView>`
/// 或 `Arc<dyn ConfigRuntime>`，同时杜绝为读取而深拷贝整份配置。
pub trait ConfigView: Send + Sync {
    /// 返回当前权威共享快照（零拷贝）。
    fn snapshot(&self) -> Arc<DynamicConfig>;

    /// 返回当前配置仓库实例的本地修订号，仅在本实例生命周期内单调递增。
    fn current_local_revision(&self) -> u64;

    /// 原子返回同一时刻的权威配置快照与本地修订号。
    ///
    /// # 设计原理（Why）
    /// 分两次调用 `snapshot()` 与 `current_local_revision()` 期间可能插入新提交，
    /// 导致应用旧配置却标记新修订号，进而把后续新快照误判为陈旧事件丢弃。
    /// 需要成对消费快照与修订号的恢复/重试路径必须使用本接口。
    fn snapshot_with_revision(&self) -> (Arc<DynamicConfig>, u64);

    /// 返回当前配置仓库实例的 Prometheus 指标快照。
    fn metric_families(&self) -> Vec<prometheus::proto::MetricFamily>;
}

/// 面向控制面/控制台的权威配置仓库运行期接口（只读视图 + 写入与生命周期能力）。
///
/// 由 `CachedConfigStore` 装饰器实现：包装任意 [`ConfigBackend`] 持久化后端，
/// 维护权威共享快照、本地修订号、Prometheus 指标与细粒度 [`ConfigNotification`] 订阅。
/// 只读消费方应优先依赖 [`ConfigView`]，避免获得不必要的写入权限。
#[async_trait]
pub trait ConfigRuntime: ConfigView {
    /// 原子修改并立即提交权威快照、广播细粒度通知。
    ///
    /// 变更维度由装饰器对比前后快照推断，适用于外部来源或未声明维度的通用写路径；
    /// 已知变更维度的调用方应优先使用 [`ConfigRuntime::modify_all_with_mask`]。
    async fn modify_all(&self, modify: ConfigModify) -> ConfigStoreResult<()>;

    /// 携带明确变更维度声明地原子修改配置，跳过全量结构 diff 比较。
    ///
    /// # 契约
    /// - `mask` 必须覆盖本次闭包相对当前权威快照引起的全部维度变更；空掩码由装饰器回退全量 diff。
    /// - 同实例本地写由装饰器串行执行并保序提交；若后端可能存在绕过本实例的外部写者并发修改，
    ///   应使用 [`modify_all`](Self::modify_all) 走全量 diff，避免声明掩码遗漏外部已合入快照的其它维度。
    /// - 默认实现退化为 [`modify_all`](Self::modify_all)，由支持声明的装饰器覆盖。
    async fn modify_all_with_mask(
        &self,
        _mask: ChangeMask,
        modify: ConfigModify,
    ) -> ConfigStoreResult<()> {
        self.modify_all(modify).await
    }

    /// 订阅细粒度配置变更通知流（含差异掩码与发现源增量）。
    async fn subscribe(&self) -> ConfigStoreResult<broadcast::Receiver<ConfigNotification>>;

    /// 停止监听任务并通知底层后端释放后台资源。
    ///
    /// 同步兜底接口：立即发出取消信号并中止后台任务，不等待任务收尾。
    fn shutdown(&self);

    /// 优雅停止监听任务与变更源后台任务，在限定超时内等待其退出并回收句柄。
    async fn shutdown_gracefully(&self);
}
