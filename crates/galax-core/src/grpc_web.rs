//! 数据面 gRPC-Web 桥接流式编解码器（复用 Pingora 0.9.1 内置 [`GrpcWebCtx`]）。
//!
//! # 设计原理（Why）
//! - Pingora 0.9.1 内置 `HttpModules` 的 `request_header_filter` 在 `ProxyHttp::request_filter`
//!   之前执行，无法按路由匹配结果动态开启；
//! - 将 Pingora 原生 [`GrpcWebCtx`] 封装为 [`StreamCodecFactory`] / [`StreamCodecSession`] 挂接在
//!   `CompiledTarget::Proxy` 上，既做到按路由 `grpc_web: true` 零侵入开启、普通 HTTP/WS 路由零开销，
//!   又在其基础上补齐了 Pingora 原生未涵盖的 `application/grpc-web-text` 流式 Base64 编解码；
//! - 流式 Base64 残余字节采用栈上定长数组 `[u8; 4]` / `[u8; 3]`，避免小分块反复堆分配。

use std::any::Any;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::{Bytes, BytesMut};
use galax_plugin::BodyMemoryBudget;
use http::HeaderMap;
use http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::protocols::http::bridge::grpc_web::GrpcWebCtx;
use pingora::proxy::Session;

use crate::engine::ProxyEngine;
use crate::metrics::GatewayMetrics;
use crate::proxy::RequestState;
use crate::proxy::protocol::{CodecBodyOutput, StreamCodecFactory, StreamCodecSession};

const GRPC_WEB_TEXT_PREFIX: &str = "application/grpc-web-text";
const GRPC_WEB_PREFIX: &str = "application/grpc-web";

/// 路由级 gRPC-Web 桥接工厂（无状态单例，零配置参数）。
#[derive(Debug, Default)]
pub(crate) struct GrpcWebCodecFactory;

impl StreamCodecFactory for GrpcWebCodecFactory {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn same_binding(&self, other: &dyn StreamCodecFactory) -> bool {
        other.as_any().is::<Self>()
    }

    fn start_session(
        &self,
        req: &RequestHeader,
        _body_budget: BodyMemoryBudget,
    ) -> Option<Box<dyn StreamCodecSession>> {
        let content_type = req
            .headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if content_type.len() < GRPC_WEB_PREFIX.len()
            || !content_type[..GRPC_WEB_PREFIX.len()].eq_ignore_ascii_case(GRPC_WEB_PREFIX)
        {
            return None;
        }
        let is_text = content_type.len() >= GRPC_WEB_TEXT_PREFIX.len()
            && content_type[..GRPC_WEB_TEXT_PREFIX.len()]
                .eq_ignore_ascii_case(GRPC_WEB_TEXT_PREFIX);
        let mut inner = GrpcWebCtx::default();
        inner.init();
        Some(Box::new(GrpcWebCodecSession {
            inner,
            is_text,
            req_b64_rem: [0u8; 4],
            req_b64_len: 0,
            resp_b64_rem: [0u8; 3],
            resp_b64_len: 0,
            saw_trailers_only_status: false,
            resp_trailer_seen: false,
            active: true,
        }))
    }
}

/// 单笔 gRPC-Web 请求的桥接会话。
struct GrpcWebCodecSession {
    inner: GrpcWebCtx,
    is_text: bool,
    req_b64_rem: [u8; 4],
    req_b64_len: usize,
    resp_b64_rem: [u8; 3],
    resp_b64_len: usize,
    /// 上游响应头已携带 `grpc-status`（Trailers-Only），结束时无需等待 Trailer Frame 即可冲刷残余。
    saw_trailers_only_status: bool,
    resp_trailer_seen: bool,
    active: bool,
}

fn starts_with_ignore_case(haystack: &str, prefix: &str) -> bool {
    haystack.len() >= prefix.len() && haystack[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// 将字节流直接编码为 Base64 `Bytes`（避免先分配 `String` 再转换的额外堆分配）。
fn encode_base64_bytes(input: &[u8]) -> Bytes {
    let encoded_len = base64::encoded_len(input.len(), true).unwrap_or(0);
    let mut out = vec![0u8; encoded_len];
    let written = STANDARD.encode_slice(input, &mut out).unwrap_or(0);
    out.truncate(written);
    Bytes::from(out)
}

impl GrpcWebCodecSession {
    /// 流式解码 `grpc-web-text` Base64 请求体分块（按 4 字节组对齐，残余存栈数组）。
    ///
    /// 当无历史残余且输入不含 ASCII 空白时直接切片解码，避免无谓字节拷贝。
    fn decode_text_chunk(&mut self, input: &[u8], end_of_stream: bool) -> Result<Bytes, String> {
        let has_ws = input.iter().any(u8::is_ascii_whitespace);
        if self.req_b64_len == 0 && !has_ws {
            let process_len = if end_of_stream {
                input.len()
            } else {
                let usable = (input.len() / 4) * 4;
                let rem = &input[usable..];
                self.req_b64_rem[..rem.len()].copy_from_slice(rem);
                self.req_b64_len = rem.len();
                usable
            };
            if process_len == 0 {
                return Ok(Bytes::new());
            }
            return STANDARD
                .decode(&input[..process_len])
                .map(Bytes::from)
                .map_err(|err| format!("gRPC-Web text 请求体 Base64 解码失败: {err}"));
        }

        let mut combined = Vec::with_capacity(self.req_b64_len + input.len());
        combined.extend_from_slice(&self.req_b64_rem[..self.req_b64_len]);
        self.req_b64_len = 0;
        for &b in input {
            if !b.is_ascii_whitespace() {
                combined.push(b);
            }
        }
        let process_len = if end_of_stream {
            combined.len()
        } else {
            let usable = (combined.len() / 4) * 4;
            let rem = &combined[usable..];
            self.req_b64_rem[..rem.len()].copy_from_slice(rem);
            self.req_b64_len = rem.len();
            usable
        };
        if process_len == 0 {
            return Ok(Bytes::new());
        }
        STANDARD
            .decode(&combined[..process_len])
            .map(Bytes::from)
            .map_err(|err| format!("gRPC-Web text 请求体 Base64 解码失败: {err}"))
    }

    /// 流式编码 `grpc-web-text` Base64 响应体分块（按 3 字节组对齐，残余存栈数组）。
    ///
    /// 无残余字节时直接基于 `input` 切片编码，消除中间 `Vec` 全量拷贝。
    fn encode_text_chunk(&mut self, input: &[u8], flush: bool) -> Bytes {
        if self.resp_b64_len == 0 {
            let process_len = if flush {
                input.len()
            } else {
                let usable = (input.len() / 3) * 3;
                let rem = &input[usable..];
                self.resp_b64_rem[..rem.len()].copy_from_slice(rem);
                self.resp_b64_len = rem.len();
                usable
            };
            if process_len == 0 {
                return Bytes::new();
            }
            return encode_base64_bytes(&input[..process_len]);
        }

        let mut combined = Vec::with_capacity(self.resp_b64_len + input.len());
        combined.extend_from_slice(&self.resp_b64_rem[..self.resp_b64_len]);
        self.resp_b64_len = 0;
        combined.extend_from_slice(input);
        let process_len = if flush {
            combined.len()
        } else {
            let usable = (combined.len() / 3) * 3;
            let rem = &combined[usable..];
            self.resp_b64_rem[..rem.len()].copy_from_slice(rem);
            self.resp_b64_len = rem.len();
            usable
        };
        if process_len == 0 {
            return Bytes::new();
        }
        encode_base64_bytes(&combined[..process_len])
    }

    fn normalize_text_request_header(req: &mut RequestHeader) {
        let Some(raw) = req
            .headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_ascii_lowercase)
        else {
            return;
        };
        if raw.starts_with(GRPC_WEB_TEXT_PREFIX) {
            let normalized = raw.replacen(GRPC_WEB_TEXT_PREFIX, GRPC_WEB_PREFIX, 1);
            let _ = req.insert_header(CONTENT_TYPE, normalized);
        }
    }

    fn restore_text_response_header(resp: &mut ResponseHeader) {
        let Some(raw) = resp
            .headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_ascii_lowercase)
        else {
            return;
        };
        if raw.starts_with(GRPC_WEB_PREFIX) && !raw.starts_with(GRPC_WEB_TEXT_PREFIX) {
            let restored = raw.replacen(GRPC_WEB_PREFIX, GRPC_WEB_TEXT_PREFIX, 1);
            let _ = resp.insert_header(CONTENT_TYPE, restored);
        }
    }
}

#[async_trait]
impl StreamCodecSession for GrpcWebCodecSession {
    fn on_upstream_request(&mut self, upstream_request: &mut RequestHeader) {
        if self.is_text {
            Self::normalize_text_request_header(upstream_request);
        }
        self.inner.request_header_filter(upstream_request);
        if self.is_text {
            let _ = upstream_request.remove_header(&CONTENT_LENGTH);
        }
    }

    fn on_request_body<'a>(
        &'a mut self,
        _metrics: &'a GatewayMetrics,
        _session: &'a mut Session,
        _ctx: &'a mut RequestState,
        body: &'a mut Option<Bytes>,
        end_of_stream: bool,
    ) -> CodecBodyOutput<'a> {
        if !self.is_text || !self.active {
            return CodecBodyOutput::Ready(Ok(()));
        }
        let chunk = body.take().unwrap_or_default();
        match self.decode_text_chunk(&chunk, end_of_stream) {
            Ok(decoded) => {
                if !decoded.is_empty() {
                    *body = Some(decoded);
                }
                CodecBodyOutput::Ready(Ok(()))
            }
            Err(msg) => CodecBodyOutput::Ready(Err(pingora::Error::explain(
                pingora::ErrorType::ReadError,
                msg,
            ))),
        }
    }

    fn on_response_header(
        &mut self,
        ctx: &mut RequestState,
        upstream_response: &mut ResponseHeader,
    ) {
        if let Some(status) = upstream_response
            .headers
            .get("grpc-status")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u32>().ok())
        {
            self.saw_trailers_only_status = true;
            let msg = upstream_response
                .headers
                .get("grpc-message")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            ctx.plugin.set_protocol_status(status, msg);
        }
        self.inner.response_header_filter(upstream_response);
        let is_grpc_web = upstream_response
            .headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| starts_with_ignore_case(ct, GRPC_WEB_PREFIX));
        if !is_grpc_web {
            self.active = false;
            return;
        }
        if self.is_text {
            Self::restore_text_response_header(upstream_response);
        }
    }

    fn on_response_body(
        &mut self,
        _engine: &ProxyEngine,
        _ctx: &mut RequestState,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) -> bool {
        if !self.is_text || !self.active {
            return true;
        }
        let chunk = body.take().unwrap_or_default();
        // 若响应头已携带 grpc-status（Trailers-Only）或已收到 Trailers，直接在流结束时冲刷残余字节；
        // 常规含 Trailers 的流将不足 3 字节留待 on_response_trailers 与 0x80 帧合并编码，避免中间出现 '=' 填充。
        // 边界假设：遵循 gRPC 规范的响应必含响应头 grpc-status 或 Trailers；上游异常无 Trailer 截断时残余不在此冲刷。
        let flush = end_of_stream && (self.saw_trailers_only_status || self.resp_trailer_seen);
        let encoded = self.encode_text_chunk(&chunk, flush);
        if !encoded.is_empty() {
            *body = Some(encoded);
        }
        true
    }

    fn on_response_trailers(
        &mut self,
        ctx: &mut RequestState,
        upstream_trailers: &HeaderMap,
    ) -> Option<Bytes> {
        if !self.active {
            return None;
        }
        self.resp_trailer_seen = true;
        if let Some(status) = upstream_trailers
            .get("grpc-status")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u32>().ok())
        {
            let msg = upstream_trailers
                .get("grpc-message")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            ctx.plugin.set_protocol_status(status, msg);
        }
        let mut owned = upstream_trailers.clone();
        let trailer_frame = match self.inner.response_trailer_filter(&mut owned) {
            Ok(Some(frame)) => frame,
            Ok(None) => return None,
            Err(err) => {
                log::warn!(
                    "gRPC-Web 编码响应 Trailer Frame 失败: err={err}, req_id={}",
                    ctx.request_id_display()
                );
                return None;
            }
        };
        if !self.is_text {
            return Some(trailer_frame);
        }
        let mut merged = BytesMut::with_capacity(self.resp_b64_len + trailer_frame.len());
        merged.extend_from_slice(&self.resp_b64_rem[..self.resp_b64_len]);
        self.resp_b64_len = 0;
        merged.extend_from_slice(&trailer_frame);
        Some(encode_base64_bytes(&merged))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::{Method, Version};

    #[test]
    fn binary_grpc_web_rewrites_headers_and_trailer_frame() {
        let mut req = RequestHeader::build(Method::POST, b"/pkg.Svc/Call", None).unwrap();
        req.insert_header(CONTENT_TYPE, "application/grpc-web+proto")
            .unwrap();
        let factory = GrpcWebCodecFactory;
        let mut session = factory
            .start_session(&req, BodyMemoryBudget::new(1024 * 1024))
            .expect("应识别 gRPC-Web 请求");
        session.on_upstream_request(&mut req);
        assert_eq!(
            req.headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()),
            Some("application/grpc+proto")
        );
        assert_eq!(
            req.headers.get("te").and_then(|v| v.to_str().ok()),
            Some("trailers")
        );

        let mut resp = ResponseHeader::build(200, None).unwrap();
        resp.set_version(Version::HTTP_2);
        resp.insert_header(CONTENT_TYPE, "application/grpc+proto")
            .unwrap();
        let mut ctx = RequestState::new();
        session.on_response_header(&mut ctx, &mut resp);
        assert_eq!(
            resp.headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()),
            Some("application/grpc-web+proto")
        );

        let mut trailers = HeaderMap::new();
        trailers.insert("grpc-status", "0".parse().unwrap());
        let frame = session
            .on_response_trailers(&mut ctx, &trailers)
            .expect("应生成 0x80 Trailer 帧");
        assert_eq!(frame[0], 0x80);
        assert_eq!(&frame[5..], b"grpc-status:0\r\n");
    }

    #[test]
    fn text_mode_streaming_base64_roundtrip_and_trailers_only_flush() {
        let mut req = RequestHeader::build(Method::POST, b"/pkg.Svc/Call", None).unwrap();
        req.insert_header(CONTENT_TYPE, "application/grpc-web-text+proto")
            .unwrap();
        let factory = GrpcWebCodecFactory;
        let mut session = factory
            .start_session(&req, BodyMemoryBudget::new(1024 * 1024))
            .expect("应识别 grpc-web-text 请求");
        session.on_upstream_request(&mut req);
        assert_eq!(
            req.headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()),
            Some("application/grpc+proto")
        );

        let mut plain = RequestHeader::build(Method::GET, b"/health", None).unwrap();
        plain
            .insert_header(CONTENT_TYPE, "application/json")
            .unwrap();
        assert!(
            factory
                .start_session(&plain, BodyMemoryBudget::new(1024))
                .is_none()
        );

        let mut raw_session = GrpcWebCodecSession {
            inner: GrpcWebCtx::default(),
            is_text: true,
            req_b64_rem: [0u8; 4],
            req_b64_len: 0,
            resp_b64_rem: [0u8; 3],
            resp_b64_len: 0,
            saw_trailers_only_status: true,
            resp_trailer_seen: false,
            active: true,
        };
        let encoded_all = STANDARD.encode(b"hello-grpc-web");
        let p1 = raw_session
            .decode_text_chunk(&encoded_all.as_bytes()[..5], false)
            .unwrap();
        let p2 = raw_session
            .decode_text_chunk(&encoded_all.as_bytes()[5..], true)
            .unwrap();
        let mut decoded = Vec::new();
        decoded.extend_from_slice(&p1);
        decoded.extend_from_slice(&p2);
        assert_eq!(decoded, b"hello-grpc-web");

        let e1 = raw_session.encode_text_chunk(b"ab", false);
        assert!(e1.is_empty(), "不足 3 字节应暂存等待后续块");
        let e2 = raw_session.encode_text_chunk(b"cd", true);
        assert_eq!(STANDARD.decode(&e2).unwrap(), b"abcd");
    }
}
