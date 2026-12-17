//! 静态站点编译期强类型错误与批量汇总错误。

use galax_common::{ConfigApplyEntityFailure, ConfigApplyEntityKind, ConfigApplyFailureCategory};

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
