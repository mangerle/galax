use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use bytes::Bytes;
use http::HeaderValue;
use http::header::{AUTHORIZATION, COOKIE, HeaderName};
use pingora::http::ResponseHeader;
use pingora::proxy::Session;

pub use galax_plugin_schema::header::*;

#[derive(Debug, Clone)]
pub struct CompiledRule {
    pub action: HeaderAction,
    pub name: HeaderName,
    /// 预编码为共享 `Bytes` 的大小写头名，克隆时仅递增引用计数。
    pub(super) case_name: Bytes,
    pub value: Option<HeaderValue>,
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
            let (name, value) = parse_rule_fields(rule)?;
            let case_name = super::shared_header_name_bytes(&name);

            let compiled = CompiledRule {
                action: rule.action,
                name,
                case_name,
                value,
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
        META.name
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

    fn supports_local_response_filter(&self) -> bool {
        !self.response_rules.is_empty()
            && !self.response_rules.iter().any(|rule| {
                matches!(
                    rule.name.as_str(),
                    "content-length"
                        | "transfer-encoding"
                        | "content-encoding"
                        | "content-range"
                        | "content-type"
                        | "etag"
                        | "last-modified"
                        | "vary"
                )
            })
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            let req_header = session.req_header_mut();
            for rule in &self.request_rules {
                match rule.action {
                    HeaderAction::Add => {
                        if let Some(ref val) = rule.value {
                            // 必须使用 append_header 同步更新 HeaderMap 与 CaseMap，防止序列化 panic
                            req_header
                                .append_header(rule.case_name.clone(), val.clone())
                                .map_err(|e| {
                                    crate::PluginError::execution(
                                        self.name(),
                                        "request_filter",
                                        format!("追加请求头 [{}] 失败: {e:?}", rule.name),
                                    )
                                })?;
                        }
                    }
                    HeaderAction::Set => {
                        if let Some(ref val) = rule.value {
                            // insert_header 逻辑内部会自动覆盖同名 Header 键
                            req_header
                                .insert_header(rule.case_name.clone(), val.clone())
                                .map_err(|e| {
                                    crate::PluginError::execution(
                                        self.name(),
                                        "request_filter",
                                        format!("设置请求头 [{}] 失败: {e:?}", rule.name),
                                    )
                                })?;
                        }
                    }
                    HeaderAction::Remove => {
                        // 若请求原本携带标准认证头且被本插件剥离，必须补标认证凭据标志，
                        // 确保后续 ResponseCache 仍按 Fail-Closed 策略禁止写入共享缓存。
                        if (rule.name == AUTHORIZATION || rule.name == COOKIE)
                            && req_header.headers.contains_key(&rule.name)
                        {
                            ctx.set_has_auth_credentials(true);
                        }
                        super::remove_all_req_headers(req_header, &rule.name);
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
                            .append_header(rule.case_name.clone(), val.clone())
                            .map_err(|e| {
                                crate::PluginError::execution(
                                    self.name(),
                                    "response_filter",
                                    format!("追加响应头 [{}] 失败: {e:?}", rule.name),
                                )
                            })?;
                    }
                }
                HeaderAction::Set => {
                    if let Some(ref val) = rule.value {
                        upstream_response
                            .insert_header(rule.case_name.clone(), val.clone())
                            .map_err(|e| {
                                crate::PluginError::execution(
                                    self.name(),
                                    "response_filter",
                                    format!("设置响应头 [{}] 失败: {e:?}", rule.name),
                                )
                            })?;
                    }
                }
                HeaderAction::Remove => {
                    super::remove_all_resp_headers(upstream_response, &rule.name);
                }
            }
        }
        Ok(())
    }
}

impl GatewayPluginWithConfig for HeaderPlugin {
    type Config = HeaderConfig;

    fn create_with_config(
        config: Self::Config,
    ) -> crate::PluginResult<std::sync::Arc<dyn GatewayPlugin>> {
        let plugin = HeaderPlugin::new(config.rules)
            .map_err(|error| crate::PluginError::construction(META.name, error))?;
        Ok(std::sync::Arc::new(plugin))
    }
}

crate::register_plugin!(HeaderPlugin, galax_plugin_schema::header::META);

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

    #[tokio::test]
    async fn removing_auth_headers_marks_auth_credentials_for_cache_isolation() {
        use crate::context::{PluginState, RequestCoreView, RequestInfo};

        let plugin = HeaderPlugin::new(vec![
            HeaderRule {
                action: HeaderAction::Remove,
                target: HeaderTarget::Request,
                name: "Authorization".to_string(),
                value: None,
            },
            HeaderRule {
                action: HeaderAction::Remove,
                target: HeaderTarget::Request,
                name: "Cookie".to_string(),
                value: None,
            },
        ])
        .unwrap();

        let mut authed = crate::impls::test_support::mock_session(
            b"GET /items HTTP/1.1\r\nHost: example.com\r\nAuthorization: Bearer secret\r\n\r\n",
        )
        .await;
        let mut state = PluginState::with_active_slot(0);
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut state);
        plugin
            .request_filter(&mut authed, &mut ctx)
            .resolve()
            .await
            .unwrap();
        assert!(
            authed.req_header().headers.get(AUTHORIZATION).is_none(),
            "Authorization 请求头应被剥离"
        );
        assert!(
            ctx.has_auth_credentials(),
            "剥离实际存在的 Authorization 后必须标记认证凭据以保障缓存 Fail-Closed"
        );

        let mut anon = crate::impls::test_support::mock_session(
            b"GET /items HTTP/1.1\r\nHost: example.com\r\n\r\n",
        )
        .await;
        let mut anon_state = PluginState::with_active_slot(0);
        let mut anon_ctx = PluginCtx::new(RequestCoreView::default(), &mut anon_state);
        plugin
            .request_filter(&mut anon, &mut anon_ctx)
            .resolve()
            .await
            .unwrap();
        assert!(
            !anon_ctx.has_auth_credentials(),
            "原本未携带认证头的请求不得被误标为带认证凭据"
        );
    }
}
