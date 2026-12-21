use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock};

use anyhow::{Context, Result, bail};
use reqwest::redirect::Policy;
use thiserror::Error;

use galax_model::{McpServiceConfig, OpenapiLocation, RuntimeConfig};

use super::ParsedToolPair;
use super::ssrf::SsrfSafeResolver;
pub use super::ssrf::{is_private_or_restricted_ip, validate_remote_url_ssrf};
use crate::service::{McpRegistry, McpServiceRuntime, PrefetchedTools};

/// 远程/本地/内联 OpenAPI 规范大小上限（8MB），防止误配超大文件触发 OOM。
pub const MAX_OPENAPI_BYTES: usize = 8 * 1024 * 1024;
/// OpenAPI HTTP/1 最大响应头数量上限，防止畸形超大响应头攻击。
const MAX_OPENAPI_HTTP1_HEADERS: usize = 256;
/// 预取并发窗口上限，防止配置大量远程或内联 OpenAPI 时热更新瞬时打满内存与 CPU。
const MAX_CONCURRENT_OPENAPI_FETCH: usize = 8;
/// 本地 OpenAPI 沙箱根目录环境变量名（配置后强制限制 `Local` 源只能读取该目录内常规文件）。
const OPENAPI_SANDBOX_DIR_ENV: &str = "GALAX_OPENAPI_BASE_DIR";

/// 远程 OpenAPI 锁外预取结果：服务 id -> 已编译工具集合或可读错误。
///
/// 预取阶段即把解析结果编译为预序列化工具集合，构建快照时仅克隆轻量句柄，
/// 避免将工具经 `Value` 中转重复序列化或在重试间深拷贝解析产物。
pub type PrefetchedOpenapi = HashMap<String, Result<PrefetchedTools, String>>;

/// 全局 OpenAPI 拉取客户端初始化错误。
#[derive(Debug, Clone, Error)]
#[error("构建全局 OpenAPI HTTP 客户端失败: {details}")]
pub struct OpenApiHttpClientError {
    details: String,
}

/// 全局单例 OpenAPI 拉取客户端，复用连接池与 DNS 缓存，禁用重定向与环境变量代理防 SSRF 绕过。
static OPENAPI_HTTP_CLIENT: LazyLock<std::result::Result<reqwest::Client, OpenApiHttpClientError>> =
    LazyLock::new(|| {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .http1_max_headers(MAX_OPENAPI_HTTP1_HEADERS)
            .no_proxy()
            .redirect(Policy::none())
            .dns_resolver(Arc::new(SsrfSafeResolver))
            .build()
            .map_err(|error| OpenApiHttpClientError {
                details: format!("{error:#}"),
            })
    });

fn openapi_http_client() -> std::result::Result<&'static reqwest::Client, OpenApiHttpClientError> {
    OPENAPI_HTTP_CLIENT
        .as_ref()
        .map_err(OpenApiHttpClientError::clone)
}

/// 回收一条已完成的 OpenAPI 预取任务结果。
fn record_prefetch_join(
    result: &mut PrefetchedOpenapi,
    joined: std::result::Result<(String, Result<PrefetchedTools, String>), tokio::task::JoinError>,
) {
    match joined {
        Ok((id, outcome)) => {
            result.insert(id, outcome);
        }
        Err(e) => log::warn!("OpenAPI 预取任务异常退出: {:?}", e),
    }
}

/// 锁外并发预取并卸载阻塞解析所有已启用 MCP 服务的 OpenAPI 规范（含 Remote、Local 与 Inline）。
///
/// 通过固定并发窗口（[`MAX_CONCURRENT_OPENAPI_FETCH`]）限制瞬时内存与 CPU 尖峰。
pub async fn prefetch_openapi(config: &RuntimeConfig) -> PrefetchedOpenapi {
    prefetch_openapi_services(&config.mcp_services).await
}

/// 仅预取指定 MCP 服务列表（供增量 MCP 配置变更按需刷新变更服务）。
pub async fn prefetch_openapi_services(services: &[McpServiceConfig]) -> PrefetchedOpenapi {
    let mut result = HashMap::with_capacity(services.len());
    let mut set = tokio::task::JoinSet::new();
    for svc in services {
        if !svc.enabled {
            continue;
        }
        if set.len() >= MAX_CONCURRENT_OPENAPI_FETCH
            && let Some(joined) = set.join_next().await
        {
            record_prefetch_join(&mut result, joined);
        }
        let id = svc.id.clone();
        let include = svc.openapi.include.clone();
        let exclude = svc.openapi.exclude.clone();
        match &svc.openapi.source {
            OpenapiLocation::Remote { url, .. } => {
                let url = url.clone();
                set.spawn(async move {
                    let outcome = match fetch_remote_openapi(&url).await {
                        Ok(content) => tokio::task::spawn_blocking(move || {
                            super::parse_openapi(&content, &include, &exclude)
                                .map(PrefetchedTools::from_pairs)
                        })
                        .await
                        .unwrap_or_else(|e| Err(anyhow::anyhow!("OpenAPI 解析任务 join 失败: {e}")))
                        .map_err(|e| format!("拉取并解析 [{url}] 失败: {e}")),
                        Err(e) => Err(format!("拉取 [{url}] 失败: {e}")),
                    };
                    (id, outcome)
                });
            }
            OpenapiLocation::Local { path } => {
                let path = path.clone();
                set.spawn(async move {
                    let loc = OpenapiLocation::Local { path: path.clone() };
                    let outcome = tokio::task::spawn_blocking(move || {
                        let content = load_local_or_inline_openapi(&loc)?;
                        super::parse_openapi(&content, &include, &exclude)
                            .map(PrefetchedTools::from_pairs)
                    })
                    .await
                    .unwrap_or_else(|e| {
                        Err(anyhow::anyhow!("本地 OpenAPI 解析任务 join 失败: {e}"))
                    })
                    .map_err(|e| format!("读取并解析本地 [{path}] 失败: {e}"));
                    (id, outcome)
                });
            }
            OpenapiLocation::Inline { content } => {
                let content = content.clone();
                set.spawn(async move {
                    let outcome = tokio::task::spawn_blocking(move || {
                        if content.len() > MAX_OPENAPI_BYTES {
                            bail!(
                                "内联 OpenAPI 规范大小 {} 字节超出 {} 字节上限",
                                content.len(),
                                MAX_OPENAPI_BYTES
                            );
                        }
                        super::parse_openapi(&content, &include, &exclude)
                            .map(PrefetchedTools::from_pairs)
                    })
                    .await
                    .unwrap_or_else(|e| {
                        Err(anyhow::anyhow!("内联 OpenAPI 解析任务 join 失败: {e}"))
                    })
                    .map_err(|e| format!("解析内联 OpenAPI 失败: {e}"));
                    (id, outcome)
                });
            }
        }
    }
    while let Some(joined) = set.join_next().await {
        record_prefetch_join(&mut result, joined);
    }
    result
}

/// 构建 MCP 服务注册表；优先复用异步锁外预取结果，单个服务解析失败时降级为空工具表。
pub fn build_registry(
    services: &[McpServiceConfig],
    prefetched: &PrefetchedOpenapi,
) -> McpRegistry {
    build_registry_with_reuse(services, prefetched, None)
}

/// 构建 MCP 服务注册表并复用前置注册表中未变更服务的已编译工具集合。
///
/// # 阻塞语义约束
/// 当某个本地文件/内联 OpenAPI 服务未命中 `prefetched` 与 `previous` 时，本函数会同步执行
/// `fs::canonicalize` / `fs::read_to_string` 与 OpenAPI 解析；在异步运行时中调用时必须包裹于
/// `tokio::task::spawn_blocking`。
///
/// 增量 MCP 配置变更只预取发生变化的服务；未出现在 `prefetched` 中的服务若存在于
/// `previous` 注册表则直接复用工具元数据，避免重新读取/解析 OpenAPI 或重新序列化工具。
pub fn build_registry_with_reuse(
    services: &[McpServiceConfig],
    prefetched: &PrefetchedOpenapi,
    previous: Option<&McpRegistry>,
) -> McpRegistry {
    let mut runtimes = Vec::with_capacity(services.len());
    for svc in services {
        if !svc.enabled {
            continue;
        }
        let runtime = if let Some(prefetched_res) = prefetched.get(&svc.id) {
            match prefetched_res {
                Ok(tools) => McpServiceRuntime::from_compiled_parts(
                    svc.id.clone(),
                    svc.enabled,
                    svc.upstream.clone(),
                    tools.parts.clone(),
                ),
                Err(e) => {
                    log::warn!(
                        "MCP 服务 [{}] 解析 OpenAPI 失败,以空工具表启动: 预取失败: {e}",
                        svc.id
                    );
                    McpServiceRuntime::new(
                        svc.id.clone(),
                        svc.enabled,
                        svc.upstream.clone(),
                        Vec::new(),
                    )
                }
            }
        } else if let Some(old) = previous.and_then(|registry| registry.get(&svc.id)) {
            McpServiceRuntime::reuse_from(old, svc.id.clone(), svc.enabled, svc.upstream.clone())
        } else {
            let pairs: Result<Vec<ParsedToolPair>, String> = match &svc.openapi.source {
                OpenapiLocation::Remote { .. } => {
                    Err("远程 OpenAPI 尚未预取，将由后台刷新任务拉取".to_string())
                }
                local_or_inline => load_local_or_inline_openapi(local_or_inline)
                    .and_then(|content| {
                        super::parse_openapi(&content, &svc.openapi.include, &svc.openapi.exclude)
                    })
                    .map_err(|error| error.to_string()),
            };
            match pairs {
                Ok(pairs) => {
                    McpServiceRuntime::new(svc.id.clone(), svc.enabled, svc.upstream.clone(), pairs)
                }
                Err(e) => {
                    log::warn!(
                        "MCP 服务 [{}] 解析 OpenAPI 失败,以空工具表启动: {e}",
                        svc.id
                    );
                    McpServiceRuntime::new(
                        svc.id.clone(),
                        svc.enabled,
                        svc.upstream.clone(),
                        Vec::new(),
                    )
                }
            }
        };
        let prev_governor = previous
            .and_then(|registry| registry.get(&svc.id))
            .map(|old| old.governor_arc());
        runtimes.push(Arc::new(
            runtime.with_governance_reusing(&svc.tool_governance, prev_governor),
        ));
    }
    McpRegistry::new(runtimes)
}

/// 校验并规范化本地 OpenAPI 文件路径，防路径穿越、非正则设备文件读取与越界沙箱访问。
fn resolve_safe_local_openapi_path(raw_path: &str, sandbox_root: Option<&Path>) -> Result<PathBuf> {
    if raw_path.contains('\0') {
        bail!("本地 OpenAPI 文件路径包含非法空字符");
    }
    let path = Path::new(raw_path);
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        bail!("本地 OpenAPI 文件路径禁止包含上级目录穿越段 (..): {raw_path}");
    }
    let candidate = match sandbox_root {
        Some(root) if path.is_relative() => root.join(path),
        _ => path.to_path_buf(),
    };
    let canonical = fs::canonicalize(&candidate)
        .with_context(|| format!("规范化本地 OpenAPI 文件路径失败: {raw_path}"))?;
    if let Some(root) = sandbox_root {
        let canonical_root = fs::canonicalize(root)
            .with_context(|| format!("规范化 OpenAPI 沙箱根目录失败: {}", root.display()))?;
        if !canonical.starts_with(&canonical_root) {
            bail!(
                "本地 OpenAPI 文件 [{raw_path}] 越出受控沙箱根目录 [{}]",
                canonical_root.display()
            );
        }
    }
    for forbidden in ["/proc", "/sys", "/dev"] {
        if canonical.starts_with(forbidden) {
            bail!("禁止将系统伪文件系统路径作为本地 OpenAPI 源: {raw_path}");
        }
    }
    let metadata = fs::metadata(&canonical)
        .with_context(|| format!("读取本地 OpenAPI 文件元数据失败: {raw_path}"))?;
    if !metadata.is_file() {
        bail!("本地 OpenAPI 路径必须指向常规文件: {raw_path}");
    }
    if metadata.len() > MAX_OPENAPI_BYTES as u64 {
        bail!(
            "本地 OpenAPI 文件大小 {} 字节超出 {} 字节上限 [{raw_path}]",
            metadata.len(),
            MAX_OPENAPI_BYTES
        );
    }
    Ok(canonical)
}

/// 加载本地文件或内联 OpenAPI 文本（仅处理非远程源）。
fn load_local_or_inline_openapi(source: &OpenapiLocation) -> Result<String> {
    match source {
        OpenapiLocation::Local { path } => {
            let sandbox_root = std::env::var_os(OPENAPI_SANDBOX_DIR_ENV)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "未配置受控沙箱目录环境变量 {OPENAPI_SANDBOX_DIR_ENV}，拒绝读取本地 OpenAPI 文件 [{path}]（Fail-Closed）"
                    )
                })?;
            let canonical = resolve_safe_local_openapi_path(path, Some(sandbox_root.as_path()))?;
            fs::read_to_string(&canonical)
                .with_context(|| format!("读取本地 OpenAPI 文件失败: {path}"))
        }
        OpenapiLocation::Inline { content } => {
            if content.len() > MAX_OPENAPI_BYTES {
                bail!(
                    "内联 OpenAPI 规范大小 {} 字节超出 {} 字节上限",
                    content.len(),
                    MAX_OPENAPI_BYTES
                );
            }
            Ok(content.clone())
        }
        OpenapiLocation::Remote { .. } => bail!("内部错误: 远程 OpenAPI 源必须走异步拉取路径"),
    }
}

fn format_openapi_http_error(action: &str, url: &str, error: &reqwest::Error) -> anyhow::Error {
    let category = if error.is_dns() {
        "DNS 解析异常"
    } else if error.is_timeout() {
        "请求超时"
    } else if error.is_connect() {
        "TCP 连接异常"
    } else {
        "HTTP 传输异常"
    };
    anyhow::anyhow!("{action} [{url}]（{category}）: {error}")
}

/// 异步拉取远程 OpenAPI 规范（带 SSRF 前置校验、禁用重定向与 8MB 流式上限）。
///
/// # Errors
/// URL 非法、目标受限、网络失败、状态码错误、响应超限或非 UTF-8 时返回错误。
pub async fn fetch_remote_openapi(url: &str) -> Result<String> {
    validate_remote_url_ssrf(url)?;
    let client = openapi_http_client().map_err(anyhow::Error::new)?;
    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format_openapi_http_error("拉取远程 OpenAPI 失败", url, &e))?
        .error_for_status()
        .map_err(|e| anyhow::anyhow!("远程 OpenAPI 返回错误状态 [{url}]: {e}"))?;

    if let Some(len) = resp.content_length()
        && len > MAX_OPENAPI_BYTES as u64
    {
        bail!("远程 OpenAPI 规范大小 {len} 超出 8MB 上限 [{url}]");
    }

    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format_openapi_http_error("流式读取远程 OpenAPI 响应失败", url, &e))?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_OPENAPI_BYTES {
            bail!("远程 OpenAPI 规范大小超出 8MB 上限 [{url}]");
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf)
        .map_err(|e| anyhow::anyhow!("远程 OpenAPI 响应非合法 UTF-8 [{url}]: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::dns::{Name, Resolve, Resolving};

    #[test]
    fn test_inline_openapi_builds_registry() {
        let services = vec![McpServiceConfig {
            id: "demo".to_string(),
            enabled: true,
            description: None,
            base_path: Some("/custom".to_string()),
            openapi: galax_model::OpenapiConfig {
                source: OpenapiLocation::Inline {
                    content: r#"openapi: 3.0.0
info:
  title: demo
  version: 1.0.0
paths:
  /pets:
    get:
      operationId: listPets
      responses:
        '200':
          description: ok
"#
                    .to_string(),
                },
                include: Vec::new(),
                exclude: Vec::new(),
            },
            upstream: Some("lb://demo".to_string()),
            tool_governance: Default::default(),
        }];
        let registry = build_registry(&services, &PrefetchedOpenapi::new());
        assert!(!registry.is_empty());
        assert_eq!(registry.get("demo").map(|s| s.tools_count()), Some(1));
    }

    #[tokio::test]
    async fn test_openapi_dns_failure_classification() {
        struct DenyResolver;
        impl Resolve for DenyResolver {
            fn resolve(&self, _name: Name) -> Resolving {
                Box::pin(async move {
                    Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "mock dns failure",
                    ))
                        as Box<dyn std::error::Error + Send + Sync>)
                })
            }
        }
        let client = reqwest::Client::builder()
            .dns_resolver(Arc::new(DenyResolver))
            .http1_max_headers(MAX_OPENAPI_HTTP1_HEADERS)
            .build()
            .unwrap();
        let err = client
            .get("http://openapi-missing.invalid/spec.yaml")
            .send()
            .await
            .unwrap_err();
        assert!(err.is_dns());
        let formatted = format_openapi_http_error(
            "拉取远程 OpenAPI 失败",
            "http://openapi-missing.invalid/spec.yaml",
            &err,
        );
        assert!(formatted.to_string().contains("DNS 解析异常"));
    }

    #[test]
    fn test_ssrf_rejects_localhost_variants_multicast_and_doc_ranges() {
        for url in [
            "http://localhost./api.json",
            "http://sub.localhost/api.json",
            "http://224.0.0.1/api.json",
            "http://192.0.2.1/api.json",
            "http://198.51.100.1/api.json",
            "http://203.0.113.1/api.json",
        ] {
            assert!(
                validate_remote_url_ssrf(url).is_err(),
                "应拒绝受限 URL: {url}"
            );
        }
    }

    #[test]
    fn test_local_openapi_rejects_traversal_and_sandbox_escape() {
        assert!(resolve_safe_local_openapi_path("../etc/passwd", None).is_err());
        assert!(resolve_safe_local_openapi_path("/proc/self/environ", None).is_err());

        let base =
            std::env::temp_dir().join(format!("galax-openapi-sandbox-{}", std::process::id()));
        let outside =
            std::env::temp_dir().join(format!("galax-openapi-outside-{}.yaml", std::process::id()));
        let _ = fs::create_dir_all(&base);
        let inside = base.join("ok.yaml");
        fs::write(&inside, "openapi: 3.0.0").unwrap();
        fs::write(&outside, "openapi: 3.0.0").unwrap();

        assert!(resolve_safe_local_openapi_path("ok.yaml", Some(&base)).is_ok());
        assert!(
            resolve_safe_local_openapi_path(&outside.to_string_lossy(), Some(&base)).is_err(),
            "越出沙箱根目录的绝对路径必须被拒绝"
        );
        let _ = fs::remove_file(&inside);
        let _ = fs::remove_file(&outside);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_inline_openapi_rejects_oversized_payload() {
        let oversized = "a".repeat(MAX_OPENAPI_BYTES + 1);
        let err = load_local_or_inline_openapi(&OpenapiLocation::Inline { content: oversized })
            .expect_err("超过 8MB 的 Inline OpenAPI 必须被拒绝");
        assert!(err.to_string().contains("超出"));
    }

    #[test]
    fn test_schema_dag_explosion_is_bounded() {
        let mut schemas = serde_json::Map::new();
        for i in 0..25 {
            let next = format!("#/components/schemas/S{}", i + 1);
            schemas.insert(
                format!("S{i}"),
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "a": { "$ref": next },
                        "b": { "$ref": next }
                    }
                }),
            );
        }
        schemas.insert("S25".to_string(), serde_json::json!({ "type": "string" }));
        let doc = serde_json::json!({
            "openapi": "3.0.0",
            "info": { "title": "dag", "version": "1.0" },
            "paths": {
                "/boom": {
                    "post": {
                        "operationId": "boom",
                        "requestBody": {
                            "content": {
                                "application/json": {
                                    "schema": { "$ref": "#/components/schemas/S0" }
                                }
                            }
                        },
                        "responses": { "200": { "description": "ok" } }
                    }
                }
            },
            "components": { "schemas": schemas }
        });
        let parsed = super::super::parse_openapi(&doc.to_string(), &[], &[])
            .expect("25 层二分支无环 DAG 应在节点预算内安全截断而非 OOM");
        assert_eq!(parsed.len(), 1);
    }
}
