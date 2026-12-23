//! 控制台节点注册与心跳应用服务，隔离 HTTP handler 与节点存储层。

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use galax_common::{
    ConfigApplyState, ConfigApplyStatus, NodeConfigApplyStatus, NodeHeartbeat, NodeSelector,
    is_safe_node_report_ip,
};
use serde::Serialize;

use super::security::now_secs_i64;
pub(crate) use crate::admin::NodeRecord;
use crate::admin::{AdminError, AdminResult, NodeRegistration, NodeRegistryStore};
use crate::runtime::{NodeRuntimeClient, RuntimeNodeError};

/// 集群视角下单节点的动态配置收敛状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeConfigSyncState {
    Synced,
    Pending,
    Lagging,
    Failed,
    Unreachable,
    Offline,
}

impl NodeConfigSyncState {
    /// 异常优先排序权重，确保运维打开页面即可看到最需关注的问题节点。
    fn sort_rank(self) -> u8 {
        match self {
            Self::Failed => 0,
            Self::Unreachable => 1,
            Self::Lagging => 2,
            Self::Pending => 3,
            Self::Synced => 4,
            Self::Offline => 5,
        }
    }
}

/// 集群节点治理顶部汇总指标。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterNodesSummary {
    pub total_nodes: usize,
    pub online_nodes: usize,
    pub offline_nodes: usize,
    pub synced_nodes: usize,
    pub pending_nodes: usize,
    pub lagging_nodes: usize,
    pub failed_nodes: usize,
    pub unreachable_nodes: usize,
    pub target_revision: Option<u64>,
    pub version_consistent: bool,
    pub unique_versions: Vec<String>,
}

/// 单个注册节点的聚合治理视图（合并心跳注册信息与实时配置生效状态）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterNodeOverviewItem {
    pub node_id: String,
    pub api_url: String,
    pub version: String,
    pub started_at: i64,
    pub last_heartbeat_at: i64,
    pub metadata: String,
    pub online: bool,
    pub config_sync_state: NodeConfigSyncState,
    pub config_status: Option<ConfigApplyStatus>,
    pub config_error: Option<String>,
}

/// 集群节点治理全量聚合响应。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterNodesOverview {
    pub generated_at: i64,
    pub summary: ClusterNodesSummary,
    pub nodes: Vec<ClusterNodeOverviewItem>,
}

/// 控制台节点注册与心跳应用服务。
#[derive(Clone)]
pub(crate) struct NodeApplication {
    store: Arc<dyn NodeRegistryStore>,
}

impl NodeApplication {
    pub(crate) fn new(store: Arc<dyn NodeRegistryStore>) -> Self {
        Self { store }
    }

    /// 校验、规范化网关节点心跳载荷并写入注册表。
    pub(crate) async fn record_heartbeat(&self, payload: NodeHeartbeat) -> AdminResult<()> {
        if payload.service_port == 0 || payload.observability_port == 0 {
            return Err(AdminError::Validation(
                "servicePort 与 observabilityPort 均不能为 0".to_string(),
            ));
        }
        if payload.version.len() > 64 || payload.metadata.len() > 1024 {
            return Err(AdminError::Validation(
                "节点心跳字段长度超出限制".to_string(),
            ));
        }
        if payload.ip.trim().is_empty() {
            return Err(AdminError::Validation("节点心跳必须携带 ip".to_string()));
        }
        let node_ip = payload
            .ip
            .trim()
            .parse::<IpAddr>()
            .map_err(|_| AdminError::Validation("节点上报的 ip 格式非法".to_string()))?;
        if !is_safe_node_report_ip(node_ip) {
            return Err(AdminError::Validation(
                "节点上报的 ip 属于回环、链路本地、组播或保留地址，禁止作为运行态查询目标"
                    .to_string(),
            ));
        }
        let node_id = SocketAddr::new(node_ip, payload.service_port).to_string();
        let api_url = format!(
            "http://{}",
            SocketAddr::new(node_ip, payload.observability_port)
        );
        if api_url.len() > 512 {
            return Err(AdminError::Validation(
                "推导出的节点运行态地址过长".to_string(),
            ));
        }
        let registration = NodeRegistration {
            node_id,
            api_url,
            version: payload.version,
            started_at: payload.started_at,
            metadata: payload.metadata,
        };
        self.store
            .upsert_node_heartbeat(registration, now_secs_i64())
            .await
    }

    /// 查询全部已注册节点及其在线状态。
    pub(crate) async fn list_nodes(&self) -> AdminResult<Vec<NodeRecord>> {
        self.store.list_nodes(now_secs_i64()).await
    }

    /// 聚合节点心跳注册表与在线节点的动态配置生效状态。
    ///
    /// # 设计原理（Why）
    /// 节点列表查询失败不应因单个节点观测端不可达或并发心跳窗口竞态而返回 503；
    /// 将运行态抓取异常降级为节点级 `unreachable` 状态与原因说明，保障运维仍可定位全集群现状。
    pub(crate) async fn cluster_overview(
        &self,
        runtime_client: &NodeRuntimeClient,
    ) -> AdminResult<ClusterNodesOverview> {
        let records = self.list_nodes().await?;
        let has_online = records.iter().any(|node| node.online);
        let apply_statuses = if has_online {
            match runtime_client
                .config_apply_status(&NodeSelector::Cluster)
                .await
            {
                Ok(statuses) => statuses,
                Err(error)
                    if matches!(
                        error.downcast_ref::<RuntimeNodeError>(),
                        Some(RuntimeNodeError::NoOnlineNode)
                    ) =>
                {
                    Vec::new()
                }
                Err(error) => {
                    let message = format!("拉取节点配置生效状态失败: {error}");
                    log::warn!("{message}");
                    records
                        .iter()
                        .filter(|node| node.online)
                        .map(|node| NodeConfigApplyStatus {
                            node_id: node.node_id.clone(),
                            status: None,
                            error: Some(message.clone()),
                        })
                        .collect()
                }
            }
        } else {
            Vec::new()
        };
        Ok(build_cluster_nodes_overview(
            records,
            apply_statuses,
            now_secs_i64(),
        ))
    }
}

/// 纯函数：合并注册节点记录与配置生效状态，计算目标修订、同步状态与版本一致性。
fn build_cluster_nodes_overview(
    records: Vec<NodeRecord>,
    apply_statuses: Vec<NodeConfigApplyStatus>,
    generated_at: i64,
) -> ClusterNodesOverview {
    let status_map: HashMap<String, NodeConfigApplyStatus> = apply_statuses
        .into_iter()
        .map(|item| (item.node_id.clone(), item))
        .collect();
    let target_revision = resolve_target_revision(&records, &status_map);
    let unique_versions = collect_unique_versions(&records);
    let version_consistent = unique_versions.len() <= 1;

    let mut summary = ClusterNodesSummary {
        total_nodes: records.len(),
        online_nodes: 0,
        offline_nodes: 0,
        synced_nodes: 0,
        pending_nodes: 0,
        lagging_nodes: 0,
        failed_nodes: 0,
        unreachable_nodes: 0,
        target_revision,
        version_consistent,
        unique_versions,
    };
    let mut nodes = Vec::with_capacity(records.len());
    for record in records {
        let item = build_overview_item(record, &status_map, target_revision);
        record_item_in_summary(&mut summary, &item);
        nodes.push(item);
    }
    nodes.sort_by(|left, right| {
        left.config_sync_state
            .sort_rank()
            .cmp(&right.config_sync_state.sort_rank())
            .then_with(|| left.node_id.cmp(&right.node_id))
    });
    ClusterNodesOverview {
        generated_at,
        summary,
        nodes,
    }
}

fn resolve_target_revision(
    records: &[NodeRecord],
    status_map: &HashMap<String, NodeConfigApplyStatus>,
) -> Option<u64> {
    let max_desired = records
        .iter()
        .filter(|node| node.online)
        .filter_map(|node| status_map.get(&node.node_id))
        .filter_map(|entry| entry.status.as_ref())
        .filter_map(|status| status.desired_revision)
        .max();
    if max_desired.is_some() {
        return max_desired;
    }
    records
        .iter()
        .filter(|node| node.online)
        .filter_map(|node| status_map.get(&node.node_id))
        .filter_map(|entry| entry.status.as_ref())
        .map(|status| status.active_revision)
        .max()
}

fn collect_unique_versions(records: &[NodeRecord]) -> Vec<String> {
    let mut versions = BTreeSet::new();
    for record in records {
        let trimmed = record.version.trim();
        if !trimmed.is_empty() {
            versions.insert(trimmed.to_string());
        }
    }
    versions.into_iter().collect()
}

fn build_overview_item(
    record: NodeRecord,
    status_map: &HashMap<String, NodeConfigApplyStatus>,
    target_revision: Option<u64>,
) -> ClusterNodeOverviewItem {
    let (config_sync_state, config_status, config_error) = if !record.online {
        (NodeConfigSyncState::Offline, None, None)
    } else if let Some(entry) = status_map.get(&record.node_id) {
        if entry.error.is_some() || entry.status.is_none() {
            (
                NodeConfigSyncState::Unreachable,
                None,
                entry
                    .error
                    .clone()
                    .or_else(|| Some("节点未返回配置生效状态".to_string())),
            )
        } else {
            let status = entry.status.clone();
            let sync_state = match status.as_ref() {
                Some(st) => classify_online_sync_state(st, target_revision),
                None => NodeConfigSyncState::Unreachable,
            };
            (sync_state, status, None)
        }
    } else {
        (
            NodeConfigSyncState::Unreachable,
            None,
            Some("尚未获取到节点配置生效状态".to_string()),
        )
    };
    ClusterNodeOverviewItem {
        node_id: record.node_id,
        api_url: record.api_url,
        version: record.version,
        started_at: record.started_at,
        last_heartbeat_at: record.last_heartbeat_at,
        metadata: record.metadata,
        online: record.online,
        config_sync_state,
        config_status,
        config_error,
    }
}

fn classify_online_sync_state(
    status: &ConfigApplyStatus,
    target_revision: Option<u64>,
) -> NodeConfigSyncState {
    match status.state {
        ConfigApplyState::Failed => NodeConfigSyncState::Failed,
        ConfigApplyState::Starting
        | ConfigApplyState::Publishing
        | ConfigApplyState::Pending
        | ConfigApplyState::Draining => NodeConfigSyncState::Pending,
        ConfigApplyState::Applied => {
            if target_revision.is_some_and(|target| status.active_revision < target) {
                NodeConfigSyncState::Lagging
            } else {
                NodeConfigSyncState::Synced
            }
        }
    }
}

fn record_item_in_summary(summary: &mut ClusterNodesSummary, item: &ClusterNodeOverviewItem) {
    if item.online {
        summary.online_nodes += 1;
    } else {
        summary.offline_nodes += 1;
    }
    match item.config_sync_state {
        NodeConfigSyncState::Synced => summary.synced_nodes += 1,
        NodeConfigSyncState::Pending => summary.pending_nodes += 1,
        NodeConfigSyncState::Lagging => summary.lagging_nodes += 1,
        NodeConfigSyncState::Failed => summary.failed_nodes += 1,
        NodeConfigSyncState::Unreachable => summary.unreachable_nodes += 1,
        NodeConfigSyncState::Offline => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_node(node_id: &str, version: &str, online: bool) -> NodeRecord {
        NodeRecord {
            node_id: node_id.to_string(),
            api_url: format!("http://{node_id}"),
            version: version.to_string(),
            started_at: 100,
            last_heartbeat_at: 200,
            metadata: String::new(),
            online,
        }
    }

    fn sample_status(
        state: ConfigApplyState,
        active_revision: u64,
        desired_revision: Option<u64>,
    ) -> ConfigApplyStatus {
        ConfigApplyStatus {
            state,
            pending_reason: None,
            lifecycle: "ready".to_string(),
            active_generation: active_revision,
            active_revision,
            desired_revision,
            active_routes_count: 10,
            active_static_sites: Vec::new(),
            last_attempt_revision: Some(active_revision),
            last_success_revision: Some(active_revision),
            last_success_generation: Some(active_revision),
            last_success_at_ms: Some(1_700_000_000_000),
            failure_count: 0,
            pending_dimensions: Vec::new(),
            last_failure: None,
        }
    }

    #[test]
    fn build_overview_handles_empty_and_all_offline_clusters() {
        let empty = build_cluster_nodes_overview(Vec::new(), Vec::new(), 1000);
        assert_eq!(empty.summary.total_nodes, 0);
        assert!(empty.summary.version_consistent);
        assert_eq!(empty.summary.target_revision, None);

        let offline = build_cluster_nodes_overview(
            vec![sample_node("node-off", "1.5.0", false)],
            vec![NodeConfigApplyStatus {
                node_id: "node-off".to_string(),
                status: Some(sample_status(ConfigApplyState::Applied, 9, Some(9))),
                error: None,
            }],
            1000,
        );
        assert_eq!(offline.summary.offline_nodes, 1);
        assert_eq!(offline.summary.online_nodes, 0);
        assert_eq!(offline.summary.target_revision, None);
        assert_eq!(
            offline.nodes[0].config_sync_state,
            NodeConfigSyncState::Offline
        );
        assert!(offline.nodes[0].config_status.is_none());
    }

    #[test]
    fn build_overview_classifies_and_sorts_anomalies_first() {
        let records = vec![
            sample_node("node-synced", "1.5.0", true),
            sample_node("node-offline", "1.5.0", false),
            sample_node("node-pending", "1.5.0", true),
            sample_node("node-lagging", "1.4.0", true),
            sample_node("node-unreachable", "1.5.0", true),
            sample_node("node-failed", "1.5.0", true),
        ];
        let statuses = vec![
            NodeConfigApplyStatus {
                node_id: "node-synced".to_string(),
                status: Some(sample_status(ConfigApplyState::Applied, 5, Some(5))),
                error: None,
            },
            NodeConfigApplyStatus {
                node_id: "node-pending".to_string(),
                status: Some(sample_status(ConfigApplyState::Pending, 4, Some(5))),
                error: None,
            },
            NodeConfigApplyStatus {
                node_id: "node-lagging".to_string(),
                status: Some(sample_status(ConfigApplyState::Applied, 4, Some(4))),
                error: None,
            },
            NodeConfigApplyStatus {
                node_id: "node-unreachable".to_string(),
                status: None,
                error: Some("连接超时".to_string()),
            },
            NodeConfigApplyStatus {
                node_id: "node-failed".to_string(),
                status: Some(sample_status(ConfigApplyState::Failed, 3, Some(5))),
                error: None,
            },
        ];

        let overview = build_cluster_nodes_overview(records, statuses, 1234);
        assert_eq!(overview.generated_at, 1234);
        assert_eq!(overview.summary.total_nodes, 6);
        assert_eq!(overview.summary.online_nodes, 5);
        assert_eq!(overview.summary.offline_nodes, 1);
        assert_eq!(overview.summary.synced_nodes, 1);
        assert_eq!(overview.summary.pending_nodes, 1);
        assert_eq!(overview.summary.lagging_nodes, 1);
        assert_eq!(overview.summary.failed_nodes, 1);
        assert_eq!(overview.summary.unreachable_nodes, 1);
        assert_eq!(overview.summary.target_revision, Some(5));
        assert!(!overview.summary.version_consistent);
        assert_eq!(overview.summary.unique_versions, vec!["1.4.0", "1.5.0"]);

        let ordered_ids: Vec<&str> = overview.nodes.iter().map(|n| n.node_id.as_str()).collect();
        assert_eq!(
            ordered_ids,
            vec![
                "node-failed",
                "node-unreachable",
                "node-lagging",
                "node-pending",
                "node-synced",
                "node-offline",
            ]
        );
    }

    #[test]
    fn resolve_target_revision_falls_back_to_max_active_revision() {
        let records = vec![
            sample_node("node-a", "1.5.0", true),
            sample_node("node-b", "1.5.0", true),
        ];
        let statuses = vec![
            NodeConfigApplyStatus {
                node_id: "node-a".to_string(),
                status: Some(sample_status(ConfigApplyState::Applied, 2, None)),
                error: None,
            },
            NodeConfigApplyStatus {
                node_id: "node-b".to_string(),
                status: Some(sample_status(ConfigApplyState::Applied, 4, None)),
                error: None,
            },
        ];
        let overview = build_cluster_nodes_overview(records, statuses, 100);
        assert_eq!(overview.summary.target_revision, Some(4));
        assert_eq!(overview.summary.lagging_nodes, 1);
        assert_eq!(overview.summary.synced_nodes, 1);
        assert!(overview.summary.version_consistent);
    }
}
