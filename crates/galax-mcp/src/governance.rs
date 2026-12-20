//! MCP 工具级治理引擎：工具粒度 RBAC 权限控制、有界令牌桶限流与 W3C Trace 审计。
//!
//! # 设计原理（Why）
//! - 网关级的全局 JWT / RateLimit 插件只能感知到 HTTP 路径（如 `/mcp-servers/sse`），
//!   无法识别 JSON-RPC 请求体中的 `tools/call` 工具名；本模块在协议分发层执行细粒度治理。
//! - 限流桶容器采用有界 `DashMap`（上限 `MAX_TOOL_BUCKETS`），防止恶意伪造 `X-Mcp-Caller`
//!   制造高基数 Key 耗尽内存。
//! - 所有 RBAC 规则与通配符在快照构建期预编译，热路径零正则编译、零锁争用。

use std::collections::HashSet;
use std::fmt::Write as _;
use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;
use std::time::{Duration, Instant};

use galax_model::{McpToolGovernanceConfig, McpToolRateLimitRule, McpToolRbacRule};
use mini_moka::sync::Cache;
use parking_lot::Mutex;

/// 单个 MCP 服务限流桶最大条目数，防高基数伪造调用方 Key 触发 OOM。
const MAX_TOOL_BUCKETS: u64 = 4096;
/// 空闲限流桶的自动过期回收时长。
const TOOL_BUCKET_IDLE_TTL: Duration = Duration::from_secs(300);

/// MCP 工具治理按需读取请求头与链路追踪 ID 的只读视图。
///
/// # 设计原理（Why）
/// 在聚合入口分发 `tools/call` 之前尚未确定目标服务及其声明的 `role_header` / `caller_header`。
/// 通过只读视图将请求头读取推迟到目标服务定位之后：
/// - 严格仅读取目标服务声明的自定义头，彻底消除缺失自定义头时回退默认头导致的 RBAC 绕过；
/// - `initialize` / `ping` / `tools/list` 等非 `tools/call` 方法完全跳过头解析与全服务遍历；
/// - 角色解析直接流式比对借用切片，热路径零 `Vec<String>` 分配。
pub trait McpCallerView {
    /// 按头名（大小写不敏感）读取原始请求头值。
    fn header(&self, name: &str) -> Option<&str>;

    /// 返回当前请求关联的 W3C `trace_id`（若启用链路追踪）。
    fn trace_id(&self) -> Option<&str> {
        None
    }
}

/// 空调用方视图（无任何请求头与追踪 ID），供默认分发路径与单元测试复用。
#[derive(Debug, Clone, Copy, Default)]
pub struct EmptyCallerView;

impl McpCallerView for EmptyCallerView {
    #[inline]
    fn header(&self, _name: &str) -> Option<&str> {
        None
    }
}

/// 基于内存键值表构造的调用方上下文（实现 [`McpCallerView`]），便于单元测试与离线校验。
#[derive(Debug, Clone, Default)]
pub struct McpCallerContext {
    /// 请求头键值表（按头名大小写不敏感精确匹配，绝不跨头回退）。
    headers: Vec<(String, String)>,
    /// 关联的 W3C `trace_id`（32 位十六进制字符串）。
    trace_id: Option<String>,
}

impl McpCallerContext {
    /// 创建空调用方上下文。
    pub fn new() -> Self {
        Self::default()
    }

    /// 附加一条请求头（链式构造）。
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// 设置关联的 W3C `trace_id`（链式构造）。
    pub fn with_trace_id(mut self, trace_id: impl Into<String>) -> Self {
        self.trace_id = Some(trace_id.into());
        self
    }
}

impl McpCallerView for McpCallerContext {
    fn header(&self, name: &str) -> Option<&str> {
        let target = name.trim();
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(target))
            .map(|(_, v)| v.as_str())
    }

    fn trace_id(&self) -> Option<&str> {
        self.trace_id.as_deref()
    }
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
    allowed_roles: Vec<Box<str>>,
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

/// 基于 `mini_moka` W-TinyLFU 自动驱逐与 64 分片冷启动锁的有界令牌桶表。
///
/// # 设计原理（Why）
/// - 相比无淘汰上限的 `DashMap`（打满后永久拒绝所有新调用方形成自毁 DoS），`mini_moka` 在达到
///   `MAX_TOOL_BUCKETS` 时自动 O(1) 驱逐冷桶并支持空闲 TTL 回收；
/// - 64 分片互斥锁仅保护冷启动未命中创建路径，消除并发首建 TOCTOU 竞态；
/// - 复用线程本地 `String` 缓冲区构造查询键，热路径命中零堆分配。
struct BoundedToolBuckets {
    cache: Cache<String, Arc<Mutex<TokenBucket>>>,
    init_locks: Box<[Mutex<()>; 64]>,
    hasher: RandomState,
}

impl std::fmt::Debug for BoundedToolBuckets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundedToolBuckets")
            .field("entry_count", &self.cache.entry_count())
            .finish()
    }
}

impl BoundedToolBuckets {
    fn new(max_capacity: u64) -> Self {
        Self {
            cache: Cache::builder()
                .max_capacity(max_capacity)
                .time_to_idle(TOOL_BUCKET_IDLE_TTL)
                .build(),
            init_locks: Box::new(std::array::from_fn(|_| Mutex::new(()))),
            hasher: RandomState::new(),
        }
    }

    fn try_acquire(
        &self,
        rule_idx: usize,
        tool_name: &str,
        caller_id: Option<&str>,
        capacity: f64,
        refill_per_sec: f64,
    ) -> bool {
        thread_local! {
            static BUCKET_KEY_BUF: std::cell::RefCell<String> =
                const { std::cell::RefCell::new(String::new()) };
        }
        let now = Instant::now();
        let bucket = BUCKET_KEY_BUF.with(|buf| {
            let mut key = buf.borrow_mut();
            key.clear();
            let _ = write!(key, "{rule_idx}:{tool_name}");
            if let Some(caller) = caller_id {
                key.push(':');
                key.push_str(caller);
            }
            if let Some(existing) = self.cache.get(&*key) {
                return existing;
            }
            let shard = (self.hasher.hash_one(key.as_str()) as usize) & 63;
            let _guard = self.init_locks[shard].lock();
            if let Some(existing) = self.cache.get(&*key) {
                return existing;
            }
            let created = Arc::new(Mutex::new(TokenBucket {
                tokens: capacity,
                last_refill: now,
            }));
            self.cache.insert(key.clone(), Arc::clone(&created));
            created
        });

        let mut entry = bucket.lock();
        let elapsed = now
            .saturating_duration_since(entry.last_refill)
            .as_secs_f64();
        entry.tokens = (entry.tokens + elapsed * refill_per_sec).min(capacity);
        entry.last_refill = now;
        if entry.tokens >= 1.0 {
            entry.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// 单个 MCP 服务的工具级治理引擎。
#[derive(Debug)]
pub struct McpToolGovernor {
    source_config: McpToolGovernanceConfig,
    role_header: String,
    caller_header: String,
    rbac_rules: Vec<CompiledRbacRule>,
    rate_limit_rules: Vec<CompiledRateLimitRule>,
    buckets: BoundedToolBuckets,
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
        Self::from_config_with_capacity(cfg, MAX_TOOL_BUCKETS)
    }

    fn from_config_with_capacity(cfg: &McpToolGovernanceConfig, max_buckets: u64) -> Self {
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
            source_config: cfg.clone(),
            role_header: cfg.role_header.trim().to_string(),
            caller_header: cfg.caller_header.trim().to_string(),
            rbac_rules,
            rate_limit_rules,
            buckets: BoundedToolBuckets::new(max_buckets),
            audit_enabled: cfg.audit_enabled,
        }
    }

    /// 判断当前治理引擎是否与指定配置等价，供快照热重载复用原实例并保留限流桶状态。
    #[inline]
    pub fn matches_config(&self, cfg: &McpToolGovernanceConfig) -> bool {
        &self.source_config == cfg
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
    ///
    /// # Errors
    /// 当调用方缺少所需角色时返回 [`ToolGovernanceDenied::Forbidden`]，
    /// 触发令牌桶限流时返回 [`ToolGovernanceDenied::RateLimited`]。
    pub fn evaluate_call<V: McpCallerView + ?Sized>(
        &self,
        service_id: &str,
        tool_name: &str,
        caller: &V,
    ) -> Result<(), ToolGovernanceDenied> {
        let caller_id = caller
            .header(&self.caller_header)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("anonymous");
        let trace_id = caller.trace_id().unwrap_or("-");

        // 1. RBAC 权限校验（严格按本服务配置的 role_header 读取，命中首条匹配规则即生效）
        if !self.rbac_rules.is_empty() {
            let raw_roles = caller.header(&self.role_header);
            for rule in &self.rbac_rules {
                if rule.pattern.matches(tool_name) {
                    let allowed = raw_roles.is_some_and(|raw| {
                        raw.split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .any(|role| {
                                rule.allowed_roles
                                    .iter()
                                    .any(|allowed| allowed.eq_ignore_ascii_case(role))
                            })
                    });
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

        // 2. 工具级令牌桶限流（命中首条匹配规则即生效，热路径借用线程本地键缓冲零分配）
        for (rule_idx, rule) in self.rate_limit_rules.iter().enumerate() {
            if !rule.pattern.matches(tool_name) {
                continue;
            }
            let per_caller_id = rule.per_caller.then_some(caller_id);
            if !self.buckets.try_acquire(
                rule_idx,
                tool_name,
                per_caller_id,
                rule.capacity,
                rule.refill_per_sec,
            ) {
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
            log::debug!(
                "MCP 工具调用审计[放行]: service={}, tool={}, caller={}, trace_id={}",
                service_id,
                tool_name,
                caller_id,
                trace_id
            );
        }
        Ok(())
    }
}

fn compile_rbac_rule(rule: &McpToolRbacRule) -> CompiledRbacRule {
    let mut seen = HashSet::new();
    let allowed_roles = rule
        .allowed_roles
        .iter()
        .map(|r| r.trim().to_ascii_lowercase())
        .filter(|r| !r.is_empty() && seen.insert(r.clone()))
        .map(String::into_boxed_str)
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

        let reader = McpCallerContext::new()
            .with_header("X-Mcp-Role", "Reader")
            .with_header("X-Mcp-Caller", "alice")
            .with_trace_id("0123456789abcdef0123456789abcdef");
        assert!(gov.evaluate_call("orders", "get_order", &reader).is_ok());
        assert!(matches!(
            gov.evaluate_call("orders", "delete_order", &reader),
            Err(ToolGovernanceDenied::Forbidden(_))
        ));

        let admin = McpCallerContext::new()
            .with_header("X-Mcp-Role", "admin")
            .with_header("X-Mcp-Caller", "bob");
        assert!(gov.evaluate_call("orders", "delete_order", &admin).is_ok());
    }

    #[test]
    fn custom_role_header_does_not_fallback_to_default_header() {
        let cfg = McpToolGovernanceConfig {
            role_header: "X-Internal-Role".to_string(),
            caller_header: "X-Internal-Caller".to_string(),
            rbac: vec![McpToolRbacRule {
                tool_pattern: "*".to_string(),
                allowed_roles: vec!["admin".to_string()],
            }],
            ..Default::default()
        };
        let gov = McpToolGovernor::from_config(&cfg);

        // 仅携带默认 X-Mcp-Role 而缺失自定义 X-Internal-Role 时必须拒绝，防止聚合入口 RBAC 绕过
        let spoofed = McpCallerContext::new()
            .with_header("X-Mcp-Role", "admin")
            .with_header("X-Mcp-Caller", "attacker");
        assert!(matches!(
            gov.evaluate_call("orders", "delete_order", &spoofed),
            Err(ToolGovernanceDenied::Forbidden(_))
        ));

        // 正确携带自定义头时放行
        let trusted = McpCallerContext::new()
            .with_header("x-internal-role", "reader, ADMIN")
            .with_header("x-internal-caller", "svc-a");
        assert!(
            gov.evaluate_call("orders", "delete_order", &trusted)
                .is_ok()
        );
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
        let alice = McpCallerContext::new().with_header("X-Mcp-Caller", "alice");
        let bob = McpCallerContext::new().with_header("X-Mcp-Caller", "bob");

        assert!(gov.evaluate_call("pay", "pay_create", &alice).is_ok());
        assert!(gov.evaluate_call("pay", "pay_create", &alice).is_ok());
        assert!(matches!(
            gov.evaluate_call("pay", "pay_create", &alice),
            Err(ToolGovernanceDenied::RateLimited(_))
        ));
        // 独立调用方拥有独立配额
        assert!(gov.evaluate_call("pay", "pay_create", &bob).is_ok());
    }

    #[test]
    fn bounded_buckets_evict_instead_of_permanently_denying_new_callers() {
        let cfg = McpToolGovernanceConfig {
            rate_limits: vec![McpToolRateLimitRule {
                tool_pattern: "*".to_string(),
                capacity: 2,
                refill_per_sec: 1,
                per_caller: true,
            }],
            ..Default::default()
        };
        let gov = McpToolGovernor::from_config_with_capacity(&cfg, 8);
        // 模拟超出桶容量上限的高基数调用方流量，新合法调用方不得被永久拒绝
        for idx in 0..32 {
            let caller =
                McpCallerContext::new().with_header("X-Mcp-Caller", format!("caller-{idx}"));
            assert!(
                gov.evaluate_call("svc", "tool_a", &caller).is_ok(),
                "达到桶容量上限时应由 W-TinyLFU 自动驱逐冷桶，不得永久拒绝新调用方 caller-{idx}"
            );
        }
    }
}
