//! 动态配置发布状态跟踪与失败原因结构化分类。
//!
//! # 设计原理（Why）
//! 配置应用失败时，旧代际继续服务，但控制面此前只保留累计失败计数与日志字符串，
//! 管理端无法得知“保存成功但未生效”的具体原因。本模块把发布历史（最近成功代际/修订号、
//! 最近失败实体明细）收口为并发安全的 [`ApplyStatusTracker`]，并基于强类型编译错误
//! 生成结构化 [`ConfigApplyFailure`]；对外状态快照由 [`Gateway::config_apply_status`]
//! 统一拼装当前代际元数据、生命周期与待收敛脏维度，避免各端自行解释日志文本。

use std::time::{SystemTime, UNIX_EPOCH};

use galax_common::{
    ActiveStaticSite, ConfigApplyEntityFailure, ConfigApplyFailure, ConfigApplyState,
    ConfigApplyStatus,
};
use galax_config::ChangeMask;
use galax_router::RouteRegistryError;

use super::{Gateway, LifecycleState};
use crate::static_site::StaticSiteBatchError;

/// 当前 Unix 时间（毫秒）。
pub(crate) fn now_unix_ms() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    i64::try_from(millis).unwrap_or(i64::MAX)
}

/// 控制面发布历史的不可变快照。
#[derive(Debug, Clone, Default)]
pub(crate) struct ApplyStatusHistory {
    /// 最近一次尝试应用的修订号（成功或失败均更新）。
    pub(crate) last_attempt_revision: Option<u64>,
    /// 最近一次成功发布生效的修订号。
    pub(crate) last_success_revision: u64,
    /// 最近一次成功发布生效的代际编号。
    pub(crate) last_success_generation: u64,
    /// 最近一次成功发布时间（Unix 毫秒）。
    pub(crate) last_success_at_ms: i64,
    /// 最近一次发布失败详情；成功提交后清空。
    pub(crate) last_failure: Option<ConfigApplyFailure>,
}

/// 控制面发布状态跟踪器（写频次低，读频次低，使用轻量同步锁保护一致性）。
#[derive(Default)]
pub(crate) struct ApplyStatusTracker {
    history: parking_lot::Mutex<ApplyStatusHistory>,
}

impl ApplyStatusTracker {
    /// 记录一次配置发布成功：推进最近成功修订/代际并清除上次失败原因。
    pub(crate) fn record_success(&self, revision: u64, generation: u64) {
        let mut history = self.history.lock();
        history.last_attempt_revision = Some(revision);
        history.last_success_revision = revision;
        history.last_success_generation = generation;
        history.last_success_at_ms = now_unix_ms();
        history.last_failure = None;
    }

    /// 记录一次配置发布失败：保留上一成功代际信息并写入最新结构化失败原因。
    pub(crate) fn record_failure(&self, failure: ConfigApplyFailure) {
        let mut history = self.history.lock();
        history.last_attempt_revision = Some(failure.attempted_revision);
        history.last_failure = Some(failure);
    }

    /// 返回发布历史快照。
    pub(crate) fn snapshot(&self) -> ApplyStatusHistory {
        self.history.lock().clone()
    }
}

/// 构造并发冲突重试耗尽后的结构化失败记录。
pub(crate) fn concurrency_failure(attempted_revision: u64, message: String) -> ConfigApplyFailure {
    ConfigApplyFailure {
        category: "concurrency_exhausted".to_string(),
        message: message.clone(),
        attempted_revision,
        occurred_at_ms: now_unix_ms(),
        entities: vec![ConfigApplyEntityFailure {
            entity_type: "config".to_string(),
            entity_id: "global".to_string(),
            reason: message,
            detail: None,
        }],
    }
}

/// 将编译错误链转换为结构化发布失败记录（提取静态站点与路由实体级原因）。
pub(crate) fn classify_apply_failure(
    error: &anyhow::Error,
    attempted_revision: u64,
) -> ConfigApplyFailure {
    let message = format!("{error:#}");
    let mut category: Option<String> = None;
    let mut entities: Vec<ConfigApplyEntityFailure> = Vec::new();
    for cause in error.chain() {
        if let Some(batch) = cause.downcast_ref::<StaticSiteBatchError>() {
            for failure in &batch.failures {
                if category.is_none() {
                    category = Some(failure.category().to_string());
                }
                entities.push(failure.entity_failure());
            }
        }
        if let Some(RouteRegistryError::PayloadBuild { route_id, .. }) =
            cause.downcast_ref::<RouteRegistryError>()
        {
            if category.is_none() {
                category = Some("route_compile".to_string());
            }
            entities.push(ConfigApplyEntityFailure {
                entity_type: "route".to_string(),
                entity_id: route_id.clone(),
                reason: cause.to_string(),
                detail: None,
            });
        }
    }
    if entities.is_empty() {
        entities.push(ConfigApplyEntityFailure {
            entity_type: "config".to_string(),
            entity_id: "global".to_string(),
            reason: message.clone(),
            detail: None,
        });
    }
    ConfigApplyFailure {
        category: category.unwrap_or_else(|| "config_compile".to_string()),
        message,
        attempted_revision,
        occurred_at_ms: now_unix_ms(),
        entities,
    }
}

/// 将待重试变更掩码转换为可读维度标签。
fn pending_dimension_labels(mask: ChangeMask) -> Vec<String> {
    if mask.is_empty() {
        return Vec::new();
    }
    mask.summary().split(", ").map(str::to_string).collect()
}

impl Gateway {
    /// 返回当前动态配置发布与生效状态快照。
    ///
    /// `desired_revision` 为节点配置仓库当前目标修订号（由调用方从配置视图读取），
    /// 用于识别尚未收敛的领先写入；当无可用配置视图时传 `None`。
    pub fn config_apply_status(&self, desired_revision: Option<u64>) -> ConfigApplyStatus {
        let generation = self.engine.state.load();
        let lifecycle = self.engine.lifecycle.state();
        let pending_mask = self.control.pending_dirty_mask();
        let history = self.control.apply_status_snapshot();
        let active_revision = generation.applied_local_revision();
        let state = if history.last_failure.is_some() {
            ConfigApplyState::Failed
        } else if lifecycle == LifecycleState::Starting {
            ConfigApplyState::Starting
        } else if !pending_mask.is_empty()
            || desired_revision.is_some_and(|desired| desired > active_revision)
        {
            ConfigApplyState::Pending
        } else {
            ConfigApplyState::Applied
        };
        let mut active_static_sites: Vec<ActiveStaticSite> = generation
            .static_sites()
            .iter()
            .map(|(id, runtime)| ActiveStaticSite {
                id: id.clone(),
                configured_root: runtime.configured_root.clone(),
                resolved_root: runtime.root.to_string_lossy().into_owned(),
            })
            .collect();
        active_static_sites.sort_by(|left, right| left.id.cmp(&right.id));
        ConfigApplyStatus {
            state,
            lifecycle: lifecycle.as_str().to_string(),
            active_generation: generation.generation_id(),
            active_revision,
            desired_revision,
            active_routes_count: generation.route_registry().route_count()
                + generation.dynamic_routes().len(),
            active_static_sites,
            last_attempt_revision: history.last_attempt_revision,
            last_success_revision: history.last_success_revision,
            last_success_generation: history.last_success_generation,
            last_success_at_ms: history.last_success_at_ms,
            failure_count: self.control.rebuild_fail_count(),
            pending_dimensions: pending_dimension_labels(pending_mask),
            last_failure: history.last_failure,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_model::RuntimeConfig;
    use galax_model::TimeoutConfig;

    #[test]
    fn classify_extracts_static_site_entity_failures() {
        let config = RuntimeConfig {
            static_sites: vec![galax_model::StaticSiteConfig {
                id: "web".to_string(),
                root: "./missing-galax-static-classify".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let error = crate::static_site::compile_static_sites(&config)
            .err()
            .expect("缺失 root 应编译失败");
        let failure = classify_apply_failure(&error, 7);
        assert_eq!(failure.category, "static_site_root_not_found");
        assert_eq!(failure.attempted_revision, 7);
        assert_eq!(failure.entities.len(), 1);
        assert_eq!(failure.entities[0].entity_type, "static_site");
        assert_eq!(failure.entities[0].entity_id, "web");
        assert_eq!(
            failure.entities[0].detail.as_deref(),
            Some("./missing-galax-static-classify")
        );
        assert!(failure.message.contains("web"));
    }

    #[tokio::test]
    async fn gateway_status_reports_failure_and_keeps_last_success_generation() {
        let gateway = Gateway::new(RuntimeConfig::default(), TimeoutConfig::default(), None)
            .expect("构造网关");
        let initial = gateway.config_apply_status(None);
        assert_eq!(initial.state, ConfigApplyState::Starting);
        assert_eq!(initial.active_generation, 1);

        let mut config = RuntimeConfig::default();
        config.static_sites.push(galax_model::StaticSiteConfig {
            id: "web".to_string(),
            root: "./missing-galax-static-status".to_string(),
            ..Default::default()
        });
        assert!(
            gateway
                .apply_dynamic(std::sync::Arc::new(config), 3)
                .await
                .is_err()
        );

        let failed = gateway.config_apply_status(Some(3));
        assert_eq!(failed.state, ConfigApplyState::Failed);
        assert!(failed.last_failure.is_some());
        assert_eq!(failed.last_attempt_revision, Some(3));
        assert_eq!(failed.active_generation, 1);
        assert_eq!(failed.active_revision, 0);
        assert_eq!(failed.failure_count, 1);
        assert_eq!(failed.pending_dimensions, vec!["FullReload".to_string()]);
    }

    #[tokio::test]
    async fn gateway_status_reports_applied_after_successful_publish() {
        let gateway = Gateway::new(RuntimeConfig::default(), TimeoutConfig::default(), None)
            .expect("构造网关");
        gateway
            .apply_dynamic(std::sync::Arc::new(RuntimeConfig::default()), 5)
            .await
            .expect("合法默认配置应发布成功");
        let status = gateway.config_apply_status(Some(5));
        assert_eq!(status.state, ConfigApplyState::Applied);
        assert_eq!(status.lifecycle, "ready");
        assert_eq!(status.active_revision, 5);
        assert_eq!(status.last_success_revision, 5);
        assert_eq!(status.last_success_generation, status.active_generation);
        assert!(status.last_success_at_ms > 0);
        assert!(status.last_failure.is_none());
        assert!(status.pending_dimensions.is_empty());
    }
}
