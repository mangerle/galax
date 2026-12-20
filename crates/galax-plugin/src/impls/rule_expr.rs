//! RuleExpr 规则表达式插件数据面实现（支持请求阶段拦截/改写 + 响应头阶段改写）。
//!
//! 在配置加载期完成全部表达式 AST 与 HTTP 头名/头值预编译，请求与响应热路径执行微秒级求值。

use std::borrow::Cow;
use std::sync::Arc;

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use pingora::http::ResponseHeader;
use pingora::proxy::Session;

use crate::context::{PluginCtx, RequestInfo};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};

pub use galax_plugin_schema::rule_expr::*;

/// 基于 Pingora `Session`、可选 `ResponseHeader` 与 `PluginCtx` 的零拷贝 [`ExprContext`] 视图，
/// 供 `RuleExprPlugin` 与 `RateLimitPlugin` 共享复用。
pub(crate) struct SessionExprCtx<'a> {
    session: &'a Session,
    ctx: &'a PluginCtx<'a>,
    response: Option<&'a ResponseHeader>,
}

impl<'a> SessionExprCtx<'a> {
    pub(crate) fn for_request(session: &'a Session, ctx: &'a PluginCtx<'a>) -> Self {
        Self {
            session,
            ctx,
            response: None,
        }
    }

    pub(crate) fn for_response(
        session: &'a Session,
        ctx: &'a PluginCtx<'a>,
        response: &'a ResponseHeader,
    ) -> Self {
        Self {
            session,
            ctx,
            response: Some(response),
        }
    }
}

impl ExprContext for SessionExprCtx<'_> {
    fn method(&self) -> &str {
        self.session.req_header().method.as_str()
    }

    fn path(&self) -> &str {
        self.session.req_header().uri.path()
    }

    fn host(&self) -> Cow<'_, str> {
        self.session
            .req_header()
            .headers
            .get(http::header::HOST)
            .and_then(|v| v.to_str().ok())
            .map(Cow::Borrowed)
            .unwrap_or(Cow::Borrowed(""))
    }

    fn client_ip(&self) -> Cow<'_, str> {
        self.ctx.client_ip_str()
    }

    fn header(&self, lower_name: &str) -> Cow<'_, str> {
        self.session
            .req_header()
            .headers
            .get(lower_name)
            .and_then(|v| v.to_str().ok())
            .map(Cow::Borrowed)
            .unwrap_or(Cow::Borrowed(""))
    }

    fn query(&self, name: &str) -> Cow<'_, str> {
        if let Some(query) = self.session.req_header().uri.query() {
            for pair in query.split('&') {
                if let Some((k, v)) = pair.split_once('=')
                    && galax_model::url_util::percent_decode(k) == name
                {
                    return Cow::Owned(galax_model::url_util::percent_decode(v));
                }
            }
        }
        Cow::Borrowed("")
    }

    fn response_status(&self) -> Cow<'_, str> {
        match self.response {
            Some(resp) => Cow::Owned(resp.status.as_u16().to_string()),
            None => Cow::Borrowed(""),
        }
    }

    fn response_header(&self, lower_name: &str) -> Cow<'_, str> {
        self.response
            .and_then(|resp| resp.headers.get(lower_name))
            .and_then(|v| v.to_str().ok())
            .map(Cow::Borrowed)
            .unwrap_or(Cow::Borrowed(""))
    }
}

enum CompiledRequestAction {
    Deny {
        status: u16,
        body: Bytes,
    },
    SetHeader {
        name: HeaderName,
        value: HeaderValue,
    },
}

struct CompiledRequestRule {
    when: BoolExpr,
    action: CompiledRequestAction,
}

struct CompiledResponseRule {
    when: BoolExpr,
    name: HeaderName,
    value: HeaderValue,
}

/// 基于预编译 CEL 风格安全表达式的轻量可编程插件（覆盖请求拦截/改写与响应头改写）。
pub struct RuleExprPlugin {
    request_rules: Vec<CompiledRequestRule>,
    response_rules: Vec<CompiledResponseRule>,
    phases: PluginPhases,
}

impl RuleExprPlugin {
    fn from_config(config: &RuleExprConfig) -> anyhow::Result<Self> {
        validate_rule_expr_config(config)?;
        let mut request_rules = Vec::new();
        let mut response_rules = Vec::new();

        for item in &config.rules {
            let when = compile_bool_expr(&item.when)
                .map_err(|err| anyhow::anyhow!("编译规则表达式失败: {err}"))?;
            match &item.action {
                RuleExprAction::Deny { status, message } => {
                    request_rules.push(CompiledRequestRule {
                        when,
                        action: CompiledRequestAction::Deny {
                            status: *status,
                            body: Bytes::from(message.clone()),
                        },
                    });
                }
                RuleExprAction::SetHeader { name, value } => {
                    request_rules.push(CompiledRequestRule {
                        when,
                        action: CompiledRequestAction::SetHeader {
                            name: galax_plugin_schema::parse_header_name(
                                name,
                                "RuleExpr SetHeader 键",
                            )?,
                            value: HeaderValue::from_str(value)
                                .map_err(|err| anyhow::anyhow!("非法 Header 值: {err}"))?,
                        },
                    });
                }
                RuleExprAction::SetResponseHeader { name, value } => {
                    response_rules.push(CompiledResponseRule {
                        when,
                        name: galax_plugin_schema::parse_header_name(
                            name,
                            "RuleExpr SetResponseHeader 键",
                        )?,
                        value: HeaderValue::from_str(value)
                            .map_err(|err| anyhow::anyhow!("非法响应 Header 值: {err}"))?,
                    });
                }
            }
        }

        let phases = match (request_rules.is_empty(), response_rules.is_empty()) {
            (false, false) => PluginPhases::REQUEST_FILTER | PluginPhases::RESPONSE_FILTER,
            (false, true) => PluginPhases::REQUEST_FILTER,
            (true, false) => PluginPhases::RESPONSE_FILTER,
            (true, true) => PluginPhases::REQUEST_FILTER,
        };

        Ok(Self {
            request_rules,
            response_rules,
            phases,
        })
    }
}

impl GatewayPlugin for RuleExprPlugin {
    fn name(&self) -> &'static str {
        META.name
    }

    fn phases(&self) -> PluginPhases {
        self.phases
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready({
            let mut pending_headers: Vec<(HeaderName, HeaderValue)> = Vec::new();
            {
                let expr_ctx = SessionExprCtx::for_request(session, ctx);
                for rule in &self.request_rules {
                    if !eval_bool(&rule.when, &expr_ctx) {
                        continue;
                    }
                    match &rule.action {
                        CompiledRequestAction::Deny { status, body } => {
                            return HookOutput::Ready(Ok(PluginAction::ShortCircuit {
                                status: *status,
                                body: body.clone(),
                                headers: None,
                                reason: Some(Cow::Borrowed("命中 RuleExpr 拦截规则")),
                            }));
                        }
                        CompiledRequestAction::SetHeader { name, value } => {
                            pending_headers.push((name.clone(), value.clone()));
                        }
                    }
                }
            }
            for (name, value) in pending_headers {
                let _ = session.req_header_mut().insert_header(name, value);
            }
            Ok(PluginAction::Continue)
        })
    }

    fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut PluginCtx,
    ) -> crate::PluginResult<()> {
        let mut pending_headers: Vec<(HeaderName, HeaderValue)> = Vec::new();
        {
            let expr_ctx = SessionExprCtx::for_response(session, ctx, upstream_response);
            for rule in &self.response_rules {
                if eval_bool(&rule.when, &expr_ctx) {
                    pending_headers.push((rule.name.clone(), rule.value.clone()));
                }
            }
        }
        for (name, value) in pending_headers {
            let _ = upstream_response.insert_header(name, value);
        }
        Ok(())
    }
}

impl GatewayPluginWithConfig for RuleExprPlugin {
    type Config = RuleExprConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        let plugin = RuleExprPlugin::from_config(&config)
            .map_err(|error| crate::PluginError::validation(META.name, error))?;
        Ok(Arc::new(plugin))
    }
}

crate::register_plugin!(RuleExprPlugin, galax_plugin_schema::rule_expr::META);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::impls::test_support::mock_session;

    #[tokio::test]
    async fn rule_expr_handles_request_deny_set_header_and_response_header() {
        let config = RuleExprConfig {
            rules: vec![
                RuleExprItem {
                    when: r#"request.method == "DELETE" && !(request.header["X-Role"] == "admin")"#
                        .to_string(),
                    action: RuleExprAction::Deny {
                        status: 403,
                        message: "仅管理员允许删除".to_string(),
                    },
                },
                RuleExprItem {
                    when:
                        r#"starts_with(request.path, "/vip/") || request.query["tier"] == "gold""#
                            .to_string(),
                    action: RuleExprAction::SetHeader {
                        name: "X-Priority".to_string(),
                        value: "high".to_string(),
                    },
                },
                RuleExprItem {
                    when: r#"response.status == "200" && request.query["tier"] == "gold""#
                        .to_string(),
                    action: RuleExprAction::SetResponseHeader {
                        name: "X-Served-Tier".to_string(),
                        value: "gold".to_string(),
                    },
                },
            ],
        };
        let plugin = RuleExprPlugin::create_with_config(config).expect("编译合法规则应成功");
        assert!(plugin.phases().contains(PluginPhases::REQUEST_FILTER));
        assert!(plugin.phases().contains(PluginPhases::RESPONSE_FILTER));

        // 1. 非 admin DELETE 请求被 403 短路
        let mut s1 = mock_session(
            b"DELETE /api/orders/1 HTTP/1.1\r\nHost: api.local\r\nX-Role: guest\r\n\r\n",
        )
        .await;
        let mut state1 = crate::context::PluginState::default();
        let mut ctx1 = PluginCtx::new(crate::context::RequestCoreView::default(), &mut state1);
        let act1 = plugin
            .request_filter(&mut s1, &mut ctx1)
            .resolve()
            .await
            .expect("求值不应报错");
        assert!(matches!(
            act1,
            PluginAction::ShortCircuit { status: 403, .. }
        ));

        // 2. query tier=gold 命中 SetHeader 与 SetResponseHeader 规则
        let mut s2 =
            mock_session(b"GET /api/items?tier=gold HTTP/1.1\r\nHost: api.local\r\n\r\n").await;
        let mut state2 = crate::context::PluginState::default();
        let mut ctx2 = PluginCtx::new(crate::context::RequestCoreView::default(), &mut state2);
        let act2 = plugin
            .request_filter(&mut s2, &mut ctx2)
            .resolve()
            .await
            .expect("求值不应报错");
        assert!(matches!(act2, PluginAction::Continue));
        assert_eq!(
            s2.req_header()
                .headers
                .get("x-priority")
                .and_then(|v| v.to_str().ok()),
            Some("high")
        );

        let mut resp = ResponseHeader::build(200, None).expect("构造测试响应头");
        plugin
            .response_filter(&mut s2, &mut resp, &mut ctx2)
            .expect("响应阶段求值不应报错");
        assert_eq!(
            resp.headers
                .get("x-served-tier")
                .and_then(|v| v.to_str().ok()),
            Some("gold")
        );
    }

    #[test]
    fn rule_expr_rejects_excessive_nesting_and_unknown_field() {
        let deep = format!(
            "{}request.method == \"GET\"{}",
            "(".repeat(40),
            ")".repeat(40)
        );
        assert!(compile_bool_expr(&deep).is_err(), "超深括号嵌套必须被拒绝");
        assert!(
            compile_bool_expr(r#"request.unknown == "x""#).is_err(),
            "未知字段必须被拒绝"
        );
    }
}
