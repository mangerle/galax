use super::common::*;
use axum::extract::{Extension, Path as AxumPath, State};
use galax_model::{
    ExprContext, ExprPhase, PluginDefinition, compile_bool_expr_for_phase,
    compile_value_expr_for_phase, eval_bool, eval_value,
};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use crate::server::AppState;

/// 表达式沙箱演练请求载荷。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleExprSandboxRequest {
    pub expression: String,
    #[serde(default = "default_sandbox_mode")]
    pub mode: String,
    #[serde(default = "default_sandbox_phase")]
    pub phase: String,
    #[serde(default = "default_method")]
    pub method: String,
    #[serde(default = "default_path")]
    pub path: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub client_ip: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub query: HashMap<String, String>,
    #[serde(default)]
    pub response_status: String,
    #[serde(default)]
    pub response_headers: HashMap<String, String>,
}

fn default_sandbox_mode() -> String {
    "bool".to_string()
}

fn default_sandbox_phase() -> String {
    "request".to_string()
}

fn default_method() -> String {
    "GET".to_string()
}

fn default_path() -> String {
    "/".to_string()
}

/// 表达式沙箱演练响应结果。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleExprSandboxResponse {
    pub compiled: bool,
    pub compile_error: Option<String>,
    pub matched: Option<bool>,
    pub evaluated_value: Option<String>,
}

struct SandboxExprCtx {
    method: String,
    path: String,
    host: String,
    client_ip: String,
    headers_lower: HashMap<String, String>,
    query: HashMap<String, String>,
    response_status: String,
    response_headers_lower: HashMap<String, String>,
}

impl ExprContext for SandboxExprCtx {
    fn method(&self) -> &str {
        &self.method
    }
    fn path(&self) -> &str {
        &self.path
    }
    fn host(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.host)
    }
    fn client_ip(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.client_ip)
    }
    fn header(&self, lower_name: &str) -> Cow<'_, str> {
        self.headers_lower
            .get(lower_name)
            .map(|s| Cow::Borrowed(s.as_str()))
            .unwrap_or(Cow::Borrowed(""))
    }
    fn query(&self, name: &str) -> Cow<'_, str> {
        self.query
            .get(name)
            .map(|s| Cow::Borrowed(s.as_str()))
            .unwrap_or(Cow::Borrowed(""))
    }
    fn response_status(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.response_status)
    }
    fn response_header(&self, lower_name: &str) -> Cow<'_, str> {
        self.response_headers_lower
            .get(lower_name)
            .map(|s| Cow::Borrowed(s.as_str()))
            .unwrap_or(Cow::Borrowed(""))
    }
}

/// 在线沙箱演练 RuleExpr 布尔条件或值提取表达式，直接复用数据面同源编译器与求值器。
pub async fn test_rule_expr_sandbox(
    ApiJson(payload): ApiJson<RuleExprSandboxRequest>,
) -> ApiResult<RuleExprSandboxResponse> {
    let phase = match payload.phase.trim().to_ascii_lowercase().as_str() {
        "route_match" | "route" => ExprPhase::RouteMatch,
        "response" => ExprPhase::Response,
        _ => ExprPhase::Request,
    };
    let ctx = SandboxExprCtx {
        method: payload.method.trim().to_ascii_uppercase(),
        path: payload.path,
        host: payload.host,
        client_ip: payload.client_ip,
        headers_lower: payload
            .headers
            .into_iter()
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v))
            .collect(),
        query: payload.query,
        response_status: payload.response_status,
        response_headers_lower: payload
            .response_headers
            .into_iter()
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v))
            .collect(),
    };

    if payload.mode.eq_ignore_ascii_case("value") {
        match compile_value_expr_for_phase(&payload.expression, phase) {
            Ok(ast) => ok_json(RuleExprSandboxResponse {
                compiled: true,
                compile_error: None,
                matched: None,
                evaluated_value: Some(eval_value(&ast, &ctx).into_owned()),
            }),
            Err(err) => ok_json(RuleExprSandboxResponse {
                compiled: false,
                compile_error: Some(err),
                matched: None,
                evaluated_value: None,
            }),
        }
    } else {
        match compile_bool_expr_for_phase(&payload.expression, phase) {
            Ok(ast) => ok_json(RuleExprSandboxResponse {
                compiled: true,
                compile_error: None,
                matched: Some(eval_bool(&ast, &ctx)),
                evaluated_value: None,
            }),
            Err(err) => ok_json(RuleExprSandboxResponse {
                compiled: false,
                compile_error: Some(err),
                matched: None,
                evaluated_value: None,
            }),
        }
    }
}

pub async fn get_global_plugins(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Vec<serde_json::Value>> {
    let plugins = state
        .plugin_app()
        .list_global()
        .await
        .map_err(|e| ApiError::internal("读取全局插件配置失败", e))?;
    ok_json(build_plugin_view_list(&plugins, -100, "auth", false))
}

pub async fn update_global_plugin(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    AxumPath(plugin_name): AxumPath<String>,
    ApiJson(payload): ApiJson<PluginConfigPayload>,
) -> ApiResult<()> {
    ensure_admin(&current, "全局插件配置仅管理员可修改")?;
    let plugin = if payload.enabled {
        let args = parse_plugin_yaml_args(&payload.config_yaml).map_err(ApiError::bad_request)?;
        Some(PluginDefinition {
            name: plugin_name.clone(),
            args,
            order: payload.priority.unwrap_or(0),
        })
    } else {
        None
    };
    state
        .plugin_app()
        .update_global(&plugin_name, plugin)
        .await?;
    ok_json(())
}
