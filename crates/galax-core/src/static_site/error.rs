//! 静态站点编译期强类型错误与批量汇总错误。

use galax_common::{ConfigApplyEntityFailure, ConfigApplyEntityKind, ConfigApplyFailureCategory};

/// 静态站点单个实体编译失败的具体原因分类。
#[derive(Debug, thiserror::Error)]
pub(crate) enum StaticSiteCompileErrorKind {
    /// 模型级实体校验或头/缓存规则编译失败。
    #[error("配置校验失败: {reason}")]
    InvalidConfig { reason: String },
    /// root 目录不存在（canonicalize 返回 NotFound）。
    #[error("root 目录不存在")]
    RootNotFound {
        #[source]
        source: std::io::Error,
    },
    /// root 无法解析为规范路径（权限/IO 异常等）。
    #[error("root 目录无法解析为规范路径: {source}")]
    RootCanonicalizeFailed {
        #[source]
        source: std::io::Error,
    },
    /// root 规范路径元数据读取失败。
    #[error("root 目录无法读取元数据: {source}")]
    RootMetadataFailed {
        #[source]
        source: std::io::Error,
    },
    /// root 指向普通文件而非目录。
    #[error("root [{resolved_root}] 不是目录")]
    RootNotDirectory { resolved_root: String },
    /// root 指向文件系统根目录。
    #[error("root 不能是文件系统根目录 [{resolved_root}]")]
    RootIsFilesystemRoot { resolved_root: String },
}

/// 静态站点单个实体的编译失败强类型错误（外层统一携带站点上下文，避免各变体重复字段）。
#[derive(Debug, thiserror::Error)]
#[error("静态站点 [{site_id}] (root={root}) {kind}")]
pub(crate) struct StaticSiteCompileError {
    site_id: String,
    root: String,
    #[source]
    kind: StaticSiteCompileErrorKind,
}

impl StaticSiteCompileError {
    /// 构造带站点上下文的编译期错误。
    pub(crate) fn new(
        site_id: impl Into<String>,
        root: impl Into<String>,
        kind: StaticSiteCompileErrorKind,
    ) -> Self {
        Self {
            site_id: site_id.into(),
            root: root.into(),
            kind,
        }
    }

    /// 返回强类型的失败分类，供发布状态契约跨层运输。
    pub(crate) fn category(&self) -> ConfigApplyFailureCategory {
        match self.kind {
            StaticSiteCompileErrorKind::InvalidConfig { .. } => {
                ConfigApplyFailureCategory::StaticSiteConfigInvalid
            }
            StaticSiteCompileErrorKind::RootNotFound { .. } => {
                ConfigApplyFailureCategory::StaticSiteRootNotFound
            }
            StaticSiteCompileErrorKind::RootCanonicalizeFailed { .. }
            | StaticSiteCompileErrorKind::RootMetadataFailed { .. } => {
                ConfigApplyFailureCategory::StaticSiteRootInvalid
            }
            StaticSiteCompileErrorKind::RootNotDirectory { .. } => {
                ConfigApplyFailureCategory::StaticSiteRootNotDirectory
            }
            StaticSiteCompileErrorKind::RootIsFilesystemRoot { .. } => {
                ConfigApplyFailureCategory::StaticSiteRootForbidden
            }
        }
    }

    /// 失败归属的站点 ID（供单元测试直接断言）。
    #[cfg(test)]
    pub(crate) fn site_id(&self) -> &str {
        &self.site_id
    }

    /// 转换为跨进程传输的实体级失败明细。
    pub(crate) fn entity_failure(&self) -> ConfigApplyEntityFailure {
        ConfigApplyEntityFailure {
            entity_type: ConfigApplyEntityKind::StaticSite,
            entity_id: self.site_id.clone(),
            reason: self.to_string(),
            detail: Some(self.root.clone()),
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
