use crate::body_collector::BodyBufferCollector;
use crate::context::PluginCtx;
use crate::runtime::{BodyBudgetCell, BodyMemoryBudget, BodyMemoryReservation, PluginBuildContext};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use bytes::Bytes;
use flate2::read::GzDecoder;
use pingora::proxy::Session;
use serde::Deserialize;
use std::borrow::Cow;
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

/// 超过该压缩体积阈值或解压上限较大时卸载到 `tokio::task::spawn_blocking`，避免小压缩包（Zip Bomb）在事件循环内爆 CPU。
const DECOMPRESS_OFFLOAD_THRESHOLD: usize = 4096;
/// 允许的最大解压目标体积超过此值时同样强制卸载到阻塞线程池。
const DECOMPRESS_MAX_SIZE_OFFLOAD_THRESHOLD: usize = 64 * 1024;

/// 解压失败分类：用于准确区分客户端格式错误（400）与体积/膨胀比超限（413）。
enum DecompressError {
    PayloadTooLarge(&'static str),
    InvalidStream(&'static str),
}

impl DecompressError {
    fn status_and_code(&self) -> (u16, &'static str, &'static str) {
        match self {
            Self::PayloadTooLarge(msg) => (413, "Payload Too Large", msg),
            Self::InvalidStream(msg) => (400, "Bad Request", msg),
        }
    }
}

/// 统一的有界流式读取辅助函数：限制最大解压字节数与最大膨胀比，消除 Gzip/Brotli/Zstd 重复实现。
fn read_bounded<R: Read>(
    mut reader: R,
    input_len: usize,
    max_decompressed_size: usize,
    max_decompression_ratio: usize,
    stream_err: &'static str,
) -> Result<Vec<u8>, DecompressError> {
    let initial_cap = input_len
        .saturating_mul(2)
        .min(max_decompressed_size)
        .min(64 * 1024);
    let mut output = Vec::with_capacity(initial_cap);
    let mut buf = [0u8; 8192];
    let mut total_read: usize = 0;
    let ratio_limit = input_len.saturating_mul(max_decompression_ratio);

    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(output),
            Ok(n) => {
                total_read = total_read.saturating_add(n);
                if total_read > max_decompressed_size {
                    return Err(DecompressError::PayloadTooLarge(
                        "解压后请求体超出 max_decompressed_size 限制 (Zip Bomb 防御)",
                    ));
                }
                if total_read > ratio_limit {
                    return Err(DecompressError::PayloadTooLarge(
                        "解压膨胀比例超出 max_decompression_ratio 限制 (Zip Bomb 防御)",
                    ));
                }
                output.extend_from_slice(&buf[..n]);
            }
            Err(_) => return Err(DecompressError::InvalidStream(stream_err)),
        }
    }
}

/// 统一处理解压结果：将解压增量纳入全局 `BodyMemoryBudget` 检查并把租约保留到请求上下文结束。
fn apply_decompressed_result(
    algo: DecompressAlgo,
    compressed_len: usize,
    res: Result<Vec<u8>, DecompressError>,
    body: &mut Option<Bytes>,
    budget: &BodyMemoryBudget,
    ctx: &mut PluginCtx,
) -> PluginAction {
    match res {
        Ok(decompressed) => {
            let extra = decompressed.len().saturating_sub(compressed_len);
            if extra > 0 {
                let Some(reservation) = budget.try_reserve(extra) else {
                    log::warn!(
                        "RequestDecompression: 解压后体积 ({} 字节) 超出全局 Body 内存预算",
                        decompressed.len()
                    );
                    return PluginAction::reject_with_reason(
                        503,
                        "Service Unavailable",
                        "网关全局请求体内存预算不足，已拒绝解压请求",
                        "解压后请求体超出全局 BodyMemoryBudget 预算",
                    );
                };
                // 将增量租约挂载到请求级状态，保障解压后体在后续流水线与转发期间始终计入配额
                if let Some(state) = ctx.get_state_mut::<RequestDecompressState>() {
                    state.decompressed_reservation = Some(reservation);
                }
            }
            log::debug!(
                "RequestDecompression: 成功解压 {:?} 请求体, {} 字节 -> {} 字节",
                algo,
                compressed_len,
                decompressed.len()
            );
            *body = Some(Bytes::from(decompressed));
            PluginAction::Continue
        }
        Err(err) => {
            let (status, error_code, err_msg) = err.status_and_code();
            log::warn!("RequestDecompression: 解压拦截: {}", err_msg);
            PluginAction::reject_with_reason(
                status,
                error_code,
                err_msg,
                format!("请求体解压失败: {}", err_msg),
            )
        }
    }
}

/// 纯函数执行解压与安全校验（可安全移入 `spawn_blocking`）。
fn decompress_bytes(
    algo: DecompressAlgo,
    input: &[u8],
    max_decompressed_size: usize,
    max_decompression_ratio: usize,
) -> Result<Vec<u8>, DecompressError> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    match algo {
        DecompressAlgo::Gzip => read_bounded(
            GzDecoder::new(input),
            input.len(),
            max_decompressed_size,
            max_decompression_ratio,
            "Gzip 解压解析失败，可能并非合法的 gzip 数据流",
        ),
        DecompressAlgo::Brotli => read_bounded(
            brotli::Decompressor::new(input, 4096),
            input.len(),
            max_decompressed_size,
            max_decompression_ratio,
            "Brotli 解压解析失败，可能并非合法的 br 数据流",
        ),
        DecompressAlgo::Zstd => {
            let decoder = zstd::Decoder::new(input)
                .map_err(|_| DecompressError::InvalidStream("Zstd 解压器初始化失败"))?;
            read_bounded(
                decoder,
                input.len(),
                max_decompressed_size,
                max_decompression_ratio,
                "Zstd 解压解析失败，可能并非合法的 zstd 数据流",
            )
        }
    }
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
    decompressed_reservation: Option<BodyMemoryReservation>,
}

/// 请求体解压插件：自动解压客户端压缩上传的 gzip/br/zstd 请求体，含解压炸弹防御。
pub struct RequestDecompressionPlugin {
    algorithms: Vec<DecompressAlgo>,
    max_decompressed_size: usize,
    max_decompression_ratio: usize,
    body_budget: BodyBudgetCell,
}

impl RequestDecompressionPlugin {
    /// 校验 RequestDecompression 配置字段合法性（无副作用）。
    fn validate_config_fields(config: &RequestDecompressionConfig) -> anyhow::Result<()> {
        if config.algorithms.is_empty() {
            anyhow::bail!("algorithms 不能为空");
        }
        if config.max_decompressed_size == 0 {
            anyhow::bail!("max_decompressed_size 必须大于 0");
        }
        if config.max_decompression_ratio == 0 {
            anyhow::bail!("max_decompression_ratio 必须大于 0");
        }
        Ok(())
    }

    pub fn new(config: RequestDecompressionConfig) -> anyhow::Result<Self> {
        Self::validate_config_fields(&config)?;

        Ok(Self {
            algorithms: config.algorithms,
            max_decompressed_size: config.max_decompressed_size,
            max_decompression_ratio: config.max_decompression_ratio,
            body_budget: BodyBudgetCell::default(),
        })
    }

    /// 执行解压并进行安全校验
    #[cfg(test)]
    fn decompress(&self, algo: DecompressAlgo, input: &[u8]) -> Result<Vec<u8>, &'static str> {
        decompress_bytes(
            algo,
            input,
            self.max_decompressed_size,
            self.max_decompression_ratio,
        )
        .map_err(|e| match e {
            DecompressError::PayloadTooLarge(msg) | DecompressError::InvalidStream(msg) => msg,
        })
    }
}

impl GatewayPlugin for RequestDecompressionPlugin {
    fn name(&self) -> &'static str {
        "RequestDecompression"
    }

    fn attach_build_context(&self, context: &PluginBuildContext) {
        self.body_budget.set(context.body_budget());
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::REQUEST_BODY_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        let req_header = session.req_header_mut();

        let content_encoding = req_header
            .headers
            .get(http::header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok());

        let Some(enc_str) = content_encoding else {
            return HookOutput::Ready(Ok(PluginAction::Continue));
        };

        if enc_str.trim().eq_ignore_ascii_case("identity") {
            return HookOutput::Ready(Ok(PluginAction::Continue));
        }

        let Some(algo) = DecompressAlgo::from_encoding_str(enc_str) else {
            log::warn!(
                "RequestDecompression: 不支持的 Content-Encoding [{}]",
                enc_str
            );
            return HookOutput::Ready(Ok(PluginAction::ShortCircuit {
                status: 415,
                body: Bytes::from_static(
                    b"{\"error\":\"Unsupported Media Type\",\"message\":\"unknown Content-Encoding\"}",
                ),
                headers: None,
                reason: Some(Cow::Owned(format!("不支持的 Content-Encoding [{}]", enc_str))),
            }));
        };

        if !self.algorithms.contains(&algo) {
            log::warn!(
                "RequestDecompression: 该算法 [{:?}] 未在配置的允许列表中",
                algo
            );
            return HookOutput::Ready(Ok(PluginAction::ShortCircuit {
                status: 415,
                body: Bytes::from_static(
                    b"{\"error\":\"Unsupported Media Type\",\"message\":\"Content-Encoding not allowed\"}",
                ),
                headers: None,
                reason: Some(Cow::Owned(format!(
                    "Content-Encoding 算法 [{:?}] 不在白名单允许列表中",
                    algo
                ))),
            }));
        }

        let _ = req_header.remove_header(http::header::CONTENT_ENCODING.as_str());
        let _ = req_header.remove_header(http::header::CONTENT_LENGTH.as_str());

        ctx.set_state(RequestDecompressState {
            algo,
            collector: BodyBufferCollector::with_budget(
                self.max_decompressed_size,
                self.body_budget.get(),
            ),
            decompressed_reservation: None,
        });

        HookOutput::Ready(Ok(PluginAction::Continue))
    }

    fn request_body_filter<'a>(
        &'a self,
        _session: &'a mut Session,
        body: &'a mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        let (algo, compressed_bytes) = {
            let Some(state) = ctx.get_state_mut::<RequestDecompressState>() else {
                return HookOutput::Ready(Ok(PluginAction::Continue));
            };
            let compressed_bytes =
                match state
                    .collector
                    .drive_or_reject("RequestDecompression", body, end_of_stream)
                {
                    crate::BodyCollectStep::Buffering => {
                        return HookOutput::Ready(Ok(PluginAction::Continue));
                    }
                    crate::BodyCollectStep::ShortCircuit(action) => {
                        return HookOutput::Ready(Ok(action));
                    }
                    crate::BodyCollectStep::Completed(bytes) => bytes,
                };
            (state.algo, compressed_bytes)
        };
        let compressed_len = compressed_bytes.len();
        let max_size = self.max_decompressed_size;
        let max_ratio = self.max_decompression_ratio;

        // 基于实际可能产生的最大输出（压缩体体积 × 膨胀比上限，再截断到 max_size）判定是否卸载，
        // 避免默认 max_decompressed_size=10MB 导致 50 字节小请求也 100% 强制 Box::pin + spawn_blocking。
        let effective_max_output = compressed_len.saturating_mul(max_ratio).min(max_size);
        let budget = self.body_budget.get();
        if compressed_len > DECOMPRESS_OFFLOAD_THRESHOLD
            || effective_max_output > DECOMPRESS_MAX_SIZE_OFFLOAD_THRESHOLD
        {
            return HookOutput::pending(async move {
                let decompressed_res = tokio::task::spawn_blocking(move || {
                    decompress_bytes(algo, &compressed_bytes, max_size, max_ratio)
                })
                .await
                .map_err(|error| {
                    crate::PluginError::from_anyhow(
                        "RequestDecompression",
                        "等待解压阻塞任务",
                        anyhow::Error::new(error),
                    )
                })?;
                Ok(apply_decompressed_result(
                    algo,
                    compressed_len,
                    decompressed_res,
                    body,
                    &budget,
                    ctx,
                ))
            });
        }

        let res = decompress_bytes(algo, &compressed_bytes, max_size, max_ratio);
        HookOutput::Ready(Ok(apply_decompressed_result(
            algo,
            compressed_len,
            res,
            body,
            &budget,
            ctx,
        )))
    }
}

impl GatewayPluginWithConfig for RequestDecompressionPlugin {
    type Config = RequestDecompressionConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        Self::validate_config_fields(&config).map_err(crate::PluginError::from)
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(
    RequestDecompressionPlugin,
    "RequestDecompression",
    "请求体解压 (RequestDecompression)",
    "自动解压客户端压缩上传的 Gzip/Brotli/Zstd 请求体，内嵌解压大小与膨胀比例校验以防御 Zip Bomb 拒绝服务攻击。",
    "traffic"
);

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

        let mut session = crate::impls::test_support::mock_empty_session();
        let mut ctx = PluginCtx::default();
        ctx.set_state(RequestDecompressState {
            algo: DecompressAlgo::Gzip,
            collector: BodyBufferCollector::new(10),
            decompressed_reservation: None,
        });

        // 超过 10 字节的压缩块
        let mut big_chunk = Some(Bytes::from_static(b"123456789012345"));
        let action = plugin
            .request_body_filter(&mut session, &mut big_chunk, false, &mut ctx)
            .resolve()
            .await
            .unwrap();

        match action {
            PluginAction::ShortCircuit { status, .. } => {
                assert_eq!(status, 413, "压缩包超限应当返回 413");
            }
            _ => panic!("应当返回 ShortCircuit 413"),
        }
    }

    #[tokio::test]
    async fn test_decompressed_extra_memory_stays_reserved_until_ctx_drop() {
        let budget = BodyMemoryBudget::new(4096);
        let plugin = RequestDecompressionPlugin::new(RequestDecompressionConfig {
            algorithms: vec![DecompressAlgo::Gzip],
            max_decompressed_size: 2048,
            max_decompression_ratio: 100,
        })
        .unwrap();
        plugin
            .attach_build_context(&PluginBuildContext::new(None).with_body_budget(budget.clone()));

        let raw_payload = vec![b'x'; 512];
        let mut encoder = GzEncoder::new(Vec::new(), GzLevel::best());
        encoder.write_all(&raw_payload).unwrap();
        let compressed = encoder.finish().unwrap();
        assert!(compressed.len() < raw_payload.len());

        let mut session = crate::impls::test_support::mock_empty_session();
        {
            let mut ctx = PluginCtx::default();
            ctx.set_state(RequestDecompressState {
                algo: DecompressAlgo::Gzip,
                collector: BodyBufferCollector::with_budget(2048, budget.clone()),
                decompressed_reservation: None,
            });
            let mut chunk = Some(Bytes::from(compressed));
            let action = plugin
                .request_body_filter(&mut session, &mut chunk, true, &mut ctx)
                .resolve()
                .await
                .unwrap();
            assert_eq!(action, PluginAction::Continue);
            assert_eq!(chunk.as_ref().map(Bytes::len), Some(raw_payload.len()));
            assert!(
                budget.used_bytes() >= raw_payload.len(),
                "解压后膨胀增量在请求结束前不得被提前释放，实际占用: {}",
                budget.used_bytes()
            );
        }
        assert_eq!(budget.used_bytes(), 0, "请求上下文析构后配额必须完整归还");
    }
}
