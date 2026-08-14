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
    compressed_buffer: Vec<u8>,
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
                let decoder = GzDecoder::new(input);
                // 限制最多读取 max_decompressed_size + 1 字节以判断是否超限
                let mut take = decoder.take((self.max_decompressed_size + 1) as u64);
                if take.read_to_end(&mut output).is_err() {
                    return Err("Gzip 解压失败: 损坏的数据流");
                }
            }
            DecompressAlgo::Brotli => {
                let mut decompressor = brotli::Decompressor::new(input, 4096);
                let mut take = (&mut decompressor).take((self.max_decompressed_size + 1) as u64);
                if take.read_to_end(&mut output).is_err() {
                    return Err("Brotli 解压失败: 损坏的数据流");
                }
            }
            DecompressAlgo::Zstd => {
                let decoder = match zstd::Decoder::new(input) {
                    Ok(d) => d,
                    Err(_) => return Err("Zstd 初始化解码器失败"),
                };
                let mut take = decoder.take((self.max_decompressed_size + 1) as u64);
                if take.read_to_end(&mut output).is_err() {
                    return Err("Zstd 解压失败: 损坏的数据流");
                }
            }
        }

        // 1. 检查大小上限
        if output.len() > self.max_decompressed_size {
            return Err("解压后请求体超出 max_decompressed_size 上限 (可能为 Zip Bomb 攻击)");
        }

        // 2. 检查膨胀比例 (当原始数据量大于 64 字节时生效，避免小报文比例失真)
        if input.len() >= 64 && output.len() > input.len() * self.max_decompression_ratio {
            return Err("解压膨胀比例超出 max_decompression_ratio 上限 (可能为 Zip Bomb 攻击)");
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

        // 检查 Content-Encoding
        let encoding_header = req_header
            .headers
            .get(http::header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok());

        let Some(enc_str) = encoding_header else {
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
                body: Arc::from(
                    r#"{"code":415,"message":"Unsupported Media Type: unknown Content-Encoding"}"#,
                ),
                headers: None,
            });
        };

        if !self.algorithms.contains(&algo) {
            log::warn!(
                "RequestDecompression: 该算法 [{:?}] 未在配置的允许列表中",
                algo
            );
            return Ok(PluginAction::ShortCircuit {
                status: 415,
                body: Arc::from(
                    r#"{"code":415,"message":"Unsupported Media Type: Content-Encoding not allowed"}"#,
                ),
                headers: None,
            });
        }

        // 移除下游发送的 Content-Encoding 头（因为解压后不再是压缩格式）
        let _ = req_header.remove_header(http::header::CONTENT_ENCODING.as_str());

        ctx.protocol_state = Some(Box::new(RequestDecompressState {
            algo,
            compressed_buffer: Vec::new(),
        }));

        Ok(PluginAction::Continue)
    }

    async fn request_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let Some(state_any) = &mut ctx.protocol_state else {
            return Ok(PluginAction::Continue);
        };

        let Some(state) = state_any.downcast_mut::<RequestDecompressState>() else {
            return Ok(PluginAction::Continue);
        };

        if let Some(chunk) = body {
            state.compressed_buffer.extend_from_slice(chunk);
        }

        if end_of_stream {
            match self.decompress(state.algo, &state.compressed_buffer) {
                Ok(decompressed) => {
                    log::debug!(
                        "RequestDecompression: 成功解压 {:?} 请求体, {} 字节 -> {} 字节",
                        state.algo,
                        state.compressed_buffer.len(),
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
                        body: Arc::from(err_json.to_string().as_str()),
                        headers: None,
                    });
                }
            }
        } else {
            // 扣住数据块直至全部接收完成解压
            *body = None;
        }

        Ok(PluginAction::Continue)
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
}
