//! 动态配置发布与节点生效状态契约（数据面节点、控制台与运维共享）。
//!
//! # 设计原理（Why）
//! 配置仓库写入成功只代表“持久化成功”，不代表数据面代际已成功编译发布。
//! 将发布状态建模为独立的结构化契约（而非在日志中散落字符串）后：
//! - 节点可在内部运行态接口与 `/health` 中暴露当前生效代际、最近成功修订号与失败明细；
//! - 控制台可向目标节点拉取并聚合生效状态，前端以统一横幅展示“保存成功但未生效”的原因；
//! - 失败原因包含实体级明细（如静态站点 root 不存在/无法规范化），便于定位到具体配置项。

use serde::{Deserialize, Serialize};

/// 节点配置生效状态分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigApplyState {
    /// 节点尚未完成首次配置发布（启动中）。
    Starting,
    /// 目标配置已生效且无待收敛脏维度。
    Applied,
    /// 目标配置领先于已生效修订号，或存在待重试脏维度，正在收敛。
    Pending,
    /// 最近一次发布失败，旧代际继续提供服务。
    Failed,
}

impl ConfigApplyState {
    /// 返回适合日志与 JSON 输出的小写状态名。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Applied => "applied",
            Self::Pending => "pending",
            Self::Failed => "failed",
        }
    }
}

/// 发布失败中的实体级明细。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigApplyEntityFailure {
    /// 实体类型，例如 `static_site` / `route` / `config`。
    pub entity_type: String,
    /// 实体标识（站点 ID、路由 ID 等）。
    pub entity_id: String,
    /// 中文失败原因。
    pub reason: String,
    /// 可选补充上下文（如静态站点配置的 root 路径）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// 最近一次配置发布失败详情。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigApplyFailure {
    /// 失败分类代码，例如 `static_site_root_not_found` / `static_site_root_invalid`。
    pub category: String,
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

/// 节点动态配置生效状态快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigApplyStatus {
    /// 生效状态分类。
    pub state: ConfigApplyState,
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
    /// 最近一次成功发布生效的配置修订号。
    pub last_success_revision: u64,
    /// 最近一次成功发布生效的代际编号。
    pub last_success_generation: u64,
    /// 最近一次成功发布时间（Unix 毫秒）。
    pub last_success_at_ms: i64,
    /// 控制面累计发布失败次数。
    pub failure_count: u64,
    /// 等待下一次重试收敛的变更维度。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_dimensions: Vec<String>,
    /// 最近一次发布失败详情；成功提交新代际后清空。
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
            last_success_revision: 2,
            last_success_generation: 3,
            last_success_at_ms: 1_700_000_000_000,
            failure_count: 5,
            pending_dimensions: vec!["StaticSites".to_string()],
            last_failure: Some(ConfigApplyFailure {
                category: "static_site_root_not_found".to_string(),
                message: "root 不存在".to_string(),
                attempted_revision: 4,
                occurred_at_ms: 1_700_000_001_000,
                entities: vec![ConfigApplyEntityFailure {
                    entity_type: "static_site".to_string(),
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
}
