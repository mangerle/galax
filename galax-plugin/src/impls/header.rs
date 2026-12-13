use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Deserialize;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HeaderAction {
    Add,
    Set,
    Remove,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HeaderTarget {
    Request,
    Response,
}

#[derive(Debug, Clone)]
pub struct CompiledRule {
    pub action: HeaderAction,
    pub name: http::header::HeaderName,
    pub value: Option<http::header::HeaderValue>,
}

/// 请求头/响应头修饰插件（构建期按阶段拆桶为 `request_rules` 与 `response_rules`，热路径零 `target` 分支过滤）。
#[derive(Debug)]
pub struct HeaderPlugin {
    pub request_rules: Vec<CompiledRule>,
    pub response_rules: Vec<CompiledRule>,
}

impl HeaderPlugin {
    /// 解析、校验并按阶段拆分规则列表。
    fn compile_rules(
        config_rules: &[HeaderRule],
    ) -> anyhow::Result<(Vec<CompiledRule>, Vec<CompiledRule>)> {
        let mut request_rules = Vec::new();
        let mut response_rules = Vec::new();
        for rule in config_rules {
            let header_name = http::header::HeaderName::from_str(&rule.name)
                .map_err(|e| anyhow::anyhow!("无效的 Header 键 [{}]: {}", rule.name, e))?;

            let header_value = if let Some(ref val_str) = rule.value {
                let val = http::header::HeaderValue::from_str(val_str)
                    .map_err(|e| anyhow::anyhow!("无效的 Header 值 [{}]: {}", val_str, e))?;
                Some(val)
            } else {
                if rule.action != HeaderAction::Remove {
                    anyhow::bail!("当操作类型为 Add 或 Set 时，Header 值不能为空");
                }
                None
            };

            let compiled = CompiledRule {
                action: rule.action,
                name: header_name,
                value: header_value,
            };
            match rule.target {
                HeaderTarget::Request => request_rules.push(compiled),
                HeaderTarget::Response => response_rules.push(compiled),
            }
        }
        Ok((request_rules, response_rules))
    }

    pub fn new(config_rules: Vec<HeaderRule>) -> anyhow::Result<Self> {
        let (request_rules, response_rules) = Self::compile_rules(&config_rules)?;
        Ok(Self {
            request_rules,
            response_rules,
        })
    }
}
impl GatewayPlugin for HeaderPlugin {
    fn name(&self) -> &'static str {
        "Header"
    }

    fn phases(&self) -> PluginPhases {
        let mut phases = PluginPhases::EMPTY;
        if !self.request_rules.is_empty() {
            phases = phases | PluginPhases::REQUEST_FILTER;
        }
        if !self.response_rules.is_empty() {
            phases = phases | PluginPhases::RESPONSE_FILTER;
        }
        phases
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        _ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            let req_header = session.req_header_mut();
            for rule in &self.request_rules {
                match rule.action {
                    HeaderAction::Add => {
                        if let Some(ref val) = rule.value {
                            // 必须使用 append_header 同步更新 HeaderMap 与 CaseMap，防止序列化 panic
                            req_header
                                .append_header(rule.name.clone(), val.clone())
                                .map_err(|e| {
                                    anyhow::anyhow!("追加请求头 [{}] 失败: {:?}", rule.name, e)
                                })?;
                        }
                    }
                    HeaderAction::Set => {
                        if let Some(ref val) = rule.value {
                            // insert_header 逻辑内部会自动覆盖同名 Header 键
                            req_header.insert_header(rule.name.clone(), val.clone())?;
                        }
                    }
                    HeaderAction::Remove => {
                        req_header.remove_header(&rule.name);
                    }
                }
            }
            Ok(PluginAction::Continue)
        })())
    }

    fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        _ctx: &mut PluginCtx,
    ) -> crate::PluginResult<()> {
        let _ = session;
        for rule in &self.response_rules {
            match rule.action {
                HeaderAction::Add => {
                    if let Some(ref val) = rule.value {
                        upstream_response
                            .append_header(rule.name.clone(), val.clone())
                            .map_err(|e| {
                                anyhow::anyhow!("追加响应头 [{}] 失败: {:?}", rule.name, e)
                            })?;
                    }
                }
                HeaderAction::Set => {
                    if let Some(ref val) = rule.value {
                        upstream_response.insert_header(rule.name.clone(), val.clone())?;
                    }
                }
                HeaderAction::Remove => {
                    upstream_response.remove_header(&rule.name);
                }
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
pub struct HeaderRule {
    pub action: HeaderAction,
    pub target: HeaderTarget,
    pub name: String,
    pub value: Option<String>,
}

#[derive(Deserialize)]
pub struct HeaderConfig {
    pub rules: Vec<HeaderRule>,
}

impl GatewayPluginWithConfig for HeaderPlugin {
    type Config = HeaderConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        let _ = HeaderPlugin::compile_rules(&config.rules)?;
        Ok(())
    }

    fn create_with_config(
        config: Self::Config,
    ) -> crate::PluginResult<std::sync::Arc<dyn GatewayPlugin>> {
        let plugin = HeaderPlugin::new(config.rules)?;
        Ok(std::sync::Arc::new(plugin))
    }
}

crate::register_plugin!(
    HeaderPlugin,
    "Header",
    "Header 头修饰 (Header)",
    "在请求或响应的不同阶段，进行追加、设置、覆盖或删除 HTTP 头操作。",
    "traffic"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_header_config_deserialization() {
        let args = serde_json::json!({
            "rules": [
                {
                    "action": "add",
                    "target": "request",
                    "name": "X-Request-Add",
                    "value": "add-val"
                },
                {
                    "action": "set",
                    "target": "response",
                    "name": "X-Response-Set",
                    "value": "set-val"
                },
                {
                    "action": "remove",
                    "target": "request",
                    "name": "X-Request-Remove"
                }
            ]
        });

        let config: HeaderConfig = serde_json::from_value(args).unwrap();
        assert_eq!(config.rules.len(), 3);
        assert_eq!(config.rules[0].action, HeaderAction::Add);
        assert_eq!(config.rules[0].target, HeaderTarget::Request);
        assert_eq!(config.rules[0].name, "X-Request-Add");
        assert_eq!(config.rules[0].value.as_deref(), Some("add-val"));

        assert_eq!(config.rules[2].action, HeaderAction::Remove);
        assert_eq!(config.rules[2].target, HeaderTarget::Request);
        assert_eq!(config.rules[2].name, "X-Request-Remove");
        assert!(config.rules[2].value.is_none());

        let plugin = HeaderPlugin::new(config.rules).unwrap();
        assert_eq!(plugin.request_rules.len(), 2);
        assert_eq!(plugin.response_rules.len(), 1);
        assert_eq!(plugin.request_rules[0].action, HeaderAction::Add);
        assert_eq!(plugin.request_rules[0].name.as_str(), "x-request-add"); // http HeaderName will be lowercase
        assert_eq!(
            plugin.request_rules[0]
                .value
                .as_ref()
                .unwrap()
                .to_str()
                .unwrap(),
            "add-val"
        );
        assert_eq!(plugin.response_rules[0].action, HeaderAction::Set);
        assert_eq!(plugin.response_rules[0].name.as_str(), "x-response-set");
    }

    #[test]
    fn test_header_config_invalid_action_missing_value() {
        let rules = vec![HeaderRule {
            action: HeaderAction::Add,
            target: HeaderTarget::Request,
            name: "X-Request-Add".to_string(),
            value: None,
        }];
        let err = HeaderPlugin::new(rules).unwrap_err();
        assert!(
            err.to_string()
                .contains("当操作类型为 Add 或 Set 时，Header 值不能为空")
        );
    }
}
