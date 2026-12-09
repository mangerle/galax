use crate::context::PluginCtx;
use crate::traits::{GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginPhases};
use bytes::Bytes;
use flate2::Compression as GzLevel;
use flate2::write::GzEncoder;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Deserialize;
use std::io::Write;
use std::sync::Arc;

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

/// 压缩器流式状态
enum StreamCompressor {
    Gzip(GzEncoder<Vec<u8>>),
    Brotli(Box<brotli::CompressorWriter<Vec<u8>>>),
    Zstd(zstd::Encoder<'static, Vec<u8>>),
}

impl StreamCompressor {
    fn new(algo: CompressionAlgo, level: u32) -> anyhow::Result<Self> {
        // 同步 response_body_filter 运行在事件循环工作线程中，
        // 将压缩等级上限钳制在 1..=6 以防止 Brotli 11 / Zstd 22 导致严重尾延迟。
        let safe_level = level.clamp(1, 6);
        match algo {
            CompressionAlgo::Gzip => {
                let lvl = GzLevel::new(safe_level);
                Ok(Self::Gzip(GzEncoder::new(Vec::new(), lvl)))
            }
            CompressionAlgo::Brotli => {
                let params = brotli::enc::backward_references::BrotliEncoderParams {
                    quality: safe_level as i32,
                    ..Default::default()
                };
                let writer = brotli::CompressorWriter::with_params(Vec::new(), 4096, &params);
                Ok(Self::Brotli(Box::new(writer)))
            }
            CompressionAlgo::Zstd => {
                let encoder = zstd::Encoder::new(Vec::new(), safe_level as i32)
                    .map_err(|e| anyhow::anyhow!("创建 Zstd 压缩器失败: {:?}", e))?;
                Ok(Self::Zstd(encoder))
            }
        }
    }

    fn write_chunk(&mut self, chunk: &[u8]) -> anyhow::Result<Vec<u8>> {
        match self {
            Self::Gzip(enc) => {
                enc.write_all(chunk)?;
                let out = std::mem::take(enc.get_mut());
                Ok(out)
            }
            Self::Brotli(enc) => {
                enc.write_all(chunk)?;
                let out = std::mem::take(enc.get_mut());
                Ok(out)
            }
            Self::Zstd(enc) => {
                enc.write_all(chunk)?;
                let out = std::mem::take(enc.get_mut());
                Ok(out)
            }
        }
    }

    fn finish(self) -> anyhow::Result<Vec<u8>> {
        match self {
            Self::Gzip(enc) => Ok(enc.finish()?),
            Self::Brotli(mut enc) => {
                enc.flush()?;
                Ok(enc.into_inner())
            }
            Self::Zstd(enc) => Ok(enc.finish()?),
        }
    }
}

/// 暂存在 PluginCtx.protocol_state 中的压缩器状态
struct CompressionState {
    compressor: StreamCompressor,
}

/// 响应压缩插件：根据客户端 Accept-Encoding 动态协商并压缩响应体，显著降低带宽开销。
pub struct CompressionPlugin {
    algorithms: Vec<CompressionAlgo>,
    min_length: usize,
    content_types: Vec<String>,
    level: u32,
}

impl CompressionPlugin {
    pub fn new(config: CompressionConfig) -> anyhow::Result<Self> {
        if config.algorithms.is_empty() {
            anyhow::bail!("algorithms 列表不能为空");
        }

        Ok(Self {
            algorithms: config.algorithms,
            min_length: config.min_length,
            content_types: config.content_types,
            level: config.level,
        })
    }

    /// 根据客户端 Accept-Encoding 与配置的优先级做算法协商
    pub fn negotiate_algorithm(&self, accept_encoding: Option<&str>) -> Option<CompressionAlgo> {
        let ae = accept_encoding?;

        let mut supported_by_client: Vec<(&str, f32)> = Vec::new();
        for item in ae.split(',') {
            let mut parts = item.split(';');
            let encoding = parts.next()?.trim().to_lowercase();
            let mut q = 1.0f32;
            for param in parts {
                let p = param.trim();
                if let Some(val) = p.strip_prefix("q=") {
                    if let Ok(qv) = val.trim().parse::<f32>() {
                        q = qv;
                    }
                }
            }
            if q > 0.0 {
                supported_by_client.push((
                    match encoding.as_str() {
                        "gzip" => "gzip",
                        "br" => "br",
                        "zstd" => "zstd",
                        _ => continue,
                    },
                    q,
                ));
            }
        }

        // 优先根据配置中的优先级顺序比对
        for algo in &self.algorithms {
            let target_name = algo.encoding_name();
            if supported_by_client
                .iter()
                .any(|(enc, _)| *enc == target_name)
            {
                return Some(*algo);
            }
        }

        None
    }

    /// 检查 Content-Type 是否属于可压缩类型
    fn is_compressible_content_type(&self, content_type: &str) -> bool {
        let ct_lower = content_type.to_lowercase();
        // SSE 与流式推送坚决不压缩
        if ct_lower.contains("text/event-stream") {
            return false;
        }

        self.content_types
            .iter()
            .any(|allowed| ct_lower.starts_with(allowed))
    }
}
impl GatewayPlugin for CompressionPlugin {
    fn name(&self) -> &str {
        "Compression"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::RESPONSE_FILTER | PluginPhases::RESPONSE_BODY_FILTER
    }

    fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut PluginCtx,
    ) -> anyhow::Result<()> {
        // 0. HEAD 请求按 RFC 9110 规范严禁返回 Body，直接跳过压缩与响应头修改
        if session.req_header().method == http::Method::HEAD {
            return Ok(());
        }

        let status = upstream_response.status.as_u16();

        // 1. 跳过特殊状态码(101 Switching Protocols / 204 No Content / 304 Not Modified / 206 Partial Content)
        // 206 响应包含 Content-Range 字节区间声明，动态压缩会破坏字节偏移与断点续传/流媒体播放
        if status == 101 || status == 204 || status == 304 || status == 206 {
            return Ok(());
        }

        // 2. 若上游已压缩，跳过
        if upstream_response
            .headers
            .get(http::header::CONTENT_ENCODING)
            .is_some()
        {
            return Ok(());
        }

        // 3. 检查 Content-Type
        let content_type = upstream_response
            .headers
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();

        if !self.is_compressible_content_type(content_type) {
            return Ok(());
        }

        // 4. 检查 Content-Length（已知时且小于 min_length 则跳过）
        if let Some(content_length) = upstream_response
            .headers
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok())
        {
            if content_length < self.min_length {
                return Ok(());
            }
        }

        // 5. 协商算法
        let accept_encoding = session
            .req_header()
            .headers
            .get(http::header::ACCEPT_ENCODING)
            .and_then(|v| v.to_str().ok());

        let Some(algo) = self.negotiate_algorithm(accept_encoding) else {
            return Ok(());
        };

        // 6. 初始化压缩器并更新响应头
        let compressor = StreamCompressor::new(algo, self.level)?;

        // 移除旧 Content-Length，设置 Content-Encoding 与 Vary
        let _ = upstream_response.remove_header(http::header::CONTENT_LENGTH.as_str());
        let _ = upstream_response.insert_header(
            http::header::CONTENT_ENCODING.as_str(),
            algo.encoding_name(),
        );

        // 压缩改变了响应体字节表示，将强 ETag 降级为弱 ETag（RFC 9110）
        if let Some(etag) = upstream_response
            .headers
            .get(http::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            && !etag.is_empty()
            && !etag.starts_with("W/")
            && !etag.starts_with("w/")
        {
            let weak_etag = format!("W/{}", etag);
            let _ = upstream_response.insert_header(http::header::ETAG.as_str(), weak_etag);
        }

        // 追加 Vary: Accept-Encoding
        if let Some(existing_vary) = upstream_response.headers.get(http::header::VARY) {
            if let Ok(v_str) = existing_vary.to_str() {
                if !v_str.to_lowercase().contains("accept-encoding") {
                    let new_vary = format!("{}, Accept-Encoding", v_str);
                    let _ = upstream_response.insert_header(http::header::VARY.as_str(), new_vary);
                }
            }
        } else {
            let _ = upstream_response.insert_header(http::header::VARY.as_str(), "Accept-Encoding");
        }

        ctx.set_state(CompressionState { compressor });

        Ok(())
    }

    fn response_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut PluginCtx,
    ) -> anyhow::Result<PluginAction> {
        let Some(state) = ctx.get_state_mut::<CompressionState>() else {
            return Ok(PluginAction::Continue);
        };

        let mut output_bytes = Vec::new();

        if let Some(chunk) = body {
            if !chunk.is_empty() {
                let out = state.compressor.write_chunk(chunk)?;
                output_bytes.extend_from_slice(&out);
            }
        }

        if end_of_stream {
            if let Some(st) = ctx.take_state::<CompressionState>() {
                let final_chunk = st.compressor.finish()?;
                output_bytes.extend_from_slice(&final_chunk);
            }
        }

        if output_bytes.is_empty() {
            *body = None;
        } else {
            *body = Some(Bytes::from(output_bytes));
        }

        Ok(PluginAction::Continue)
    }
}

impl GatewayPluginWithConfig for CompressionPlugin {
    type Config = CompressionConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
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
