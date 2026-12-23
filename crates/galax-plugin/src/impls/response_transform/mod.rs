use super::transform_ops::{CompiledTransformOp, try_compile_transforms};
use super::transform_patch::{JsonTransformFailure, StreamingPatchPlan, apply_patch_or_dom};
use crate::body_collector::{BodyBufferCollector, BufferResult};
use crate::context::PluginCtx;
use crate::runtime::{BodyMemoryBudget, PluginBuildContext};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, PluginErrorPolicy, PluginPhase, PluginPhases,
    ResponseBodyAction,
};
use bytes::Bytes;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use std::borrow::Cow;
use std::sync::Arc;

pub use galax_plugin_schema::response_transform::*;

/// 大于该阈值的响应在多线程 Tokio 运行时中通过 `block_in_place` 让渡工作线程，防止阻塞事件循环。
const BLOCK_IN_PLACE_THRESHOLD: usize = 16 * 1024;
/// 单次同步转换超过该耗时即记录告警，便于发现配置逼近 CPU 临界点。
const SLOW_TRANSFORM_WARN_MS: u64 = 5;

/// 暂存在 PluginCtx 中的转换状态
pub(crate) struct ResponseTransformState {
    pub(crate) collector: BodyBufferCollector,
}

/// 响应体转换插件：对上游 JSON 响应体执行字段级脱敏、重构、增删与重命名。
pub struct ResponseTransformPlugin {
    operations: Vec<CompiledTransformOp>,
    patch_plan: Option<StreamingPatchPlan>,
    status_codes: Vec<u16>,
    max_body_size: usize,
    fail_strategy: FailStrategy,
    body_budget: BodyMemoryBudget,
    sm4_headers: Vec<super::transform_ops::CompiledSm4HeaderOp>,
}

impl ResponseTransformPlugin {
    pub fn new(config: ResponseTransformConfig) -> anyhow::Result<Self> {
        Self::with_context(config, &PluginBuildContext::default())
    }

    pub fn with_context(
        config: ResponseTransformConfig,
        context: &PluginBuildContext,
    ) -> anyhow::Result<Self> {
        validate_config_fields(&config)?;

        let operations = try_compile_transforms(&config.operations)?;
        let patch_plan = StreamingPatchPlan::compile(&operations);
        let sm4_headers = super::transform_ops::compile_sm4_header_ops(&config.sm4_headers)?;
        Ok(Self {
            operations,
            patch_plan,
            status_codes: config.status_codes,
            max_body_size: config.max_body_size,
            fail_strategy: config.fail_strategy,
            body_budget: context.body_budget(),
            sm4_headers,
        })
    }
}
impl GatewayPlugin for ResponseTransformPlugin {
    fn name(&self) -> &'static str {
        META.name
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::RESPONSE_FILTER | PluginPhases::RESPONSE_BODY_FILTER
    }

    fn error_policy(&self, phase: PluginPhase) -> PluginErrorPolicy {
        match phase {
            PluginPhase::ResponseBodyFilter => PluginErrorPolicy::FailClosed,
            _ => phase.default_error_policy(),
        }
    }

    fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut PluginCtx,
    ) -> crate::PluginResult<()> {
        // 无响应体请求/状态码不应剥离 Content-Length 或注入分块头
        if session.req_header().method == http::Method::HEAD {
            return Ok(());
        }
        let status = upstream_response.status.as_u16();
        if upstream_response.status.is_informational() || matches!(status, 204 | 304) {
            return Ok(());
        }

        // 1. 检查状态码是否在白名单中
        if !self.status_codes.contains(&status) {
            return Ok(());
        }
        if !self.sm4_headers.is_empty() {
            match super::transform_ops::compute_sm4_header_updates(
                &upstream_response.headers,
                &self.sm4_headers,
            ) {
                Ok(updates) => {
                    for (name, val) in updates {
                        let _ = upstream_response.insert_header(name, val);
                    }
                }
                Err(err) => {
                    if self.fail_strategy == FailStrategy::Block500 {
                        log::warn!(
                            "ResponseTransform SM4 Header 处理失败，已按 Block500 拦截: {err}"
                        );
                        return Err(crate::PluginError::execution(
                            META.name,
                            "sm4_header",
                            format!("响应头 SM4 加解密失败: {err}"),
                        ));
                    }
                    log::warn!("ResponseTransform SM4 Header 处理失败，按 Passthrough 放行: {err}");
                }
            }
        }

        // 2. 若响应体已被压缩或非 JSON 类型，跳过 JSON 转换
        if crate::is_non_identity_content_encoding(&upstream_response.headers)
            || !crate::is_json_content_type(&upstream_response.headers)
        {
            return Ok(());
        }

        let content_length = crate::parse_content_length(&upstream_response.headers);
        if content_length == Some(0) {
            return Ok(());
        }

        // 4. 已知 Content-Length 超限时：Passthrough 策略直接流式透传（不删头、零缓冲）；
        // Block500 策略保留缓冲以便在 body 阶段安全阻断，防止超限绕过强制脱敏。
        if self.fail_strategy == FailStrategy::Passthrough
            && let Some(content_length) = content_length
            && content_length > self.max_body_size
        {
            log::warn!(
                "ResponseTransform: 上游响应 Content-Length [{}] 超出 max_body_size [{}], 按 Passthrough 策略原样流式透传",
                content_length,
                self.max_body_size
            );
            return Ok(());
        }

        let capacity_hint = content_length.unwrap_or(0);
        // 移除原始 Content-Length 与 Accept-Ranges；Pingora proxy_h1 仅在调用 response_filter 前
        // 检测是否缺省长度，因此此处移除后必须补齐 Transfer-Encoding: chunked 以免退化为 close-delimited
        let _ = upstream_response.remove_header(&http::header::CONTENT_LENGTH);
        let _ = upstream_response.remove_header(&http::header::ACCEPT_RANGES);
        if !upstream_response
            .headers
            .contains_key(http::header::TRANSFER_ENCODING)
        {
            if upstream_response.version == http::Version::HTTP_10 {
                upstream_response.set_version(http::Version::HTTP_11);
            }
            let _ = upstream_response.insert_header(
                &http::header::TRANSFER_ENCODING,
                http::HeaderValue::from_static("chunked"),
            );
        }

        let state = ResponseTransformState {
            collector: BodyBufferCollector::with_budget_and_capacity(
                self.max_body_size,
                self.body_budget.clone(),
                capacity_hint,
            ),
        };
        ctx.set_state(state);

        Ok(())
    }

    fn response_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut PluginCtx,
    ) -> crate::PluginResult<ResponseBodyAction> {
        let Some(state) = ctx.get_state_mut::<ResponseTransformState>() else {
            return Ok(ResponseBodyAction::Continue);
        };

        match state.collector.collect_chunk(body, end_of_stream) {
            BufferResult::Buffering => {
                // 中间块扣留等待整体转换
                Ok(ResponseBodyAction::Continue)
            }
            BufferResult::BudgetExhausted => {
                log::warn!("ResponseTransform: 全局 Body 缓冲内存配额耗尽，截断连接");
                Ok(ResponseBodyAction::Truncate {
                    reason: Cow::Borrowed("ResponseTransform: 全局 Body 缓冲内存配额耗尽"),
                })
            }
            BufferResult::Exceeded { current_len, limit } => {
                log::warn!(
                    "ResponseTransform: 响应体大小 [{}] 超出 max_body_size [{}], 截断连接",
                    current_len,
                    limit
                );
                Ok(ResponseBodyAction::Truncate {
                    reason: Cow::Owned(format!(
                        "响应体大小 ({} 字节) 超出最大缓冲上限 ({} 字节)",
                        current_len, limit
                    )),
                })
            }
            BufferResult::Completed(full_bytes) => self.transform_completed_body(body, full_bytes),
        }
    }
}

impl ResponseTransformPlugin {
    /// 对完整缓冲后的响应体执行同步 JSON 转换，并在耗时超阈值时发出告警。
    fn transform_completed_body(
        &self,
        body: &mut Option<Bytes>,
        full_bytes: Bytes,
    ) -> crate::PluginResult<ResponseBodyAction> {
        if full_bytes.is_empty() {
            return Ok(ResponseBodyAction::Continue);
        }
        let started = std::time::Instant::now();
        let input_len = full_bytes.len();
        let strict_validate = self.fail_strategy == FailStrategy::Block500;

        let run_transform = || match apply_patch_or_dom(
            "ResponseTransform",
            self.patch_plan.as_ref(),
            None,
            &full_bytes,
            &self.operations,
            strict_validate,
        ) {
            Ok(new_bytes) => {
                log::debug!(
                    "ResponseTransform: 成功完成响应体转换, 原大小: {} 字节 -> 新大小: {} 字节",
                    full_bytes.len(),
                    new_bytes.len()
                );
                *body = Some(Bytes::from(new_bytes));
                Ok(())
            }
            Err(JsonTransformFailure::Parse) => {
                if self.fail_strategy == FailStrategy::Block500 {
                    log::error!(
                        "ResponseTransform: 策略为 Block500, 拦截未脱敏响应体防止数据泄露 (BUG-5)"
                    );
                    *body = None;
                    return Err(ResponseBodyAction::Truncate {
                        reason: Cow::Borrowed("响应体 JSON 解析失败，策略 Block500 触发拦截"),
                    });
                }
                *body = Some(full_bytes);
                Ok(())
            }
            Err(JsonTransformFailure::Transform) => {
                if self.fail_strategy == FailStrategy::Block500 {
                    log::error!("ResponseTransform: 策略为 Block500, 字段转换失败，拦截响应体");
                    *body = None;
                    return Err(ResponseBodyAction::Truncate {
                        reason: Cow::Borrowed(
                            "响应体字段转换（如 SM4 加解密）失败，策略 Block500 触发短路",
                        ),
                    });
                }
                *body = Some(full_bytes);
                Ok(())
            }
            Err(JsonTransformFailure::Serialize) => {
                if self.fail_strategy == FailStrategy::Block500 {
                    log::error!("ResponseTransform: 策略为 Block500, 拦截损坏的响应体");
                    *body = None;
                    return Err(ResponseBodyAction::Truncate {
                        reason: Cow::Borrowed("响应体转换重新序列化失败，策略 Block500 触发短路"),
                    });
                }
                *body = Some(full_bytes);
                Ok(())
            }
        };

        // Pingora 的 response_body_filter 契约本身为同步签名，无法返回 Future；
        // 对较大 JSON 响应在多线程 Tokio 运行时中显式让出工作线程迁移其余并发任务。
        if let Err(truncate) = super::body_pipeline::run_sync_with_block_in_place(
            input_len,
            BLOCK_IN_PLACE_THRESHOLD,
            run_transform,
        ) {
            return Ok(truncate);
        }
        let elapsed = started.elapsed();
        if elapsed.as_millis() as u64 >= SLOW_TRANSFORM_WARN_MS {
            log::warn!(
                "ResponseTransform: 同步响应转换耗时 {} ms，输入 {} 字节，已接近 Worker 阻塞风险阈值",
                elapsed.as_millis(),
                input_len
            );
        } else {
            log::debug!(
                "ResponseTransform: 同步响应转换耗时 {} us，输入 {} 字节",
                elapsed.as_micros(),
                input_len
            );
        }
        Ok(ResponseBodyAction::Continue)
    }
}

impl GatewayPluginWithConfig for ResponseTransformPlugin {
    type Config = ResponseTransformConfig;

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
    ResponseTransformPlugin,
    galax_plugin_schema::response_transform::META
);

#[cfg(test)]
mod tests;
