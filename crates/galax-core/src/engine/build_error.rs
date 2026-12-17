//! 编译边界结构化错误：把底层 anyhow 错误统一转换为可跨层运输的发布失败契约。
//!
//! # 设计原理（Why）
//! 发布状态层不应认识静态站点编译器、路由注册表等具体错误类型，也不应通过解析日志字符串
//! 猜测失败原因。编译构建边界在返回错误前把底层错误收敛为 [`BuildError`]（携带强类型
//! 失败分类与实体明细），`apply_status` 只消费该结构，实现“编译子系统 -> 发布状态”的
//! 单向依赖与稳定契约；新增编译错误时只需在边界构造对应分类，不会让状态层静默退化。

use std::fmt;

use galax_common::{
    ConfigApplyEntityFailure, ConfigApplyEntityKind, ConfigApplyFailure, ConfigApplyFailureCategory,
};
use galax_router::RouteRegistryError;

use super::apply_status::now_unix_ms;
use crate::static_site::{StaticSiteBatchError, StaticSiteCompileError};

/// 编译构建边界的结构化错误。
#[derive(Debug)]
pub(crate) struct BuildError {
    category: ConfigApplyFailureCategory,
    message: String,
    entities: Vec<ConfigApplyEntityFailure>,
}

impl BuildError {
    /// 由静态站点批量编译失败构造：列出全部失败站点实体。
    pub(crate) fn from_static_sites(batch: StaticSiteBatchError) -> Self {
        let category = batch
            .failures
            .first()
            .map(StaticSiteCompileError::category)
            .unwrap_or(ConfigApplyFailureCategory::StaticSiteConfigInvalid);
        let entities: Vec<ConfigApplyEntityFailure> = batch
            .failures
            .iter()
            .map(StaticSiteCompileError::entity_failure)
            .collect();
        Self {
            category,
            message: batch.summary,
            entities,
        }
    }

    /// 由路由注册表编译失败构造：识别路由注册错误并归属 `route_compile`。
    pub(crate) fn from_route_registry(error: anyhow::Error) -> Self {
        let message = format!("{error:#}");
        for cause in error.chain() {
            if let Some(registry_error) = cause.downcast_ref::<RouteRegistryError>() {
                let route_id = route_registry_route_id(registry_error);
                return Self {
                    category: ConfigApplyFailureCategory::RouteCompile,
                    message,
                    entities: vec![ConfigApplyEntityFailure {
                        entity_type: ConfigApplyEntityKind::Route,
                        entity_id: route_id.to_string(),
                        reason: registry_error.to_string(),
                        detail: None,
                    }],
                };
            }
        }
        Self::from_message(ConfigApplyFailureCategory::ConfigCompile, message)
    }

    /// 由任意编译错误构造通用配置编译失败（TLS/插件/MCP 等）。
    pub(crate) fn generic(error: anyhow::Error) -> Self {
        let message = format!("{error:#}");
        Self::from_message(ConfigApplyFailureCategory::ConfigCompile, message)
    }

    /// 由明确分类和完整错误摘要构造配置级失败。
    pub(crate) fn from_message(category: ConfigApplyFailureCategory, message: String) -> Self {
        let entities = vec![ConfigApplyEntityFailure {
            entity_type: ConfigApplyEntityKind::Config,
            entity_id: "global".to_string(),
            reason: message.clone(),
            detail: None,
        }];
        Self {
            category,
            message,
            entities,
        }
    }

    /// 转换为跨进程传输的发布失败记录。
    pub(crate) fn to_config_failure(&self, attempted_revision: u64) -> ConfigApplyFailure {
        ConfigApplyFailure {
            category: self.category,
            message: self.message.clone(),
            attempted_revision,
            occurred_at_ms: now_unix_ms(),
            entities: self.entities.clone(),
        }
    }
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BuildError {}

/// 提取路由注册错误关联的路由 ID。
fn route_registry_route_id(error: &RouteRegistryError) -> &str {
    match error {
        RouteRegistryError::MissingPath { route_id }
        | RouteRegistryError::InvalidMethod { route_id }
        | RouteRegistryError::InvalidPathPattern { route_id, .. }
        | RouteRegistryError::PayloadBuild { route_id, .. } => route_id,
    }
}
