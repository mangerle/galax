use crate::body_collector::{BodyBufferCollector, BufferResult};
use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};
use async_trait::async_trait;
use bytes::Bytes;
use flate2::read::GzDecoder;
use pingora::proxy::Session;
use serde::Deserialize;
use std::io::Read;
use std::sync::Arc;

fn default_decompress_algorithms() -> Vec<DecompressAlgo> {
    vec![
        DecompressAlgo::Gzip,
        DecompressAlgo::Brotli,
        DecompressAlgo::Zstd,
    ]
}

fn default_10mb() -> usize {
    10 * 1024 * 1024 // 默认 10MB
}

fn default_100() -> usize {
    100 // 默认 100 倍
}

/// 支持的解压算法
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum DecompressAlgo {
    Gzip,
    Brotli,
    Zstd,
}

impl DecompressAlgo {
    pub fn from_encoding_str(s: &str) -> Option<Self> {
        let lower = s.trim().to_lowercase();
        match lower.as_str() {
            "gzip" => Some(Self::Gzip),
            "br" => Some(Self::Brotli),
            "zstd" => Some(Self::Zstd),
            _ => None,
        }
    }
}

/// 请求体解压插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct RequestDecompressionConfig {
    /// 允许解压的 Content-Encoding 算法，默认 ["Gzip", "Brotli", "Zstd"]
    #[serde(default = "default_decompress_algorithms")]
    pub algorithms: Vec<DecompressAlgo>,
    /// 解压后最大请求体大小（字节），防止 Zip Bomb 拒绝服务攻击，默认 10MB
    #[serde(default = "default_10mb")]
    pub max_decompressed_size: usize,
    /// 最大解压膨胀倍数（解压后体积 / 压缩前体积），超过直接拒绝，默认 100
    #[serde(default = "default_100")]
    pub max_decompression_ratio: usize,
}

/// 解压状态
struct RequestDecompressState {
    algo: DecompressAlgo,
    collector: BodyBufferCollector,
}

/// 请求体解压插件：自动解压客户端压缩上传的 gzip/br/zstd 请求体，含解压炸弹防御。
pub struct RequestDecompressionPlugin {
    algorithms: Vec<DecompressAlgo>,
    max_decompressed_size: usize,
    max_decompression_ratio: usize,
}

impl RequestDecompressionPlugin {
    pub fn new(config: RequestDecompressionConfig) -> anyhow::Result<Self> {
        if config.algorithms.is_empty() {
            anyhow::bail!("algorithms 不能为空");
        }
        if config.max_decompressed_size == 0 {
            anyhow::bail!("max_decompressed_size 必须大于 0");
        }
        if config.max_decompression_ratio == 0 {
            anyhow::bail!("max_decompression_ratio 必须大于 0");
        }

        Ok(Self {
            algorithms: config.algorithms,
            max_decompressed_size: config.max_decompressed_size,
            max_decompression_ratio: config.max_decompression_ratio,
        })
    }

    /// 执行解压并进行安全校验
    fn decompress(&self, algo: DecompressAlgo, input: &[u8]) -> Result<Vec<u8>, &'static str> {
        if input.is_empty() {
            return Ok(Vec::new());
        }

        let mut output = Vec::new();

        match algo {
            DecompressAlgo::Gzip => {
                let mut decoder = GzDecoder::new(input);
                let mut buf = [0u8; 8192];
                let mut total_read = 0;

                loop {
                    match decoder.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            total_read += n;
                            if total_read > self.max_decompressed_size {
                                return Err(
                                    "解压后请求体超出 max_decompressed_size 限制 (Zip Bomb 防御)",
                                );
                            }
                            if total_read > input.len().saturating_mul(self.max_decompression_ratio)
                            {
                                return Err(
                                    "解压膨胀比例超出 max_decompression_ratio 限制 (Zip Bomb 防御)",
                                );
                            }
                            output.extend_from_slice(&buf[..n]);
                        }
                        Err(_) => return Err("Gzip 解压解析失败，可能并非合法的 gzip 数据流"),
                    }
                }
            }
            DecompressAlgo::Brotli => {
                let mut decoder = brotli::Decompressor::new(input, 4096);
                let mut buf = [0u8; 8192];
                let mut total_read = 0;

                loop {
                    match decoder.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            total_read += n;
                            if total_read > self.max_decompressed_size {
                                return Err(
                                    "解压后请求体超出 max_decompressed_size 限制 (Zip Bomb 防御)",
                                );
                            }
                            if total_read > input.len().saturating_mul(self.max_decompression_ratio)
                            {
                                return Err(
                                    "解压膨胀比例超出 max_decompression_ratio 限制 (Zip Bomb 防御)",
                                );
                            }
                            output.extend_from_slice(&buf[..n]);
                        }
                        Err(_) => return Err("Brotli 解压解析失败，可能并非合法的 br 数据流"),
                    }
                }
            }
            DecompressAlgo::Zstd => {
                let mut decoder = match zstd::Decoder::new(input) {
                    Ok(d) => d,
                    Err(_) => return Err("Zstd 解压器初始化失败"),
                };
                let mut buf = [0u8; 8192];
                let mut total_read = 0;

                loop {
                    match decoder.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            total_read += n;
                            if total_read > self.max_decompressed_size {
                                return Err(
                                    "解压后请求体超出 max_decompressed_size 限制 (Zip Bomb 防御)",
                                );
                            }
                            if total_read > input.len().saturating_mul(self.max_decompression_ratio)
                            {
                                return Err(
                                    "解压膨胀比例超出 max_decompression_ratio 限制 (Zip Bomb 防御)",
                                );
                            }
                            output.extend_from_slice(&buf[..n]);
                        }
                        Err(_) => return Err("Zstd 解压解析失败，可能并非合法的 zstd 数据流"),
                    }
                }
            }
        }

        Ok(output)
    }
}

#[async_trait]
impl GatewayPlugin for RequestDecompressionPlugin {
    fn name(&self) -> &str {
        "RequestDecompression"
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let req_header = session.req_header_mut();

        // 检查 Content-Encoding 头
        let content_encoding = req_header
            .headers
            .get(http::header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok());

        let Some(enc_str) = content_encoding else {
            return Ok(PluginAction::Continue);
        };

        if enc_str.trim().eq_ignore_ascii_case("identity") {
            return Ok(PluginAction::Continue);
        }

        let Some(algo) = DecompressAlgo::from_encoding_str(enc_str) else {
            log::warn!(
                "RequestDecompression: 不支持的 Content-Encoding [{}]",
                enc_str
            );
            return Ok(PluginAction::ShortCircuit {
                status: 415,
                body: Bytes::from_static(
                    b"{\"code\":415,\"message\":\"Unsupported Media Type: unknown Content-Encoding\"}",
                ),
                headers: None,
                reason: Some(format!("不支持的 Content-Encoding [{}]", enc_str)),
            });
        };

        if !self.algorithms.contains(&algo) {
            log::warn!(
                "RequestDecompression: 该算法 [{:?}] 未在配置的允许列表中",
                algo
            );
            return Ok(PluginAction::ShortCircuit {
                status: 415,
                body: Bytes::from_static(
                    b"{\"code\":415,\"message\":\"Unsupported Media Type: Content-Encoding not allowed\"}",
                ),
                headers: None,
                reason: Some(format!("Content-Encoding 算法 [{:?}] 不在白名单允许列表中", algo)),
            });
        }

        // 移除下游发送的 Content-Encoding 与 Content-Length 头（解压后格式与体积均改变）
        let _ = req_header.remove_header(http::header::CONTENT_ENCODING.as_str());
        let _ = req_header.remove_header(http::header::CONTENT_LENGTH.as_str());

        ctx.set_state(RequestDecompressState {
            algo,
            collector: BodyBufferCollector::new(self.max_decompressed_size),
        });

        Ok(PluginAction::Continue)
    }

    async fn request_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let Some(state) = ctx.get_state_mut::<RequestDecompressState>() else {
            return Ok(PluginAction::Continue);
        };

        match state.collector.collect_chunk(body, end_of_stream) {
            BufferResult::Buffering => {
                // 扣住中间分块等待全部接收后解压
                Ok(PluginAction::Continue)
            }
            BufferResult::Exceeded { current_len, limit } => {
                log::warn!(
                    "RequestDecompression: 压缩请求体累计大小 [{}] 超出上限 [{}], 触发拒绝",
                    current_len,
                    limit
                );
                let err_json = serde_json::json!({
                    "code": 413,
                    "message": "Payload Too Large: 压缩请求体超出最大允许上限"
                });
                Ok(PluginAction::ShortCircuit {
                    status: 413,
                    body: Bytes::from(err_json.to_string()),
                    headers: None,
                    reason: Some(format!(
                        "压缩请求体累计大小 ({} 字节) 超出上限 ({} 字节)",
                        current_len, limit
                    )),
                })
            }
            BufferResult::Completed(compressed_bytes) => {
                match self.decompress(state.algo, &compressed_bytes) {
                    Ok(decompressed) => {
                        log::debug!(
                            "RequestDecompression: 成功解压 {:?} 请求体, {} 字节 -> {} 字节",
                            state.algo,
                            compressed_bytes.len(),
                            decompressed.len()
                        );
                        *body = Some(Bytes::from(decompressed));
                    }
                    Err(err_msg) => {
                        log::warn!("RequestDecompression: 解压拦截: {}", err_msg);
                        let err_json = serde_json::json!({
                            "code": 413,
                            "message": err_msg
                        });
                        return Ok(PluginAction::ShortCircuit {
                            status: 413,
                            body: Bytes::from(err_json.to_string()),
                            headers: None,
                            reason: Some(format!("请求体解压失败: {}", err_msg)),
                        });
                    }
                }
                Ok(PluginAction::Continue)
            }
        }
    }
}

impl GatewayPluginWithConfig for RequestDecompressionPlugin {
    type Config = RequestDecompressionConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

inventory::submit! {
    &AutoPluginCreator::<RequestDecompressionPlugin>::new("RequestDecompression") as &'static dyn PluginCreator
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression as GzLevel;
    use flate2::write::GzEncoder;
    use std::io::Write;

    #[test]
    fn test_request_decompression_config_deserialization() {
        let json = serde_json::json!({
            "algorithms": ["Gzip", "Zstd"],
            "max_decompressed_size": 5242880,
            "max_decompression_ratio": 50
        });
        let config: RequestDecompressionConfig = serde_json::from_value(json).unwrap();
        assert_eq!(
            config.algorithms,
            vec![DecompressAlgo::Gzip, DecompressAlgo::Zstd]
        );
        assert_eq!(config.max_decompressed_size, 5242880);
        assert_eq!(config.max_decompression_ratio, 50);

        let plugin = RequestDecompressionPlugin::new(config);
        assert!(plugin.is_ok());
    }

    #[test]
    fn test_gzip_decompression() {
        let config = RequestDecompressionConfig {
            algorithms: vec![DecompressAlgo::Gzip],
            max_decompressed_size: 1024 * 1024,
            max_decompression_ratio: 100,
        };
        let plugin = RequestDecompressionPlugin::new(config).unwrap();

        let raw_payload = b"test gzip decompressed payload data 123456789";
        let mut encoder = GzEncoder::new(Vec::new(), GzLevel::default());
        encoder.write_all(raw_payload).unwrap();
        let compressed = encoder.finish().unwrap();

        let decompressed = plugin
            .decompress(DecompressAlgo::Gzip, &compressed)
            .unwrap();
        assert_eq!(decompressed, raw_payload);
    }

    #[tokio::test]
    async fn test_request_decompression_streaming_and_exceeded() {
        let config = RequestDecompressionConfig {
            algorithms: vec![DecompressAlgo::Gzip],
            max_decompressed_size: 10, // 上限 10 字节
            max_decompression_ratio: 100,
        };
        let plugin = RequestDecompressionPlugin::new(config).unwrap();

        let (_client, server) = tokio::io::duplex(1024);
        let stream: pingora::protocols::Stream = Box::new(server);
        let mut session = Session::new_h1(stream);
        let mut ctx = GatewayCtx::default();
        ctx.set_state(RequestDecompressState {
            algo: DecompressAlgo::Gzip,
            collector: BodyBufferCollector::new(10),
        });

        // 超过 10 字节的压缩块
        let mut big_chunk = Some(Bytes::from_static(b"123456789012345"));
        let action = plugin
            .request_body_filter(&mut session, &mut big_chunk, false, &mut ctx)
            .await
            .unwrap();

        match action {
            PluginAction::ShortCircuit { status, .. } => {
                assert_eq!(status, 413, "压缩包超限应当返回 413");
            }
            _ => panic!("应当返回 ShortCircuit 413"),
        }
    }
}
