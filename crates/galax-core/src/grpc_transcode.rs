//! 数据面 HTTP/JSON ↔ gRPC 自动转码协议处理器（支持 Unary 与 Server Streaming 转 SSE）。
//!
//! # 设计原理（Why）
//! - 转码绑定在编译期展开为一等 [`crate::engine::CompiledRoute`] 注入主路由树，
//!   自动共享全局插件链（鉴权、限流、WAF、CORS、RequestId）、`ServiceSlot`、`timeout_slot`
//!   与路由级指标；
//! - 上游选点直接复用 [`ProxyEngine::select_matched_lb_peer`] 与
//!   [`ProxyEngine::resolve_direct_peer_compiled`]，彻底消除旁路 LB 与裸 `lookup_host`；
//! - 请求体缓冲接入全局 [`galax_plugin::BodyMemoryBudget`]，超限（413）、配额耗尽（503）
//!   与编码失败（400）均在异步请求体阶段直接短路写回响应并记账，不再借 `ProxyErrorCode` 伪装上游错误；
//! - 大请求体（>= 64 KiB）的 JSON → Protobuf 反射编码自动卸载至 `spawn_blocking`，避免阻塞 Pingora 工作线程；
//! - 同时在响应头与 HTTP/2 Trailers 写入 `ctx.plugin.set_protocol_status`，保证访问日志
//!   `grpc_status` / `grpc_message` 准确落值，且不在 Trailer 阶段覆写已发出的 HTTP 状态码。

use std::any::Any;
use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use galax_grpc_transcode::{
    CompiledTranscodeBinding, GrpcFrameDecoder, TranscodeMatch, decode_protobuf_payload_to_json,
    encode_http_request_to_grpc_frame, grpc_status_to_http_status,
};
use galax_model::UpstreamProtocol;
use galax_plugin::{BodyBufferCollector, BodyMemoryBudget, BodyMemoryReservation, BufferResult};
use http::header::{CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, TE};
use http::{Method, Uri};
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;

use crate::engine::ProxyEngine;
use crate::error::GatewayErrorResponse;
use crate::metrics::GatewayMetrics;
use crate::proxy::RequestState;
use crate::proxy::protocol::{CodecBodyOutput, StreamCodecFactory, StreamCodecSession};
use crate::proxy::short_circuit::{record_short_circuit, respond_decorated_short_circuit};

/// 触发 `spawn_blocking` 卸载的大请求体阈值（64 KiB），避免大 JSON 反射编码阻塞 Pingora I/O 线程。
const GRPC_ENCODE_BLOCKING_THRESHOLD_BYTES: usize = 64 * 1024;
/// Pingora 同步 `response_body_filter` 回调中允许单帧同步反射解码的硬上限（4 MiB）。
///
/// # 设计原理（Why）
/// Pingora 0.9 的 `response_body_filter` 为同步方法，运行在 Tokio 工作线程上。
/// 即使路由配置了更大的 `max_response_frame_bytes`，同步解码单帧也必须受此硬上限约束，
/// 防止超大 Protobuf 反射解码与 JSON 序列化长时间阻塞同线程上的其他普通 HTTP 连接。
const MAX_SYNC_RESPONSE_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// 单笔 gRPC 转码请求的冷路径状态。
pub(crate) struct GrpcTranscodeCtx {
    pub matched: TranscodeMatch,
    pub query_params: Vec<(String, String)>,
    /// 接入全局 `BodyMemoryBudget` 的有界请求体收集器（RAII 自动归还配额）。
    pub req_body_collector: BodyBufferCollector,
    pub req_body_encoded: bool,
    pub frame_decoder: GrpcFrameDecoder,
    /// 响应侧帧解码缓冲共享的全局 `BodyMemoryBudget` 租约（RAII 自动归还配额）。
    resp_budget_reservation: BodyMemoryReservation,
    pub unary_json_sent: bool,
    /// 上游原始 HTTP 状态码（用于 Unary 空体且无 `grpc-status` 头时兜底输出结构化错误 JSON）。
    upstream_http_status: Option<u16>,
    /// 上游响应头是否已携带 `grpc-status`（Trailers-Only 错误）。
    saw_grpc_status_header: bool,
}

impl GrpcTranscodeCtx {
    pub(crate) fn new(
        matched: TranscodeMatch,
        query_params: Vec<(String, String)>,
        body_budget: BodyMemoryBudget,
    ) -> Self {
        let max_req = matched.binding.max_request_body_bytes;
        let max_frame = matched
            .binding
            .max_response_frame_bytes
            .min(MAX_SYNC_RESPONSE_FRAME_BYTES);
        Self {
            matched,
            query_params,
            req_body_collector: BodyBufferCollector::with_budget(max_req, body_budget.clone()),
            req_body_encoded: false,
            frame_decoder: GrpcFrameDecoder::new(max_frame),
            resp_budget_reservation: BodyMemoryReservation::new(body_budget),
            unary_json_sent: false,
            upstream_http_status: None,
            saw_grpc_status_header: false,
        }
    }

    /// 终止响应帧解码并立即归还响应侧内存配额。
    #[inline]
    fn abort_response_decoder(&mut self) {
        self.frame_decoder.abort();
        self.resp_budget_reservation.clear();
    }

    /// 在喂入响应字节块前按增量申请全局 `BodyMemoryBudget` 配额。
    #[inline]
    fn reserve_response_chunk(&mut self, chunk_len: usize) -> bool {
        let projected = self.frame_decoder.buffered_len().saturating_add(chunk_len);
        let extra = projected.saturating_sub(self.resp_budget_reservation.bytes());
        self.resp_budget_reservation.try_grow(extra)
    }

    /// 解包消费后按当前实际残留缓冲收缩响应侧内存租约。
    #[inline]
    fn reconcile_response_budget(&mut self) {
        self.resp_budget_reservation
            .shrink_to(self.frame_decoder.buffered_len());
    }
}

/// gRPC 自动转码流式协议会话工厂（实现开放扩展点 [`StreamCodecFactory`]）。
pub(crate) struct GrpcStreamCodecFactory {
    binding: CompiledTranscodeBinding,
}

impl GrpcStreamCodecFactory {
    pub(crate) fn new(binding: CompiledTranscodeBinding) -> Self {
        Self { binding }
    }
}

impl StreamCodecFactory for GrpcStreamCodecFactory {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn same_binding(&self, other: &dyn StreamCodecFactory) -> bool {
        other
            .as_any()
            .downcast_ref::<Self>()
            .is_some_and(|rhs| Arc::ptr_eq(&self.binding.binding, &rhs.binding.binding))
    }

    fn start_session(
        &self,
        req: &RequestHeader,
        body_budget: BodyMemoryBudget,
    ) -> Option<Box<dyn StreamCodecSession>> {
        let tc = GrpcTranscodeHandler::from_compiled_binding(&self.binding, req, body_budget)?;
        Some(Box::new(GrpcStreamCodecSession { tc }))
    }
}

/// 单笔 gRPC 转码请求的流式协议会话（实现 [`StreamCodecSession`]，完全与核心上下文解耦）。
struct GrpcStreamCodecSession {
    tc: GrpcTranscodeCtx,
}

#[async_trait]
impl StreamCodecSession for GrpcStreamCodecSession {
    fn target_service_override(&self) -> Option<&str> {
        Some(self.tc.matched.binding.service_id.as_str())
    }

    async fn upstream_peer(
        &mut self,
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut RequestState,
    ) -> Option<pingora::Result<Box<HttpPeer>>> {
        Some(GrpcTranscodeHandler::on_upstream_peer(engine, session, ctx).await)
    }

    fn on_request_body<'a>(
        &'a mut self,
        metrics: &'a GatewayMetrics,
        session: &'a mut Session,
        ctx: &'a mut RequestState,
        body: &'a mut Option<Bytes>,
        end_of_stream: bool,
    ) -> CodecBodyOutput<'a> {
        if self.tc.req_body_encoded {
            return CodecBodyOutput::Ready(Ok(()));
        }
        let collected = match self
            .tc
            .req_body_collector
            .collect_chunk(body, end_of_stream)
        {
            BufferResult::Buffering => return CodecBodyOutput::Ready(Ok(())),
            BufferResult::Exceeded { current_len, limit } => {
                let full_method = self.tc.matched.binding.full_method.clone();
                log::warn!(
                    "gRPC 转码请求体超过上限 [method={full_method}, size={current_len}, limit={limit}]"
                );
                let target_svc = self.tc.matched.binding.service_id.clone();
                return CodecBodyOutput::Pending(Box::pin(
                    GrpcTranscodeHandler::short_circuit_request_error(
                        metrics,
                        session,
                        ctx,
                        body,
                        413,
                        "PAYLOAD_TOO_LARGE",
                        format!("gRPC 转码服务 [{target_svc}] 请求体大小超过允许上限"),
                    ),
                ));
            }
            BufferResult::BudgetExhausted => {
                let full_method = self.tc.matched.binding.full_method.clone();
                log::warn!(
                    "gRPC 转码请求体触发全局 BodyMemoryBudget 配额上限 [method={full_method}]"
                );
                let target_svc = self.tc.matched.binding.service_id.clone();
                return CodecBodyOutput::Pending(Box::pin(
                    GrpcTranscodeHandler::short_circuit_request_error(
                        metrics,
                        session,
                        ctx,
                        body,
                        503,
                        "BODY_BUDGET_EXHAUSTED",
                        format!(
                            "gRPC 转码服务 [{target_svc}] 触发全局 Body 内存配额上限，请稍后重试"
                        ),
                    ),
                ));
            }
            BufferResult::Completed(collected) => {
                self.tc.req_body_encoded = true;
                collected
            }
        };

        if collected.len() < GRPC_ENCODE_BLOCKING_THRESHOLD_BYTES {
            return match encode_http_request_to_grpc_frame(
                &self.tc.matched.binding,
                &self.tc.matched.path_params,
                &self.tc.query_params,
                &collected,
            ) {
                Ok(frame) => {
                    *body = Some(frame);
                    CodecBodyOutput::Ready(Ok(()))
                }
                Err(err) => {
                    log::warn!("HTTP 请求转码为 gRPC 失败: {err}");
                    let target_svc = self.tc.matched.binding.service_id.clone();
                    CodecBodyOutput::Pending(Box::pin(
                        GrpcTranscodeHandler::short_circuit_request_error(
                            metrics,
                            session,
                            ctx,
                            body,
                            400,
                            "GRPC_TRANSCODE_ENCODE_FAILED",
                            format!("gRPC 转码服务 [{target_svc}] 请求参数或 JSON 体编码失败"),
                        ),
                    ))
                }
            };
        }

        let binding = Arc::clone(&self.tc.matched.binding);
        let path_params = self.tc.matched.path_params.clone();
        let query_params = self.tc.query_params.clone();
        let target_svc = self.tc.matched.binding.service_id.clone();
        CodecBodyOutput::Pending(Box::pin(async move {
            let encode_result = tokio::task::spawn_blocking(move || {
                encode_http_request_to_grpc_frame(&binding, &path_params, &query_params, &collected)
            })
            .await
            .map_err(|err| format!("gRPC 请求体编码阻塞任务异常退出: {err}"))
            .and_then(|res| res.map_err(|err| err.to_string()));
            match encode_result {
                Ok(frame) => {
                    *body = Some(frame);
                    Ok(())
                }
                Err(err) => {
                    log::warn!("HTTP 请求转码为 gRPC 失败: {err}");
                    GrpcTranscodeHandler::short_circuit_request_error(
                        metrics,
                        session,
                        ctx,
                        body,
                        400,
                        "GRPC_TRANSCODE_ENCODE_FAILED",
                        format!("gRPC 转码服务 [{target_svc}] 请求参数或 JSON 体编码失败"),
                    )
                    .await
                }
            }
        }))
    }

    fn on_upstream_request(&mut self, upstream_request: &mut RequestHeader) {
        GrpcTranscodeHandler::on_upstream_request_filter(&self.tc, upstream_request);
    }

    fn on_response_header(
        &mut self,
        ctx: &mut RequestState,
        upstream_response: &mut ResponseHeader,
    ) {
        GrpcTranscodeHandler::on_response_filter(&mut self.tc, ctx, upstream_response);
    }

    fn on_response_body(
        &mut self,
        _engine: &ProxyEngine,
        _ctx: &mut RequestState,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) -> bool {
        GrpcTranscodeHandler::on_response_body_filter(&mut self.tc, body, end_of_stream);
        true
    }

    fn on_response_trailers(
        &mut self,
        ctx: &mut RequestState,
        upstream_trailers: &HeaderMap,
    ) -> Option<Bytes> {
        GrpcTranscodeHandler::on_response_trailer_filter(&mut self.tc, ctx, upstream_trailers)
    }
}

/// HTTP/JSON ↔ gRPC 转码协议执行器。
pub(crate) struct GrpcTranscodeHandler;

impl GrpcTranscodeHandler {
    /// 直接从主路由节点嵌入的预编译绑定构造转码上下文（单次匹配，消除二次线性扫描）。
    pub(crate) fn from_compiled_binding(
        compiled: &CompiledTranscodeBinding,
        req: &RequestHeader,
        body_budget: BodyMemoryBudget,
    ) -> Option<GrpcTranscodeCtx> {
        let path_params = compiled.extract_path_params(req.uri.path())?;
        let mut query_params = Vec::new();
        if let Some(q) = req.uri.query() {
            for pair in q.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    query_params.push((
                        galax_model::url_util::percent_decode(k),
                        galax_model::url_util::percent_decode(v),
                    ));
                }
            }
        }
        Some(GrpcTranscodeCtx::new(
            TranscodeMatch {
                binding: Arc::clone(&compiled.binding),
                path_params,
            },
            query_params,
            body_budget,
        ))
    }

    /// 复用主路由统一上游装配管线构建强制 HTTP/2 的 [`HttpPeer`]。
    pub(crate) async fn on_upstream_peer(
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut RequestState,
    ) -> pingora::Result<Box<HttpPeer>> {
        engine
            .resolve_compiled_upstream_peer(session, ctx, Some(UpstreamProtocol::Http2), false)
            .await
    }

    /// 统一写回 gRPC 转码本地请求校验/配额短路响应，直接走 `ShortCircuited` 终态通道。
    async fn short_circuit_request_error(
        metrics: &GatewayMetrics,
        session: &mut Session,
        ctx: &mut RequestState,
        body: &mut Option<Bytes>,
        status: u16,
        err_code: &'static str,
        err_msg: String,
    ) -> pingora::Result<()> {
        ctx.mark_short_circuit(status, "grpc_transcode", Some(Cow::Borrowed(err_code)));
        let err_body = GatewayErrorResponse::new_json(Some(err_code), "Gateway Error", &err_msg);
        respond_decorated_short_circuit(session, ctx, status, err_body, None).await?;
        record_short_circuit(metrics, ctx, session, "grpc_transcode", status);
        *body = None;
        Err(pingora::Error::new(pingora::ErrorType::ReadError))
    }

    /// 改写发往上游的请求头为标准 gRPC HTTP/2 请求格式。
    pub(crate) fn on_upstream_request_filter(
        tc: &GrpcTranscodeCtx,
        upstream_request: &mut RequestHeader,
    ) {
        let grpc_path = tc.matched.binding.grpc_path.as_str();
        upstream_request.set_method(Method::POST);
        if let Ok(uri) = grpc_path.parse::<Uri>() {
            upstream_request.set_uri(uri);
        }
        let _ = upstream_request.insert_header(CONTENT_TYPE, "application/grpc");
        let _ = upstream_request.insert_header(TE, "trailers");
        let _ = upstream_request.remove_header(&CONTENT_LENGTH);
    }

    /// 改写下游响应头：映射 Trailers-Only 场景的 `grpc-status` 到 HTTP 状态码并记录协议状态；
    /// Unary 输出 JSON，Server Streaming 输出 SSE。
    pub(crate) fn on_response_filter(
        tc: &mut GrpcTranscodeCtx,
        ctx: &mut RequestState,
        upstream_response: &mut ResponseHeader,
    ) {
        let is_streaming = tc.matched.binding.is_server_streaming;
        tc.upstream_http_status = Some(upstream_response.status.as_u16());

        if let Some(code) = parse_grpc_status(&upstream_response.headers) {
            tc.saw_grpc_status_header = true;
            let grpc_msg = parse_grpc_message(&upstream_response.headers);
            ctx.plugin.set_protocol_status(code.max(0) as u32, grpc_msg);
            let http_status = grpc_status_to_http_status(code);
            let _ = upstream_response.set_status(http_status);
            ctx.set_upstream_status(http_status);
            tc.upstream_http_status = Some(http_status);
        }

        let _ = upstream_response.remove_header(&CONTENT_LENGTH);
        if is_streaming {
            ctx.lifecycle.mark_long_connection();
            let _ =
                upstream_response.insert_header(CONTENT_TYPE, "text/event-stream; charset=utf-8");
            let _ = upstream_response.insert_header(CACHE_CONTROL, "no-cache");
            let _ = upstream_response.insert_header("x-accel-buffering", "no");
        } else {
            let _ =
                upstream_response.insert_header(CONTENT_TYPE, "application/json; charset=utf-8");
        }
    }

    /// 流式转码上游 gRPC 响应体：Server Streaming 逐帧输出 SSE，Unary 解包单帧输出 JSON（零每帧字符串克隆）。
    ///
    /// - 喂入字节前接入全局 `BodyMemoryBudget`，超配额时立即中止解码并输出错误帧；
    /// - 出错或 Unary 完成首帧后进入终态并释放缓冲，阻止后续分块继续扩容或重复报错。
    pub(crate) fn on_response_body_filter(
        tc: &mut GrpcTranscodeCtx,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) {
        if tc.frame_decoder.is_aborted() || tc.unary_json_sent {
            *body = None;
            return;
        }
        let chunk = body.take().unwrap_or_default();
        if !chunk.is_empty() && !tc.reserve_response_chunk(chunk.len()) {
            log::warn!(
                "gRPC 转码响应缓冲触发全局 BodyMemoryBudget 配额上限 [method={}]",
                tc.matched.binding.full_method
            );
            let is_streaming = tc.matched.binding.is_server_streaming;
            tc.abort_response_decoder();
            tc.unary_json_sent = true;
            let json =
                encode_error_json(Some(8), Some(503), "全局 Body 缓冲内存配额耗尽，请稍后重试");
            *body = Some(if is_streaming {
                Bytes::from(format!("event: error\ndata: {json}\n\n"))
            } else {
                Bytes::from(json)
            });
            return;
        }

        let output_desc = tc.matched.binding.method_desc.output();
        let response_body = tc.matched.binding.response_body.as_deref();
        let full_method = tc.matched.binding.full_method.as_str();

        if tc.matched.binding.is_server_streaming {
            match tc.frame_decoder.transcode_streaming_chunk_to_sse(
                &chunk,
                &output_desc,
                response_body,
                full_method,
            ) {
                Ok(sse_bytes) => {
                    tc.reconcile_response_budget();
                    if !sse_bytes.is_empty() {
                        *body = Some(sse_bytes);
                    }
                }
                Err(err) => {
                    log::warn!("gRPC Server Streaming 响应帧转码失败: {err}");
                    tc.abort_response_decoder();
                    let json = encode_error_json(None, None, &err.to_string());
                    *body = Some(Bytes::from(format!("event: error\ndata: {json}\n\n")));
                }
            }
            return;
        }

        // Unary 模式：增量收集直至收齐完整单帧并输出 JSON，随后立刻进入终态释放缓冲。
        match tc.frame_decoder.push_chunk(&chunk) {
            Ok(frames) => {
                if let Some(first) = frames.into_iter().next() {
                    let result = decode_protobuf_payload_to_json(
                        &output_desc,
                        &first,
                        response_body,
                        full_method,
                    );
                    tc.abort_response_decoder();
                    tc.unary_json_sent = true;
                    match result {
                        Ok(json_bytes) => {
                            *body = Some(Bytes::from(json_bytes));
                        }
                        Err(err) => {
                            log::warn!("gRPC Unary 响应解码失败: {err}");
                            *body =
                                Some(Bytes::from(encode_error_json(None, None, &err.to_string())));
                        }
                    }
                } else {
                    tc.reconcile_response_budget();
                    if end_of_stream && !tc.unary_json_sent {
                        // 若上游返回非标准 HTTP 错误（状态 >= 400）、空响应体且无 grpc-status 响应头，
                        // HTTP/2 Trailers 不会再触发业务错误输出，需在此兜底结构化 JSON，避免 JSON 头配空体。
                        if let Some(status) = tc.upstream_http_status
                            && status >= 400
                            && !tc.saw_grpc_status_header
                        {
                            tc.abort_response_decoder();
                            tc.unary_json_sent = true;
                            *body = Some(Bytes::from(encode_error_json(
                                None,
                                Some(status),
                                &format!("gRPC 上游返回异常 HTTP 状态码 {status} 且无响应体"),
                            )));
                        }
                    }
                }
            }
            Err(err) => {
                log::warn!("gRPC Unary 响应帧解包失败: {err}");
                tc.abort_response_decoder();
                tc.unary_json_sent = true;
                *body = Some(Bytes::from(encode_error_json(None, None, &err.to_string())));
            }
        }
    }

    /// 消费上游 HTTP/2 Trailers 中的 `grpc-status` 与 `grpc-message`：
    /// 写入 `ctx.plugin.set_protocol_status` 供访问日志采集，且不覆写已发出的 HTTP 状态码。
    pub(crate) fn on_response_trailer_filter(
        tc: &mut GrpcTranscodeCtx,
        ctx: &mut RequestState,
        upstream_trailers: &HeaderMap,
    ) -> Option<Bytes> {
        let code = parse_grpc_status(upstream_trailers)?;
        let grpc_msg = parse_grpc_message(upstream_trailers);
        ctx.plugin
            .set_protocol_status(code.max(0) as u32, grpc_msg.clone());
        let http_status = grpc_status_to_http_status(code);
        let msg = grpc_msg.unwrap_or_default();

        if code != 0 {
            let json = encode_error_json(Some(code), Some(http_status), &msg);
            if tc.matched.binding.is_server_streaming {
                return Some(Bytes::from(format!("event: error\ndata: {json}\n\n")));
            }
            if !tc.unary_json_sent {
                tc.unary_json_sent = true;
                return Some(Bytes::from(json));
            }
            return None;
        }

        if !tc.matched.binding.is_server_streaming && !tc.unary_json_sent {
            tc.unary_json_sent = true;
            return Some(Bytes::from_static(b"{}"));
        }
        None
    }
}

fn parse_grpc_status(headers: &HeaderMap) -> Option<i32> {
    headers
        .get("grpc-status")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<i32>().ok())
}

fn parse_grpc_message(headers: &HeaderMap) -> Option<String> {
    headers
        .get("grpc-message")
        .and_then(|v| v.to_str().ok())
        .map(galax_model::url_util::percent_decode)
        .filter(|s| !s.is_empty())
}

/// 借助 `serde_json` 完整转义控制字符与换行符，杜绝 SSE 帧注入或非法 JSON。
fn encode_error_json(code: Option<i32>, http_status: Option<u16>, message: &str) -> String {
    let mut obj = serde_json::Map::with_capacity(3);
    if let Some(c) = code {
        obj.insert("code".to_string(), serde_json::Value::from(c));
    }
    if let Some(s) = http_status {
        obj.insert("http_status".to_string(), serde_json::Value::from(s));
    }
    obj.insert(
        "error".to_string(),
        serde_json::Value::String(message.to_string()),
    );
    serde_json::Value::Object(obj).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_grpc_transcode::GrpcTranscodeRegistry;
    use galax_model::{GrpcHttpBindingOverride, GrpcTranscodeServiceConfig, ProtoDescriptorSource};

    /// 最小 `FileDescriptorSet` Base64：`echo.proto`（`syntax="proto3"; package test; message Empty {} service Echo { rpc Ping(Empty) returns (Empty); }`）。
    const ECHO_FDS_B64: &str = "Ck0KCmVjaG8ucHJvdG8SBHRlc3QiBwoFRW1wdHkyKAoERWNobxIgCgRQaW5nEgsudGVzdC5FbXB0eRoLLnRlc3QuRW1wdHliBnByb3RvMw==";

    fn build_unary_test_ctx() -> GrpcTranscodeCtx {
        let cfg = GrpcTranscodeServiceConfig {
            id: "echo".to_string(),
            enabled: true,
            upstream: "lb://echo-grpc".to_string(),
            descriptor: ProtoDescriptorSource::InlineBase64 {
                content: ECHO_FDS_B64.to_string(),
            },
            services: vec![],
            custom_bindings: vec![GrpcHttpBindingOverride {
                full_method: "test.Echo/Ping".to_string(),
                http_method: "POST".to_string(),
                path: "/v1/ping".to_string(),
                body: Some("*".to_string()),
                response_body: None,
            }],
            max_request_body_bytes: 64 * 1024,
            max_response_frame_bytes: 64 * 1024,
        };
        let registry = GrpcTranscodeRegistry::compile(&[cfg]).expect("编译最小转码注册表应成功");
        let matched = registry
            .match_request("POST", "/v1/ping")
            .expect("应匹配 Unary 测试路由");
        GrpcTranscodeCtx::new(matched, vec![], BodyMemoryBudget::new(1024 * 1024))
    }

    #[test]
    fn encode_error_json_escapes_newlines_and_control_chars() {
        let json = encode_error_json(Some(3), Some(400), "bad\nline\r\n\"quote\"\t\x01");
        let parsed: serde_json::Value =
            serde_json::from_str(&json).expect("转义后必须为合法单行 JSON");
        assert!(
            !json.contains('\n'),
            "单行 JSON 不得含裸换行破坏 SSE 帧边界"
        );
        assert_eq!(parsed["code"], 3);
        assert_eq!(parsed["http_status"], 400);
        assert_eq!(parsed["error"], "bad\nline\r\n\"quote\"\t\x01");
    }

    #[test]
    fn unary_empty_http_error_without_grpc_status_emits_fallback_json() {
        let mut tc = build_unary_test_ctx();
        let mut req_ctx = RequestState::new();
        let mut resp = ResponseHeader::build(502, None).expect("构造 502 响应头应成功");
        GrpcTranscodeHandler::on_response_filter(&mut tc, &mut req_ctx, &mut resp);

        let mut body = None;
        GrpcTranscodeHandler::on_response_body_filter(&mut tc, &mut body, true);

        let payload = body.expect("非 200 空体且无 grpc-status 时应输出兜底 JSON");
        let parsed: serde_json::Value =
            serde_json::from_slice(&payload).expect("兜底响应体必须为合法 JSON");
        assert_eq!(parsed["http_status"], 502);
        assert!(
            parsed["error"].as_str().is_some_and(|s| s.contains("502")),
            "错误信息应包含异常 HTTP 状态码"
        );
        assert!(tc.unary_json_sent);
    }

    #[test]
    fn unary_empty_response_skips_fallback_when_grpc_status_header_present() {
        let mut tc = build_unary_test_ctx();
        let mut req_ctx = RequestState::new();
        let mut resp = ResponseHeader::build(200, None).expect("构造响应头应成功");
        resp.insert_header("grpc-status", "5")
            .expect("写入 grpc-status 头应成功");
        GrpcTranscodeHandler::on_response_filter(&mut tc, &mut req_ctx, &mut resp);

        let mut body = None;
        GrpcTranscodeHandler::on_response_body_filter(&mut tc, &mut body, true);

        assert!(
            body.is_none(),
            "已携带 grpc-status 头时不应触发 HTTP 空错误兜底"
        );
        assert!(!tc.unary_json_sent);
    }

    #[test]
    fn unary_empty_200_response_does_not_emit_error_fallback() {
        let mut tc = build_unary_test_ctx();
        let mut req_ctx = RequestState::new();
        let mut resp = ResponseHeader::build(200, None).expect("构造 200 响应头应成功");
        GrpcTranscodeHandler::on_response_filter(&mut tc, &mut req_ctx, &mut resp);

        let mut body = None;
        GrpcTranscodeHandler::on_response_body_filter(&mut tc, &mut body, true);

        assert!(body.is_none(), "200 空响应体不得误写错误 JSON");
        assert!(!tc.unary_json_sent);
    }
}
