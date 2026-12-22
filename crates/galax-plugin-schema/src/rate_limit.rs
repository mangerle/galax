//! RateLimit 插件配置类型、展示元数据与纯配置校验模块。

use http::header::HeaderName;
use serde::Deserialize;

use crate::ip_pattern::{IpPattern, parse_trusted_proxies};
use crate::{PluginMeta, parse_header_name, parse_plugin_config};

/// RateLimit 插件展示元数据。
pub const META: PluginMeta = PluginMeta {
    name: "RateLimit",
    title: "限流保护 (RateLimit)",
    description: "基于令牌桶与滑动窗口算法限流，支持客户端 IP 或请求头细粒度频次限流。",
    category: "traffic",
};

/// 限流算法配置规格。
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum AlgorithmSpec {
    /// 令牌桶:以恒定速率补充令牌,允许突发,长期平均速率受限。
    TokenBucket {
        /// 桶容量,即允许积压的最大令牌数(瞬时可放行的突发请求数)。
        capacity: u32,
        /// 每秒补充的令牌数(长期平均允许的 QPS)。
        refill_rate: u32,
    },
    /// 滑动窗口:在指定时间窗口内最多允许 N 个请求,无窗口边界突刺。
    ///
    /// 注意：单机模式采用 16 子桶精确环形窗口；Redis 分布式模式采用 O(1) 内存双窗口加权计数器近似实现。
    /// 两者在突发边界与 `Retry-After` 估算上存在轻微差异。
    SlidingWindow {
        /// 窗口时长(毫秒)。
        window_ms: u64,
        /// 窗口内允许通过的最大请求数。
        max_requests: u32,
    },
}

/// 限流插件配置。
#[derive(Deserialize)]
pub struct RateLimitConfig {
    /// 限流算法及其参数。
    pub algorithm: AlgorithmSpec,
    /// 限流 key 维度,决定「按什么区分请求方分别计数」。
    ///
    /// 留空(默认 `None`)表示**不区分请求方**,所有命中本插件的请求共用一个桶;
    /// 此时限流的「作用范围」由插件挂载位置决定:
    /// - 挂**路由插件** → 本路由总量限流(保护单个下游服务);
    /// - 挂**全局插件** → 全网关总量限流(保护网关整体容量)。
    ///
    /// 配置为 `Ip` / `Header` 时按对应维度分别计数(防滥用 / 公平性)。
    /// key 维度与挂载位置正交,可组合,如「路由插件 + Ip」= 本路由内每 IP 限额。
    #[serde(default)]
    pub key: Option<KeySpec>,
    /// 限流状态后端存储（默认单机内存 `Local`；多副本集群统一配额可切至 `Redis`）。
    #[serde(default)]
    pub storage: RateLimitStorage,
    /// 流控效果（默认快速失败 `reject`；支持冷启动预热 `warm_up` 与有界匀速排队 `queueing`）。
    #[serde(default)]
    pub behavior: RateLimitBehavior,
    /// 被限流时返回的 HTTP 状态码,默认 429 Too Many Requests。
    #[serde(default = "default_rejected_status")]
    pub rejected_status: u16,
    /// 被限流时返回的响应体内容(JSON 字符串)。
    #[serde(default = "default_rejected_message")]
    pub rejected_message: String,
}

/// 流控效果（超限或冷启动时的流量整形策略）。
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RateLimitBehavior {
    /// 快速失败（默认）：超限立刻返回 `rejected_status` 与 `Retry-After`。
    #[default]
    Reject,
    /// 冷启动预热（仅适用于 `TokenBucket`）：从 `refill_rate / cold_factor` 速率起步，
    /// 在 `warm_up_secs` 内平滑线性爬升至满额 `refill_rate`，保护冷启动下游。
    WarmUp {
        /// 预热窗口时长（秒，范围 `1..=3600`）。
        warm_up_secs: u64,
        /// 冷启动冷却因子（范围 `2..=100`，默认 `3` 表示初始速率为满额速率的 1/3）。
        #[serde(default = "default_cold_factor")]
        cold_factor: u32,
    },
    /// 有界匀速排队（仅适用于 `TokenBucket`）：通过 GCRA 预留未来发包时间槽并异步等待；
    /// 等待时长超过 `max_wait_ms` 或并发等待数达到 `max_waiting` 时立即快速失败。
    Queueing {
        /// 单请求允许的最大排队等待时长（毫秒，范围 `1..=30000`）。
        max_wait_ms: u64,
        /// 单个插件实例允许的并发等待请求数硬上限（范围 `1..=65536`，防 OOM / FD 耗尽）。
        max_waiting: u32,
    },
}

const fn default_cold_factor() -> u32 {
    3
}

/// 限流后端存储策略。
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RateLimitStorage {
    /// 单机内存态（默认，零网络开销）。
    #[default]
    Local,
    /// Redis 分布式集群协同限流（支持精确 Lua 与批量预支配额两种模式）。
    Redis {
        /// 限流规则命名空间前缀（区分不同路由/全局规则，避免键冲突；默认 `"default"`）。
        #[serde(default = "default_redis_namespace")]
        namespace: String,
        /// 单次 Redis 命令超时上限（毫秒，默认 `30`，范围 `1..=5000`）。
        #[serde(default = "default_redis_timeout_ms")]
        timeout_ms: u64,
        /// Redis 故障或超时时的降级策略（默认 `fallback_local`）。
        #[serde(default)]
        failure_policy: RedisFailurePolicy,
        /// 分布式执行模式（默认 `exact`）。
        #[serde(default)]
        mode: RedisRateLimitMode,
    },
}

/// Redis 故障或超时降级策略。
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RedisFailurePolicy {
    /// 自动回退为当前网关节点的本地内存限流（推荐默认，兼顾可用性与防雪崩）。
    #[default]
    FallbackLocal,
    /// 故障放行（优先保证业务可用）。
    FailOpen,
    /// 故障拒绝（强安全边界场景）。
    FailClosed,
}

/// 分布式限流执行模式。
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RedisRateLimitMode {
    /// 精确模式：每次请求通过原子 Lua 脚本（`EVALSHA`）在 Redis 实时扣减。
    #[default]
    Exact,
    /// 批量预支配额模式：每次向 Redis 批量申请 `batch_size` 个令牌并在本地原子扣减，
    /// 可将高 QPS 场景的 Redis 调用量降低 1~2 个数量级。
    Batch {
        /// 单次向 Redis 预支的配额数量（范围 `2..=10000`）。
        batch_size: u64,
    },
}

fn default_redis_namespace() -> String {
    "default".to_string()
}

const fn default_redis_timeout_ms() -> u64 {
    30
}

/// 被限流时默认返回的 HTTP 状态码。
pub fn default_rejected_status() -> u16 {
    429
}

/// 被限流时默认返回的响应体内容。
pub fn default_rejected_message() -> String {
    "{\"error\": \"Too Many Requests\", \"message\": \"请求过于频繁,请稍后再试\"}".to_string()
}

/// 限流 key 维度规格。决定「按什么维度区分请求方,分别计数」。
///
/// 采用枚举而非 trait object:key 提取逻辑轻量,枚举零开销且配置序列化自然。
///
/// **「作用范围」(本路由 / 整个网关)不由 key 表达**,而由插件挂载位置
/// (全局插件 / 路由插件)决定,二者正交。若要「所有命中本插件的请求共用一个桶」
/// (即路由总量或网关总量限流),将 [`RateLimitConfig`] 的 `key` 留空(默认 `None`)即可,
/// 无需也无法通过本枚举表达。
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(tag = "type")]
pub enum KeySpec {
    /// 按客户端 IP 限流。
    ///
    /// 默认使用 TCP 直连地址(不可伪造);仅当 `trust_x_forwarded_for: true` 且
    /// 直连对端命中 `trusted_proxies` 可信代理列表时,才从 `X-Forwarded-For`
    /// 右向左跳过受信代理取首个非受信 IP,缺失时回退 `X-Real-IP`——否则客户端
    /// 可伪造这些头绕过限流,并对每个伪 IP 各取一个满桶。
    Ip {
        /// 是否信任 `X-Forwarded-For` / `X-Real-IP` 代理头(默认 false)。
        #[serde(default)]
        trust_x_forwarded_for: bool,
        /// 可信反向代理 IP/CIDR 列表；开启 `trust_x_forwarded_for` 时必填且非空。
        #[serde(default)]
        trusted_proxies: Vec<String>,
    },
    /// 按指定请求头的值限流(如 `X-User-Id`)。
    Header {
        /// 请求头名称
        name: String,
    },
    /// 按 CEL 风格值表达式动态提取限流 Key（如 `concat(request.header["X-Tenant"], ":", request.path)`）。
    Expr {
        /// 值提取表达式
        expr: String,
    },
}

/// 构建期预编译后的限流 Key 提取规格,消除热路径 `HeaderName` 字符串查找与校验开销。
#[derive(Debug, Clone)]
pub enum CompiledKeySpec {
    Ip {
        trust_x_forwarded_for: bool,
        trusted_proxies: Vec<IpPattern>,
    },
    Header {
        name: HeaderName,
    },
    Expr {
        expr: galax_model::ValueExpr,
    },
}

impl KeySpec {
    /// 校验配置期 Key 规格并在构造期预编译 HTTP 请求头名或动态值表达式。
    ///
    /// # Errors
    /// `Header` 维度的 `name` 不是合法 HTTP 头名，或 `Expr` 表达式非法时返回中文错误。
    pub fn compile(&self) -> anyhow::Result<CompiledKeySpec> {
        match self {
            KeySpec::Ip {
                trust_x_forwarded_for,
                trusted_proxies,
            } => Ok(CompiledKeySpec::Ip {
                trust_x_forwarded_for: *trust_x_forwarded_for,
                trusted_proxies: parse_trusted_proxies(*trust_x_forwarded_for, trusted_proxies)?,
            }),
            KeySpec::Header { name } => {
                let header_name = parse_header_name(name, "限流 key.header.name")?;
                Ok(CompiledKeySpec::Header { name: header_name })
            }
            KeySpec::Expr { expr } => {
                let compiled = galax_model::compile_value_expr_for_phase(
                    expr,
                    galax_model::ExprPhase::Request,
                )
                .map_err(|err| anyhow::anyhow!("限流 key.expr 表达式非法: {err}"))?;
                Ok(CompiledKeySpec::Expr { expr: compiled })
            }
        }
    }
}

impl CompiledKeySpec {
    /// 返回 key 维度的可读标签,用于日志。
    pub fn label(&self) -> &'static str {
        match self {
            CompiledKeySpec::Ip { .. } => "ip",
            CompiledKeySpec::Header { .. } => "header",
            CompiledKeySpec::Expr { .. } => "expr",
        }
    }
}

/// 校验限流算法参数语义合法性（供配置预检与运行期模板构建共用）。
///
/// # Errors
/// 算法参数为 0 时返回中文错误。
pub fn validate_algorithm_spec(spec: &AlgorithmSpec) -> anyhow::Result<()> {
    match spec {
        AlgorithmSpec::TokenBucket {
            capacity,
            refill_rate,
        } => {
            if *capacity == 0 {
                anyhow::bail!("令牌桶 capacity 必须大于 0");
            }
            if *refill_rate == 0 {
                anyhow::bail!("令牌桶 refill_rate 必须大于 0");
            }
        }
        AlgorithmSpec::SlidingWindow {
            window_ms,
            max_requests,
        } => {
            if *window_ms == 0 {
                anyhow::bail!("滑动窗口 window_ms 必须大于 0");
            }
            if *max_requests == 0 {
                anyhow::bail!("滑动窗口 max_requests 必须大于 0");
            }
        }
    }
    Ok(())
}

/// 校验限流插件配置语义合法性。
///
/// # Errors
/// 状态码越界、限流 key 头名非法或算法参数为 0 时返回中文错误。
pub fn validate_rate_limit_config(config: &RateLimitConfig) -> anyhow::Result<()> {
    if !(300..600).contains(&config.rejected_status) {
        anyhow::bail!(
            "限流插件配置无效: rejected_status({}) 必须在 300..=599 范围内,\
             2xx 会被客户端当作成功、1xx 无响应体语义",
            config.rejected_status
        );
    }
    if let Some(key) = &config.key {
        let _ = key.compile()?;
    }
    validate_storage_spec(&config.storage)?;
    validate_algorithm_spec(&config.algorithm)?;
    validate_behavior_spec(&config.behavior, &config.algorithm, &config.storage)
}

/// 校验流控效果参数及与算法、存储模式的组合合法性。
///
/// # Errors
/// 预热/排队参数越界、与非令牌桶算法混用，或与 Redis 批量预支模式混用时返回中文错误。
pub fn validate_behavior_spec(
    behavior: &RateLimitBehavior,
    algorithm: &AlgorithmSpec,
    storage: &RateLimitStorage,
) -> anyhow::Result<()> {
    match behavior {
        RateLimitBehavior::Reject => Ok(()),
        RateLimitBehavior::WarmUp {
            warm_up_secs,
            cold_factor,
        } => {
            if !matches!(algorithm, AlgorithmSpec::TokenBucket { .. }) {
                anyhow::bail!("WarmUp 预热流控仅支持 TokenBucket 算法");
            }
            if matches!(
                storage,
                RateLimitStorage::Redis {
                    mode: RedisRateLimitMode::Batch { .. },
                    ..
                }
            ) {
                anyhow::bail!("WarmUp 预热流控不支持 Redis batch 批量预支模式，请改用 exact 模式");
            }
            if !(1..=3600).contains(warm_up_secs) {
                anyhow::bail!("WarmUp warm_up_secs ({warm_up_secs}) 必须在 1..=3600 秒范围内");
            }
            if !(2..=100).contains(cold_factor) {
                anyhow::bail!("WarmUp cold_factor ({cold_factor}) 必须在 2..=100 范围内");
            }
            Ok(())
        }
        RateLimitBehavior::Queueing {
            max_wait_ms,
            max_waiting,
        } => {
            if !matches!(algorithm, AlgorithmSpec::TokenBucket { .. }) {
                anyhow::bail!("Queueing 匀速排队流控仅支持 TokenBucket 算法");
            }
            if matches!(
                storage,
                RateLimitStorage::Redis {
                    mode: RedisRateLimitMode::Batch { .. },
                    ..
                }
            ) {
                anyhow::bail!(
                    "Queueing 匀速排队流控不支持 Redis batch 批量预支模式，请改用 exact 模式"
                );
            }
            if !(1..=30_000).contains(max_wait_ms) {
                anyhow::bail!("Queueing max_wait_ms ({max_wait_ms}) 必须在 1..=30000 毫秒范围内");
            }
            if !(1..=65_536).contains(max_waiting) {
                anyhow::bail!("Queueing max_waiting ({max_waiting}) 必须在 1..=65536 范围内");
            }
            Ok(())
        }
    }
}

/// 校验限流存储后端配置合法性。
///
/// # Errors
/// Redis 命名空间为空或超长、超时越界或批量预支大小非法时返回中文错误。
pub fn validate_storage_spec(storage: &RateLimitStorage) -> anyhow::Result<()> {
    match storage {
        RateLimitStorage::Local => Ok(()),
        RateLimitStorage::Redis {
            namespace,
            timeout_ms,
            mode,
            ..
        } => {
            if namespace.trim().is_empty() || namespace.len() > 64 {
                anyhow::bail!("Redis 限流 namespace 长度必须在 1..=64 字节范围内");
            }
            if *timeout_ms == 0 || *timeout_ms > 5000 {
                anyhow::bail!("Redis 限流 timeout_ms ({timeout_ms}) 必须在 1..=5000 范围内");
            }
            if let RedisRateLimitMode::Batch { batch_size } = mode
                && !(2..=10_000).contains(batch_size)
            {
                anyhow::bail!("Redis 批量限流 batch_size ({batch_size}) 必须在 2..=10000 范围内");
            }
            Ok(())
        }
    }
}

/// 从 JSON 参数解析并校验 RateLimit 插件配置。
///
/// # Errors
/// JSON 结构不符合配置 Schema 或语义校验失败时返回中文错误。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: RateLimitConfig = parse_plugin_config(args)?;
    validate_rate_limit_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
