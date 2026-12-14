use prometheus::{IntCounter, Registry, register_int_counter_with_registry};

/// 控制台实例级 Prometheus 指标。
pub(crate) struct ConsoleMetrics {
    registry: Registry,
    auth_fail_closed_total: IntCounter,
}

impl ConsoleMetrics {
    /// 创建控制台独立指标 Registry。
    ///
    /// # Errors
    /// 指标名称、帮助文本或重复注册非法时返回错误。
    pub(crate) fn try_new() -> Result<Self, prometheus::Error> {
        let registry = Registry::new();
        let auth_fail_closed_total = register_int_counter_with_registry!(
            "galax_console_auth_fail_closed_total",
            "鉴权回查因存储故障且无历史快照而拒绝放行的次数",
            &registry
        )?;
        Ok(Self {
            registry,
            auth_fail_closed_total,
        })
    }

    /// 记录一次撤销检查 fail-closed 拒绝。
    pub(crate) fn record_auth_fail_closed(&self) {
        self.auth_fail_closed_total.inc();
    }

    /// 收集当前控制台实例指标。
    pub(crate) fn gather(&self) -> Vec<prometheus::proto::MetricFamily> {
        self.registry.gather()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_metrics_are_instance_scoped() {
        let first = ConsoleMetrics::try_new().expect("首个控制台指标应创建成功");
        let second = ConsoleMetrics::try_new().expect("第二个控制台指标应创建成功");
        first.record_auth_fail_closed();
        assert_eq!(first.auth_fail_closed_total.get(), 1);
        assert_eq!(second.auth_fail_closed_total.get(), 0);
    }
}
