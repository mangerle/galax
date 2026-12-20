//! RuleExpr 规则表达式插件数据面实现。
//!
//! 在配置加载期完成全部表达式 AST 与 HTTP 头名/头值预编译，请求热路径执行零分配微秒级求值。

use std::borrow::Cow;
use std::sync::Arc;

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use pingora::proxy::Session;

use crate::context::{PluginCtx, RequestInfo};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};

pub use galax_plugin_schema::rule_expr::*;

enum CompiledAction {
    Deny {
        status: u16,
        body: Bytes,
    },
    SetHeader {
        name: HeaderName,
        value: HeaderValue,
    },
}

struct CompiledRule {
    when: BoolExpr,
    action: CompiledAction,
}

/// 基于预编译 CEL 风格安全表达式的轻量可编程插件。
pub struct RuleExprPlugin {
    rules: Vec<CompiledRule>,
}

impl RuleExprPlugin {
    fn from_config(config: &RuleExprConfig) -> anyhow::Result<Self> {
        validate_rule_expr_config(config)?;
        let mut rules = Vec::with_capacity(config.rules.len());
        for item in &config.rules {
            let when = compile_bool_expr(&item.when)?;
            let action = match &item.action {
                RuleExprAction::Deny { status, message } => CompiledAction::Deny {
                    status: *status,
                    body: Bytes::from(message.clone()),
                },
                RuleExprAction::SetHeader { name, value } => CompiledAction::SetHeader {
                    name: galax_plugin_schema::parse_header_name(name, "RuleExpr SetHeader 键")?,
                    value: HeaderValue::from_str(value)
                        .map_err(|err| anyhow::anyhow!("非法 Header 值: {err}"))?,
                },
            };
            rules.push(CompiledRule { when, action });
        }
        Ok(Self { rules })
    }
}

fn eval_value<'a>(expr: &'a ValueExpr, session: &'a Session, ctx: &'a PluginCtx) -> Cow<'a, str> {
    let req = session.req_header();
    match expr {
        ValueExpr::Literal(s) => Cow::Borrowed(s.as_str()),
        ValueExpr::Method => Cow::Borrowed(req.method.as_str()),
        ValueExpr::Path => Cow::Borrowed(req.uri.path()),
        ValueExpr::Host => req
            .headers
            .get(http::header::HOST)
            .and_then(|v| v.to_str().ok())
            .map(Cow::Borrowed)
            .unwrap_or(Cow::Borrowed("")),
        ValueExpr::ClientIp => ctx.client_ip_str(),
        ValueExpr::Header(lower_key) => req
            .headers
            .get(lower_key.as_str())
            .and_then(|v| v.to_str().ok())
            .map(Cow::Borrowed)
            .unwrap_or(Cow::Borrowed("")),
        ValueExpr::Query(key) => {
            if let Some(query) = req.uri.query() {
                for pair in query.split('&') {
                    if let Some((k, v)) = pair.split_once('=')
                        && galax_model::url_util::percent_decode(k) == *key
                    {
                        return Cow::Owned(galax_model::url_util::percent_decode(v));
                    }
                }
            }
            Cow::Borrowed("")
        }
    }
}

fn eval_bool(expr: &BoolExpr, session: &Session, ctx: &PluginCtx) -> bool {
    match expr {
        BoolExpr::Or(a, b) => eval_bool(a, session, ctx) || eval_bool(b, session, ctx),
        BoolExpr::And(a, b) => eval_bool(a, session, ctx) && eval_bool(b, session, ctx),
        BoolExpr::Not(inner) => !eval_bool(inner, session, ctx),
        BoolExpr::Eq(a, b) => eval_value(a, session, ctx) == eval_value(b, session, ctx),
        BoolExpr::Ne(a, b) => eval_value(a, session, ctx) != eval_value(b, session, ctx),
        BoolExpr::StartsWith(a, b) => {
            eval_value(a, session, ctx).starts_with(eval_value(b, session, ctx).as_ref())
        }
        BoolExpr::EndsWith(a, b) => {
            eval_value(a, session, ctx).ends_with(eval_value(b, session, ctx).as_ref())
        }
        BoolExpr::Contains(a, b) => {
            eval_value(a, session, ctx).contains(eval_value(b, session, ctx).as_ref())
        }
    }
}

impl GatewayPlugin for RuleExprPlugin {
    fn name(&self) -> &'static str {
        META.name
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready({
            let mut pending_headers: Vec<(HeaderName, HeaderValue)> = Vec::new();
            for rule in &self.rules {
                if !eval_bool(&rule.when, session, ctx) {
                    continue;
                }
                match &rule.action {
                    CompiledAction::Deny { status, body } => {
                        return HookOutput::Ready(Ok(PluginAction::ShortCircuit {
                            status: *status,
                            body: body.clone(),
                            headers: None,
                            reason: Some(Cow::Borrowed("命中 RuleExpr 拦截规则")),
                        }));
                    }
                    CompiledAction::SetHeader { name, value } => {
                        pending_headers.push((name.clone(), value.clone()));
                    }
                }
            }
            for (name, value) in pending_headers {
                let _ = session.req_header_mut().insert_header(name, value);
            }
            Ok(PluginAction::Continue)
        })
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
    async fn rule_expr_denies_unauthorized_delete_and_sets_header_for_vip() {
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
            ],
        };
        let plugin = RuleExprPlugin::create_with_config(config).expect("编译合法规则应成功");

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

        // 2. query tier=gold 命中 SetHeader 规则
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
