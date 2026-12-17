//! 静态站点代际编译与配置校验：复用 `galax-model` 单一校验源生成不可变运行期视图。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use galax_model::{RuntimeConfig, StaticSiteConfig, compile_static_site_rules};

use super::error::{StaticSiteBatchError, StaticSiteCompileError, StaticSiteCompileErrorKind};
use super::runtime::{StaticSiteRuntime, StaticSiteRuntimeInit};

impl StaticSiteRuntime {
    /// 将站点配置编译为运行期视图。
    ///
    /// # Errors
    /// 当站点实体校验失败、root 无法 canonicalize、root 不是目录或为文件系统根目录、
    /// 预压缩/缓存/响应头配置无法编译为合法 HTTP 头值时返回带站点上下文的结构化错误。
    pub(crate) fn compile(site: &StaticSiteConfig) -> Result<Self, StaticSiteCompileError> {
        let compiled_rules = compile_static_site_rules(site).map_err(|error| {
            StaticSiteCompileError::new(
                &site.id,
                &site.root,
                StaticSiteCompileErrorKind::InvalidConfig {
                    reason: error.message().to_string(),
                },
            )
        })?;
        // 无论是 "/" 还是 "/."，在运行期均统一归类为 StaticSiteRootForbidden。
        if site.root.trim() == "/" {
            return Err(StaticSiteCompileError::new(
                &site.id,
                &site.root,
                StaticSiteCompileErrorKind::RootIsFilesystemRoot {
                    resolved_root: "/".to_string(),
                },
            ));
        }
        let root = resolve_site_root(site)?;
        warn_if_not_found_unavailable(&site.id, &root, site.not_found.as_deref());
        #[cfg(target_os = "linux")]
        let root_dir = std::fs::File::open(&root).ok();
        Ok(Self::from_compiled(StaticSiteRuntimeInit {
            id: Arc::from(site.id.as_str()),
            configured_root: site.root.clone(),
            root,
            index: site.index.clone(),
            spa_fallback: site.spa_fallback,
            precompressed: site.precompressed.clone(),
            cache_control: compiled_rules.cache_control,
            headers: compiled_rules.headers,
            not_found: site.not_found.clone(),
            verify_open_fd_path: crate::fs_capabilities::linux_fd_path_verification_supported(),
            #[cfg(target_os = "linux")]
            root_dir,
        }))
    }
}

/// 校验并规范化站点 root：必须存在、为目录且不能是文件系统根目录。
fn resolve_site_root(site: &StaticSiteConfig) -> Result<PathBuf, StaticSiteCompileError> {
    let make_err = |kind| StaticSiteCompileError::new(&site.id, &site.root, kind);
    let root = match std::fs::canonicalize(site.root.trim()) {
        Ok(root) => root,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return Err(make_err(StaticSiteCompileErrorKind::RootNotFound {
                source,
            }));
        }
        Err(source) => {
            return Err(make_err(
                StaticSiteCompileErrorKind::RootCanonicalizeFailed { source },
            ));
        }
    };
    let metadata = std::fs::metadata(&root)
        .map_err(|source| make_err(StaticSiteCompileErrorKind::RootMetadataFailed { source }))?;
    if !metadata.is_dir() {
        return Err(make_err(StaticSiteCompileErrorKind::RootNotDirectory {
            resolved_root: root.display().to_string(),
        }));
    }
    if root.parent().is_none() {
        return Err(make_err(StaticSiteCompileErrorKind::RootIsFilesystemRoot {
            resolved_root: root.display().to_string(),
        }));
    }
    Ok(root)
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
