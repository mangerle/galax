use axum::{
    Extension,
    extract::{Query, State},
};
use serde::Serialize;
use std::sync::Arc;

use super::common::*;
use crate::models::UserRole;
use crate::server::AppState;
use galax_common::{ConfigApplyFailure, ConfigApplyStatus, NodeConfigApplyStatus, SystemMetrics};

/// 运行监控指标接口（节点运行态通过 HTTP 客户端查询并做短时缓存）。
pub async fn metrics_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<NodeSelectionQuery>,
) -> ApiResult<Arc<SystemMetrics>> {
    let collected = state
        .runtime_client()
        .metrics(&query.selector())
        .await
        .map_err(|error| ApiError::internal("采集运行监控指标失败", error))?;
    ok_json(Arc::new(collected))
}

/// 节点动态配置生效状态聚合报告。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigStatusReport {
    /// 控制台配置仓库当前修订号（仅供参考，节点最终以自身期望/生效修订为准）。
    pub config_revision: u64,
    /// 目标节点生效状态列表。
    pub nodes: Vec<NodeConfigApplyStatus>,
}

/// 查询目标节点动态配置生效状态（已认证用户可用，供全局状态指示器与异常告警展示）。
///
/// # 设计原理（Why）
/// 静态站点 `root` 与失败实体明细属于 admin-only 敏感信息；服务端按当前登录角色进行
/// 投影：管理员获得完整节点详情，普通用户仅获得脱敏摘要（清空站点根目录、实体明细与
/// 节点内部接口错误文本），避免权限信息通过可观测性接口泄漏。
pub async fn config_status_handler(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Query(query): Query<NodeSelectionQuery>,
) -> ApiResult<ConfigStatusReport> {
    let nodes = state
        .runtime_client()
        .config_apply_status(&query.selector())
        .await
        .map_err(|error| ApiError::internal("查询节点配置生效状态失败", error))?;
    let nodes = project_nodes_for_role(nodes, current.role == UserRole::Admin);
    let config_revision = state.config_view.current_local_revision();
    ok_json(ConfigStatusReport {
        config_revision,
        nodes,
    })
}

/// 按角色投影节点状态：非管理员移除静态站点根目录、实体级失败明细与内部错误详情。
fn project_nodes_for_role(
    nodes: Vec<NodeConfigApplyStatus>,
    is_admin: bool,
) -> Vec<NodeConfigApplyStatus> {
    if is_admin {
        return nodes;
    }
    nodes
        .into_iter()
        .map(|mut node| {
            if node.error.is_some() {
                node.error = Some("无法获取该节点配置生效状态".to_string());
            }
            node.status = node.status.map(sanitize_config_status);
            node
        })
        .collect()
}

/// 对单个节点状态执行非管理员脱敏投影。
fn sanitize_config_status(mut status: ConfigApplyStatus) -> ConfigApplyStatus {
    status.active_static_sites.clear();
    status.last_failure = status.last_failure.take().map(sanitize_failure);
    status
}

/// 将失败详情投影为仅包含分类、脱敏摘要与时间信息的结构。
fn sanitize_failure(failure: ConfigApplyFailure) -> ConfigApplyFailure {
    ConfigApplyFailure {
        category: failure.category,
        message: failure.category.summary_zh().to_string(),
        attempted_revision: failure.attempted_revision,
        occurred_at_ms: failure.occurred_at_ms,
        entities: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_common::{
        ActiveStaticSite, ConfigApplyEntityFailure, ConfigApplyEntityKind,
        ConfigApplyFailureCategory, ConfigApplyPendingReason, ConfigApplyState,
    };

    #[test]
    fn non_admin_projection_redacts_static_paths_and_failure_details() {
        let status = ConfigApplyStatus {
            state: ConfigApplyState::Failed,
            pending_reason: Some(ConfigApplyPendingReason::PendingDimensions),
            lifecycle: "ready".to_string(),
            active_generation: 2,
            active_revision: 1,
            desired_revision: Some(3),
            active_routes_count: 2,
            active_static_sites: vec![ActiveStaticSite {
                id: "web".to_string(),
                configured_root: "/data/secret-root".to_string(),
                resolved_root: "/real/secret-root".to_string(),
            }],
            last_attempt_revision: Some(3),
            last_success_revision: Some(1),
            last_success_generation: Some(2),
            last_success_at_ms: Some(1_700_000_000_000),
            failure_count: 1,
            pending_dimensions: vec!["StaticSites".to_string()],
            last_failure: Some(ConfigApplyFailure {
                category: ConfigApplyFailureCategory::StaticSiteRootNotFound,
                message: "静态站点 [web] 的 root 目录 [/data/secret-root] 不存在".to_string(),
                attempted_revision: 3,
                occurred_at_ms: 1_700_000_001_000,
                entities: vec![ConfigApplyEntityFailure {
                    entity_type: ConfigApplyEntityKind::StaticSite,
                    entity_id: "web".to_string(),
                    reason: "目录不存在".to_string(),
                    detail: Some("/data/secret-root".to_string()),
                }],
            }),
        };
        let nodes = vec![
            NodeConfigApplyStatus {
                node_id: "node-a".to_string(),
                status: Some(status),
                error: None,
            },
            NodeConfigApplyStatus {
                node_id: "node-b".to_string(),
                status: None,
                error: Some("连接 http://10.0.0.1:9000 失败".to_string()),
            },
        ];

        let user_nodes = project_nodes_for_role(nodes.clone(), false);
        let user_status = user_nodes[0].status.as_ref().expect("管理员节点状态应保留");
        assert!(user_status.active_static_sites.is_empty());
        let failure = user_status.last_failure.as_ref().expect("失败摘要应保留");
        assert_eq!(
            failure.category,
            ConfigApplyFailureCategory::StaticSiteRootNotFound
        );
        assert_eq!(failure.message, "静态站点 root 目录不存在");
        assert!(failure.entities.is_empty());
        assert_eq!(
            user_nodes[1].error.as_deref(),
            Some("无法获取该节点配置生效状态")
        );

        let admin_nodes = project_nodes_for_role(nodes, true);
        let admin_status = admin_nodes[0]
            .status
            .as_ref()
            .expect("管理员节点状态应保留");
        assert_eq!(admin_status.active_static_sites.len(), 1);
        assert_eq!(
            admin_status
                .last_failure
                .as_ref()
                .and_then(|failure| failure.entities.first())
                .and_then(|entity| entity.detail.as_deref()),
            Some("/data/secret-root")
        );
        assert_eq!(
            admin_nodes[1].error.as_deref(),
            Some("连接 http://10.0.0.1:9000 失败")
        );
    }
}
