use crate::context::PluginCtx;
use crate::traits::{GatewayPlugin, GatewayPluginWithConfig, PluginPhases};
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::modules::http::compression::ResponseCompression;
use pingora::protocols::http::compression::Algorithm;
use pingora::proxy::Session;
use serde::Deserialize;
use std::sync::{Arc, OnceLock};

fn default_algorithms() -> Vec<CompressionAlgo> {
    vec![
        CompressionAlgo::Brotli,
        CompressionAlgo::Zstd,
        CompressionAlgo::Gzip,
    ]
}

fn default_1024() -> usize {
    1024 // 默认 1KB
}

fn default_4() -> u32 {
    4
}

fn default_compressible_types() -> Vec<String> {
    vec![
        "text/".to_string(),
        "application/json".to_string(),
        "application/xml".to_string(),
        "application/javascript".to_string(),
        "application/wasm".to_string(),
        "image/svg+xml".to_string(),
    ]
}

/// 支持的压缩算法
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum CompressionAlgo {
    Gzip,
    Brotli,
    Zstd,
}

impl CompressionAlgo {
    pub fn encoding_name(&self) -> &'static str {
        match self {
            CompressionAlgo::Gzip => "gzip",
            CompressionAlgo::Brotli => "br",
            CompressionAlgo::Zstd => "zstd",
        }
    }

    #[inline]
    fn to_pingora_algo(self) -> Algorithm {
        match self {
            CompressionAlgo::Gzip => Algorithm::Gzip,
            CompressionAlgo::Brotli => Algorithm::Brotli,
            CompressionAlgo::Zstd => Algorithm::Zstd,
        }
    }
}

/// 响应压缩插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct CompressionConfig {
    /// 启用的压缩算法及优先级（从高到低），默认 ["Brotli", "Zstd", "Gzip"]
    #[serde(default = "default_algorithms")]
    pub algorithms: Vec<CompressionAlgo>,
    /// 最小压缩阈值（字节），响应体小于此值不压缩，默认 1024
    #[serde(default = "default_1024")]
    pub min_length: usize,
    /// 可压缩的 Content-Type 前缀列表
    #[serde(default = "default_compressible_types")]
    pub content_types: Vec<String>,
    /// 压缩级别（1-9 或算法特定），默认 4
    #[serde(default = "default_4")]
    pub level: u32,
}

/// 响应压缩插件：根据客户端 Accept-Encoding 协商并配置 Pingora 原生下游流式压缩模块。
///
/// 通过 `session.downstream_modules_ctx.get_mut::<ResponseCompression>()` 动态调整压缩算法与等级，
/// 由 Pingora 原生模块在流式下行路径完成压缩与头改写，不在同步 `response_body_filter` 中阻塞线程。
pub struct CompressionPlugin {
    algorithms: Vec<CompressionAlgo>,
    min_length: usize,
    content_types: Vec<String>,
    level: u32,
}

impl CompressionPlugin {
    pub fn new(config: CompressionConfig) -> anyhow::Result<Self> {
        if config.algorithms.is_empty() {
            return Err(anyhow::anyhow!("algorithms 列表不能为空"));
        }

        Ok(Self {
            algorithms: config.algorithms,
            min_length: config.min_length,
            content_types: config.content_types,
            level: config.level,
        })
    }

    /// 根据客户端 Accept-Encoding 的 q 权重与配置优先级协商算法。
    ///
    /// q 权重优先；q 相同时按配置中的算法顺序选择。编码名与 q 参数均使用
    /// ASCII 大小写无关比较，避免每请求构造小写字符串。
    pub fn negotiate_algorithm(&self, accept_encoding: Option<&str>) -> Option<CompressionAlgo> {
        let ae = accept_encoding?;
        let mut qualities: [Option<f32>; 3] = [None; 3];

        for item in ae.split(',') {
            let mut parts = item.split(';');
            let encoding = parts.next()?.trim();
            let index = if encoding.eq_ignore_ascii_case("gzip") {
                0
            } else if encoding.eq_ignore_ascii_case("br") {
                1
            } else if encoding.eq_ignore_ascii_case("zstd") {
                2
            } else {
                continue;
            };
            let mut q = 1.0f32;
            for param in parts {
                let p = param.trim();
                if p.len() >= 2
                    && p.get(..2)
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("q="))
                {
                    q = p[2..].trim().parse::<f32>().unwrap_or(0.0).clamp(0.0, 1.0);
                }
            }
            if q > 0.0 {
                qualities[index] = Some(qualities[index].map_or(q, |old| old.max(q)));
            }
        }

        let mut chosen = None;
        let mut best_q = 0.0f32;
        for algorithm in &self.algorithms {
            let index = match algorithm {
                CompressionAlgo::Gzip => 0,
                CompressionAlgo::Brotli => 1,
                CompressionAlgo::Zstd => 2,
            };
            if let Some(q) = qualities[index]
                && q > best_q
            {
                best_q = q;
                chosen = Some(*algorithm);
            }
        }
        chosen
    }

    /// 检查 Content-Type 是否属于可压缩类型（ASCII 大小写无关，零分配）。
    fn is_compressible_content_type(&self, content_type: &str) -> bool {
        let mime = content_type.split(';').next().unwrap_or("").trim();
        if mime.eq_ignore_ascii_case("text/event-stream") {
            return false;
        }
        self.content_types.iter().any(|allowed| {
            mime.get(..allowed.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(allowed))
        })
    }
}
impl GatewayPlugin for CompressionPlugin {
    fn name(&self) -> &'static str {
        "Compression"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::RESPONSE_FILTER
    }

    fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        _ctx: &mut PluginCtx,
    ) -> crate::PluginResult<()> {
        let chosen = if self.should_compress(session, upstream_response) {
            let accept_encoding = session
                .req_header()
                .headers
                .get(http::header::ACCEPT_ENCODING)
                .and_then(|v| v.to_str().ok());
            self.negotiate_algorithm(accept_encoding)
        } else {
            None
        };
        let safe_level = self.level.clamp(1, 6);

        if let Some(compression) = session
            .downstream_modules_ctx
            .get_mut::<ResponseCompression>()
        {
            apply_negotiated_compression(compression, chosen, safe_level);
        }

        Ok(())
    }
}

static SYNTH_REQ_GZIP: OnceLock<Option<RequestHeader>> = OnceLock::new();
static SYNTH_REQ_BROTLI: OnceLock<Option<RequestHeader>> = OnceLock::new();
static SYNTH_REQ_ZSTD: OnceLock<Option<RequestHeader>> = OnceLock::new();

/// 构造并缓存仅包含单个协商算法 `Accept-Encoding` 的只读请求头，消除压缩热路径堆分配。
fn synthetic_accept_encoding_request(algo: CompressionAlgo) -> Option<&'static RequestHeader> {
    let slot = match algo {
        CompressionAlgo::Gzip => &SYNTH_REQ_GZIP,
        CompressionAlgo::Brotli => &SYNTH_REQ_BROTLI,
        CompressionAlgo::Zstd => &SYNTH_REQ_ZSTD,
    };
    slot.get_or_init(|| {
        let mut req = RequestHeader::build("GET", b"/", Some(1)).ok()?;
        req.insert_header(http::header::ACCEPT_ENCODING, algo.encoding_name())
            .ok()?;
        Some(req)
    })
    .as_ref()
}

/// 将协商完成的压缩算法与等级同步写入 Pingora 原生下游压缩模块。
///
/// # 设计原理（Why）
/// Pingora 默认通过 `ResponseCompressionBuilder::enable(0)` 初始化每请求上下文（全算法等级为 0），
/// 导致请求头阶段的 `ResponseCompressionCtx::request_filter` 因 `!is_enabled()` 直接早退而未解析
/// `Accept-Encoding`；同时 Pingora 在响应阶段直接选取 `accept_encoding[0]` 而无视插件白名单与 `q`
/// 权重，因此必须在此处开启目标算法等级后，以协商出的单一算法请求头补调 `request_filter`。
fn apply_negotiated_compression(
    compression: &mut ResponseCompression,
    chosen: Option<CompressionAlgo>,
    level: u32,
) {
    compression.adjust_level(0);
    if let Some(algo) = chosen {
        compression.adjust_algorithm_level(algo.to_pingora_algo(), level);
        if compression.is_header_phase()
            && let Some(req) = synthetic_accept_encoding_request(algo)
        {
            compression.request_filter(req);
        }
    }
}

impl CompressionPlugin {
    /// 判断当前响应是否满足动态压缩前置条件。
    fn should_compress(&self, session: &Session, upstream_response: &ResponseHeader) -> bool {
        if session.req_header().method == http::Method::HEAD {
            return false;
        }
        let status = upstream_response.status.as_u16();
        if status == 101 || status == 204 || status == 304 || status == 206 {
            return false;
        }
        if upstream_response
            .headers
            .get(http::header::CONTENT_ENCODING)
            .is_some()
        {
            return false;
        }
        let content_type = upstream_response
            .headers
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if !self.is_compressible_content_type(content_type) {
            return false;
        }
        if let Some(content_length) = upstream_response
            .headers
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok())
            && content_length < self.min_length
        {
            return false;
        }
        true
    }
}

impl GatewayPluginWithConfig for CompressionPlugin {
    type Config = CompressionConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        if config.algorithms.is_empty() {
            return Err(anyhow::anyhow!("algorithms 列表不能为空").into());
        }
        Ok(())
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(
    CompressionPlugin,
    "Compression",
    "响应动态压缩 (Compression)",
    "根据客户端 Accept-Encoding 请求头，对上游文本响应体动态执行 Gzip/Brotli/Zstd 压缩，节省网络带宽。",
    "traffic"
);

#[cfg(test)]
mod tests;
