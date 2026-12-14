use super::transform_ops::{CompiledTransformOp, TransformOp, compile_transforms};
use super::transform_patch::{JsonTransformFailure, StreamingPatchPlan, apply_patch_or_dom};
use crate::body_collector::{BodyBufferCollector, BufferResult};
use crate::context::PluginCtx;
use crate::runtime::{BodyBudgetCell, PluginBuildContext};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, PluginErrorPolicy, PluginPhase, PluginPhases,
    ResponseBodyAction,
};
use bytes::Bytes;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Deserialize;
use std::borrow::Cow;
use std::sync::Arc;

fn default_200_status() -> Vec<u16> {
    vec![200]
}

/// 同步 response_body_filter 内的默认安全处理上限。
const DEFAULT_SYNC_MAX_BODY_SIZE: usize = 64 * 1024;
/// 同步 JSON 转换允许配置的硬上限，超过时必须改用异步卸载方案。
const MAX_SYNC_BODY_SIZE: usize = 128 * 1024;
/// 大于该阈值的响应在多线程 Tokio 运行时中通过 `block_in_place` 让渡工作线程，防止阻塞事件循环。
const BLOCK_IN_PLACE_THRESHOLD: usize = 16 * 1024;
/// 单次同步转换超过该耗时即记录告警，便于发现配置逼近 CPU 临界点。
const SLOW_TRANSFORM_WARN_MS: u64 = 5;

fn default_sync_max_body_size() -> usize {
    DEFAULT_SYNC_MAX_BODY_SIZE
}

/// 响应体转换失败时的容错策略 (BUG-5, 问题 16)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FailStrategy {
    #[default]
    Passthrough,
    #[serde(alias = "block_500")]
    Block500,
}

/// 响应体转换插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct ResponseTransformConfig {
    /// 字段操作列表，按顺序执行
    pub operations: Vec<TransformOp>,
    /// 触发转换的 HTTP 响应状态码列表，默认 [200]
    #[serde(default = "default_200_status")]
    pub status_codes: Vec<u16>,
    /// 响应体最大处理大小（字节），超过则截断停止转换，默认 512KB
    #[serde(default = "default_sync_max_body_size")]
    pub max_body_size: usize,
    /// 解析或序列化失败时的容错策略：Passthrough（透传原始响应）或 Block500（阻断响应体防止敏感数据泄露 BUG-5）
    #[serde(default)]
    pub fail_strategy: FailStrategy,
}

/// 暂存在 PluginCtx 中的转换状态
struct ResponseTransformState {
    collector: BodyBufferCollector,
}

/// 响应体转换插件：对上游 JSON 响应体执行字段级脱敏、重构、增删与重命名。
pub struct ResponseTransformPlugin {
    operations: Vec<CompiledTransformOp>,
    patch_plan: Option<StreamingPatchPlan>,
    status_codes: Vec<u16>,
    max_body_size: usize,
    fail_strategy: FailStrategy,
    body_budget: BodyBudgetCell,
}

impl ResponseTransformPlugin {
    pub fn new(config: ResponseTransformConfig) -> anyhow::Result<Self> {
        if config.max_body_size == 0 {
            anyhow::bail!("max_body_size 不能为 0");
        }
        if config.max_body_size > MAX_SYNC_BODY_SIZE {
            anyhow::bail!(
                "ResponseTransform max_body_size({} 字节) 超过同步转换硬上限 {} 字节，请降低处理体量",
                config.max_body_size,
                MAX_SYNC_BODY_SIZE
            );
        }

        let operations = compile_transforms(&config.operations);
        let patch_plan = StreamingPatchPlan::compile(&operations);
        Ok(Self {
            operations,
            patch_plan,
            status_codes: config.status_codes,
            max_body_size: config.max_body_size,
            fail_strategy: config.fail_strategy,
            body_budget: BodyBudgetCell::default(),
        })
    }
}
impl GatewayPlugin for ResponseTransformPlugin {
    fn name(&self) -> &'static str {
        "ResponseTransform"
    }

    fn attach_build_context(&self, context: &PluginBuildContext) {
        self.body_budget.set(context.body_budget());
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::RESPONSE_FILTER | PluginPhases::RESPONSE_BODY_FILTER
    }

    fn error_policy(&self, phase: PluginPhase) -> PluginErrorPolicy {
        match phase {
            PluginPhase::ResponseBody => PluginErrorPolicy::FailClosed,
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
        let _ = upstream_response.remove_header(http::header::CONTENT_LENGTH.as_str());
        let _ = upstream_response.remove_header(http::header::ACCEPT_RANGES.as_str());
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
                self.body_budget.get(),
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
            BufferResult::Completed(full_bytes) => {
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
                    Err(JsonTransformFailure::ParseFailed) => {
                        if self.fail_strategy == FailStrategy::Block500 {
                            log::error!(
                                "ResponseTransform: 策略为 Block500, 拦截未脱敏响应体防止数据泄露 (BUG-5)"
                            );
                            *body = None;
                            return Err(ResponseBodyAction::Truncate {
                                reason: Cow::Borrowed(
                                    "响应体 JSON 解析失败，策略 Block500 触发拦截",
                                ),
                            });
                        }
                        *body = Some(full_bytes);
                        Ok(())
                    }
                    Err(JsonTransformFailure::SerializeFailed) => {
                        if self.fail_strategy == FailStrategy::Block500 {
                            log::error!("ResponseTransform: 策略为 Block500, 拦截损坏的响应体");
                            *body = None;
                            return Err(ResponseBodyAction::Truncate {
                                reason: Cow::Borrowed(
                                    "响应体转换重新序列化失败，策略 Block500 触发短路",
                                ),
                            });
                        }
                        *body = Some(full_bytes);
                        Ok(())
                    }
                };

                // Pingora 的 response_body_filter 契约本身为同步签名，无法返回 Future；
                // 对较大 JSON 响应在多线程 Tokio 运行时中显式让出工作线程迁移其余并发任务。
                let outcome = if input_len > BLOCK_IN_PLACE_THRESHOLD
                    && tokio::runtime::Handle::try_current().is_ok_and(|h| {
                        matches!(
                            h.runtime_flavor(),
                            tokio::runtime::RuntimeFlavor::MultiThread
                        )
                    }) {
                    tokio::task::block_in_place(run_transform)
                } else {
                    run_transform()
                };
                if let Err(truncate) = outcome {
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
    }
}

impl GatewayPluginWithConfig for ResponseTransformPlugin {
    type Config = ResponseTransformConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        if config.max_body_size == 0 {
            return Err(anyhow::anyhow!("max_body_size 不能为 0").into());
        }
        if config.max_body_size > MAX_SYNC_BODY_SIZE {
            return Err(anyhow::anyhow!(
                "ResponseTransform max_body_size({} 字节) 超过同步转换硬上限 {} 字节",
                config.max_body_size,
                MAX_SYNC_BODY_SIZE
            )
            .into());
        }
        Ok(())
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(
    ResponseTransformPlugin,
    "ResponseTransform",
    "响应体转换 (ResponseTransform)",
    "对上游 JSON 响应体执行字段级脱敏、重构、增删与重命名，实现统一响应结构与敏感数据擦除。",
    "traffic"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_response_transform_config_deserialization() {
        let json = serde_json::json!({
            "operations": [
                {
                    "action": "remove",
                    "path": "$.user.password_hash"
                },
                {
                    "action": "set",
                    "path": "$.source",
                    "value": "api-gateway"
                }
            ],
            "status_codes": [200, 201],
            "max_body_size": 65536,
            "fail_strategy": "block500"
        });
        let config: ResponseTransformConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.operations.len(), 2);
        assert_eq!(config.status_codes, vec![200, 201]);
        assert_eq!(config.max_body_size, 65536);
        assert_eq!(config.fail_strategy, FailStrategy::Block500);

        let plugin = ResponseTransformPlugin::new(config);
        assert!(plugin.is_ok());
    }

    #[test]
    fn test_response_transform_fail_closed_on_invalid_json() {
        let config = ResponseTransformConfig {
            operations: vec![TransformOp::Remove {
                path: "$.password".to_string(),
            }],
            status_codes: vec![200],
            max_body_size: 1024,
            fail_strategy: FailStrategy::Block500,
        };
        let plugin = ResponseTransformPlugin::new(config).unwrap();

        let mut session = crate::impls::test_support::mock_empty_session();
        let mut ctx = PluginCtx::default();
        ctx.set_state(ResponseTransformState {
            collector: BodyBufferCollector::new(1024),
        });

        // 畸形/非 JSON 数据
        let mut chunk = Some(Bytes::from_static(b"invalid-json-content-with-secret-data"));
        let act = plugin
            .response_body_filter(&mut session, &mut chunk, true, &mut ctx)
            .unwrap();

        // 策略为 Block500 时必须阻断并清空 body (BUG-5)
        match act {
            ResponseBodyAction::Truncate { .. } => {}
            _ => panic!("Block500 策略下非法 JSON 应当返回 ShortCircuit 阻断"),
        }
        assert!(chunk.is_none());
    }

    #[test]
    fn test_response_transform_streaming_and_exceeded() {
        let config = ResponseTransformConfig {
            operations: vec![TransformOp::Remove {
                path: "$.secret".to_string(),
            }],
            status_codes: vec![200],
            max_body_size: 30,
            fail_strategy: FailStrategy::Passthrough,
        };
        let plugin = ResponseTransformPlugin::new(config).unwrap();

        let mut session = crate::impls::test_support::mock_empty_session();
        let mut ctx = PluginCtx::default();
        ctx.set_state(ResponseTransformState {
            collector: BodyBufferCollector::new(30),
        });

        // 块 1: 扣留
        let mut chunk1 = Some(Bytes::from_static(b"{\"secret\":\"123\","));
        let act1 = plugin
            .response_body_filter(&mut session, &mut chunk1, false, &mut ctx)
            .unwrap();
        assert_eq!(act1, ResponseBodyAction::Continue);
        assert!(chunk1.as_ref().is_some_and(Bytes::is_empty));

        // 块 2: 结束，脱敏并写回
        let mut chunk2 = Some(Bytes::from_static(b"\"ok\":true}"));
        let act2 = plugin
            .response_body_filter(&mut session, &mut chunk2, true, &mut ctx)
            .unwrap();
        assert_eq!(act2, ResponseBodyAction::Continue);
        let transformed = chunk2.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&transformed).unwrap();
        assert!(parsed.get("secret").is_none());
        assert_eq!(parsed["ok"], true);

        // 超限截断测试
        let mut ctx_overflow = PluginCtx::default();
        ctx_overflow.set_state(ResponseTransformState {
            collector: BodyBufferCollector::new(10),
        });
        let mut big = Some(Bytes::from_static(b"123456789012345"));
        let act_overflow = plugin
            .response_body_filter(&mut session, &mut big, false, &mut ctx_overflow)
            .unwrap();
        match act_overflow {
            ResponseBodyAction::Truncate { .. } => {}
            _ => panic!("超限应当返回 ShortCircuit 截断"),
        }
    }

    #[tokio::test]
    async fn test_response_transform_passthrough_skips_oversized_content_length() {
        let mut session = crate::impls::test_support::mock_session(
            b"GET /big HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;

        // 1. Passthrough: Content-Length 超限直接跳过，保留 Content-Length 且不写入状态
        let pt_plugin = ResponseTransformPlugin::new(ResponseTransformConfig {
            operations: vec![TransformOp::Remove {
                path: "secret".to_string(),
            }],
            status_codes: vec![200],
            max_body_size: 100,
            fail_strategy: FailStrategy::Passthrough,
        })
        .unwrap();

        let mut resp_pt = ResponseHeader::build(200, None).unwrap();
        resp_pt
            .insert_header("Content-Type", "application/json")
            .unwrap();
        resp_pt.insert_header("Content-Length", "1024").unwrap();

        let mut ctx_pt = PluginCtx::default();
        pt_plugin
            .response_filter(&mut session, &mut resp_pt, &mut ctx_pt)
            .unwrap();
        assert_eq!(
            resp_pt
                .headers
                .get("Content-Length")
                .unwrap()
                .to_str()
                .unwrap(),
            "1024"
        );
        assert!(ctx_pt.get_state::<ResponseTransformState>().is_none());

        // 2. Block500: 仍移除 Content-Length 并进入收集状态以便截断保护
        let blk_plugin = ResponseTransformPlugin::new(ResponseTransformConfig {
            operations: vec![TransformOp::Remove {
                path: "secret".to_string(),
            }],
            status_codes: vec![200],
            max_body_size: 100,
            fail_strategy: FailStrategy::Block500,
        })
        .unwrap();

        let mut resp_blk = ResponseHeader::build(200, None).unwrap();
        resp_blk
            .insert_header("Content-Type", "application/json")
            .unwrap();
        resp_blk.insert_header("Content-Length", "1024").unwrap();

        let mut ctx_blk = PluginCtx::default();
        blk_plugin
            .response_filter(&mut session, &mut resp_blk, &mut ctx_blk)
            .unwrap();
        assert!(resp_blk.headers.get("Content-Length").is_none());
        assert!(ctx_blk.get_state::<ResponseTransformState>().is_some());
    }

    #[tokio::test]
    async fn test_response_filter_adds_chunked_encoding_and_skips_head_request() {
        let plugin = ResponseTransformPlugin::new(ResponseTransformConfig {
            operations: vec![TransformOp::Set {
                path: "$.ok".to_string(),
                value: serde_json::json!(true),
            }],
            status_codes: vec![200],
            max_body_size: 4096,
            fail_strategy: FailStrategy::Passthrough,
        })
        .unwrap();

        // 1. 普通 GET JSON 响应：剥离 Content-Length/Accept-Ranges 并补齐 Transfer-Encoding: chunked
        let mut get_session = crate::impls::test_support::mock_session(
            b"GET /data HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        let mut resp = ResponseHeader::build(200, None).unwrap();
        resp.set_version(http::Version::HTTP_10);
        resp.insert_header("Content-Type", "application/json")
            .unwrap();
        resp.insert_header("Content-Length", "128").unwrap();
        resp.insert_header("Accept-Ranges", "bytes").unwrap();

        let mut ctx = PluginCtx::default();
        plugin
            .response_filter(&mut get_session, &mut resp, &mut ctx)
            .unwrap();
        assert_eq!(resp.version, http::Version::HTTP_11);
        assert!(resp.headers.get("Content-Length").is_none());
        assert!(resp.headers.get("Accept-Ranges").is_none());
        assert_eq!(
            resp.headers
                .get("Transfer-Encoding")
                .and_then(|v| v.to_str().ok()),
            Some("chunked")
        );
        assert!(ctx.get_state::<ResponseTransformState>().is_some());

        // 2. HEAD 请求不应剥离 Content-Length 或注入分块传输头
        let mut head_session = crate::impls::test_support::mock_session(
            b"HEAD /data HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        let mut head_resp = ResponseHeader::build(200, None).unwrap();
        head_resp
            .insert_header("Content-Type", "application/json")
            .unwrap();
        head_resp.insert_header("Content-Length", "128").unwrap();

        let mut head_ctx = PluginCtx::default();
        plugin
            .response_filter(&mut head_session, &mut head_resp, &mut head_ctx)
            .unwrap();
        assert_eq!(
            head_resp
                .headers
                .get("Content-Length")
                .and_then(|v| v.to_str().ok()),
            Some("128")
        );
        assert!(head_resp.headers.get("Transfer-Encoding").is_none());
        assert!(head_ctx.get_state::<ResponseTransformState>().is_none());
    }

    #[test]
    fn test_response_transform_zero_dom_equivalence_and_block500_strict_sibling_check() {
        let ops = vec![
            TransformOp::Remove {
                path: "user.secret".to_string(),
            },
            TransformOp::Set {
                path: "user.gateway".to_string(),
                value: serde_json::json!("galax"),
            },
        ];

        // 1. 验证 Zero-DOM 补丁结果与 DOM 路径完全一致
        let passthrough = ResponseTransformPlugin::new(ResponseTransformConfig {
            operations: ops.clone(),
            status_codes: vec![200],
            max_body_size: 4096,
            fail_strategy: FailStrategy::Passthrough,
        })
        .unwrap();
        assert!(passthrough.patch_plan.is_some());

        let input = br#"{"user":{"name":"alice","secret":"xyz"},"items":[1,2,3]}"#;
        let mut session = crate::impls::test_support::mock_empty_session();
        let mut ctx = PluginCtx::default();
        ctx.set_state(ResponseTransformState {
            collector: BodyBufferCollector::new(4096),
        });
        let mut chunk = Some(Bytes::from_static(input));
        let act = passthrough
            .response_body_filter(&mut session, &mut chunk, true, &mut ctx)
            .unwrap();
        assert_eq!(act, ResponseBodyAction::Continue);
        let actual: serde_json::Value = serde_json::from_slice(&chunk.unwrap()).unwrap();
        let expected = serde_json::json!({
            "user": { "name": "alice", "gateway": "galax" },
            "items": [1, 2, 3]
        });
        assert_eq!(actual, expected);

        // 2. 验证 Block500 下即使兄弟数组里藏有非法语法，也不会因 Zero-DOM 跳值而放行
        let block = ResponseTransformPlugin::new(ResponseTransformConfig {
            operations: ops,
            status_codes: vec![200],
            max_body_size: 4096,
            fail_strategy: FailStrategy::Block500,
        })
        .unwrap();
        let mut ctx_blk = PluginCtx::default();
        ctx_blk.set_state(ResponseTransformState {
            collector: BodyBufferCollector::new(4096),
        });
        let mut bad_chunk = Some(Bytes::from_static(
            br#"{"user":{"name":"alice","secret":"xyz"},"items":[bad_token]}"#,
        ));
        let act_blk = block
            .response_body_filter(&mut session, &mut bad_chunk, true, &mut ctx_blk)
            .unwrap();
        assert!(matches!(act_blk, ResponseBodyAction::Truncate { .. }));
        assert!(bad_chunk.is_none());
    }
}

#[cfg(test)]
mod sync_limit_tests {
    use super::*;

    #[test]
    fn rejects_body_size_above_sync_hard_limit() {
        let config = ResponseTransformConfig {
            operations: Vec::new(),
            status_codes: vec![200],
            max_body_size: MAX_SYNC_BODY_SIZE + 1,
            fail_strategy: FailStrategy::Passthrough,
        };
        assert!(ResponseTransformPlugin::new(config).is_err());
    }
}
