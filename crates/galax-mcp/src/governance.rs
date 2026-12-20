//! MCP 工具级治理引擎：工具粒度 RBAC 权限控制、有界令牌桶限流与 W3C Trace 审计。
//!
//! # 设计原理（Why）
//! - 网关级的全局 JWT / RateLimit 插件只能感知到 HTTP 路径（如 `/mcp-servers/sse`），
//!   无法识别 JSON-RPC 请求体中的 `tools/call` 工具名；本模块在协议分发层执行细粒度治理。
//! - 限流桶容器采用有界 `DashMap`（上限 `MAX_TOOL_BUCKETS`），防止恶意伪造 `X-Mcp-Caller`
//!   制造高基数 Key 耗尽内存。
//! - 所有 RBAC 规则与通配符在快照构建期预编译，热路径零正则编译、零锁争用。

use std::collections::HashSet;
use std::time::Instant;

use dashmap::DashMap;
use galax_model::{McpToolGovernanceConfig, McpToolRateLimitRule, McpToolRbacRule};

/// 单个 MCP 服务限流桶最大条目数，防高基数伪造调用方 Key 触发 OOM。
const MAX_TOOL_BUCKETS: usize = 4096;

/// 调用方治理上下文（由 `galax-core` 在请求入口从 HTTP 请求头与 W3C Trace 上下文提取）。
#[derive(Debug, Clone, Default)]
pub struct McpCallerContext {
    /// 调用方携带的角色列表（已拆分、去空白）。
    pub roles: Vec<String>,
    /// 调用方唯一标识（用于按调用方独立限流与中文审计日志）。
    pub caller_id: Option<String>,
    /// 关联的 W3C `trace_id`（32 位十六进制字符串，用于串联多跳工具调用链）。
    pub trace_id: Option<String>,
    /// 当服务配置了自定义 `role_header` / `caller_header` 时的原始头值查找表（小写头名 -> 头值）。
    pub custom_headers: Vec<(String, String)>,
}

impl McpCallerContext {
    /// 按服务配置的 `role_header` 提取生效角色集合（小写归一化）。
    pub(crate) fn effective_roles(&self, role_header: &str) -> Vec<String> {
        let lower_header = role_header.trim().to_ascii_lowercase();
        if let Some((_, raw)) = self
            .custom_headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&lower_header))
        {
            return parse_comma_roles(raw);
        }
        self.roles
            .iter()
            .map(|r| r.trim().to_ascii_lowercase())
            .filter(|r| !r.is_empty())
            .collect()
    }

    /// 按服务配置的 `caller_header` 提取调用方标识。
    pub(crate) fn effective_caller<'a>(&'a self, caller_header: &str) -> &'a str {
        let lower_header = caller_header.trim().to_ascii_lowercase();
        if let Some((_, raw)) = self
            .custom_headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&lower_header))
            && !raw.trim().is_empty()
        {
            return raw.trim();
        }
        self.caller_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("anonymous")
    }
}

/// 将逗号分隔的角色头值拆分为小写角色列表。
pub fn parse_comma_roles(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// 工具级治理拒绝原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolGovernanceDenied {
    /// RBAC 权限校验未通过（JSON-RPC `-32003`）。
    Forbidden(String),
    /// 触发工具级令牌桶限流（JSON-RPC `-32029`）。
    RateLimited(String),
}

#[derive(Debug, Clone)]
enum CompiledToolPattern {
    Any,
    Prefix(String),
    Exact(String),
}

impl CompiledToolPattern {
    fn compile(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed == "*" {
            Self::Any
        } else if let Some(prefix) = trimmed.strip_suffix('*') {
            Self::Prefix(prefix.to_string())
        } else {
            Self::Exact(trimmed.to_string())
        }
    }

    fn matches(&self, tool_name: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Prefix(p) => tool_name.starts_with(p.as_str()),
            Self::Exact(e) => tool_name == e.as_str(),
        }
    }
}

#[derive(Debug, Clone)]
struct CompiledRbacRule {
    pattern: CompiledToolPattern,
    allowed_roles: HashSet<String>,
}

#[derive(Debug, Clone)]
struct CompiledRateLimitRule {
    pattern: CompiledToolPattern,
    capacity: f64,
    refill_per_sec: f64,
    per_caller: bool,
}

#[derive(Debug, Clone)]
struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
}

/// 单个 MCP 服务的工具级治理引擎。
#[derive(Debug)]
pub struct McpToolGovernor {
    role_header: String,
    caller_header: String,
    rbac_rules: Vec<CompiledRbacRule>,
    rate_limit_rules: Vec<CompiledRateLimitRule>,
    buckets: DashMap<String, TokenBucket>,
    audit_enabled: bool,
}

impl Default for McpToolGovernor {
    fn default() -> Self {
        Self::from_config(&McpToolGovernanceConfig::default())
    }
}

impl McpToolGovernor {
    /// 从配置编译工具级治理引擎。
    pub fn from_config(cfg: &McpToolGovernanceConfig) -> Self {
        let rbac_rules = cfg
            .rbac
            .iter()
            .filter(|r| !r.tool_pattern.trim().is_empty())
            .map(compile_rbac_rule)
            .collect();

        let rate_limit_rules = cfg
            .rate_limits
            .iter()
            .filter(|r| !r.tool_pattern.trim().is_empty() && r.capacity > 0 && r.refill_per_sec > 0)
            .map(compile_rate_limit_rule)
            .collect();

        Self {
            role_header: cfg.role_header.clone(),
            caller_header: cfg.caller_header.clone(),
            rbac_rules,
            rate_limit_rules,
            buckets: DashMap::new(),
            audit_enabled: cfg.audit_enabled,
        }
    }

    /// 返回配置的角色请求头名称。
    pub fn role_header(&self) -> &str {
        &self.role_header
    }

    /// 返回配置的调用方标识请求头名称。
    pub fn caller_header(&self) -> &str {
        &self.caller_header
    }

    /// 对单次 `tools/call` 执行 RBAC 权限校验、工具级令牌桶限流与结构化中文审计。
    pub fn evaluate_call(
        &self,
        service_id: &str,
        tool_name: &str,
        caller: &McpCallerContext,
    ) -> Result<(), ToolGovernanceDenied> {
        let caller_id = caller.effective_caller(&self.caller_header);
        let trace_id = caller.trace_id.as_deref().unwrap_or("-");

        // 1. RBAC 权限校验（命中首条匹配规则即生效；若未配置或未命中则默认放行）
        if !self.rbac_rules.is_empty() {
            let caller_roles = caller.effective_roles(&self.role_header);
            for rule in &self.rbac_rules {
                if rule.pattern.matches(tool_name) {
                    let allowed = caller_roles
                        .iter()
                        .any(|role| rule.allowed_roles.contains(role));
                    if !allowed {
                        let reason = format!(
                            "调用方 [{}] 无权调用 MCP 工具 [{}/{}]，缺少所需角色",
                            caller_id, service_id, tool_name
                        );
                        if self.audit_enabled {
                            log::warn!(
                                "MCP 工具调用审计[拒绝-RBAC]: service={}, tool={}, caller={}, trace_id={}",
                                service_id,
                                tool_name,
                                caller_id,
                                trace_id
                            );
                        }
                        return Err(ToolGovernanceDenied::Forbidden(reason));
                    }
                    break;
                }
            }
        }

        // 2. 工具级令牌桶限流（命中首条匹配规则即生效）
        for (rule_idx, rule) in self.rate_limit_rules.iter().enumerate() {
            if !rule.pattern.matches(tool_name) {
                continue;
            }
            let bucket_key = if rule.per_caller {
                format!("{rule_idx}:{tool_name}:{caller_id}")
            } else {
                format!("{rule_idx}:{tool_name}")
            };
            if !self.try_acquire_token(&bucket_key, rule.capacity, rule.refill_per_sec) {
                let reason = format!(
                    "MCP 工具 [{}/{}] 触发调用限流（容量: {}, 速率: {}/s）",
                    service_id, tool_name, rule.capacity as u32, rule.refill_per_sec as u32
                );
                if self.audit_enabled {
                    log::warn!(
                        "MCP 工具调用审计[拒绝-限流]: service={}, tool={}, caller={}, trace_id={}",
                        service_id,
                        tool_name,
                        caller_id,
                        trace_id
                    );
                }
                return Err(ToolGovernanceDenied::RateLimited(reason));
            }
            break;
        }

        if self.audit_enabled {
            log::info!(
                "MCP 工具调用审计[放行]: service={}, tool={}, caller={}, trace_id={}",
                service_id,
                tool_name,
                caller_id,
                trace_id
            );
        }
        Ok(())
    }

    fn try_acquire_token(&self, key: &str, capacity: f64, refill_per_sec: f64) -> bool {
        let now = Instant::now();
        if let Some(mut entry) = self.buckets.get_mut(key) {
            let elapsed = now.duration_since(entry.last_refill).as_secs_f64();
            entry.tokens = (entry.tokens + elapsed * refill_per_sec).min(capacity);
            entry.last_refill = now;
            if entry.tokens >= 1.0 {
                entry.tokens -= 1.0;
                return true;
            }
            return false;
        }

        // 桶数量达到有界上限时直接拒绝新建桶，防止高基数伪造 caller_header 导致内存膨胀
        if self.buckets.len() >= MAX_TOOL_BUCKETS {
            return false;
        }

        let initial_tokens = (capacity - 1.0).max(0.0);
        self.buckets.insert(
            key.to_string(),
            TokenBucket {
                tokens: initial_tokens,
                last_refill: now,
            },
        );
        true
    }
}

fn compile_rbac_rule(rule: &McpToolRbacRule) -> CompiledRbacRule {
    let allowed_roles = rule
        .allowed_roles
        .iter()
        .map(|r| r.trim().to_ascii_lowercase())
        .filter(|r| !r.is_empty())
        .collect();
    CompiledRbacRule {
        pattern: CompiledToolPattern::compile(&rule.tool_pattern),
        allowed_roles,
    }
}

fn compile_rate_limit_rule(rule: &McpToolRateLimitRule) -> CompiledRateLimitRule {
    CompiledRateLimitRule {
        pattern: CompiledToolPattern::compile(&rule.tool_pattern),
        capacity: f64::from(rule.capacity),
        refill_per_sec: f64::from(rule.refill_per_sec),
        per_caller: rule.per_caller,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rbac_enforces_exact_and_prefix_wildcards_case_insensitively() {
        let cfg = McpToolGovernanceConfig {
            rbac: vec![
                McpToolRbacRule {
                    tool_pattern: "delete_*".to_string(),
                    allowed_roles: vec!["Admin".to_string()],
                },
                McpToolRbacRule {
                    tool_pattern: "*".to_string(),
                    allowed_roles: vec!["reader".to_string(), "admin".to_string()],
                },
            ],
            ..Default::default()
        };
        let gov = McpToolGovernor::from_config(&cfg);

        let reader = McpCallerContext {
            roles: vec!["Reader".to_string()],
            caller_id: Some("alice".to_string()),
            trace_id: Some("0123456789abcdef0123456789abcdef".to_string()),
            custom_headers: Vec::new(),
        };
        assert!(gov.evaluate_call("orders", "get_order", &reader).is_ok());
        assert!(matches!(
            gov.evaluate_call("orders", "delete_order", &reader),
            Err(ToolGovernanceDenied::Forbidden(_))
        ));

        let admin = McpCallerContext {
            roles: vec!["admin".to_string()],
            caller_id: Some("bob".to_string()),
            trace_id: None,
            custom_headers: Vec::new(),
        };
        assert!(gov.evaluate_call("orders", "delete_order", &admin).is_ok());
    }

    #[test]
    fn rate_limit_blocks_excess_calls_per_caller() {
        let cfg = McpToolGovernanceConfig {
            rate_limits: vec![McpToolRateLimitRule {
                tool_pattern: "pay_*".to_string(),
                capacity: 2,
                refill_per_sec: 1,
                per_caller: true,
            }],
            ..Default::default()
        };
        let gov = McpToolGovernor::from_config(&cfg);
        let alice = McpCallerContext {
            caller_id: Some("alice".to_string()),
            ..Default::default()
        };
        let bob = McpCallerContext {
            caller_id: Some("bob".to_string()),
            ..Default::default()
        };

        assert!(gov.evaluate_call("pay", "pay_create", &alice).is_ok());
        assert!(gov.evaluate_call("pay", "pay_create", &alice).is_ok());
        assert!(matches!(
            gov.evaluate_call("pay", "pay_create", &alice),
            Err(ToolGovernanceDenied::RateLimited(_))
        ));
        // 独立调用方拥有独立配额
        assert!(gov.evaluate_call("pay", "pay_create", &bob).is_ok());
    }
}
