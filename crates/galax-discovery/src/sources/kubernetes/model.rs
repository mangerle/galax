//! Kubernetes `discovery.k8s.io/v1` EndpointSlice API 响应模型。
//!
//! 所有非必需字段均标注 `#[serde(default)]`，防止不同 K8s 发行版字段增删导致反序列化失败。

use std::collections::HashMap;

use serde::Deserialize;

/// K8s List 分页元数据。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ListMeta {
    #[serde(default, rename = "continue")]
    pub continue_token: String,
}

/// EndpointSlice 列表响应（`/apis/discovery.k8s.io/v1/[namespaces/{ns}/]endpointslices`）。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EndpointSliceList {
    #[serde(default)]
    pub metadata: ListMeta,
    #[serde(default)]
    pub items: Vec<EndpointSlice>,
}

/// 单个 EndpointSlice 资源对象。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EndpointSlice {
    #[serde(default)]
    pub metadata: ObjectMeta,
    #[serde(default)]
    pub address_type: String,
    #[serde(default)]
    pub endpoints: Vec<Endpoint>,
    #[serde(default)]
    pub ports: Vec<EndpointPort>,
}

/// K8s 通用对象元数据子集。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ObjectMeta {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub namespace: String,
    #[serde(default)]
    pub labels: HashMap<String, String>,
}

/// EndpointSlice 中的单个后端端点。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Endpoint {
    #[serde(default)]
    pub addresses: Vec<String>,
    #[serde(default)]
    pub conditions: Option<EndpointConditions>,
    #[serde(default)]
    pub node_name: Option<String>,
    #[serde(default)]
    pub zone: Option<String>,
    #[serde(default)]
    pub target_ref: Option<TargetReference>,
}

impl Endpoint {
    /// 判断端点是否可用于接收流量：
    /// 遵循 Kubernetes EndpointSlice 语义——未显式标记 `ready == false` 且 `serving != false` 且未 `terminating == true`。
    pub(super) fn is_routable(&self) -> bool {
        let Some(cond) = &self.conditions else {
            return true;
        };
        if cond.terminating == Some(true) {
            return false;
        }
        if cond.serving == Some(false) {
            return false;
        }
        cond.ready != Some(false)
    }
}

/// 端点健康状态条件。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EndpointConditions {
    #[serde(default)]
    pub ready: Option<bool>,
    #[serde(default)]
    pub serving: Option<bool>,
    #[serde(default)]
    pub terminating: Option<bool>,
}

/// 端点关联目标对象引用（通常为 Pod）。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct TargetReference {
    #[serde(default)]
    pub name: Option<String>,
}

/// EndpointSlice 暴露端口定义。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EndpointPort {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
}
