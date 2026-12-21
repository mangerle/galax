use super::body_pipeline::{
    hint_request_body_capacity, mark_strip_upstream_content_encoding,
    mark_strip_upstream_content_length, replace_shared_request_body_and_release_reservation,
};
use crate::context::PluginCtx;
use crate::runtime::{BodyMemoryBudget, BodyMemoryReservation, PluginBuildContext};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use bytes::Bytes;
use flate2::read::GzDecoder;
use pingora::proxy::Session;
use std::borrow::Cow;
use std::io::Read;
use std::sync::Arc;

pub use galax_plugin_schema::request_decompression::*;

/// 超过该压缩体积阈值或解压上限较大时卸载到 `tokio::task::spawn_blocking`，避免小压缩包（Zip Bomb）在事件循环内爆 CPU。
const DECOMPRESS_OFFLOAD_THRESHOLD: usize = 4096;
/// 允许的最大解压目标体积超过此值时同样强制卸载到阻塞线程池。
const DECOMPRESS_MAX_SIZE_OFFLOAD_THRESHOLD: usize = 64 * 1024;

/// 解压失败分类：用于准确区分客户端格式错误（400）、体积/膨胀比超限（413）与全局预算不足（503）。
#[derive(Debug, PartialEq, Eq)]
enum DecompressError {
    PayloadTooLarge(&'static str),
    InvalidStream(&'static str),
    BudgetExceeded,
}

impl DecompressError {
    fn status_and_code(&self) -> (u16, &'static str, &'static str) {
        match self {
            Self::PayloadTooLarge(msg) => (413, "Payload Too Large", msg),
            Self::InvalidStream(msg) => (400, "Bad Request", msg),
            Self::BudgetExceeded => (
                503,
                "Service Unavailable",
                "网关全局请求体内存预算不足，已拒绝解压请求",
            ),
        }
    }
}

/// 解压有界读取约束参数（收敛多参列表，保证解压期增量占用严格受全局预算控制）。
struct DecompressLimits<'a> {
    max_decompressed_size: usize,
    max_decompression_ratio: usize,
    budget: &'a BodyMemoryBudget,
}

/// 统一的有界流式读取辅助函数：限制最大解压字节数、最大膨胀比，并在每次写入前向
/// `BodyMemoryBudget` 增量预留配额，防止并发压缩炸弹在 `spawn_blocking` 中先分配再记账触发 OOM。
fn read_bounded<R: Read>(
    mut reader: R,
    input_len: usize,
    limits: &DecompressLimits<'_>,
    stream_err: &'static str,
) -> Result<(Vec<u8>, BodyMemoryReservation), DecompressError> {
    let initial_cap = input_len
        .saturating_mul(2)
        .min(limits.max_decompressed_size)
        .min(64 * 1024);
    let mut output = Vec::with_capacity(initial_cap);
    let mut reservation = BodyMemoryReservation::new(limits.budget.clone());
    let mut buf = [0u8; 8192];
    let mut total_read: usize = 0;
    let ratio_limit = input_len.saturating_mul(limits.max_decompression_ratio);
    // 批量预留全局预算，减少每个 8 KiB 读取块的全局原子 CAS；预算不足时回退到
    // 精确按需预留，避免小响应因批量粒度被误判超限。返回前收缩到实际解压字节数。
    const BUDGET_BATCH_BYTES: usize = 32 * 1024;

    loop {
        match reader.read(&mut buf) {
            Ok(0) => {
                reservation.shrink_to(total_read);
                return Ok((output, reservation));
            }
            Ok(n) => {
                total_read = total_read.saturating_add(n);
                if total_read > limits.max_decompressed_size {
                    return Err(DecompressError::PayloadTooLarge(
                        "解压后请求体超出 max_decompressed_size 限制 (Zip Bomb 防御)",
                    ));
                }
                if total_read > ratio_limit {
                    return Err(DecompressError::PayloadTooLarge(
                        "解压膨胀比例超出 max_decompression_ratio 限制 (Zip Bomb 防御)",
                    ));
                }
                if total_read > reservation.bytes() {
                    let needed = total_read - reservation.bytes();
                    let batch = needed.max(BUDGET_BATCH_BYTES);
                    if !reservation.try_grow(batch) && !reservation.try_grow(needed) {
                        return Err(DecompressError::BudgetExceeded);
                    }
                }
                output.extend_from_slice(&buf[..n]);
            }
            Err(_) => return Err(DecompressError::InvalidStream(stream_err)),
        }
    }
}

/// 统一处理解压结果：将流式解压期间已预留的 `BodyMemoryReservation` 移交请求上下文持有。
fn apply_decompressed_result(
    algo: DecompressAlgo,
    compressed_len: usize,
    res: Result<(Vec<u8>, BodyMemoryReservation), DecompressError>,
    body: &mut Option<Bytes>,
    ctx: &mut PluginCtx,
) -> PluginAction {
    match res {
        Ok((decompressed, reservation)) => {
            if let Some(state) = ctx.get_state_mut::<RequestDecompressState>() {
                state.decompressed_reservation = Some(reservation);
            }
            log::debug!(
                "RequestDecompression: 成功解压 {:?} 请求体, {} 字节 -> {} 字节",
                algo,
                compressed_len,
                decompressed.len()
            );
            let bytes = Bytes::from(decompressed);
            // 解压后新 Bytes 租约已由 RequestDecompressState 接管，立即释放原压缩体租约防双重计费。
            replace_shared_request_body_and_release_reservation(ctx, bytes.clone());
            *body = Some(bytes);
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
    limits: &DecompressLimits<'_>,
) -> Result<(Vec<u8>, BodyMemoryReservation), DecompressError> {
    if input.is_empty() {
        return Ok((
            Vec::new(),
            BodyMemoryReservation::new(limits.budget.clone()),
        ));
    }
    match algo {
        DecompressAlgo::Gzip => read_bounded(
            GzDecoder::new(input),
            input.len(),
            limits,
            "Gzip 解压解析失败，可能并非合法的 gzip 数据流",
        ),
        DecompressAlgo::Brotli => read_bounded(
            brotli::Decompressor::new(input, 4096),
            input.len(),
            limits,
            "Brotli 解压解析失败，可能并非合法的 br 数据流",
        ),
        DecompressAlgo::Zstd => {
            let decoder = zstd::Decoder::new(input)
                .map_err(|_| DecompressError::InvalidStream("Zstd 解压器初始化失败"))?;
            read_bounded(
                decoder,
                input.len(),
                limits,
                "Zstd 解压解析失败，可能并非合法的 zstd 数据流",
            )
        }
    }
}

/// 解压状态（紧凑 24 字节，按请求存入 PluginCtx 槽位隔离保存）
pub(crate) struct RequestDecompressState {
    algo: DecompressAlgo,
    decompressed_reservation: Option<BodyMemoryReservation>,
}

/// 请求体解压插件：自动解压客户端压缩上传的 gzip/br/zstd 请求体，含解压炸弹防御。
pub struct RequestDecompressionPlugin {
    algorithms: Vec<DecompressAlgo>,
    max_decompressed_size: usize,
    max_decompression_ratio: usize,
    body_budget: BodyMemoryBudget,
}

impl RequestDecompressionPlugin {
    pub fn new(config: RequestDecompressionConfig) -> anyhow::Result<Self> {
        Self::with_context(config, &PluginBuildContext::default())
    }

    pub fn with_context(
        config: RequestDecompressionConfig,
        context: &PluginBuildContext,
    ) -> anyhow::Result<Self> {
        galax_plugin_schema::request_decompression::validate_config_fields(&config)?;

        Ok(Self {
            algorithms: config.algorithms,
            max_decompressed_size: config.max_decompressed_size,
            max_decompression_ratio: config.max_decompression_ratio,
            body_budget: context.body_budget(),
        })
    }

    /// 执行解压并进行安全校验
    #[cfg(test)]
    fn decompress(&self, algo: DecompressAlgo, input: &[u8]) -> Result<Vec<u8>, &'static str> {
        let budget = self.body_budget.clone();
        let limits = DecompressLimits {
            max_decompressed_size: self.max_decompressed_size,
            max_decompression_ratio: self.max_decompression_ratio,
            budget: &budget,
        };
        decompress_bytes(algo, input, &limits)
            .map(|(output, _reservation)| output)
            .map_err(|e| e.status_and_code().2)
    }
}

impl GatewayPlugin for RequestDecompressionPlugin {
    fn name(&self) -> &'static str {
        META.name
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

        if let Some(hint) = crate::parse_content_length(&req_header.headers) {
            if hint > self.max_decompressed_size {
                return HookOutput::Ready(Ok(PluginAction::reject_with_reason(
                    413,
                    "Payload Too Large",
                    "压缩请求体体积已超出 max_decompressed_size 上限",
                    "请求头 Content-Length 超出 RequestDecompression 解压体积上限",
                )));
            }
            hint_request_body_capacity(ctx, hint);
        }
        // 延迟到 upstream_request_filter 移除上游头部，避免破坏 Pingora 下游 BodyReader 长度计算
        mark_strip_upstream_content_encoding(ctx);
        mark_strip_upstream_content_length(ctx);

        ctx.set_state(RequestDecompressState {
            algo,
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
        let algo = {
            let Some(state) = ctx.get_state::<RequestDecompressState>() else {
                return HookOutput::Ready(Ok(PluginAction::Continue));
            };
            state.algo
        };
        let compressed_bytes = match super::body_pipeline::drive_shared_body_chunk(
            "RequestDecompression",
            self.max_decompressed_size,
            &self.body_budget,
            ctx,
            body,
            end_of_stream,
        ) {
            super::body_pipeline::SharedBodyChunkOutcome::Buffering => {
                return HookOutput::Ready(Ok(PluginAction::Continue));
            }
            super::body_pipeline::SharedBodyChunkOutcome::Empty => Bytes::new(),
            super::body_pipeline::SharedBodyChunkOutcome::ShortCircuit(action) => {
                return HookOutput::Ready(Ok(action));
            }
            super::body_pipeline::SharedBodyChunkOutcome::Ready(bytes) => bytes,
        };
        let compressed_len = compressed_bytes.len();
        let max_size = self.max_decompressed_size;
        let max_ratio = self.max_decompression_ratio;

        // 基于实际可能产生的最大输出（压缩体体积 × 膨胀比上限，再截断到 max_size）判定是否卸载，
        // 避免默认 max_decompressed_size=10MB 导致 50 字节小请求也 100% 强制 Box::pin + spawn_blocking。
        let effective_max_output = compressed_len.saturating_mul(max_ratio).min(max_size);
        let offload = compressed_len > DECOMPRESS_OFFLOAD_THRESHOLD
            || effective_max_output > DECOMPRESS_MAX_SIZE_OFFLOAD_THRESHOLD;
        let budget = self.body_budget.clone();
        super::body_pipeline::run_with_offload(
            "RequestDecompression",
            "等待解压阻塞任务",
            offload,
            move || {
                let limits = DecompressLimits {
                    max_decompressed_size: max_size,
                    max_decompression_ratio: max_ratio,
                    budget: &budget,
                };
                decompress_bytes(algo, &compressed_bytes, &limits)
            },
            move |res| apply_decompressed_result(algo, compressed_len, res, body, ctx),
        )
    }
}

impl GatewayPluginWithConfig for RequestDecompressionPlugin {
    type Config = RequestDecompressionConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Self::create_with_config_and_context(config, &PluginBuildContext::default())
    }

    fn create_with_config_and_context(
        config: Self::Config,
        context: &PluginBuildContext,
    ) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::with_context(config, context).map_err(
            |error| crate::PluginError::construction(META.name, error),
        )?))
    }
}

crate::register_plugin!(
    RequestDecompressionPlugin,
    galax_plugin_schema::request_decompression::META
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PluginState, RequestCoreView};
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
        let mut ctx_state = PluginState::with_active_slot(0);
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
        ctx.set_state(RequestDecompressState {
            algo: DecompressAlgo::Gzip,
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
        let plugin = RequestDecompressionPlugin::with_context(
            RequestDecompressionConfig {
                algorithms: vec![DecompressAlgo::Gzip],
                max_decompressed_size: 2048,
                max_decompression_ratio: 100,
            },
            &PluginBuildContext::new(None).with_body_budget(budget.clone()),
        )
        .unwrap();

        let raw_payload = vec![b'x'; 512];
        let mut encoder = GzEncoder::new(Vec::new(), GzLevel::best());
        encoder.write_all(&raw_payload).unwrap();
        let compressed = encoder.finish().unwrap();
        assert!(compressed.len() < raw_payload.len());

        let mut session = crate::impls::test_support::mock_empty_session();
        {
            let mut ctx_state = PluginState::with_active_slot(0);
            let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
            ctx.set_state(RequestDecompressState {
                algo: DecompressAlgo::Gzip,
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
            assert_eq!(
                budget.used_bytes(),
                raw_payload.len(),
                "解压后原压缩体租约应已释放，全局预算应精确等于解压后字节数"
            );
        }
        assert_eq!(budget.used_bytes(), 0, "请求上下文析构后配额必须完整归还");
    }

    #[test]
    fn test_streaming_decompress_aborts_immediately_when_budget_exceeded() {
        let raw_payload = vec![b'B'; 64 * 1024];
        let mut encoder = GzEncoder::new(Vec::new(), GzLevel::best());
        encoder.write_all(&raw_payload).unwrap();
        let compressed = encoder.finish().unwrap();

        let tight_budget = BodyMemoryBudget::new(16 * 1024);
        let limits = DecompressLimits {
            max_decompressed_size: 1024 * 1024,
            max_decompression_ratio: 1000,
            budget: &tight_budget,
        };
        let err = decompress_bytes(DecompressAlgo::Gzip, &compressed, &limits)
            .expect_err("流式解压超出全局预算时必须中途立即中止");
        assert_eq!(err, DecompressError::BudgetExceeded);
        assert_eq!(
            tight_budget.used_bytes(),
            0,
            "解压中止后已预留的增量配额必须立即归还"
        );
    }
}
