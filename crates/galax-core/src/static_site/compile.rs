//! 静态站点代际编译与配置校验：将配置编译为不可变运行期视图并汇总失败站点。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use galax_model::{
    RESERVED_STATIC_RESPONSE_HEADERS, RuntimeConfig, StaticSiteConfig, validate_static_site_entity,
};
use http::{HeaderName, HeaderValue};

use super::error::{StaticSiteBatchError, StaticSiteCompileError};
use super::runtime::StaticSiteRuntime;

impl StaticSiteRuntime {
    /// 将站点配置编译为运行期视图。
    ///
    /// # Errors
    /// 当站点实体校验失败、root 无法 canonicalize、root 不是目录或为文件系统根目录、
    /// 预压缩/缓存/响应头配置无法编译为合法 HTTP 头值时返回带站点上下文的结构化错误。
    pub(crate) fn compile(site: &StaticSiteConfig) -> Result<Self, StaticSiteCompileError> {
        validate_static_site_entity(site).map_err(|error| {
            StaticSiteCompileError::InvalidConfig {
                site_id: site.id.clone(),
                root: site.root.clone(),
                reason: error.message().to_string(),
            }
        })?;
        let root = resolve_site_root(site)?;
        let cache_control = compile_cache_rules(site).map_err(|reason| {
            StaticSiteCompileError::InvalidCacheControl {
                site_id: site.id.clone(),
                root: site.root.clone(),
                reason,
            }
        })?;
        let headers = compile_custom_headers(site).map_err(|reason| {
            StaticSiteCompileError::InvalidHeaders {
                site_id: site.id.clone(),
                root: site.root.clone(),
                reason,
            }
        })?;
        warn_if_not_found_unavailable(&site.id, &root, site.not_found.as_deref());
        Ok(Self {
            id: Arc::from(site.id.as_str()),
            configured_root: site.root.clone(),
            root,
            index: site.index.clone(),
            spa_fallback: site.spa_fallback,
            precompressed: site.precompressed.clone(),
            cache_control,
            headers,
            not_found: site.not_found.clone(),
            verify_open_fd_path: detect_fd_path_verification(),
        })
    }
}

/// 校验并规范化站点 root：必须存在、为目录且不能是文件系统根目录。
fn resolve_site_root(site: &StaticSiteConfig) -> Result<PathBuf, StaticSiteCompileError> {
    let site_id = site.id.as_str();
    let declared_root = site.root.as_str();
    let root = match std::fs::canonicalize(site.root.trim()) {
        Ok(root) => root,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return Err(StaticSiteCompileError::RootNotFound {
                site_id: site_id.to_string(),
                root: declared_root.to_string(),
                source,
            });
        }
        Err(source) => {
            return Err(StaticSiteCompileError::RootCanonicalizeFailed {
                site_id: site_id.to_string(),
                root: declared_root.to_string(),
                source,
            });
        }
    };
    let metadata =
        std::fs::metadata(&root).map_err(|source| StaticSiteCompileError::RootMetadataFailed {
            site_id: site_id.to_string(),
            root: declared_root.to_string(),
            source,
        })?;
    if !metadata.is_dir() {
        return Err(StaticSiteCompileError::RootNotDirectory {
            site_id: site_id.to_string(),
            root: root.display().to_string(),
        });
    }
    if root.parent().is_none() {
        return Err(StaticSiteCompileError::RootIsFilesystemRoot {
            site_id: site_id.to_string(),
            root: root.display().to_string(),
        });
    }
    Ok(root)
}

/// 检测当前平台是否支持基于 `/proc/self/fd` 的打开后真实路径复核。
fn detect_fd_path_verification() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::path::Path::new("/proc/self/fd").is_dir()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// 编译期校验配置的 `not_found` 文件是否在站点 root 沙箱内存在且为普通文件。
///
/// 不可用时仅在代际编译阶段告警一次，避免每个 404 请求重复打印日志造成日志风暴；
/// 运行期仍保持回退标准 JSON 404 的兼容语义，若文件随后被部署出来可正常生效。
fn warn_if_not_found_unavailable(site_id: &str, root: &std::path::Path, not_found: Option<&str>) {
    let Some(relative) = not_found else {
        return;
    };
    let candidate = root.join(relative);
    let available = std::fs::canonicalize(&candidate)
        .ok()
        .filter(|canonical| canonical.starts_with(root))
        .and_then(|canonical| std::fs::metadata(canonical).ok())
        .is_some_and(|metadata| metadata.is_file());
    if !available {
        log::warn!(
            "静态站点 [{}] 配置的 not_found 文件 [{}] 不存在、不是普通文件或越出站点根目录，404 时将回退标准 JSON 响应",
            site_id,
            relative
        );
    }
}

/// 预编译 Cache-Control 规则列表。
fn compile_cache_rules(site: &StaticSiteConfig) -> Result<Vec<(String, HeaderValue)>, String> {
    let mut compiled = Vec::with_capacity(site.cache_control.len());
    for (index, rule) in site.cache_control.iter().enumerate() {
        let value = HeaderValue::from_str(&rule.value).map_err(|error| {
            format!(
                "第 {} 条 cache_control 规则值 [{}] 非法: {error}",
                index + 1,
                rule.value
            )
        })?;
        compiled.push((rule.prefix.clone(), value));
    }
    Ok(compiled)
}

/// 预编译附加响应头，并再次防护保留头覆盖（避免绕过模型校验直接构造配置）。
fn compile_custom_headers(
    site: &StaticSiteConfig,
) -> Result<Vec<(HeaderName, HeaderValue)>, String> {
    let mut compiled = Vec::with_capacity(site.headers.len());
    for (name, value) in &site.headers {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|error| format!("headers 头名 [{name}] 非法: {error}"))?;
        if RESERVED_STATIC_RESPONSE_HEADERS.contains(&header_name.as_str()) {
            return Err(format!("headers 不得覆盖框架保留头 [{}]", header_name));
        }
        let header_value = HeaderValue::from_str(value)
            .map_err(|error| format!("headers 头 [{}] 的值非法: {error}", header_name))?;
        compiled.push((header_name, header_value));
    }
    Ok(compiled)
}

/// 编译当前配置中的全部静态站点，返回 `site_id -> 运行期视图` 映射。
///
/// # Errors
/// 任一站点的 root 目录不可用或站点配置无法编译时返回汇总错误（包含全部失败站点），
/// 阻止新代际发布并保留旧代际继续服务。
pub(crate) fn compile_static_sites(
    config: &RuntimeConfig,
) -> Result<HashMap<String, Arc<StaticSiteRuntime>>, StaticSiteBatchError> {
    let mut sites = HashMap::with_capacity(config.static_sites.len());
    let mut failures = Vec::new();
    for site in &config.static_sites {
        match StaticSiteRuntime::compile(site) {
            Ok(runtime) => {
                sites.insert(site.id.clone(), Arc::new(runtime));
            }
            Err(error) => failures.push(error),
        }
    }
    if !failures.is_empty() {
        let summary = failures
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        return Err(StaticSiteBatchError { summary, failures });
    }
    Ok(sites)
}
