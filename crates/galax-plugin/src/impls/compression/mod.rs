use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use http::Version;
use http::header::{
    ACCEPT_ENCODING, ACCEPT_RANGES, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, ETAG,
    HeaderValue, TRANSFER_ENCODING, VARY,
};
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::modules::http::compression::ResponseCompression;
use pingora::protocols::http::compression::Algorithm;
use pingora::proxy::Session;

use crate::context::PluginCtx;
use crate::traits::{GatewayPlugin, GatewayPluginWithConfig, PluginPhases, ResponseBodyAction};

mod pool;

use pool::GzipEncoderPool;
pub(crate) use pool::GzipStreamState;

pub use galax_plugin_schema::compression::*;

/// 压缩算法配置到 Pingora 压缩模块算法枚举的映射辅助。
trait CompressionAlgoPingoraExt {
    /// 转换为 Pingora 下游压缩模块使用的算法枚举。
    fn to_pingora_algo(self) -> Algorithm;
}

impl CompressionAlgoPingoraExt for CompressionAlgo {
    #[inline]
    fn to_pingora_algo(self) -> Algorithm {
        match self {
            CompressionAlgo::Gzip => Algorithm::Gzip,
            CompressionAlgo::Brotli => Algorithm::Brotli,
            CompressionAlgo::Zstd => Algorithm::Zstd,
        }
    }
}

/// 响应压缩插件：根据客户端 `Accept-Encoding` 协商最优算法并执行流式下行压缩。
///
/// # 设计原理（Why）
/// 采用「Gzip 池化流式直压 + Brotli/Zstd 委托 Pingora 原生模块」双路径架构：
/// - **Gzip 路径**：通过插件自持的有界 [`GzipEncoderPool`] 复用 `flate2::Compress` 状态
///   （`deflateReset`），在 `response_filter` 改写响应头并挂载 [`GzipStreamState`]，在
///   `response_body_filter` 完成分片流式压缩与 RFC 1952 尾标输出，彻底消除 Pingora 原生
///   压缩模块每请求重建 ~256 KiB deflate 状态导致的 `memset` CPU 热点与 RSS 膨胀；
/// - **Brotli / Zstd 路径**：保持委托 Pingora 原生 `ResponseCompression` 模块执行。
///
/// # 代价与局限（Trade-offs）
/// - Gzip 路径会注册 `RESPONSE_BODY_FILTER` 阶段位；当路由未协商到 Gzip（如未满足
///   `min_length` 或走 Brotli/Zstd）时，`response_body_filter` 仅做一次槽位判空即透传，
///   额外开销可忽略。
pub struct CompressionPlugin {
    algorithms: Vec<CompressionAlgo>,
    min_length: usize,
    content_types: Vec<String>,
    level: u32,
    gzip_pool: Arc<GzipEncoderPool>,
}

impl CompressionPlugin {
    pub fn new(config: CompressionConfig) -> anyhow::Result<Self> {
        validate_compression_config(&config)?;
        let safe_level = config.level.clamp(1, 6);

        Ok(Self {
            algorithms: config.algorithms,
            min_length: config.min_length,
            content_types: config.content_types,
            level: safe_level,
            gzip_pool: GzipEncoderPool::new(safe_level),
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

    /// 判断当前响应是否满足动态压缩前置条件。
    fn should_compress(&self, session: &Session, upstream_response: &ResponseHeader) -> bool {
        if session.req_header().method == http::Method::HEAD {
            return false;
        }
        let status = upstream_response.status.as_u16();
        if status == 101 || status == 204 || status == 304 || status == 206 {
            return false;
        }
        if upstream_response.headers.get(CONTENT_ENCODING).is_some() {
            return false;
        }
        let content_type = upstream_response
            .headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if !self.is_compressible_content_type(content_type) {
            return false;
        }
        if let Some(content_length) = upstream_response
            .headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok())
            && content_length < self.min_length
        {
            return false;
        }
        true
    }
}

impl GatewayPlugin for CompressionPlugin {
    fn name(&self) -> &'static str {
        META.name
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::RESPONSE_FILTER | PluginPhases::RESPONSE_BODY_FILTER
    }

    fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut PluginCtx,
    ) -> crate::PluginResult<()> {
        let chosen = if self.should_compress(session, upstream_response) {
            let accept_encoding = session
                .req_header()
                .headers
                .get(ACCEPT_ENCODING)
                .and_then(|v| v.to_str().ok());
            self.negotiate_algorithm(accept_encoding)
        } else {
            None
        };

        match chosen {
            Some(CompressionAlgo::Gzip) => {
                // 明确关闭 Pingora 原生压缩模块，防止二次压缩或额外分配 deflate 状态
                if let Some(compression) = session
                    .downstream_modules_ctx
                    .get_mut::<ResponseCompression>()
                {
                    compression.adjust_level(0);
                }
                prepare_gzip_response_headers(upstream_response).map_err(|e| {
                    crate::PluginError::execution(self.name(), "response_filter", e)
                })?;
                ctx.set_state(self.gzip_pool.acquire());
            }
            other => {
                if let Some(compression) = session
                    .downstream_modules_ctx
                    .get_mut::<ResponseCompression>()
                {
                    apply_negotiated_compression(compression, other, self.level);
                }
            }
        }

        Ok(())
    }

    fn response_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut PluginCtx,
    ) -> crate::PluginResult<ResponseBodyAction> {
        let Some(state) = ctx.get_state_mut::<GzipStreamState>() else {
            return Ok(ResponseBodyAction::Continue);
        };

        let input = body.as_deref().unwrap_or(&[]);
        if input.is_empty() && !end_of_stream {
            return Ok(ResponseBodyAction::Continue);
        }

        let compressed = state
            .compress_chunk(input, end_of_stream)
            .map_err(|e| crate::PluginError::execution(self.name(), "response_body_filter", e))?;
        *body = compressed;

        if end_of_stream {
            let _ = ctx.take_state::<GzipStreamState>();
        }
        Ok(ResponseBodyAction::Continue)
    }
}

/// 按 RFC 9110 规范改写 Gzip 响应头：设置 `Content-Encoding`、`Vary`、分块传输并弱化强 `ETag`。
fn prepare_gzip_response_headers(upstream_response: &mut ResponseHeader) -> Result<(), String> {
    upstream_response
        .insert_header(CONTENT_ENCODING, HeaderValue::from_static("gzip"))
        .map_err(|e| format!("设置 Content-Encoding 头失败: {e:?}"))?;
    upstream_response.remove_header(&CONTENT_LENGTH);
    upstream_response.remove_header(&ACCEPT_RANGES);

    // 仅在 HTTP/1.1 下显式设置 Transfer-Encoding: chunked（RFC 9113 禁止 HTTP/2 携带该头）
    if upstream_response.version == Version::HTTP_11 {
        upstream_response
            .insert_header(TRANSFER_ENCODING, HeaderValue::from_static("chunked"))
            .map_err(|e| format!("设置 Transfer-Encoding 头失败: {e:?}"))?;
    }

    // 若现有 Vary 头未声明 Accept-Encoding，则追加以防代理缓存误复用
    let has_vary_ae = upstream_response
        .headers
        .get_all(&VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| {
            v.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("accept-encoding"))
        });
    if !has_vary_ae {
        upstream_response
            .append_header(VARY, HeaderValue::from_static("Accept-Encoding"))
            .map_err(|e| format!("追加 Vary 头失败: {e:?}"))?;
    }

    // 内容编码变更后强 ETag 不再代表原字节序列，按 RFC 9110 §8.8.3 转为弱 ETag
    if let Some(etag_str) = upstream_response
        .headers
        .get(&ETAG)
        .and_then(|v| v.to_str().ok())
        && !etag_str.starts_with("W/")
        && etag_str.starts_with('"')
    {
        let mut weak = String::with_capacity(etag_str.len() + 2);
        weak.push_str("W/");
        weak.push_str(etag_str);
        if let Ok(hv) = HeaderValue::from_str(&weak) {
            let _ = upstream_response.insert_header(ETAG, hv);
        }
    }

    Ok(())
}

static SYNTH_REQ_BROTLI: OnceLock<Option<RequestHeader>> = OnceLock::new();
static SYNTH_REQ_ZSTD: OnceLock<Option<RequestHeader>> = OnceLock::new();

/// 构造并缓存仅包含单个协商算法 `Accept-Encoding` 的只读请求头，消除 Brotli/Zstd 热路径堆分配。
fn synthetic_accept_encoding_request(algo: CompressionAlgo) -> Option<&'static RequestHeader> {
    let slot = match algo {
        CompressionAlgo::Brotli => &SYNTH_REQ_BROTLI,
        CompressionAlgo::Zstd => &SYNTH_REQ_ZSTD,
        CompressionAlgo::Gzip => return None,
    };
    slot.get_or_init(|| {
        let mut req = RequestHeader::build("GET", b"/", Some(1)).ok()?;
        req.insert_header(ACCEPT_ENCODING, algo.encoding_name())
            .ok()?;
        Some(req)
    })
    .as_ref()
}

/// 将协商完成的 Brotli/Zstd 算法与等级同步写入 Pingora 原生下游压缩模块。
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

impl GatewayPluginWithConfig for CompressionPlugin {
    type Config = CompressionConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config).map_err(|error| {
            crate::PluginError::construction(META.name, error)
        })?))
    }
}

crate::register_plugin!(CompressionPlugin, galax_plugin_schema::compression::META);

#[cfg(test)]
mod tests;
