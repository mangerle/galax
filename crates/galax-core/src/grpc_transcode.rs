//! 数据面 HTTP/JSON ↔ gRPC 自动转码协议处理器（支持 Unary 与 Server Streaming 转 SSE）。
//!
//! # 设计原理（Why）
//! - 转码绑定在编译期展开为一等 [`crate::engine::CompiledRoute`] 注入主路由树，
//!   自动共享全局插件链（鉴权、限流、WAF、CORS、RequestId）、`ServiceSlot`、`timeout_slot`
//!   与路由级指标；
//! - 上游选点直接复用 [`ProxyEngine::select_matched_lb_peer`] 与
//!   [`ProxyEngine::resolve_direct_peer_compiled`]，彻底消除旁路 LB 与裸 `lookup_host`；
//! - 请求体缓冲接入全局 [`galax_plugin::BodyMemoryBudget`]，超限与配额耗尽分别映射为强类型
//!   [`ProxyErrorCode::GrpcRequestBodyTooLarge`]（413）与 [`ProxyErrorCode::GrpcBodyBudgetExhausted`]（503）；
//! - 同时在响应头与 HTTP/2 Trailers 写入 `ctx.plugin.set_protocol_status`，保证访问日志
//!   `grpc_status` / `grpc_message` 准确落值，且不在 Trailer 阶段覆写已发出的 HTTP 状态码。

use std::sync::Arc;

use bytes::Bytes;
use galax_grpc_transcode::{
    CompiledTranscodeBinding, GrpcFrameDecoder, TranscodeMatch, decode_protobuf_payload_to_json,
    encode_http_request_to_grpc_frame, grpc_status_to_http_status,
};
use galax_model::{UpstreamProtocol, UpstreamTarget};
use galax_plugin::{BodyBufferCollector, BodyMemoryBudget, BodyMemoryReservation, BufferResult};
use http::header::{CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, TE};
use http::{Method, Uri};
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;

use crate::ProxyCtx;
use crate::engine::ProxyEngine;
use crate::proxy::ProxyErrorCode;
use crate::proxy::peer::PeerBuildSpec;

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
}

impl GrpcTranscodeCtx {
    pub(crate) fn new(
        matched: TranscodeMatch,
        query_params: Vec<(String, String)>,
        body_budget: BodyMemoryBudget,
    ) -> Self {
        let max_req = matched.binding.max_request_body_bytes;
        let max_frame = matched.binding.max_response_frame_bytes;
        Self {
            matched,
            query_params,
            req_body_collector: BodyBufferCollector::with_budget(max_req, body_budget.clone()),
            req_body_encoded: false,
            frame_decoder: GrpcFrameDecoder::new(max_frame),
            resp_budget_reservation: BodyMemoryReservation::new(body_budget),
            unary_json_sent: false,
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

    /// 复用主路由 `ServiceSlot` / `timeout_slot` / `select_matched_lb_peer` 装配强制 HTTP/2 的 [`HttpPeer`]。
    pub(crate) async fn on_upstream_peer(
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<Box<HttpPeer>> {
        let (target, direct_target, service_slot, timeout_slot) = ctx
            .matched_entry
            .as_ref()
            .map(|e| {
                (
                    e.route.target.clone(),
                    e.payload.direct_target.clone(),
                    e.payload.service_slot,
                    e.payload.timeout_slot,
                )
            })
            .ok_or_else(|| ProxyErrorCode::RouteMissing.into_pingora_error())?;

        let (socket_addr, sni_domain, is_tls, svc_name) = match target {
            UpstreamTarget::LoadBalance {
                service_name,
                is_tls,
                ..
            } => {
                let (addr, sni, _) = engine
                    .select_matched_lb_peer(session, ctx, is_tls, UpstreamProtocol::Http2)
                    .await?;
                (addr, sni, is_tls, Some(service_name))
            }
            UpstreamTarget::Direct { host, is_tls, .. } => {
                let (addr, sni, _) = match direct_target.as_ref() {
                    Some(compiled) => {
                        engine
                            .resolve_direct_peer_compiled(compiled, is_tls, UpstreamProtocol::Http2)
                            .await?
                    }
                    None => {
                        engine
                            .resolve_direct_peer(&host, is_tls, UpstreamProtocol::Http2)
                            .await?
                    }
                };
                (addr, sni, is_tls, None)
            }
            _ => return Err(ProxyErrorCode::RouteMissing.into_pingora_error()),
        };

        Ok(engine.assemble_http_peer(
            ctx,
            PeerBuildSpec {
                socket_addr,
                sni_domain,
                is_tls,
                is_ws: false,
                protocol: UpstreamProtocol::Http2,
                timeout_slot,
                service_slot,
                service_name: svc_name.as_deref(),
            },
        ))
    }

    /// 经全局 `BodyMemoryBudget` 收集有界 HTTP 请求体并转码为 5 字节帧头 + Protobuf 二进制请求帧。
    pub(crate) fn on_request_body_filter(
        ctx: &mut ProxyCtx,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) -> pingora::Result<()> {
        let Some(tc) = ctx.grpc_transcode_mut() else {
            return Ok(());
        };
        if tc.req_body_encoded {
            return Ok(());
        }

        match tc.req_body_collector.collect_chunk(body, end_of_stream) {
            BufferResult::Buffering => Ok(()),
            BufferResult::Exceeded { current_len, limit } => {
                log::warn!(
                    "gRPC 转码请求体超过上限 [method={}, size={current_len}, limit={limit}]",
                    tc.matched.binding.full_method
                );
                Err(ProxyErrorCode::GrpcRequestBodyTooLarge.into_pingora_error())
            }
            BufferResult::BudgetExhausted => {
                log::warn!(
                    "gRPC 转码请求体触发全局 BodyMemoryBudget 配额上限 [method={}]",
                    tc.matched.binding.full_method
                );
                Err(ProxyErrorCode::GrpcBodyBudgetExhausted.into_pingora_error())
            }
            BufferResult::Completed(collected) => {
                tc.req_body_encoded = true;
                let frame = encode_http_request_to_grpc_frame(
                    &tc.matched.binding,
                    &tc.matched.path_params,
                    &tc.query_params,
                    &collected,
                )
                .map_err(|err| {
                    log::warn!("HTTP 请求转码为 gRPC 失败: {err}");
                    ProxyErrorCode::GrpcRequestEncodeFailed.into_pingora_error()
                })?;
                *body = Some(frame);
                Ok(())
            }
        }
    }

    /// 改写发往上游的请求头为标准 gRPC HTTP/2 请求格式。
    pub(crate) fn on_upstream_request_filter(
        ctx: &mut ProxyCtx,
        upstream_request: &mut RequestHeader,
    ) {
        let Some(tc) = ctx.grpc_transcode() else {
            return;
        };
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
    pub(crate) fn on_response_filter(ctx: &mut ProxyCtx, upstream_response: &mut ResponseHeader) {
        let Some(is_streaming) = ctx
            .grpc_transcode()
            .map(|tc| tc.matched.binding.is_server_streaming)
        else {
            return;
        };

        if let Some(code) = parse_grpc_status(&upstream_response.headers) {
            let grpc_msg = parse_grpc_message(&upstream_response.headers);
            ctx.plugin.set_protocol_status(code.max(0) as u32, grpc_msg);
            let http_status = grpc_status_to_http_status(code);
            let _ = upstream_response.set_status(http_status);
            ctx.set_upstream_status(http_status);
        }

        let _ = upstream_response.remove_header(&CONTENT_LENGTH);
        if is_streaming {
            ctx.mark_long_connection();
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
        ctx: &mut ProxyCtx,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) {
        let Some(tc) = ctx.grpc_transcode_mut() else {
            return;
        };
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
                        // 空帧结束：先交由 HTTP/2 Trailer 钩子判定是否携带非 0 grpc-status 错误。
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
        ctx: &mut ProxyCtx,
        upstream_trailers: &HeaderMap,
    ) -> Option<Bytes> {
        let code = parse_grpc_status(upstream_trailers)?;
        let grpc_msg = parse_grpc_message(upstream_trailers);
        ctx.plugin
            .set_protocol_status(code.max(0) as u32, grpc_msg.clone());
        let http_status = grpc_status_to_http_status(code);
        let msg = grpc_msg.unwrap_or_default();

        let tc = ctx.grpc_transcode_mut()?;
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
}
