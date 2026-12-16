use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};
use pingora::proxy::Session;
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub use galax_plugin_schema::time_based_access::*;

/// 时段访问控制插件：支持允许/拒绝策略，以及在特定时间之前、之后、绝对时间段、周期性星期/时段、特定日期等多维规则匹配。
pub struct TimeBasedAccessPlugin {
    policy: AccessPolicy,
    rules: Vec<ParsedRule>,
    tz: TimeZone,
    reject_status: u16,
    reject_body: bytes::Bytes,
    /// 秒级决策原子缓存：编码为 `(unix_secs << 1) | (allowed as u64)`，0 表示未初始化。
    /// 所有时间规则精度均为秒级，200k QPS 下将 `jiff` 时区查表与规则遍历降频为 1 次/秒。
    cached_decision: AtomicU64,
}

impl TimeBasedAccessPlugin {
    pub fn new(config: TimeBasedAccessConfig) -> anyhow::Result<Self> {
        let (tz, parsed_rules) =
            galax_plugin_schema::time_based_access::validate_and_parse(&config)?;

        let reject_body = PluginAction::reject_json_bytes("Forbidden", &config.reject_message);

        Ok(Self {
            policy: config.policy,
            rules: parsed_rules,
            tz,
            reject_status: config.reject_status,
            reject_body,
            cached_decision: AtomicU64::new(0),
        })
    }

    /// 判定当前时间是否命中任一配置的时间规则
    pub fn matches_any_rule(&self, now: &ZonedDateTime) -> bool {
        self.rules.iter().any(|r| r.matches(now))
    }

    /// 结合策略模式评估是否允许放行（Fail-Closed 原则）
    pub fn is_allowed(&self, now: &ZonedDateTime) -> bool {
        if self.rules.is_empty() {
            return match self.policy {
                AccessPolicy::Allow => false, // 白名单为空时拒绝所有（Fail-Closed）
                AccessPolicy::Deny => true,   // 黑名单为空时允许所有
            };
        }
        let matched = self.matches_any_rule(now);
        match self.policy {
            AccessPolicy::Allow => matched,
            AccessPolicy::Deny => !matched,
        }
    }
}
impl GatewayPlugin for TimeBasedAccessPlugin {
    fn name(&self) -> &'static str {
        META.name
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        _session: &'a mut Session,
        _ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready({
            let now_ts = Timestamp::now();
            let unix_secs = now_ts.as_second();
            let allowed = if unix_secs > 0 {
                let sec_u64 = unix_secs as u64;
                let cached = self.cached_decision.load(Ordering::Relaxed);
                if cached != 0 && (cached >> 1) == sec_u64 {
                    (cached & 1) == 1
                } else {
                    let now_in_tz = now_ts.to_zoned_datetime(self.tz.clone());
                    let allowed = self.is_allowed(&now_in_tz);
                    self.cached_decision
                        .store((sec_u64 << 1) | u64::from(allowed), Ordering::Relaxed);
                    allowed
                }
            } else {
                let now_in_tz = now_ts.to_zoned_datetime(self.tz.clone());
                self.is_allowed(&now_in_tz)
            };

            if allowed {
                Ok(PluginAction::Continue)
            } else {
                let now_in_tz = now_ts.to_zoned_datetime(self.tz.clone());
                let now_rfc3339 = now_in_tz
                    .timestamp()
                    .display_with_offset(now_in_tz.offset());
                log::debug!(
                    "TimeBasedAccess: 当前时间 [{}] 不满足访问策略 ({:?})，拦截请求",
                    now_rfc3339,
                    self.policy
                );
                let reason = format!(
                    "当前时间 [{}] 不满足时间访问控制策略 ({:?})",
                    now_rfc3339, self.policy
                );
                Ok(PluginAction::ShortCircuit {
                    status: self.reject_status,
                    body: self.reject_body.clone(),
                    headers: None,
                    reason: Some(Cow::Owned(reason)),
                })
            }
        })
    }
}

impl GatewayPluginWithConfig for TimeBasedAccessPlugin {
    type Config = TimeBasedAccessConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config).map_err(|error| {
            crate::PluginError::construction(META.name, error)
        })?))
    }
}

crate::register_plugin!(
    TimeBasedAccessPlugin,
    galax_plugin_schema::time_based_access::META
);

#[cfg(test)]
mod tests;
