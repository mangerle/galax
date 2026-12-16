//! 配置仓库 Prometheus 指标集合。

use std::time::{SystemTime, UNIX_EPOCH};

use prometheus::{
    IntCounter, IntGauge, Registry, proto::MetricFamily, register_int_counter_with_registry,
    register_int_gauge_with_registry,
};

use super::contracts::{ConfigStoreResult, StoreError};

/// 单个配置仓库装饰器的指标集合。
pub(super) struct ConfigStoreMetrics {
    registry: Registry,
    reload_failures: IntCounter,
    pub(super) reload_retries: IntCounter,
    pub(super) stale_snapshots: IntCounter,
    consecutive_failures: IntGauge,
    pub(super) last_success_timestamp: IntGauge,
}

impl ConfigStoreMetrics {
    pub(super) fn new() -> ConfigStoreResult<Self> {
        let registry = Registry::new();
        let reload_failures = register_int_counter_with_registry!(
            "galax_config_store_reload_failures_total",
            "配置仓库外部变更重载失败累计次数",
            &registry
        )
        .map_err(|error| StoreError::Backend(format!("注册配置仓库指标失败: {error}")))?;
        let reload_retries = register_int_counter_with_registry!(
            "galax_config_store_reload_retries_total",
            "配置仓库外部变更重载重试累计次数",
            &registry
        )
        .map_err(|error| StoreError::Backend(format!("注册配置仓库指标失败: {error}")))?;
        let stale_snapshots = register_int_counter_with_registry!(
            "galax_config_store_stale_snapshots_total",
            "配置仓库丢弃的重复或晚到旧快照累计次数",
            &registry
        )
        .map_err(|error| StoreError::Backend(format!("注册配置仓库指标失败: {error}")))?;
        let consecutive_failures = register_int_gauge_with_registry!(
            "galax_config_store_consecutive_failures",
            "配置仓库当前连续重载失败次数",
            &registry
        )
        .map_err(|error| StoreError::Backend(format!("注册配置仓库指标失败: {error}")))?;
        let last_success_timestamp = register_int_gauge_with_registry!(
            "galax_config_store_last_success_timestamp_seconds",
            "配置仓库最近一次成功提交的 Unix 秒时间戳",
            &registry
        )
        .map_err(|error| StoreError::Backend(format!("注册配置仓库指标失败: {error}")))?;
        Ok(Self {
            registry,
            reload_failures,
            reload_retries,
            stale_snapshots,
            consecutive_failures,
            last_success_timestamp,
        })
    }

    pub(super) fn record_failure(&self) {
        self.reload_failures.inc();
        self.consecutive_failures.inc();
    }

    pub(super) fn record_success(&self) {
        self.consecutive_failures.set(0);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or_default();
        self.last_success_timestamp.set(now);
    }

    pub(super) fn record_stale(&self) {
        self.stale_snapshots.inc();
    }

    pub(super) fn gather(&self) -> Vec<MetricFamily> {
        self.registry.gather()
    }
}
