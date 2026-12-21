//! Kubernetes EndpointSlice API 拉取与服务实例映射。
//!
//! # 设计原理（Why）
//! 复用 `galax_common::k8s::K8sHttpClient` 统一完成 API Server 解析、异步 CA 加载、
//! Bound ServiceAccount Token 自动轮换与分页拉取；实例去重采用 `HashSet` 实现 O(1) 判定，
//! 彻底消除大规模 Service 下 O(N²) 线性去重退化。

use std::collections::{HashMap, HashSet};

use galax_common::k8s::{
    K8sClientParams, K8sHttpClient, K8sHttpError, MAX_K8S_LIST_PAGES, append_query_param,
    encode_query_component,
};
use galax_model::ServiceInstance;

use super::model::{EndpointPort, EndpointSlice, EndpointSliceList};
use crate::{DiscoveryError, DiscoveryResult};

/// EndpointSlice 归属 Service 名称的标准标签键。
const LABEL_SERVICE_NAME: &str = "kubernetes.io/service-name";

/// 解析后的 K8s API 访问上下文。
pub(super) struct K8sApiConnection {
    pub k8s: K8sHttpClient,
    pub endpoint_url: String,
    pub single_namespace: bool,
}

/// K8s 连接构建参数。
pub(super) struct K8sConnParams<'a> {
    pub source_id: &'a str,
    pub namespace: Option<&'a str>,
    pub label_selector: Option<&'a str>,
    pub api_server: Option<&'a str>,
    pub bearer_token: Option<&'a str>,
    pub ca_cert_path: Option<&'a str>,
    pub insecure_skip_tls_verify: bool,
}

/// 异步组装 K8s API 连接与复用型 [`K8sHttpClient`]。
pub(super) async fn build_k8s_connection(
    params: K8sConnParams<'_>,
) -> DiscoveryResult<K8sApiConnection> {
    let k8s = K8sHttpClient::new(K8sClientParams {
        api_server: params.api_server,
        bearer_token: params.bearer_token,
        ca_cert_path: params.ca_cert_path,
        insecure_skip_tls_verify: params.insecure_skip_tls_verify,
    })
    .await
    .map_err(|err| map_k8s_error(params.source_id, "初始化 Kubernetes 发现客户端", err))?;

    let (ns_segment, single_namespace) =
        match params.namespace.map(str::trim).filter(|s| !s.is_empty()) {
            Some(ns) => (format!("/namespaces/{ns}"), true),
            None => (String::new(), false),
        };

    let mut endpoint_url = format!(
        "{}/apis/discovery.k8s.io/v1{ns_segment}/endpointslices",
        k8s.base_url()
    );
    if let Some(selector) = params
        .label_selector
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        endpoint_url.push_str("?labelSelector=");
        endpoint_url.push_str(&encode_query_component(selector));
    }

    Ok(K8sApiConnection {
        k8s,
        endpoint_url,
        single_namespace,
    })
}

/// 分页拉取全量 EndpointSlice 并映射为 `service_name -> Vec<ServiceInstance>`。
pub(super) async fn fetch_endpointslices(
    source_id: &str,
    conn: &K8sApiConnection,
) -> DiscoveryResult<HashMap<String, Vec<ServiceInstance>>> {
    let mut all_slices = Vec::new();
    let mut continue_token = String::new();
    for _ in 0..MAX_K8S_LIST_PAGES {
        let url = if continue_token.is_empty() {
            conn.endpoint_url.clone()
        } else {
            append_query_param(&conn.endpoint_url, "continue", &continue_token)
        };
        let page: EndpointSliceList = conn
            .k8s
            .get_json(&url, "EndpointSlice 列表")
            .await
            .map_err(|err| map_k8s_error(source_id, "拉取 Kubernetes EndpointSlice", err))?;
        all_slices.extend(page.items);
        if page.metadata.continue_token.is_empty() {
            return parse_endpointslice_list(
                &EndpointSliceList {
                    metadata: Default::default(),
                    items: all_slices,
                },
                conn.single_namespace,
            );
        }
        continue_token = page.metadata.continue_token;
    }

    Err(DiscoveryError::unavailable(
        source_id.to_string(),
        "拉取 Kubernetes EndpointSlice",
        format!(
            "达到最大分页上限 ({MAX_K8S_LIST_PAGES} 页) 仍有剩余数据，拒绝截断覆盖服务发现快照"
        ),
    ))
}

fn map_k8s_error(source_id: &str, operation: &str, err: K8sHttpError) -> DiscoveryError {
    match err {
        K8sHttpError::Timeout { .. } => {
            DiscoveryError::timeout(source_id.to_string(), operation, err.to_string())
        }
        K8sHttpError::HttpStatus { message, .. } | K8sHttpError::Other(message) => {
            DiscoveryError::unavailable(source_id.to_string(), operation, message)
        }
    }
}

#[cfg(test)]
pub(super) fn parse_endpointslices_json(
    source_id: &str,
    raw_json: &str,
    single_namespace: bool,
) -> DiscoveryResult<HashMap<String, Vec<ServiceInstance>>> {
    let list: EndpointSliceList = serde_json::from_str(raw_json).map_err(|err| {
        DiscoveryError::unavailable(
            source_id.to_string(),
            "解析 EndpointSlice JSON",
            err.to_string(),
        )
    })?;
    parse_endpointslice_list(&list, single_namespace)
}

/// 将 EndpointSlice 列表纯函数转换为 Galax 服务实例映射（供单测与运行期共用）。
///
/// 映射规则：
/// - 始终注册全限定服务名 `<namespace>/<service>`（使用主 TCP 端口）；
/// - 若存在显式端口定义，额外注册 `<namespace>/<service>:<port>` 与 `<namespace>/<service>:<port_name>`；
/// - 单命名空间模式或 `default` 命名空间下，额外注册无冲突短名 `<service>`，兼容既有路由写法。
pub(super) fn parse_endpointslice_list(
    list: &EndpointSliceList,
    single_namespace: bool,
) -> DiscoveryResult<HashMap<String, Vec<ServiceInstance>>> {
    let mut result: HashMap<String, Vec<ServiceInstance>> = HashMap::new();
    let mut seen_ids: HashMap<String, HashSet<String>> = HashMap::new();
    let mut short_name_owners: HashMap<String, String> = HashMap::new();
    let mut ambiguous_short_names: HashSet<String> = HashSet::new();

    for slice in &list.items {
        collect_slice_instances(
            slice,
            single_namespace,
            &mut result,
            &mut seen_ids,
            &mut short_name_owners,
            &mut ambiguous_short_names,
        );
    }

    for dup in ambiguous_short_names {
        result.remove(&dup);
    }

    Ok(result)
}

fn collect_slice_instances(
    slice: &EndpointSlice,
    single_namespace: bool,
    result: &mut HashMap<String, Vec<ServiceInstance>>,
    seen_ids: &mut HashMap<String, HashSet<String>>,
    short_name_owners: &mut HashMap<String, String>,
    ambiguous_short_names: &mut HashSet<String>,
) {
    // 跳过 FQDN 外部域名切片（EndpointSlice IPv4/IPv6 为标准 Pod 端点）
    if slice.address_type.eq_ignore_ascii_case("FQDN") {
        return;
    }
    let Some(svc_name) = slice
        .metadata
        .labels
        .get(LABEL_SERVICE_NAME)
        .map(String::as_str)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let ns = if slice.metadata.namespace.is_empty() {
        "default"
    } else {
        slice.metadata.namespace.as_str()
    };

    let tcp_ports: Vec<&EndpointPort> = slice
        .ports
        .iter()
        .filter(|p| {
            p.port.is_some_and(|v| v > 0)
                && p.protocol
                    .as_deref()
                    .is_none_or(|proto| proto.eq_ignore_ascii_case("TCP"))
        })
        .collect();

    let Some(primary_port) = tcp_ports.first().and_then(|p| p.port) else {
        log::debug!(
            "EndpointSlice [{ns}/{}] 缺少有效 TCP 端口，跳过注入服务实例",
            slice.metadata.name
        );
        return;
    };
    let fq_name = format!("{ns}/{svc_name}");

    // 记录短名归属，若全集群模式下不同命名空间存在同名服务，短名仅保留不冲突项
    if single_namespace || ns == "default" {
        match short_name_owners.get(svc_name) {
            Some(prev_ns) if prev_ns != ns => {
                ambiguous_short_names.insert(svc_name.to_string());
            }
            None => {
                short_name_owners.insert(svc_name.to_string(), ns.to_string());
            }
            _ => {}
        }
    }

    for ep in &slice.endpoints {
        if !ep.is_routable() {
            continue;
        }
        let base_meta = build_endpoint_metadata(ns, svc_name, &slice.metadata.name, ep);
        for addr in &ep.addresses {
            if addr.trim().is_empty() {
                continue;
            }
            push_unique_instance(result, seen_ids, &fq_name, addr, primary_port, &base_meta);
            if (single_namespace || ns == "default") && !ambiguous_short_names.contains(svc_name) {
                push_unique_instance(result, seen_ids, svc_name, addr, primary_port, &base_meta);
            }

            // 为每个显式 TCP 端口注册端口级服务名，便于 Gateway API backendRefs 精确指定端口
            for port_def in &tcp_ports {
                let Some(port_num) = port_def.port else {
                    continue;
                };
                let port_key = format!("{fq_name}:{port_num}");
                push_unique_instance(result, seen_ids, &port_key, addr, port_num, &base_meta);
                if let Some(port_name) = port_def.name.as_deref().filter(|s| !s.is_empty()) {
                    let named_key = format!("{fq_name}:{port_name}");
                    push_unique_instance(result, seen_ids, &named_key, addr, port_num, &base_meta);
                }
            }
        }
    }
}

fn build_endpoint_metadata(
    namespace: &str,
    service: &str,
    slice_name: &str,
    ep: &super::model::Endpoint,
) -> HashMap<String, String> {
    let mut meta = HashMap::with_capacity(6);
    meta.insert("k8s.namespace".to_string(), namespace.to_string());
    meta.insert("k8s.service".to_string(), service.to_string());
    if !slice_name.is_empty() {
        meta.insert("k8s.endpoint_slice".to_string(), slice_name.to_string());
    }
    if let Some(zone) = ep.zone.as_deref().filter(|s| !s.is_empty()) {
        meta.insert("k8s.zone".to_string(), zone.to_string());
    }
    if let Some(node) = ep.node_name.as_deref().filter(|s| !s.is_empty()) {
        meta.insert("k8s.node".to_string(), node.to_string());
    }
    if let Some(target) = &ep.target_ref
        && let Some(name) = target.name.as_deref().filter(|s| !s.is_empty())
    {
        meta.insert("k8s.pod".to_string(), name.to_string());
    }
    meta
}

fn push_unique_instance(
    result: &mut HashMap<String, Vec<ServiceInstance>>,
    seen_ids: &mut HashMap<String, HashSet<String>>,
    service_name: &str,
    ip: &str,
    port: u16,
    metadata: &HashMap<String, String>,
) {
    let instance_id = ServiceInstance::default_instance_id(ip, port, service_name);
    let seen = seen_ids.entry(service_name.to_string()).or_default();
    if !seen.insert(instance_id.clone()) {
        return;
    }
    result
        .entry(service_name.to_string())
        .or_default()
        .push(ServiceInstance {
            instance_id,
            service_name: service_name.to_string(),
            ip: ip.to_string(),
            port,
            metadata: metadata.clone(),
            weight: 100,
            sni_host: None,
        });
}
