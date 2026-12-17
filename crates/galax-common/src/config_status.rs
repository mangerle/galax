//! 动态配置发布与节点生效状态契约（数据面节点、控制台与运维共享）。
//!
//! # 设计原理（Why）
//! 配置仓库写入成功只代表“持久化成功”，不代表数据面代际已成功编译发布。
//! 将发布状态建模为独立的结构化契约（而非在日志中散落字符串）后：
//! - 节点可在内部运行态接口与 `/health` 中暴露当前生效代际、最近成功修订号与失败明细；
//! - 控制台可向目标节点拉取并聚合生效状态，前端以统一状态指示/异常告警展示；
//! - 发布失败分类与实体类型使用共享枚举序列化为 snake_case 字符串，前后端共享稳定代码契约。

use std::fmt;

use serde::{Deserialize, Serialize};

/// 节点配置发布与生效状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigApplyState {
    /// 节点尚未完成首次配置发布（启动中）。
    Starting,
    /// 正在编译并尝试发布新代际配置。
    Publishing,
    /// 目标配置已生效且无待收敛脏维度。
    Applied,
    /// 已提交代际但仍有待收敛项（修订号领先、发现源同步或重试维度）。
    Pending,
    /// 最近一次发布失败，旧代际继续提供服务。
    Failed,
    /// 节点已进入优雅停机（Draining）状态。
    Draining,
}

impl ConfigApplyState {
    /// 返回适合日志与 JSON 输出的小写状态名。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Publishing => "publishing",
            Self::Applied => "applied",
            Self::Pending => "pending",
            Self::Failed => "failed",
            Self::Draining => "draining",
        }
    }
}

impl fmt::Display for ConfigApplyState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 处于 `Pending` 状态时的结构化原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigApplyPendingReason {
    /// 配置仓库目标修订号领先于当前生效修订号。
    RevisionPending,
    /// 存在等待下一次重试收敛的脏变更维度。
    PendingDimensions,
    /// 新代际已提交，但服务发现源同步未全部成功，等待定时重试。
    DiscoverySyncFailed,
}

impl ConfigApplyPendingReason {
    /// 返回稳定的小写代码。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RevisionPending => "revision_pending",
            Self::PendingDimensions => "pending_dimensions",
            Self::DiscoverySyncFailed => "discovery_sync_failed",
        }
    }
}

impl fmt::Display for ConfigApplyPendingReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 配置发布失败分类代码（前后端共享稳定枚举）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigApplyFailureCategory {
    /// 静态站点模型或编译期配置非法。
    StaticSiteConfigInvalid,
    /// 静态站点 root 目录不存在。
    StaticSiteRootNotFound,
    /// 静态站点 root 无法规范化或读取元数据。
    StaticSiteRootInvalid,
    /// 静态站点 root 不是目录。
    StaticSiteRootNotDirectory,
    /// 静态站点 root 指向文件系统根目录等禁止位置。
    StaticSiteRootForbidden,
    /// 路由编译/注册失败。
    RouteCompile,
    /// 通用配置编译失败（TLS/MCP/插件/其他）。
    ConfigCompile,
    /// 新代际已提交但发现源同步失败。
    DiscoverySync,
    /// 乐观并发提交重试耗尽。
    ConcurrencyExhausted,
}

impl ConfigApplyFailureCategory {
    /// 返回稳定的小写代码。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StaticSiteConfigInvalid => "static_site_config_invalid",
            Self::StaticSiteRootNotFound => "static_site_root_not_found",
            Self::StaticSiteRootInvalid => "static_site_root_invalid",
            Self::StaticSiteRootNotDirectory => "static_site_root_not_directory",
            Self::StaticSiteRootForbidden => "static_site_root_forbidden",
            Self::RouteCompile => "route_compile",
            Self::ConfigCompile => "config_compile",
            Self::DiscoverySync => "discovery_sync",
            Self::ConcurrencyExhausted => "concurrency_exhausted",
        }
    }
}

impl ConfigApplyFailureCategory {
    /// 返回不包含站点 ID / 文件系统路径等敏感上下文的脱敏中文摘要，
    /// 供无管理权限的普通用户与无鉴权 `/health` 摘要使用。
    pub const fn summary_zh(self) -> &'static str {
        match self {
            Self::StaticSiteConfigInvalid => "静态站点配置非法",
            Self::StaticSiteRootNotFound => "静态站点 root 目录不存在",
            Self::StaticSiteRootInvalid => "静态站点 root 目录无效",
            Self::StaticSiteRootNotDirectory => "静态站点 root 不是目录",
            Self::StaticSiteRootForbidden => "静态站点 root 位置被禁止",
            Self::RouteCompile => "路由编译失败",
            Self::ConfigCompile => "配置编译失败",
            Self::DiscoverySync => "服务发现源同步失败",
            Self::ConcurrencyExhausted => "配置并发提交重试耗尽",
        }
    }
}

impl fmt::Display for ConfigApplyFailureCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 配置失败归属的实体类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigApplyEntityKind {
    /// 静态站点。
    StaticSite,
    /// 路由。
    Route,
    /// 全局配置（含服务发现同步等配置级失败）。
    Config,
}

impl ConfigApplyEntityKind {
    /// 返回稳定的小写代码。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StaticSite => "static_site",
            Self::Route => "route",
            Self::Config => "config",
        }
    }
}

impl fmt::Display for ConfigApplyEntityKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 发布失败中的实体级明细。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigApplyEntityFailure {
    /// 实体类型。
    pub entity_type: ConfigApplyEntityKind,
    /// 实体标识（站点 ID、路由 ID 等）。
    pub entity_id: String,
    /// 中文失败原因。
    pub reason: String,
    /// 可选补充上下文（如静态站点配置的 root 路径）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// 配置发布/发现同步失败详情。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigApplyFailure {
    /// 失败分类代码。
    pub category: ConfigApplyFailureCategory,
    /// 面向运维与用户的完整中文错误摘要。
    pub message: String,
    /// 触发失败的配置修订号。
    pub attempted_revision: u64,
    /// 失败发生时间（Unix 毫秒）。
    pub occurred_at_ms: i64,
    /// 实体级失败明细（编译失败时可同时列出多个失败站点）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entities: Vec<ConfigApplyEntityFailure>,
}

/// 当前生效代际中的静态站点摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveStaticSite {
    /// 站点 ID。
    pub id: String,
    /// 配置声明的 root 原值。
    pub configured_root: String,
    /// 编译期 canonicalize 后的实际 root 绝对路径。
    pub resolved_root: String,
}

/// 节点动态配置发布与生效状态快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigApplyStatus {
    /// 发布状态机当前状态。
    pub state: ConfigApplyState,
    /// 处于 `Pending` 时的结构化原因。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_reason: Option<ConfigApplyPendingReason>,
    /// 节点生命周期状态（`starting` / `ready` / `draining` / `failed`）。
    pub lifecycle: String,
    /// 当前数据面生效代际编号。
    pub active_generation: u64,
    /// 当前数据面生效配置修订号。
    pub active_revision: u64,
    /// 节点配置仓库当前目标修订号（用于判断尚未收敛的领先写入）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desired_revision: Option<u64>,
    /// 当前生效路由总数（显式路由 + 自动发现兜底路由）。
    pub active_routes_count: usize,
    /// 当前生效静态站点摘要列表（按 ID 排序）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_static_sites: Vec<ActiveStaticSite>,
    /// 最近一次尝试应用的修订号（成功或失败均更新）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt_revision: Option<u64>,
    /// 最近一次成功发布生效的配置修订号；首次成功发布前为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_revision: Option<u64>,
    /// 最近一次成功发布生效的代际编号；首次成功发布前为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_generation: Option<u64>,
    /// 最近一次成功发布时间（Unix 毫秒）；首次成功发布前为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_at_ms: Option<i64>,
    /// 控制面累计发布失败次数。
    pub failure_count: u64,
    /// 等待下一次重试收敛的变更维度。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_dimensions: Vec<String>,
    /// 最近一次发布或发现同步失败详情；完整收敛成功后清空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure: Option<ConfigApplyFailure>,
}

/// 控制台聚合视图中的单节点生效状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeConfigApplyStatus {
    /// 节点标识。
    pub node_id: String,
    /// 查询成功时的节点生效状态。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ConfigApplyStatus>,
    /// 查询失败时的中文错误描述。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_status_serializes_camel_case_contract() {
        let status = ConfigApplyStatus {
            state: ConfigApplyState::Failed,
            pending_reason: None,
            lifecycle: "ready".to_string(),
            active_generation: 3,
            active_revision: 2,
            desired_revision: Some(4),
            active_routes_count: 1,
            active_static_sites: vec![ActiveStaticSite {
                id: "web".to_string(),
                configured_root: "/data/a".to_string(),
                resolved_root: "/data/a".to_string(),
            }],
            last_attempt_revision: Some(4),
            last_success_revision: Some(2),
            last_success_generation: Some(3),
            last_success_at_ms: Some(1_700_000_000_000),
            failure_count: 5,
            pending_dimensions: vec!["StaticSites".to_string()],
            last_failure: Some(ConfigApplyFailure {
                category: ConfigApplyFailureCategory::StaticSiteRootNotFound,
                message: "root 不存在".to_string(),
                attempted_revision: 4,
                occurred_at_ms: 1_700_000_001_000,
                entities: vec![ConfigApplyEntityFailure {
                    entity_type: ConfigApplyEntityKind::StaticSite,
                    entity_id: "web".to_string(),
                    reason: "目录不存在".to_string(),
                    detail: Some("/data/a".to_string()),
                }],
            }),
        };
        let value = serde_json::to_value(&status).expect("状态序列化应成功");
        assert_eq!(value["state"], "failed");
        assert_eq!(value["activeGeneration"], 3);
        assert_eq!(value["lastSuccessRevision"], 2);
        assert_eq!(
            value["lastFailure"]["category"],
            "static_site_root_not_found"
        );
        assert_eq!(
            value["lastFailure"]["entities"][0]["entityType"],
            "static_site"
        );
        assert_eq!(value["activeStaticSites"][0]["resolvedRoot"], "/data/a");
    }

    #[test]
    fn typed_status_codes_serialize_stably() {
        assert_eq!(
            serde_json::to_string(&ConfigApplyState::Publishing).expect("序列化状态应成功"),
            "\"publishing\""
        );
        assert_eq!(
            serde_json::to_string(&ConfigApplyPendingReason::DiscoverySyncFailed)
                .expect("序列化 pending 原因应成功"),
            "\"discovery_sync_failed\""
        );
        assert_eq!(
            serde_json::to_string(&ConfigApplyEntityKind::Route).expect("序列化实体类型应成功"),
            "\"route\""
        );
        assert_eq!(
            ConfigApplyFailureCategory::StaticSiteRootInvalid.as_str(),
            "static_site_root_invalid"
        );
        assert!(
            ConfigApplyFailureCategory::StaticSiteRootNotFound
                .summary_zh()
                .contains("静态站点")
        );
    }
}
