use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
    ShortCircuitHeader,
};
use http::HeaderValue;
use http::header::HeaderName;
use pingora::proxy::Session;
use rand::random_range;
use serde::Deserialize;
use std::borrow::Cow;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

/// 故障注入插件配置。
#[derive(Debug, Clone, Deserialize)]
pub struct FaultInjectionConfig {
    /// 延迟注入配置 (可选)
    pub delay: Option<DelayFaultConfig>,

    /// 错误中断配置 (可选)
    pub abort: Option<AbortFaultConfig>,

    /// 测试 Header 条件匹配规则 (可选)。
    /// 若配置，则仅在请求头满足该规则时才触发故障抽样；未配置时对所有请求生效。
    pub match_header: Option<HeaderMatchRule>,
}

/// 延迟注入配置细节
#[derive(Debug, Clone, Deserialize)]
pub struct DelayFaultConfig {
    /// 触发概率 (0.0 ~ 100.0)，例如 10.0 表示 10% 的请求注入延迟
    pub percentage: f64,

    /// 延迟规格 (固定 ms 或 随机区间)
    #[serde(flatten)]
    pub spec: FaultDelaySpec,
}

/// 延迟规格（复用公共 `DelaySpec`）。
pub type FaultDelaySpec = crate::impls::DelaySpec;

/// 错误中断配置细节
#[derive(Debug, Clone, Deserialize)]
pub struct AbortFaultConfig {
    /// 触发概率 (0.0 ~ 100.0)
    pub percentage: f64,

    /// 注入的 HTTP 状态码 (200 ~ 599)，例如 500 / 503
    pub status: u16,

    /// 自定义响应体 (可选)
    pub body: Option<String>,
}

/// Header 条件匹配规则
#[derive(Debug, Clone, Deserialize)]
pub struct HeaderMatchRule {
    /// 请求头 Key (不区分大小写，如 "X-Chaos-Test")
    pub name: String,

    /// 期待匹配的 Value (可选；若省略，只要包含该请求头即视为匹配)
    pub value: Option<String>,
}

struct CompiledHeaderMatchRule {
    name: HeaderName,
    value: Option<String>,
}

pub struct FaultInjectionPlugin {
    delay: Option<DelayFaultConfig>,
    abort: Option<AbortFaultConfig>,
    match_header: Option<CompiledHeaderMatchRule>,
}

impl FaultInjectionPlugin {
    /// 校验 FaultInjection 配置字段合法性并预编译匹配头名。
    fn compile_validated(
        config: &FaultInjectionConfig,
    ) -> anyhow::Result<Option<CompiledHeaderMatchRule>> {
        if config.delay.is_none() && config.abort.is_none() {
            anyhow::bail!("FaultInjection 插件必须配置 delay 或 abort 至少一项");
        }

        if let Some(delay) = &config.delay {
            if !(0.0..=100.0).contains(&delay.percentage) {
                anyhow::bail!(
                    "delay.percentage 必须落在 [0.0, 100.0] 区间内, 当前: {}",
                    delay.percentage
                );
            }
            const MAX_DELAY_MS: u64 = 60_000;
            delay.spec.validate(MAX_DELAY_MS, "FaultInjection")?;
        }

        if let Some(abort) = &config.abort {
            if !(0.0..=100.0).contains(&abort.percentage) {
                anyhow::bail!(
                    "abort.percentage 必须落在 [0.0, 100.0] 区间内, 当前: {}",
                    abort.percentage
                );
            }
            if !(200..=599).contains(&abort.status) {
                anyhow::bail!("无效的 HTTP 状态码: {}, 必须落在 200..=599", abort.status);
            }
        }

        if let Some(rule) = &config.match_header {
            let name = HeaderName::from_str(&rule.name).map_err(|e| {
                anyhow::anyhow!(
                    "match_header.name [{}] 不是合法的 HTTP 头名: {}",
                    rule.name,
                    e
                )
            })?;
            return Ok(Some(CompiledHeaderMatchRule {
                name,
                value: rule.value.clone(),
            }));
        }

        Ok(None)
    }

    pub fn new(config: FaultInjectionConfig) -> anyhow::Result<Self> {
        let match_header = Self::compile_validated(&config)?;

        Ok(Self {
            delay: config.delay,
            abort: config.abort,
            match_header,
        })
    }

    /// 检查请求是否满足 Header 匹配条件（使用构造期预编译的 `HeaderName` 直接查表）。
    fn matches_header(&self, session: &Session) -> bool {
        let Some(rule) = &self.match_header else {
            return true; // 未设置匹配条件，对所有请求生效
        };

        let req_headers = &session.req_header().headers;
        if let Some(val) = req_headers.get(&rule.name)
            && let Ok(val_str) = val.to_str()
        {
            if let Some(expected_val) = &rule.value {
                return val_str == expected_val;
            }
            return true; // 仅检查 Key 存在
        }
        false
    }
}

impl GatewayPlugin for FaultInjectionPlugin {
    fn name(&self) -> &'static str {
        "FaultInjection"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        _ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        if !self.matches_header(session) {
            return HookOutput::Ready(Ok(PluginAction::Continue));
        }

        let delay_ms = self
            .delay
            .as_ref()
            .filter(|d| {
                d.percentage >= 100.0
                    || (d.percentage > 0.0 && random_range(0.0..100.0) < d.percentage)
            })
            .map(|d| d.spec.sample_ms())
            .unwrap_or(0);

        let abort_hit = self.abort.as_ref().filter(|a| {
            a.percentage >= 100.0 || (a.percentage > 0.0 && random_range(0.0..100.0) < a.percentage)
        });

        let build_abort = |abort: &AbortFaultConfig| -> crate::PluginResult<PluginAction> {
            let message = abort.body.as_deref().unwrap_or("Fault Injected by Gateway");
            let headers: Vec<ShortCircuitHeader> = vec![(
                HeaderName::from_static("x-fault-injected"),
                HeaderValue::from_static("abort"),
            )];

            #[derive(serde::Serialize)]
            struct FaultBody<'a> {
                error: &'a str,
                message: &'a str,
            }
            let body = serde_json::to_string(&FaultBody {
                error: "FAULT_INJECTED",
                message,
            })
            .unwrap_or_else(|_| r#"{"error":"FAULT_INJECTED","message":""}"#.to_string());

            Ok(PluginAction::ShortCircuit {
                status: abort.status,
                body: bytes::Bytes::from(body),
                headers: Some(headers.into()),
                reason: Some(Cow::Owned(format!(
                    "故障注入模拟中断 (状态码: {})",
                    abort.status
                ))),
            })
        };

        if delay_ms > 0 {
            let path = session.req_header().uri.path().to_string();
            let abort_cloned = abort_hit.cloned();
            return HookOutput::pending(async move {
                log::info!(
                    "FaultInjection: 命中延迟注入, 注入休眠 {} ms, path={}",
                    delay_ms,
                    path
                );
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                if let Some(abort) = abort_cloned {
                    log::warn!(
                        "FaultInjection: 命中错误中断短路, 状态码={}, path={}",
                        abort.status,
                        path
                    );
                    return build_abort(&abort);
                }
                Ok(PluginAction::Continue)
            });
        }

        if let Some(abort) = abort_hit {
            log::warn!(
                "FaultInjection: 命中错误中断短路, 状态码={}, path={}",
                abort.status,
                session.req_header().uri.path()
            );
            return HookOutput::Ready(build_abort(abort));
        }

        HookOutput::Ready(Ok(PluginAction::Continue))
    }
}

impl GatewayPluginWithConfig for FaultInjectionPlugin {
    type Config = FaultInjectionConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        let _ = Self::compile_validated(&config)?;
        Ok(())
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(
    FaultInjectionPlugin,
    "FaultInjection",
    "故障注入 (FaultInjection)",
    "为微服务容错性测试与混沌工程提供按概率注入响应延迟 (Delay) 与 HTTP 错误码短路 (Abort) 的能力。",
    "traffic"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_validation_empty() {
        let json = serde_json::json!({});
        let cfg: Result<FaultInjectionConfig, _> = serde_json::from_value(json);
        assert!(cfg.is_ok());
        let err = FaultInjectionPlugin::new(cfg.unwrap());
        assert!(err.is_err());
    }

    #[test]
    fn test_config_validation_invalid_percentage() {
        let json = serde_json::json!({
            "delay": {
                "percentage": 105.0,
                "mode": "fixed",
                "ms": 100
            }
        });
        let cfg: FaultInjectionConfig = serde_json::from_value(json).unwrap();
        assert!(FaultInjectionPlugin::new(cfg).is_err());
    }

    #[test]
    fn test_config_validation_invalid_status() {
        // 99 越界与 100(1xx 无 body 语义)均应被拒绝
        for status in [99u16, 100] {
            let json = serde_json::json!({
                "abort": {
                    "percentage": 50.0,
                    "status": status
                }
            });
            let cfg: FaultInjectionConfig = serde_json::from_value(json).unwrap();
            assert!(FaultInjectionPlugin::new(cfg).is_err());
        }
    }

    #[test]
    fn test_config_validation_invalid_random_range() {
        let json = serde_json::json!({
            "delay": {
                "percentage": 50.0,
                "mode": "random",
                "min_ms": 1000,
                "max_ms": 500
            }
        });
        let cfg: FaultInjectionConfig = serde_json::from_value(json).unwrap();
        assert!(FaultInjectionPlugin::new(cfg).is_err());
    }

    /// 回归:非法 match_header.name(含空格/非 ASCII)必须构建期拒绝,
    /// 否则运行期恒不匹配、故障注入静默失效(fail-open)。
    #[test]
    fn test_config_validation_invalid_header_name() {
        for bad_name in ["X Chaos Test", "非法头名"] {
            let json = serde_json::json!({
                "abort": { "percentage": 50.0, "status": 503 },
                "match_header": { "name": bad_name }
            });
            let cfg: FaultInjectionConfig = serde_json::from_value(json).unwrap();
            let err = FaultInjectionPlugin::new(cfg)
                .err()
                .expect("非法头名应在构建期拒绝");
            assert!(
                format!("{err}").contains("match_header.name"),
                "错误应指明 match_header.name,实际: {err}"
            );
        }
    }

    #[test]
    fn test_valid_config_parse() {
        let json = serde_json::json!({
            "delay": {
                "percentage": 10.0,
                "mode": "fixed",
                "ms": 200
            },
            "abort": {
                "percentage": 5.0,
                "status": 503,
                "body": "Service Unavailable"
            },
            "match_header": {
                "name": "X-Chaos-Test",
                "value": "true"
            }
        });
        let cfg: FaultInjectionConfig = serde_json::from_value(json).unwrap();
        let plugin = FaultInjectionPlugin::new(cfg);
        assert!(plugin.is_ok());
        assert_eq!(plugin.unwrap().name(), "FaultInjection");
    }
}
