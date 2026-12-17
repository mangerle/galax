//! 静态资源站点运行期编译。
//!
//! # 设计原理（Why）
//! 在路由代际编译阶段将 [`StaticSiteConfig`] 一次性编译为不可变 [`StaticSiteRuntime`]：
//! 完成 root 目录 canonicalize 与安全校验、响应头预解析，使数据面热路径不再做配置解析
//! 或每次请求重复解析响应头值。编译失败（目录不存在、非目录、响应头非法等）会阻止本次
//! 配置提交并保留旧代际，遵循 Fail-Closed 热更新语义；错误以强类型携带站点 ID、root
//! 与失败分类，供发布状态契约向控制台/运维暴露结构化失败原因。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use galax_common::{ConfigApplyEntityFailure, ConfigApplyEntityKind, ConfigApplyFailureCategory};
use galax_model::{
    PrecompressedEncoding, RESERVED_STATIC_RESPONSE_HEADERS, RuntimeConfig, StaticSiteConfig,
    validate_static_site_entity,
};
use http::{HeaderName, HeaderValue};

/// 静态站点单个实体的编译失败强类型原因。
#[derive(Debug, thiserror::Error)]
pub(crate) enum StaticSiteCompileError {
    /// 模型级实体校验失败（ID/路径/缓存规则/响应头等）。
    #[error("静态站点 [{site_id}] 配置校验失败: {reason}")]
    InvalidConfig {
        site_id: String,
        root: String,
        reason: String,
    },
    /// root 目录不存在（canonicalize 返回 NotFound）。
    #[error("静态站点 [{site_id}] 的 root 目录 [{root}] 不存在")]
    RootNotFound {
        site_id: String,
        root: String,
        #[source]
        source: std::io::Error,
    },
    /// root 无法解析为规范路径（权限/IO 异常等）。
    #[error("静态站点 [{site_id}] 的 root 目录 [{root}] 无法解析为规范路径: {source}")]
    RootCanonicalizeFailed {
        site_id: String,
        root: String,
        #[source]
        source: std::io::Error,
    },
    /// root 规范路径元数据读取失败。
    #[error("静态站点 [{site_id}] 的 root 目录 [{root}] 无法读取元数据: {source}")]
    RootMetadataFailed {
        site_id: String,
        root: String,
        #[source]
        source: std::io::Error,
    },
    /// root 指向普通文件而非目录。
    #[error("静态站点 [{site_id}] 的 root [{root}] 不是目录")]
    RootNotDirectory { site_id: String, root: String },
    /// root 指向文件系统根目录。
    #[error("静态站点 [{site_id}] 的 root 不能是文件系统根目录 [{root}]")]
    RootIsFilesystemRoot { site_id: String, root: String },
    /// cache_control 规则无法编译为合法响应头值。
    #[error("静态站点 [{site_id}] 的 cache_control 配置非法: {reason}")]
    InvalidCacheControl {
        site_id: String,
        root: String,
        reason: String,
    },
    /// headers 无法编译为合法响应头或试图覆盖保留头。
    #[error("静态站点 [{site_id}] 的 headers 配置非法: {reason}")]
    InvalidHeaders {
        site_id: String,
        root: String,
        reason: String,
    },
}

impl StaticSiteCompileError {
    /// 返回强类型的失败分类，供发布状态契约跨层运输。
    pub(crate) fn category(&self) -> ConfigApplyFailureCategory {
        match self {
            Self::InvalidConfig { .. } => ConfigApplyFailureCategory::StaticSiteConfigInvalid,
            Self::RootNotFound { .. } => ConfigApplyFailureCategory::StaticSiteRootNotFound,
            Self::RootCanonicalizeFailed { .. } | Self::RootMetadataFailed { .. } => {
                ConfigApplyFailureCategory::StaticSiteRootInvalid
            }
            Self::RootNotDirectory { .. } => ConfigApplyFailureCategory::StaticSiteRootNotDirectory,
            Self::RootIsFilesystemRoot { .. } => {
                ConfigApplyFailureCategory::StaticSiteRootForbidden
            }
            Self::InvalidCacheControl { .. } | Self::InvalidHeaders { .. } => {
                ConfigApplyFailureCategory::StaticSiteConfigInvalid
            }
        }
    }

    /// 失败归属的站点 ID。
    pub(crate) fn site_id(&self) -> &str {
        match self {
            Self::InvalidConfig { site_id, .. }
            | Self::RootNotFound { site_id, .. }
            | Self::RootCanonicalizeFailed { site_id, .. }
            | Self::RootMetadataFailed { site_id, .. }
            | Self::RootNotDirectory { site_id, .. }
            | Self::RootIsFilesystemRoot { site_id, .. }
            | Self::InvalidCacheControl { site_id, .. }
            | Self::InvalidHeaders { site_id, .. } => site_id,
        }
    }

    /// 失败归属站点配置的 root 声明值。
    pub(crate) fn root(&self) -> &str {
        match self {
            Self::InvalidConfig { root, .. }
            | Self::RootNotFound { root, .. }
            | Self::RootCanonicalizeFailed { root, .. }
            | Self::RootMetadataFailed { root, .. }
            | Self::RootNotDirectory { root, .. }
            | Self::RootIsFilesystemRoot { root, .. }
            | Self::InvalidCacheControl { root, .. }
            | Self::InvalidHeaders { root, .. } => root,
        }
    }

    /// 转换为跨进程传输的实体级失败明细。
    pub(crate) fn entity_failure(&self) -> ConfigApplyEntityFailure {
        ConfigApplyEntityFailure {
            entity_type: ConfigApplyEntityKind::StaticSite,
            entity_id: self.site_id().to_string(),
            reason: self.to_string(),
            detail: Some(self.root().to_string()),
        }
    }
}

/// 一次代际编译中全部静态站点的汇总错误（一次性列出所有失败站点而非仅首个）。
#[derive(Debug, thiserror::Error)]
#[error("{summary}")]
pub(crate) struct StaticSiteBatchError {
    /// 汇总后的中文错误描述。
    pub(crate) summary: String,
    /// 各站点的结构化失败原因。
    pub(crate) failures: Vec<StaticSiteCompileError>,
}

/// 静态资源站点不可变运行期视图（随路由代际快照发布）。
///
/// 磁盘文件内容不在快照中缓存，请求时直接读取最新文件；仅站点定义变更才会触发重编译。
pub(crate) struct StaticSiteRuntime {
    /// 站点唯一标识，用于访问日志与错误上下文标注。
    pub(crate) id: Arc<str>,
    /// 配置声明的 root 原值（用于发布状态中对比配置与规范化路径）。
    pub(crate) configured_root: String,
    /// canonicalize 后的站点根目录绝对路径，所有请求路径必须落在该前缀内。
    pub(crate) root: PathBuf,
    /// 目录默认首页相对路径。
    pub(crate) index: String,
    /// 未命中时是否回退到 index 文件（SPA history 路由）。
    pub(crate) spa_fallback: bool,
    /// 预压缩编码优先级列表（按配置声明顺序）。
    pub(crate) precompressed: Vec<PrecompressedEncoding>,
    /// 预编译的 Cache-Control 前缀规则，按声明顺序首个命中生效。
    pub(crate) cache_control: Vec<(String, HeaderValue)>,
    /// 预编译的附加响应头。
    pub(crate) headers: Vec<(HeaderName, HeaderValue)>,
    /// 自定义 404 页面相对路径。
    pub(crate) not_found: Option<String>,
    /// 是否启用打开后基于 `/proc/self/fd` 的真实路径复核（Linux 且 procfs 可用时开启）。
    pub(crate) verify_open_fd_path: bool,
}

impl StaticSiteRuntime {
    /// 将站点配置编译为运行期视图。
    ///
    /// # Errors
    /// 当站点实体校验失败、root 无法 canonicalize、root 不是目录或为文件系统根目录、
    /// 预压缩/缓存/响应头配置无法编译为合法 HTTP 头值时返回带站点上下文的结构化错误。
    pub(crate) fn compile(site: &StaticSiteConfig) -> Result<Self, StaticSiteCompileError> {
        let site_id = site.id.clone();
        let declared_root = site.root.clone();
        validate_static_site_entity(site).map_err(|error| {
            StaticSiteCompileError::InvalidConfig {
                site_id: site_id.clone(),
                root: declared_root.clone(),
                reason: error.message().to_string(),
            }
        })?;
        let root = match std::fs::canonicalize(site.root.trim()) {
            Ok(root) => root,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                return Err(StaticSiteCompileError::RootNotFound {
                    site_id,
                    root: declared_root,
                    source,
                });
            }
            Err(source) => {
                return Err(StaticSiteCompileError::RootCanonicalizeFailed {
                    site_id,
                    root: declared_root,
                    source,
                });
            }
        };
        let metadata = std::fs::metadata(&root).map_err(|source| {
            StaticSiteCompileError::RootMetadataFailed {
                site_id: site_id.clone(),
                root: declared_root.clone(),
                source,
            }
        })?;
        if !metadata.is_dir() {
            return Err(StaticSiteCompileError::RootNotDirectory {
                site_id,
                root: root.display().to_string(),
            });
        }
        if root.parent().is_none() {
            return Err(StaticSiteCompileError::RootIsFilesystemRoot {
                site_id,
                root: root.display().to_string(),
            });
        }
        let cache_control = compile_cache_rules(site).map_err(|reason| {
            StaticSiteCompileError::InvalidCacheControl {
                site_id: site.id.clone(),
                root: declared_root.clone(),
                reason,
            }
        })?;
        let headers = compile_custom_headers(site).map_err(|reason| {
            StaticSiteCompileError::InvalidHeaders {
                site_id: site.id.clone(),
                root: declared_root.clone(),
                reason,
            }
        })?;
        warn_if_not_found_unavailable(&site.id, &root, site.not_found.as_deref());
        #[cfg(target_os = "linux")]
        let verify_open_fd_path = std::path::Path::new("/proc/self/fd").is_dir();
        #[cfg(not(target_os = "linux"))]
        let verify_open_fd_path = false;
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
            verify_open_fd_path,
        })
    }

    /// 按声明顺序返回首个前缀命中的 Cache-Control 响应头值。
    pub(crate) fn cache_control_for(&self, relative_path: &str) -> Option<&HeaderValue> {
        self.cache_control
            .iter()
            .find(|(prefix, _)| relative_path.starts_with(prefix.as_str()))
            .map(|(_, value)| value)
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

#[cfg(test)]
mod tests {
    use super::*;
    use galax_common::{
        ConfigApplyEntityFailure, ConfigApplyEntityKind, ConfigApplyFailureCategory,
    };
    use galax_model::StaticCacheRule;
    use std::collections::BTreeMap;

    #[test]
    fn compile_rejects_missing_and_invalid_roots_with_structured_cause() {
        let mut site = StaticSiteConfig {
            id: "web".to_string(),
            root: "./definitely-does-not-exist-galax-static".to_string(),
            ..Default::default()
        };
        let error = StaticSiteRuntime::compile(&site)
            .err()
            .expect("不存在目录应编译失败");
        assert_eq!(
            error.category(),
            ConfigApplyFailureCategory::StaticSiteRootNotFound
        );
        assert_eq!(error.site_id(), "web");
        assert_eq!(
            error.entity_failure().entity_type,
            ConfigApplyEntityKind::StaticSite
        );

        site.root = "/".to_string();
        let error = StaticSiteRuntime::compile(&site)
            .err()
            .expect("文件系统根目录应拒绝");
        assert_eq!(
            error.category(),
            ConfigApplyFailureCategory::StaticSiteConfigInvalid
        );
    }

    #[test]
    fn compile_rejects_file_root_and_reserved_headers() {
        let dir = tempfile::tempdir().expect("临时目录应创建成功");
        let file_path = dir.path().join("file.txt");
        std::fs::write(&file_path, "x").expect("测试文件应写入成功");
        let site = StaticSiteConfig {
            id: "web".to_string(),
            root: file_path.display().to_string(),
            ..Default::default()
        };
        let error = StaticSiteRuntime::compile(&site)
            .err()
            .expect("root 指向文件必须拒绝");
        assert_eq!(
            error.category(),
            ConfigApplyFailureCategory::StaticSiteRootNotDirectory
        );

        let site = StaticSiteConfig {
            id: "web".to_string(),
            root: dir.path().display().to_string(),
            headers: BTreeMap::from([("etag".to_string(), "\"x\"".to_string())]),
            ..Default::default()
        };
        let error = StaticSiteRuntime::compile(&site)
            .err()
            .expect("覆盖保留头必须拒绝");
        assert_eq!(
            error.category(),
            ConfigApplyFailureCategory::StaticSiteConfigInvalid
        );
    }

    #[test]
    fn compile_collects_all_site_failures_for_status_reporting() {
        let config = RuntimeConfig {
            static_sites: vec![
                StaticSiteConfig {
                    id: "first".to_string(),
                    root: "./missing-galax-static-a".to_string(),
                    ..Default::default()
                },
                StaticSiteConfig {
                    id: "second".to_string(),
                    root: "./missing-galax-static-b".to_string(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let error = compile_static_sites(&config).err().expect("编译应失败");
        assert_eq!(error.failures.len(), 2);
        let entities: Vec<ConfigApplyEntityFailure> = error
            .failures
            .iter()
            .map(StaticSiteCompileError::entity_failure)
            .collect();
        assert_eq!(entities[0].entity_id, "first");
        assert_eq!(entities[1].entity_id, "second");
    }

    #[test]
    fn compile_canonicalizes_root_and_precompiles_rules() {
        let dir = tempfile::tempdir().expect("临时目录应创建成功");
        let site = StaticSiteConfig {
            id: "web".to_string(),
            root: dir.path().display().to_string(),
            precompressed: vec![PrecompressedEncoding::Br, PrecompressedEncoding::Gzip],
            cache_control: vec![
                StaticCacheRule {
                    prefix: "assets/".to_string(),
                    value: "public, max-age=31536000, immutable".to_string(),
                },
                StaticCacheRule {
                    prefix: String::new(),
                    value: "no-cache".to_string(),
                },
            ],
            headers: BTreeMap::from([(
                "X-Content-Type-Options".to_string(),
                "nosniff".to_string(),
            )]),
            ..Default::default()
        };
        let runtime = StaticSiteRuntime::compile(&site).expect("合法站点应编译成功");
        assert!(runtime.root.is_absolute());
        assert_eq!(runtime.configured_root, site.root);
        assert_eq!(
            runtime
                .cache_control_for("assets/app.js")
                .and_then(|v| v.to_str().ok()),
            Some("public, max-age=31536000, immutable")
        );
        assert_eq!(
            runtime
                .cache_control_for("index.html")
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
        assert_eq!(runtime.headers.len(), 1);
    }
}
