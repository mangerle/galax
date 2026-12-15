use super::mock::sample_delay_ms;
use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
    ShortCircuitHeader,
};
use http::HeaderValue;
use http::header::HeaderName;
use pingora::proxy::Session;
use rand::random_range;
use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

pub use galax_plugin_schema::fault_injection::*;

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
        validate_config_fields(config)?;
        let Some(rule) = &config.match_header else {
            return Ok(None);
        };
        let name = parse_match_header_name(&rule.name)?;
        Ok(Some(CompiledHeaderMatchRule {
            name,
            value: rule.value.clone(),
        }))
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
            .map(|d| sample_delay_ms(&d.spec))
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
        validate_config_fields(&config).map_err(crate::PluginError::from)
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(
    FaultInjectionPlugin,
    galax_plugin_schema::fault_injection::META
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
