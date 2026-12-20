//! RuleExpr 规则表达式插件配置、展示元数据与纯配置校验。
//!
//! 表达式解析与 AST 统一复用 [`galax_model::expr`]，与路由 `Predicates.expr`、
//! `RateLimit` 动态 Key 提取共享同一套安全 CEL 风格语义。

use http::header::{HeaderName, HeaderValue};
use serde::Deserialize;

pub use galax_model::{
    BoolExpr, ExprContext, ExprPhase, MAX_EXPR_DEPTH, MAX_EXPR_LEN, ValueExpr, compile_bool_expr,
    compile_bool_expr_for_phase, compile_value_expr, compile_value_expr_for_phase, eval_bool,
    eval_value,
};

use crate::{PluginMeta, parse_header_name, parse_plugin_config};

/// RuleExpr 插件展示元数据。
pub const META: PluginMeta = PluginMeta {
    name: "RuleExpr",
    title: "规则表达式引擎 (RuleExpr)",
    description: "基于预编译 CEL 风格安全规则表达式执行动态拦截与请求/响应头改写，无需重新编译插件。",
    category: "security",
};

/// RuleExpr 插件顶层配置。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleExprConfig {
    /// 按顺序执行的规则列表（请求阶段命中首个 Deny 立即短路，SetHeader / SetResponseHeader 依次累加生效）。
    pub rules: Vec<RuleExprItem>,
}

/// 单条规则定义：条件表达式 + 命中动作。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleExprItem {
    /// CEL 风格布尔表达式，例如 `request.method == "DELETE" && request.header["X-Role"] != "admin"`
    /// 或 `response.status == "503" && starts_with(request.path, "/api/")`。
    pub when: String,
    /// 命中条件时执行的动作。
    pub action: RuleExprAction,
}

/// 规则命中动作。
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum RuleExprAction {
    /// 请求阶段短路拦截并返回指定 HTTP 状态码与消息体。
    Deny {
        #[serde(default = "default_deny_status")]
        status: u16,
        #[serde(default = "default_deny_message")]
        message: String,
    },
    /// 请求阶段动态设置或覆盖发往上游的请求头。
    SetHeader { name: String, value: String },
    /// 响应头阶段动态设置或覆盖返回客户端的响应头（支持按 `response.status` / `response.header[...]` 判断）。
    SetResponseHeader { name: String, value: String },
}

fn default_deny_status() -> u16 {
    403
}

fn default_deny_message() -> String {
    "请求被 RuleExpr 规则拦截".to_string()
}

/// 预编译后的请求阶段规则动作。
#[derive(Debug, Clone)]
pub enum CompiledRequestAction {
    Deny {
        status: u16,
        message: String,
    },
    SetHeader {
        name: HeaderName,
        value: HeaderValue,
    },
}

/// 预编译后的请求阶段规则条目。
#[derive(Debug, Clone)]
pub struct CompiledRequestRule {
    pub when: BoolExpr,
    pub action: CompiledRequestAction,
}

/// 预编译后的响应头阶段规则条目。
#[derive(Debug, Clone)]
pub struct CompiledResponseRule {
    pub when: BoolExpr,
    pub name: HeaderName,
    pub value: HeaderValue,
}

/// 一次性完成校验与预编译的 RuleExpr 规则集。
///
/// # 设计原理（Why）
/// 将 schema 校验与插件实例编译统一为单次解析输出，避免加载期先校验编译一遍再丢弃、
/// 构造插件时又重新解析一遍；同时按动作类型绑定 [`ExprPhase`]，在编译期阻断请求阶段
/// 动作误引用 `response.*` 字段。
#[derive(Debug, Clone)]
pub struct CompiledRuleExprConfig {
    pub request_rules: Vec<CompiledRequestRule>,
    pub response_rules: Vec<CompiledResponseRule>,
}

/// 校验并单次编译 RuleExpr 插件配置（按动作阶段执行编译期字段约束）。
///
/// # Errors
/// 规则列表为空、任意表达式语法非法、引用当前阶段不可用字段、拒绝状态码越界或头名/值非法时返回中文错误。
pub fn compile_rule_expr_config(config: &RuleExprConfig) -> anyhow::Result<CompiledRuleExprConfig> {
    if config.rules.is_empty() {
        anyhow::bail!("RuleExpr rules 不能为空");
    }
    let mut request_rules = Vec::new();
    let mut response_rules = Vec::new();

    for (idx, rule) in config.rules.iter().enumerate() {
        let phase = match &rule.action {
            RuleExprAction::Deny { .. } | RuleExprAction::SetHeader { .. } => ExprPhase::Request,
            RuleExprAction::SetResponseHeader { .. } => ExprPhase::Response,
        };
        let when = compile_bool_expr_for_phase(&rule.when, phase)
            .map_err(|err| anyhow::anyhow!("第 {} 条规则表达式非法: {err}", idx + 1))?;
        match &rule.action {
            RuleExprAction::Deny { status, message } => {
                if !(400..=599).contains(status) {
                    anyhow::bail!(
                        "第 {} 条规则 Deny status 须在 400..=599 范围内，当前: {status}",
                        idx + 1
                    );
                }
                request_rules.push(CompiledRequestRule {
                    when,
                    action: CompiledRequestAction::Deny {
                        status: *status,
                        message: message.clone(),
                    },
                });
            }
            RuleExprAction::SetHeader { name, value } => {
                request_rules.push(CompiledRequestRule {
                    when,
                    action: CompiledRequestAction::SetHeader {
                        name: parse_header_name(name, "RuleExpr SetHeader 键")?,
                        value: HeaderValue::from_str(value).map_err(|err| {
                            anyhow::anyhow!("RuleExpr Header 值非法 [{value}]: {err}")
                        })?,
                    },
                });
            }
            RuleExprAction::SetResponseHeader { name, value } => {
                response_rules.push(CompiledResponseRule {
                    when,
                    name: parse_header_name(name, "RuleExpr SetResponseHeader 键")?,
                    value: HeaderValue::from_str(value).map_err(|err| {
                        anyhow::anyhow!("RuleExpr 响应 Header 值非法 [{value}]: {err}")
                    })?,
                });
            }
        }
    }
    Ok(CompiledRuleExprConfig {
        request_rules,
        response_rules,
    })
}

/// 校验 RuleExpr 插件配置合法性（委托 [`compile_rule_expr_config`] 执行单源校验）。
///
/// # Errors
/// 规则列表为空、任意表达式语法非法、拒绝状态码越界或请求/响应头名/值非法时返回中文错误。
pub fn validate_rule_expr_config(config: &RuleExprConfig) -> anyhow::Result<()> {
    compile_rule_expr_config(config).map(|_| ())
}

/// 从 JSON 参数解析并校验 RuleExpr 插件配置。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: RuleExprConfig = parse_plugin_config(args)?;
    validate_rule_expr_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
