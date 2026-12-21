//! HTTP/JSON ↔ gRPC 自动转码控制面应用服务（CRUD + 描述符解析预览 + gRPC Server Reflection 拉取）。
//!
//! # 设计原理（Why）
//! - 控制台负责管理 `grpc_transcode_services` 配置、解析上传的 `.pb`（或从上游 gRPC 服务反射拉取
//!   `FileDescriptorSet`），并转存为 `inline_base64` 下发到共享配置仓库；
//! - 数据面节点完全无需引入额外网络反射客户端，仅通过 `ChangeMask::GRPC_TRANSCODE` 无锁热切换即可生效。

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::{BufMut, BytesMut};
use galax_config::{ChangeMask, ConfigRuntime, ConfigStoreResult, StoreError};
use galax_grpc_transcode::{
    DescriptorInspection, GRPC_FRAME_HEADER_LEN, GrpcFrameDecoder, inspect_descriptor,
};
use galax_model::{GrpcHttpBindingOverride, GrpcTranscodeServiceConfig, ProtoDescriptorSource};
use prost::Message as _;
use prost_reflect::prost_types::{FileDescriptorProto, FileDescriptorSet};
use reqwest::Client;
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};

/// 单条 gRPC 转码配置允许的最大请求体/响应帧字节上限（64 MiB）。
const MAX_CONFIGURED_BODY_BYTES: usize = 64 * 1024 * 1024;

use super::{load_config_snapshot, vec_store};

/// 单次 gRPC Reflection 请求超时。
const REFLECTION_TIMEOUT: Duration = Duration::from_secs(10);
/// Reflection 最多收集的 Proto 文件数量上限，防止恶意服务端构造无限依赖环。
const MAX_REFLECTED_FILES: usize = 256;
/// Reflection 单帧最大响应字节数（16 MiB）。
const MAX_REFLECTION_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Reflection 依赖追踪最大轮次。
const MAX_DEPENDENCY_ROUNDS: usize = 16;

const REFLECTION_V1_PATH: &str = "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo";
const REFLECTION_V1ALPHA_PATH: &str =
    "/grpc.reflection.v1alpha.ServerReflection/ServerReflectionInfo";

/// 反射拉取结果（含可直接下发的 `inline_base64` 与完整方法预览）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct GrpcReflectResult {
    pub descriptor_base64: String,
    pub file_count: usize,
    pub reflection_version: String,
    pub inspection: DescriptorInspection,
}

/// gRPC 转码配置管理与应用服务。
#[derive(Clone)]
pub(crate) struct GrpcTranscodeApplication {
    store: Arc<dyn ConfigRuntime>,
}

impl GrpcTranscodeApplication {
    pub(crate) fn new(store: Arc<dyn ConfigRuntime>) -> Self {
        Self { store }
    }

    pub(crate) async fn list(&self) -> anyhow::Result<Vec<GrpcTranscodeServiceConfig>> {
        Ok(load_config_snapshot(self.store.as_ref())
            .grpc_transcode_services
            .clone())
    }

    pub(crate) async fn create(
        &self,
        mut cfg: GrpcTranscodeServiceConfig,
    ) -> ConfigStoreResult<()> {
        cfg = normalize_and_validate_async(cfg).await?;
        let id = cfg.id.clone();
        vec_store(
            &self.store,
            ChangeMask::GRPC_TRANSCODE,
            |config| &mut config.grpc_transcode_services,
            |item| item.id.as_str(),
        )
        .create(cfg, "gRPC 转码服务 ID")
        .await?;
        log::info!("成功创建 gRPC 转码服务 [id={id}]");
        Ok(())
    }

    pub(crate) async fn update(
        &self,
        id: &str,
        mut cfg: GrpcTranscodeServiceConfig,
    ) -> ConfigStoreResult<()> {
        let target_id = id.trim().to_string();
        cfg.id = target_id.clone();
        cfg = normalize_and_validate_async(cfg).await?;
        self.store
            .modify_all_with_mask(
                ChangeMask::GRPC_TRANSCODE,
                Box::new(move |config| {
                    let existing = config
                        .grpc_transcode_services
                        .iter_mut()
                        .find(|item| item.id == target_id)
                        .ok_or_else(|| {
                            StoreError::NotFound(format!(
                                "未找到要修改的 gRPC 转码服务: {target_id}"
                            ))
                        })?;
                    *existing = cfg;
                    Ok(())
                }),
            )
            .await?;
        log::info!("成功更新 gRPC 转码服务 [id={id}]");
        Ok(())
    }

    pub(crate) async fn delete(&self, id: &str) -> ConfigStoreResult<()> {
        vec_store(
            &self.store,
            ChangeMask::GRPC_TRANSCODE,
            |config| &mut config.grpc_transcode_services,
            |item| item.id.as_str(),
        )
        .delete_strict(id, "未找到要删除的 gRPC 转码服务")
        .await?;
        log::info!("成功删除 gRPC 转码服务 [id={id}]");
        Ok(())
    }

    /// 校验并解析描述符（卸载至阻塞线程池，避免同步文件 I/O 与解码阻塞 Tokio 工作线程）。
    pub(crate) async fn inspect(
        &self,
        source: &ProtoDescriptorSource,
        services: &[String],
        custom_bindings: &[GrpcHttpBindingOverride],
    ) -> anyhow::Result<DescriptorInspection> {
        let source = source.clone();
        let services = services.to_vec();
        let custom_bindings = custom_bindings.to_vec();
        tokio::task::spawn_blocking(move || {
            inspect_descriptor(&source, &services, &custom_bindings)
        })
        .await
        .map_err(|err| anyhow::anyhow!("描述符解析阻塞任务异常: {err}"))?
        .map_err(|err| anyhow::anyhow!("解析 Protobuf 描述符失败: {err}"))
    }

    /// 通过标准 gRPC Server Reflection 向上游拉取完整 `FileDescriptorSet` 并返回预览。
    pub(crate) async fn reflect_upstream(
        &self,
        upstream: &str,
        services: &[String],
        custom_bindings: &[GrpcHttpBindingOverride],
    ) -> anyhow::Result<GrpcReflectResult> {
        let base_url = validate_reflection_target(upstream)?;
        let (fds_bytes, file_count, version) = fetch_reflected_descriptor(&base_url).await?;
        let descriptor_base64 = STANDARD.encode(&fds_bytes);
        let source = ProtoDescriptorSource::InlineBase64 {
            content: descriptor_base64.clone(),
        };
        let inspection = self.inspect(&source, services, custom_bindings).await?;
        log::info!(
            "通过 gRPC Server Reflection ({version}) 成功同步上游 [{base_url}]，共 {file_count} 个 proto 文件、{} 个服务",
            inspection.services.len()
        );
        Ok(GrpcReflectResult {
            descriptor_base64,
            file_count,
            reflection_version: version.to_string(),
            inspection,
        })
    }
}

async fn normalize_and_validate_async(
    mut cfg: GrpcTranscodeServiceConfig,
) -> ConfigStoreResult<GrpcTranscodeServiceConfig> {
    cfg.id = cfg.id.trim().to_string();
    cfg.upstream = cfg.upstream.trim().to_string();
    if cfg.id.is_empty() {
        return Err(StoreError::Validation(
            "gRPC 转码服务 ID 不能为空".to_string(),
        ));
    }
    if cfg.upstream.is_empty() {
        return Err(StoreError::Validation(
            "上游地址 upstream 不能为空".to_string(),
        ));
    }
    if !(cfg.upstream.starts_with("lb://")
        || cfg.upstream.starts_with("http://")
        || cfg.upstream.starts_with("https://"))
    {
        return Err(StoreError::Validation(
            "上游地址必须以 lb://、http:// 或 https:// 开头".to_string(),
        ));
    }
    if cfg.max_request_body_bytes == 0 || cfg.max_request_body_bytes > MAX_CONFIGURED_BODY_BYTES {
        return Err(StoreError::Validation(format!(
            "max_request_body_bytes 必须位于 1..={MAX_CONFIGURED_BODY_BYTES} 范围内"
        )));
    }
    if cfg.max_response_frame_bytes == 0 || cfg.max_response_frame_bytes > MAX_CONFIGURED_BODY_BYTES
    {
        return Err(StoreError::Validation(format!(
            "max_response_frame_bytes 必须位于 1..={MAX_CONFIGURED_BODY_BYTES} 范围内"
        )));
    }
    for binding in &mut cfg.custom_bindings {
        binding.full_method = binding.full_method.trim().to_string();
        binding.http_method = binding.http_method.trim().to_ascii_uppercase();
        binding.path = binding.path.trim().to_string();
        if !binding.full_method.contains('/') {
            return Err(StoreError::Validation(format!(
                "自定义映射 full_method [{}] 格式非法，期望 package.Service/Method",
                binding.full_method
            )));
        }
        if !binding.path.starts_with('/') {
            return Err(StoreError::Validation(format!(
                "自定义映射路径 [{}] 必须以 '/' 开头",
                binding.path
            )));
        }
    }
    // 提前在阻塞线程池校验描述符可读且合法，防止脏配置进入共享存储或阻塞异步工作线程
    let desc = cfg.descriptor.clone();
    let services = cfg.services.clone();
    let custom_bindings = cfg.custom_bindings.clone();
    tokio::task::spawn_blocking(move || inspect_descriptor(&desc, &services, &custom_bindings))
        .await
        .map_err(|err| StoreError::Backend(format!("描述符校验阻塞任务异常: {err}")))?
        .map_err(|err| StoreError::Validation(format!("描述符校验失败: {err}")))?;
    Ok(cfg)
}

fn is_forbidden_metadata_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local() || v4.is_unspecified() || v4.is_multicast(),
        IpAddr::V6(v6) => {
            v6.is_unicast_link_local()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.to_ipv4_mapped().is_some_and(|m| m.is_link_local())
        }
    }
}

fn validate_reflection_target(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        anyhow::bail!(
            "Reflection 目标地址必须为直连 http://host:port 或 https://host:port（当前: {trimmed}）"
        );
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|err| anyhow::anyhow!("Reflection 目标 URL 非法: {err}"))?;
    let Some(host) = parsed.host_str() else {
        anyhow::bail!("Reflection 目标 URL 缺少主机名");
    };
    let clean_host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = clean_host.parse::<IpAddr>()
        && is_forbidden_metadata_ip(ip)
    {
        anyhow::bail!("禁止向链路本地/云元数据地址发起 gRPC Reflection 请求: {ip}");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        anyhow::bail!("Reflection 目标 URL 不允许包含 userinfo 凭据");
    }
    Ok(trimmed.to_string())
}

/// 进程级单例 HTTP/2（h2c 明文优先）客户端，禁重定向防 SSRF。
fn h2c_reflection_client() -> anyhow::Result<&'static Client> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(c) = CLIENT.get() {
        return Ok(c);
    }
    let built = Client::builder()
        .redirect(Policy::none())
        .http2_prior_knowledge()
        .connect_timeout(Duration::from_secs(5))
        .timeout(REFLECTION_TIMEOUT)
        .build()
        .map_err(|err| anyhow::anyhow!("构建 h2c gRPC Reflection 客户端失败: {err}"))?;
    Ok(CLIENT.get_or_init(|| built))
}

/// 进程级单例 HTTPS/ALPN HTTP/2 客户端，禁重定向防 SSRF。
fn h2_tls_reflection_client() -> anyhow::Result<&'static Client> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(c) = CLIENT.get() {
        return Ok(c);
    }
    let built = Client::builder()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(REFLECTION_TIMEOUT)
        .build()
        .map_err(|err| anyhow::anyhow!("构建 TLS gRPC Reflection 客户端失败: {err}"))?;
    Ok(CLIENT.get_or_init(|| built))
}

/// `grpc.reflection.v1` 与 `v1alpha` 的 `ServerReflectionRequest` 共享完全一致的 Wire 字段编号。
#[derive(Clone, PartialEq, prost::Message)]
struct ReflectionRequest {
    #[prost(string, tag = "1")]
    host: String,
    #[prost(string, tag = "3")]
    file_by_filename: String,
    #[prost(string, tag = "4")]
    file_containing_symbol: String,
    #[prost(string, tag = "7")]
    list_services: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct FileDescriptorResponse {
    #[prost(bytes = "vec", repeated, tag = "1")]
    file_descriptor_proto: Vec<Vec<u8>>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ServiceResponse {
    #[prost(string, tag = "1")]
    name: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ListServiceResponse {
    #[prost(message, repeated, tag = "1")]
    service: Vec<ServiceResponse>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ReflectionErrorResponse {
    #[prost(int32, tag = "1")]
    error_code: i32,
    #[prost(string, tag = "2")]
    error_message: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ReflectionResponse {
    #[prost(message, optional, tag = "4")]
    file_descriptor_response: Option<FileDescriptorResponse>,
    #[prost(message, optional, tag = "6")]
    list_services_response: Option<ListServiceResponse>,
    #[prost(message, optional, tag = "7")]
    error_response: Option<ReflectionErrorResponse>,
}

fn encode_grpc_frames(requests: &[ReflectionRequest]) -> anyhow::Result<Vec<u8>> {
    let mut out = BytesMut::new();
    for req in requests {
        let payload = req.encode_to_vec();
        let len = u32::try_from(payload.len())
            .map_err(|_| anyhow::anyhow!("Reflection 请求帧超出 u32 长度上限"))?;
        out.reserve(GRPC_FRAME_HEADER_LEN.saturating_add(payload.len()));
        out.put_u8(0);
        out.put_u32(len);
        out.put_slice(&payload);
    }
    Ok(out.to_vec())
}

fn decode_reflection_responses(raw: &[u8]) -> anyhow::Result<Vec<ReflectionResponse>> {
    let mut decoder = GrpcFrameDecoder::new(MAX_REFLECTION_FRAME_BYTES);
    let frames = decoder
        .push_chunk(raw)
        .map_err(|err| anyhow::anyhow!("解析 gRPC Reflection 响应帧失败: {err}"))?;
    let mut out = Vec::with_capacity(frames.len());
    for frame in frames {
        let resp = ReflectionResponse::decode(frame.as_ref())
            .map_err(|err| anyhow::anyhow!("解码 ServerReflectionResponse 失败: {err}"))?;
        out.push(resp);
    }
    Ok(out)
}

async fn send_reflection_batch(
    base_url: &str,
    path: &str,
    requests: &[ReflectionRequest],
) -> anyhow::Result<(Option<i32>, Vec<ReflectionResponse>)> {
    let client = if base_url.starts_with("https://") {
        h2_tls_reflection_client()?
    } else {
        h2c_reflection_client()?
    };
    let url = format!("{base_url}{path}");
    let body = encode_grpc_frames(requests)?;
    let mut resp = client
        .post(&url)
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .body(body)
        .send()
        .await
        .map_err(|err| anyhow::anyhow!("连接上游 gRPC Reflection 服务失败({url}): {err}"))?;

    let grpc_status = resp
        .headers()
        .get("grpc-status")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<i32>().ok());
    let http_status = resp.status();
    // 有界流式读取，杜绝恶意/异常上游返回超大响应打爆控制台内存。
    let mut buf = BytesMut::with_capacity(4096);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|err| anyhow::anyhow!("读取 gRPC Reflection 响应体失败: {err}"))?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_REFLECTION_FRAME_BYTES {
            anyhow::bail!("gRPC Reflection 响应体超过上限 ({MAX_REFLECTION_FRAME_BYTES} 字节)");
        }
        buf.extend_from_slice(&chunk);
    }
    if grpc_status == Some(12) || http_status.as_u16() == 404 {
        return Ok((Some(12), Vec::new()));
    }
    if !http_status.is_success() {
        anyhow::bail!("上游 gRPC Reflection 返回非 200 状态码: {http_status}");
    }
    let decoded = decode_reflection_responses(&buf)?;
    Ok((grpc_status, decoded))
}

async fn fetch_reflected_descriptor(
    base_url: &str,
) -> anyhow::Result<(Vec<u8>, usize, &'static str)> {
    let list_req = vec![ReflectionRequest {
        list_services: "*".to_string(),
        ..Default::default()
    }];

    // 优先使用标准 v1，若上游仅实现 v1alpha（grpc-status=12 UNIMPLEMENTED）自动回退
    let (path, version, list_resps) =
        match send_reflection_batch(base_url, REFLECTION_V1_PATH, &list_req).await? {
            (Some(12), _) => {
                let (_, resps) =
                    send_reflection_batch(base_url, REFLECTION_V1ALPHA_PATH, &list_req).await?;
                (REFLECTION_V1ALPHA_PATH, "v1alpha", resps)
            }
            (_, resps) => (REFLECTION_V1_PATH, "v1", resps),
        };

    let service_names: Vec<String> = list_resps
        .into_iter()
        .filter_map(|r| r.list_services_response)
        .flat_map(|l| l.service)
        .map(|s| s.name)
        .filter(|name| {
            !name.starts_with("grpc.reflection.")
                && !name.starts_with("grpc.health.")
                && !name.is_empty()
        })
        .collect();

    if service_names.is_empty() {
        anyhow::bail!("上游未暴露任何业务 gRPC 服务（或未开启 Server Reflection）");
    }

    let mut files_by_name: BTreeMap<String, FileDescriptorProto> = BTreeMap::new();
    let mut pending_deps: VecDeque<String> = VecDeque::new();
    let mut requested_deps: HashSet<String> = HashSet::new();

    // 第一轮：按服务符号拉取主 FileDescriptorProto
    let symbol_reqs: Vec<ReflectionRequest> = service_names
        .iter()
        .map(|svc| ReflectionRequest {
            file_containing_symbol: svc.clone(),
            ..Default::default()
        })
        .collect();
    let (_, symbol_resps) = send_reflection_batch(base_url, path, &symbol_reqs).await?;
    ingest_descriptor_responses(
        symbol_resps,
        &mut files_by_name,
        &mut pending_deps,
        &mut requested_deps,
    )?;

    // 后续轮次：递归补齐缺失的 import 依赖文件
    for _ in 0..MAX_DEPENDENCY_ROUNDS {
        if pending_deps.is_empty() || files_by_name.len() >= MAX_REFLECTED_FILES {
            break;
        }
        let mut batch = Vec::new();
        while let Some(dep) = pending_deps.pop_front() {
            if !files_by_name.contains_key(&dep) {
                batch.push(ReflectionRequest {
                    file_by_filename: dep,
                    ..Default::default()
                });
            }
        }
        if batch.is_empty() {
            break;
        }
        let (_, dep_resps) = send_reflection_batch(base_url, path, &batch).await?;
        ingest_descriptor_responses(
            dep_resps,
            &mut files_by_name,
            &mut pending_deps,
            &mut requested_deps,
        )?;
    }

    let file_count = files_by_name.len();
    let fds = FileDescriptorSet {
        file: files_by_name.into_values().collect(),
    };
    Ok((fds.encode_to_vec(), file_count, version))
}

fn ingest_descriptor_responses(
    responses: Vec<ReflectionResponse>,
    files_by_name: &mut BTreeMap<String, FileDescriptorProto>,
    pending_deps: &mut VecDeque<String>,
    requested_deps: &mut HashSet<String>,
) -> anyhow::Result<()> {
    for resp in responses {
        if let Some(err) = resp.error_response {
            log::warn!(
                "gRPC Reflection 部分描述符查询返回错误(code={}): {}",
                err.error_code,
                err.error_message
            );
            continue;
        }
        let Some(fd_resp) = resp.file_descriptor_response else {
            continue;
        };
        for raw_fd in fd_resp.file_descriptor_proto {
            if files_by_name.len() >= MAX_REFLECTED_FILES {
                break;
            }
            let fd = FileDescriptorProto::decode(raw_fd.as_slice())
                .map_err(|err| anyhow::anyhow!("解码反射返回的 FileDescriptorProto 失败: {err}"))?;
            let name = fd.name.clone().unwrap_or_default();
            if name.is_empty() || files_by_name.contains_key(&name) {
                continue;
            }
            for dep in &fd.dependency {
                if !files_by_name.contains_key(dep) && requested_deps.insert(dep.clone()) {
                    pending_deps.push_back(dep.clone());
                }
            }
            files_by_name.insert(name, fd);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reflection_frame_roundtrip_works() {
        let reqs = vec![
            ReflectionRequest {
                list_services: "*".to_string(),
                ..Default::default()
            },
            ReflectionRequest {
                file_containing_symbol: "orders.v1.OrderService".to_string(),
                ..Default::default()
            },
        ];
        let framed = encode_grpc_frames(&reqs).expect("编码反射请求帧应成功");
        assert!(framed.len() > GRPC_FRAME_HEADER_LEN * 2);

        let resp = ReflectionResponse {
            list_services_response: Some(ListServiceResponse {
                service: vec![ServiceResponse {
                    name: "orders.v1.OrderService".to_string(),
                }],
            }),
            ..Default::default()
        };
        let payload = resp.encode_to_vec();
        let mut raw = BytesMut::new();
        raw.put_u8(0);
        raw.put_u32(payload.len() as u32);
        raw.put_slice(&payload);

        let decoded = decode_reflection_responses(&raw).expect("应成功解码反射响应帧");
        assert_eq!(decoded.len(), 1);
        assert_eq!(
            decoded[0].list_services_response.as_ref().unwrap().service[0].name,
            "orders.v1.OrderService"
        );
    }

    #[test]
    fn validate_reflection_target_rejects_non_http_schemes() {
        assert!(validate_reflection_target("lb://order-svc").is_err());
        assert!(validate_reflection_target("file:///etc/passwd").is_err());
        assert!(validate_reflection_target("http://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_reflection_target("http://user:pass@127.0.0.1:50051").is_err());
        assert_eq!(
            validate_reflection_target("http://127.0.0.1:50051/").unwrap(),
            "http://127.0.0.1:50051"
        );
    }
}
