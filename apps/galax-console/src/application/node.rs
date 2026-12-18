//! 控制台节点注册与心跳应用服务，隔离 HTTP handler 与节点存储层。

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use galax_common::{NodeHeartbeat, is_safe_node_report_ip};

use super::security::now_secs_i64;
pub(crate) use crate::admin::NodeRecord;
use crate::admin::{AdminError, AdminResult, NodeRegistration, NodeRegistryStore};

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
}
