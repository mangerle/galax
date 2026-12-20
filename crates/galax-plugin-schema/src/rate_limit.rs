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
    /// 被限流时返回的 HTTP 状态码,默认 429 Too Many Requests。
    #[serde(default = "default_rejected_status")]
    pub rejected_status: u16,
    /// 被限流时返回的响应体内容(JSON 字符串)。
    #[serde(default = "default_rejected_message")]
    pub rejected_message: String,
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
    validate_algorithm_spec(&config.algorithm)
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
