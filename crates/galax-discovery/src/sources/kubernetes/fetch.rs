//! Kubernetes EndpointSlice API 拉取与服务实例映射。
//!
//! # 设计原理（Why）
//! 直接基于项目已有的 `reqwest` + `serde_json` 访问 K8s `discovery.k8s.io/v1` API，
//! 不引入重型 `kube-rs` 依赖树，保持单二进制体积与内存优势；同时支持 In-Cluster 自动凭据与
//! 显式集群外配置，并可直接对接本地 Mock Server 完成离线回归测试。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::Duration;

use galax_model::ServiceInstance;

use super::model::{EndpointPort, EndpointSliceList};
use crate::{DiscoveryError, DiscoveryErrorKind, DiscoveryResult};

/// K8s In-Cluster 默认 ServiceAccount Token 路径。
const IN_CLUSTER_TOKEN_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount/token";
/// K8s In-Cluster 默认 CA 根证书路径。
const IN_CLUSTER_CA_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount/ca.crt";
/// EndpointSlice 归属 Service 名称的标准标签键。
const LABEL_SERVICE_NAME: &str = "kubernetes.io/service-name";
/// 单次拉取 HTTP 超时（秒）。
const K8S_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// 解析后的 K8s API 访问上下文。
pub(super) struct K8sApiConnection {
    pub client: reqwest::Client,
    pub endpoint_url: String,
    pub bearer_token: Option<String>,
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

/// 组装 K8s API 连接与复用型 `reqwest::Client`。
pub(super) fn build_k8s_connection(params: K8sConnParams<'_>) -> DiscoveryResult<K8sApiConnection> {
    let base_url = resolve_api_server(params.source_id, params.api_server)?;
    let bearer_token = resolve_bearer_token(params.bearer_token);
    let client = build_http_client(
        params.source_id,
        params.ca_cert_path,
        params.insecure_skip_tls_verify,
    )?;

    let (ns_segment, single_namespace) =
        match params.namespace.map(str::trim).filter(|s| !s.is_empty()) {
            Some(ns) => (format!("/namespaces/{ns}"), true),
            None => (String::new(), false),
        };

    let mut endpoint_url = format!(
        "{}/apis/discovery.k8s.io/v1{ns_segment}/endpointslices",
        base_url.trim_end_matches('/')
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
        client,
        endpoint_url,
        bearer_token,
        single_namespace,
    })
}

fn resolve_api_server(source_id: &str, configured: Option<&str>) -> DiscoveryResult<String> {
    if let Some(server) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(server.to_string());
    }
    let host = std::env::var("KUBERNETES_SERVICE_HOST").map_err(|_| {
        DiscoveryError::unavailable(
            source_id.to_string(),
            "解析 Kubernetes API Server 地址",
            "未显式配置 api_server，且当前环境缺少 KUBERNETES_SERVICE_HOST",
        )
    })?;
    let port = std::env::var("KUBERNETES_SERVICE_PORT").unwrap_or_else(|_| "443".to_string());
    if host.contains(':') && !host.starts_with('[') {
        Ok(format!("https://[{host}]:{port}"))
    } else {
        Ok(format!("https://{host}:{port}"))
    }
}

fn resolve_bearer_token(configured: Option<&str>) -> Option<String> {
    if let Some(token) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(token.to_string());
    }
    fs::read_to_string(IN_CLUSTER_TOKEN_PATH)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn build_http_client(
    source_id: &str,
    ca_cert_path: Option<&str>,
    insecure_skip_tls_verify: bool,
) -> DiscoveryResult<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .timeout(K8S_REQUEST_TIMEOUT)
        .danger_accept_invalid_certs(insecure_skip_tls_verify);

    let effective_ca = ca_cert_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            Path::new(IN_CLUSTER_CA_PATH)
                .exists()
                .then_some(IN_CLUSTER_CA_PATH)
        });

    if let Some(path) = effective_ca {
        let pem = fs::read(path).map_err(|err| {
            DiscoveryError::unavailable(
                source_id.to_string(),
                "读取 Kubernetes CA 根证书",
                format!("路径: {path}，原因: {err}"),
            )
        })?;
        let cert = reqwest::Certificate::from_pem(&pem).map_err(|err| {
            DiscoveryError::unavailable(
                source_id.to_string(),
                "解析 Kubernetes CA 根证书 PEM",
                format!("路径: {path}，原因: {err}"),
            )
        })?;
        builder = builder.add_root_certificate(cert);
    }

    builder.build().map_err(|err| {
        DiscoveryError::unavailable(
            source_id.to_string(),
            "构建 Kubernetes HTTP 客户端",
            format!("{err:#}"),
        )
    })
}

/// 从 K8s API Server 拉取当前 EndpointSlice 并映射为服务实例表。
pub(super) async fn fetch_endpointslices(
    source_id: &str,
    conn: &K8sApiConnection,
) -> DiscoveryResult<HashMap<String, Vec<ServiceInstance>>> {
    let mut req = conn
        .client
        .get(&conn.endpoint_url)
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(token) = &conn.bearer_token {
        req = req.bearer_auth(token);
    }

    let resp = req
        .send()
        .await
        .map_err(|err| DiscoveryError::OperationFailed {
            source_id: source_id.to_string(),
            operation: "拉取 Kubernetes EndpointSlice 列表".to_string(),
            kind: if err.is_timeout() {
                DiscoveryErrorKind::Timeout
            } else {
                DiscoveryErrorKind::Unavailable
            },
            details: format!("请求 {} 失败: {err}", conn.endpoint_url),
        })?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        let preview: String = body.chars().take(256).collect();
        let kind = match status.as_u16() {
            401 | 403 => DiscoveryErrorKind::Unauthorized,
            404 => DiscoveryErrorKind::NotFound,
            _ => DiscoveryErrorKind::Unavailable,
        };
        return Err(DiscoveryError::OperationFailed {
            source_id: source_id.to_string(),
            operation: "拉取 Kubernetes EndpointSlice 列表".to_string(),
            kind,
            details: format!("HTTP 状态码 {status}，响应摘要: {preview}"),
        });
    }

    let payload = resp
        .text()
        .await
        .map_err(|err| DiscoveryError::OperationFailed {
            source_id: source_id.to_string(),
            operation: "读取 Kubernetes EndpointSlice 响应体".to_string(),
            kind: DiscoveryErrorKind::Unavailable,
            details: format!("{err}"),
        })?;

    parse_endpointslices_json(source_id, &payload, conn.single_namespace)
}

/// 纯函数解析 `EndpointSliceList` JSON 为服务实例映射。
///
/// # 命名约定
/// - 每个 Service 始终以 `<namespace>/<service>` 注册；
/// - 当命名空间为 `default` 或处于单命名空间监听模式且未与其他命名空间重名时，
///   同时注册短名 `<service>`（便于 `lb://orders` 与 `lb://prod/orders` 均能解析）；
/// - 多端口或具名端口额外注册 `<namespace>/<service>:<port_name>` 与 `<namespace>/<service>:<port>`。
pub(crate) fn parse_endpointslices_json(
    source_id: &str,
    raw_json: &str,
    single_namespace: bool,
) -> DiscoveryResult<HashMap<String, Vec<ServiceInstance>>> {
    let list: EndpointSliceList =
        serde_json::from_str(raw_json).map_err(|err| DiscoveryError::OperationFailed {
            source_id: source_id.to_string(),
            operation: "解析 Kubernetes EndpointSlice JSON".to_string(),
            kind: DiscoveryErrorKind::Protocol,
            details: format!("{err}"),
        })?;

    let mut result: HashMap<String, Vec<ServiceInstance>> = HashMap::new();
    let mut short_name_owners: HashMap<String, String> = HashMap::new();
    let mut ambiguous_short_names: HashSet<String> = HashSet::new();

    for slice in list.items {
        // 仅消费 IPv4 / IPv6 端点切片，忽略 FQDN 类型以避免非 IP 地址进入直连节点池
        if slice.address_type.eq_ignore_ascii_case("FQDN") {
            continue;
        }
        let Some(svc_name) = slice
            .metadata
            .labels
            .get(LABEL_SERVICE_NAME)
            .map(String::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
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
            continue;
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
                push_unique_instance(
                    result.entry(fq_name.clone()).or_default(),
                    &fq_name,
                    addr,
                    primary_port,
                    &base_meta,
                );
                if (single_namespace || ns == "default")
                    && !ambiguous_short_names.contains(svc_name)
                {
                    push_unique_instance(
                        result.entry(svc_name.to_string()).or_default(),
                        svc_name,
                        addr,
                        primary_port,
                        &base_meta,
                    );
                }

                // 为每个显式 TCP 端口注册端口级服务名，便于 Gateway API backendRefs 精确指定端口
                for port_def in &tcp_ports {
                    let Some(port_num) = port_def.port else {
                        continue;
                    };
                    let port_key = format!("{fq_name}:{port_num}");
                    push_unique_instance(
                        result.entry(port_key.clone()).or_default(),
                        &port_key,
                        addr,
                        port_num,
                        &base_meta,
                    );
                    if let Some(port_name) = port_def.name.as_deref().filter(|s| !s.is_empty()) {
                        let named_key = format!("{fq_name}:{port_name}");
                        push_unique_instance(
                            result.entry(named_key.clone()).or_default(),
                            &named_key,
                            addr,
                            port_num,
                            &base_meta,
                        );
                    }
                }
            }
        }
    }

    for dup in ambiguous_short_names {
        result.remove(&dup);
    }

    Ok(result)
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
    target: &mut Vec<ServiceInstance>,
    service_name: &str,
    ip: &str,
    port: u16,
    metadata: &HashMap<String, String>,
) {
    let instance_id = ServiceInstance::default_instance_id(ip, port, service_name);
    if target.iter().any(|item| item.instance_id == instance_id) {
        return;
    }
    target.push(ServiceInstance {
        instance_id,
        service_name: service_name.to_string(),
        ip: ip.to_string(),
        port,
        metadata: metadata.clone(),
        weight: 100,
        sni_host: None,
    });
}

/// 最小百分比编码，用于安全拼接 `labelSelector` 查询参数。
fn encode_query_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}
