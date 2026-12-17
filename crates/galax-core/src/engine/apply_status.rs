//! 动态配置发布状态机与生效状态快照拼装。
//!
//! # 设计原理（Why）
//! 发布状态不是若干字段的临时推导结果，而是显式的状态机：
//! `Starting -> Publishing -> Applied / Pending / Failed`。
//! - 编译开始即进入 `Publishing`；失败进入 `Failed` 并记录结构化原因；
//! - 代际提交成功先记录成功修订号/代际，收尾的发现源同步决定进入 `Applied` 还是
//!   带 `DiscoverySyncFailed` 原因的 `Pending`；
//! - 晚到/冲突放弃的尝试通过 `abort_attempt` 恢复尝试前状态，不会把节点卡死在 `Publishing`；
//! - 首次成功发布前 `last_success_*` 保持 `None`，避免把初始代际伪装成一次成功发布。
//!
//! 编译失败由 [`BuildError`] 提供结构化分类与实体明细，本模块不依赖任何具体编译子系统错误类型。

use galax_common::{
    ActiveStaticSite, ConfigApplyEntityKind, ConfigApplyFailure, ConfigApplyFailureCategory,
    ConfigApplyPendingReason, ConfigApplyState, ConfigApplyStatus,
};
use galax_config::ChangeMask;
use parking_lot::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use super::{Gateway, LifecycleState};

/// 当前 Unix 时间（毫秒）。
pub(crate) fn now_unix_ms() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    i64::try_from(millis).unwrap_or(i64::MAX)
}

/// 控制面发布历史与状态机快照。
#[derive(Debug, Clone)]
pub(crate) struct ApplyStatusHistory {
    pub(crate) state: ConfigApplyState,
    pub(crate) pending_reason: Option<ConfigApplyPendingReason>,
    pub(crate) last_attempt_revision: Option<u64>,
    pub(crate) last_success_revision: Option<u64>,
    pub(crate) last_success_generation: Option<u64>,
    pub(crate) last_success_at_ms: Option<i64>,
    pub(crate) last_failure: Option<ConfigApplyFailure>,
}

impl Default for ApplyStatusHistory {
    fn default() -> Self {
        Self {
            state: ConfigApplyState::Starting,
            pending_reason: None,
            last_attempt_revision: None,
            last_success_revision: None,
            last_success_generation: None,
            last_success_at_ms: None,
            last_failure: None,
        }
    }
}

#[derive(Debug, Default)]
struct ApplyStatusInner {
    history: ApplyStatusHistory,
    /// 进入 `Publishing` 前的状态快照，用于放弃本次尝试时精确回退。
    state_before_attempt: Option<(ConfigApplyState, Option<ConfigApplyPendingReason>)>,
}

/// 控制面发布状态机（写频次低，读频次低，使用轻量同步锁保护一致性）。
#[derive(Default)]
pub(crate) struct ApplyStatusTracker {
    inner: Mutex<ApplyStatusInner>,
}

impl ApplyStatusTracker {
    /// 标记一次发布尝试开始：进入 `Publishing` 并保存回退状态。
    pub(crate) fn begin_attempt(&self, revision: u64) {
        let mut inner = self.inner.lock();
        if inner.state_before_attempt.is_none() {
            inner.state_before_attempt = Some((inner.history.state, inner.history.pending_reason));
        }
        inner.history.state = ConfigApplyState::Publishing;
        inner.history.pending_reason = None;
        inner.history.last_attempt_revision = Some(revision);
    }

    /// 放弃本次尝试（晚到/冲突重试耗尽未产生失败）：恢复尝试前状态，防止卡在 `Publishing`。
    pub(crate) fn abort_attempt(&self) {
        let mut inner = self.inner.lock();
        if let Some((state, pending_reason)) = inner.state_before_attempt.take() {
            inner.history.state = state;
            inner.history.pending_reason = pending_reason;
        }
    }

    /// 记录一次发布失败：进入 `Failed` 并保存结构化失败原因。
    pub(crate) fn record_failure(&self, failure: ConfigApplyFailure) {
        let mut inner = self.inner.lock();
        inner.state_before_attempt = None;
        inner.history.state = ConfigApplyState::Failed;
        inner.history.pending_reason = None;
        inner.history.last_attempt_revision = Some(failure.attempted_revision);
        inner.history.last_failure = Some(failure);
    }

    /// 代际提交成功：推进最近成功修订号/代际/时间并清除旧失败；状态由收尾阶段落定。
    pub(crate) fn record_commit_success(&self, revision: u64, generation: u64) {
        let mut inner = self.inner.lock();
        let history = &mut inner.history;
        history.last_attempt_revision = Some(revision);
        history.last_success_revision = Some(revision);
        history.last_success_generation = Some(generation);
        history.last_success_at_ms = Some(now_unix_ms());
        history.last_failure = None;
    }

    /// 提交后的收尾落定：根据发现源同步结果与待收敛脏维度决定 `Applied` 或带原因的 `Pending`。
    pub(crate) fn finalize_attempt(
        &self,
        discovery_failure: Option<ConfigApplyFailure>,
        has_pending_dirty: bool,
    ) {
        let mut inner = self.inner.lock();
        inner.state_before_attempt = None;
        let history = &mut inner.history;
        if let Some(failure) = discovery_failure {
            history.state = ConfigApplyState::Pending;
            history.pending_reason = Some(ConfigApplyPendingReason::DiscoverySyncFailed);
            history.last_failure = Some(failure);
        } else if has_pending_dirty {
            history.state = ConfigApplyState::Pending;
            history.pending_reason = Some(ConfigApplyPendingReason::PendingDimensions);
            history.last_failure = None;
        } else {
            history.state = ConfigApplyState::Applied;
            history.pending_reason = None;
            history.last_failure = None;
        }
    }

    /// 仅推进修订号、不重建代际的配置前进：更新成功信息并落定为已生效。
    pub(crate) fn record_revision_advanced(&self, revision: u64, generation: u64) {
        let mut inner = self.inner.lock();
        inner.state_before_attempt = None;
        let history = &mut inner.history;
        history.state = ConfigApplyState::Applied;
        history.pending_reason = None;
        history.last_attempt_revision = Some(revision);
        history.last_success_revision = Some(revision);
        history.last_success_generation = Some(generation);
        history.last_success_at_ms = Some(now_unix_ms());
        history.last_failure = None;
    }

    /// 返回发布历史快照。
    pub(crate) fn snapshot(&self) -> ApplyStatusHistory {
        self.inner.lock().history.clone()
    }
}

/// 构造新代际提交后服务发现源同步失败的结构化失败记录。
pub(crate) fn discovery_sync_failure(attempted_revision: u64) -> ConfigApplyFailure {
    let message = format!(
        "配置修订 {attempted_revision} 的新代际已提交，但服务发现源同步未全部成功，已登记 Discovery 维度等待定时对账重试"
    );
    ConfigApplyFailure {
        category: ConfigApplyFailureCategory::DiscoverySync,
        message: message.clone(),
        attempted_revision,
        occurred_at_ms: now_unix_ms(),
        entities: vec![galax_common::ConfigApplyEntityFailure {
            entity_type: ConfigApplyEntityKind::Config,
            entity_id: "global".to_string(),
            reason: message,
            detail: None,
        }],
    }
}

/// 将待重试变更掩码转换为可读维度标签。
fn pending_dimension_labels(mask: ChangeMask) -> Vec<String> {
    if mask.is_empty() {
        return Vec::new();
    }
    mask.summary().split(", ").map(str::to_string).collect()
}

/// 发布状态快照的拼装上下文（避免长参数列表并清晰表达输入来源）。
struct StatusViewInputs {
    desired_revision: Option<u64>,
    lifecycle: LifecycleState,
    history: ApplyStatusHistory,
    pending_mask: ChangeMask,
    failure_count: u64,
    active_generation: u64,
    active_revision: u64,
    active_routes_count: usize,
    active_static_sites: Vec<ActiveStaticSite>,
}

impl StatusViewInputs {
    fn into_status(self) -> ConfigApplyStatus {
        let mut state = self.history.state;
        let mut pending_reason = self.history.pending_reason;
        match self.lifecycle {
            LifecycleState::Failed => {
                state = ConfigApplyState::Failed;
                pending_reason = None;
            }
            LifecycleState::Draining if state != ConfigApplyState::Failed => {
                state = ConfigApplyState::Draining;
                pending_reason = None;
            }
            _ => {}
        }
        if matches!(state, ConfigApplyState::Applied | ConfigApplyState::Pending) {
            if !self.pending_mask.is_empty() {
                state = ConfigApplyState::Pending;
                if pending_reason.is_none() {
                    pending_reason = Some(ConfigApplyPendingReason::PendingDimensions);
                }
            } else if state == ConfigApplyState::Applied
                && pending_reason.is_none()
                && self
                    .desired_revision
                    .is_some_and(|desired| desired > self.active_revision)
            {
                state = ConfigApplyState::Pending;
                pending_reason = Some(ConfigApplyPendingReason::RevisionPending);
            }
        }
        ConfigApplyStatus {
            state,
            pending_reason,
            lifecycle: self.lifecycle.as_str().to_string(),
            active_generation: self.active_generation,
            active_revision: self.active_revision,
            desired_revision: self.desired_revision,
            active_routes_count: self.active_routes_count,
            active_static_sites: self.active_static_sites,
            last_attempt_revision: self.history.last_attempt_revision,
            last_success_revision: self.history.last_success_revision,
            last_success_generation: self.history.last_success_generation,
            last_success_at_ms: self.history.last_success_at_ms,
            failure_count: self.failure_count,
            pending_dimensions: pending_dimension_labels(self.pending_mask),
            last_failure: self.history.last_failure,
        }
    }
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
        let mut active_static_sites: Vec<ActiveStaticSite> = generation
            .static_sites()
            .iter()
            .map(|(id, runtime)| ActiveStaticSite {
                id: id.clone(),
                configured_root: runtime.configured_root().to_string(),
                resolved_root: runtime.root().to_string_lossy().into_owned(),
            })
            .collect();
        active_static_sites.sort_by(|left, right| left.id.cmp(&right.id));
        StatusViewInputs {
            desired_revision,
            lifecycle,
            history,
            pending_mask,
            failure_count: self.control.rebuild_fail_count(),
            active_generation: generation.generation_id(),
            active_revision: generation.applied_local_revision(),
            active_routes_count: generation.route_registry().route_count()
                + generation.dynamic_routes().len(),
            active_static_sites,
        }
        .into_status()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::BuildError;
    use galax_model::{RuntimeConfig, StaticSiteConfig, TimeoutConfig};
    use std::sync::Arc;

    #[test]
    fn build_error_extracts_static_site_entity_failures() {
        let config = RuntimeConfig {
            static_sites: vec![StaticSiteConfig {
                id: "web".to_string(),
                root: "./missing-galax-static-classify".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let batch = crate::static_site::compile_static_sites(&config)
            .err()
            .expect("缺失 root 应编译失败");
        let build_error = BuildError::from_static_sites(batch);
        let failure = build_error.to_config_failure(7);
        assert_eq!(
            failure.category,
            ConfigApplyFailureCategory::StaticSiteRootNotFound
        );
        assert_eq!(failure.attempted_revision, 7);
        assert_eq!(failure.entities.len(), 1);
        assert_eq!(
            failure.entities[0].entity_type,
            ConfigApplyEntityKind::StaticSite
        );
        assert_eq!(failure.entities[0].entity_id, "web");
        assert_eq!(
            failure.entities[0].detail.as_deref(),
            Some("./missing-galax-static-classify")
        );
        assert!(failure.message.contains("web"));
    }

    #[test]
    fn tracker_state_machine_covers_publish_and_discovery_phases() {
        let tracker = ApplyStatusTracker::default();
        let initial = tracker.snapshot();
        assert_eq!(initial.state, ConfigApplyState::Starting);
        assert!(initial.last_success_revision.is_none());
        assert!(initial.last_success_generation.is_none());

        tracker.begin_attempt(2);
        assert_eq!(tracker.snapshot().state, ConfigApplyState::Publishing);

        tracker.record_commit_success(2, 5);
        let committed = tracker.snapshot();
        assert_eq!(committed.state, ConfigApplyState::Publishing);
        assert_eq!(committed.last_success_revision, Some(2));
        assert_eq!(committed.last_success_generation, Some(5));

        tracker.finalize_attempt(Some(discovery_sync_failure(2)), false);
        let discovery_failed = tracker.snapshot();
        assert_eq!(discovery_failed.state, ConfigApplyState::Pending);
        assert_eq!(
            discovery_failed.pending_reason,
            Some(ConfigApplyPendingReason::DiscoverySyncFailed)
        );
        assert_eq!(
            discovery_failed
                .last_failure
                .as_ref()
                .map(|failure| failure.category),
            Some(ConfigApplyFailureCategory::DiscoverySync)
        );

        tracker.begin_attempt(3);
        tracker.finalize_attempt(None, false);
        let final_state = tracker.snapshot();
        assert_eq!(final_state.state, ConfigApplyState::Applied);
        assert!(final_state.pending_reason.is_none());
        assert!(final_state.last_failure.is_none());

        tracker.begin_attempt(4);
        tracker.abort_attempt();
        let aborted = tracker.snapshot();
        assert_eq!(aborted.state, ConfigApplyState::Applied);
        assert_eq!(aborted.last_attempt_revision, Some(4));
    }

    #[tokio::test]
    async fn gateway_status_reports_failure_without_fake_last_success() {
        let gateway = Gateway::new(RuntimeConfig::default(), TimeoutConfig::default(), None)
            .expect("构造网关");
        let initial = gateway.config_apply_status(None);
        assert_eq!(initial.state, ConfigApplyState::Starting);
        assert_eq!(initial.active_generation, 1);
        assert!(initial.last_success_revision.is_none());
        assert!(initial.last_success_generation.is_none());

        let mut config = RuntimeConfig::default();
        config.static_sites.push(StaticSiteConfig {
            id: "web".to_string(),
            root: "./missing-galax-static-status".to_string(),
            ..Default::default()
        });
        assert!(gateway.apply_dynamic(Arc::new(config), 3).await.is_err());

        let failed = gateway.config_apply_status(Some(3));
        assert_eq!(failed.state, ConfigApplyState::Failed);
        assert_eq!(
            failed.last_failure.as_ref().map(|failure| failure.category),
            Some(ConfigApplyFailureCategory::StaticSiteRootNotFound)
        );
        assert_eq!(failed.last_attempt_revision, Some(3));
        assert_eq!(failed.active_generation, 1);
        assert_eq!(failed.active_revision, 0);
        assert_eq!(failed.failure_count, 1);
        assert!(failed.last_success_revision.is_none());
        assert_eq!(failed.pending_dimensions, vec!["FullReload".to_string()]);
    }

    #[tokio::test]
    async fn gateway_status_reports_applied_and_detects_desired_revision_lag() {
        let gateway = Gateway::new(RuntimeConfig::default(), TimeoutConfig::default(), None)
            .expect("构造网关");
        gateway
            .apply_dynamic(Arc::new(RuntimeConfig::default()), 5)
            .await
            .expect("合法默认配置应发布成功");
        let status = gateway.config_apply_status(Some(5));
        assert_eq!(status.state, ConfigApplyState::Applied);
        assert_eq!(status.lifecycle, "ready");
        assert_eq!(status.active_revision, 5);
        assert_eq!(status.last_success_revision, Some(5));
        assert_eq!(
            status.last_success_generation,
            Some(status.active_generation)
        );
        assert!(status.last_success_at_ms.is_some_and(|ms| ms > 0));
        assert!(status.last_failure.is_none());
        assert!(status.pending_dimensions.is_empty());

        let lagging = gateway.config_apply_status(Some(7));
        assert_eq!(lagging.state, ConfigApplyState::Pending);
        assert_eq!(
            lagging.pending_reason,
            Some(ConfigApplyPendingReason::RevisionPending)
        );
    }

    #[tokio::test]
    async fn gateway_status_tracks_lifecycle_draining_and_failure() {
        let gateway = Gateway::new(RuntimeConfig::default(), TimeoutConfig::default(), None)
            .expect("构造网关");
        gateway
            .apply_dynamic(Arc::new(RuntimeConfig::default()), 1)
            .await
            .expect("合法默认配置应发布成功");
        gateway.engine.lifecycle.begin_drain();
        let draining = gateway.config_apply_status(None);
        assert_eq!(draining.state, ConfigApplyState::Draining);
        assert_eq!(draining.lifecycle, "draining");
    }
}
