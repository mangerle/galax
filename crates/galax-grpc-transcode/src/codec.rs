//! HTTP/JSON ↔ gRPC 双向编解码器（支持 Unary 一元调用与 Server Streaming 增量 SSE 帧转换）。

use bytes::{BufMut, Bytes, BytesMut};
use prost::Message as _;
use prost_reflect::{DynamicMessage, FieldDescriptor, Kind, MessageDescriptor, SerializeOptions};
use serde_json::{Map, Value};

use crate::descriptor::ResolvedHttpBinding;
use crate::error::{TranscodeError, TranscodeResult};

/// gRPC 帧头固定长度：1 字节压缩标志 + 4 字节大端载荷长度。
pub const GRPC_FRAME_HEADER_LEN: usize = 5;

/// 将标准 gRPC 状态码（`google.rpc.Code` 0..=16）精确映射为 HTTP 状态码。
#[inline]
pub fn grpc_status_to_http_status(code: i32) -> u16 {
    match code {
        0 => 200,  // OK
        1 => 499,  // CANCELLED
        2 => 500,  // UNKNOWN
        3 => 400,  // INVALID_ARGUMENT
        4 => 504,  // DEADLINE_EXCEEDED
        5 => 404,  // NOT_FOUND
        6 => 409,  // ALREADY_EXISTS
        7 => 403,  // PERMISSION_DENIED
        8 => 429,  // RESOURCE_EXHAUSTED
        9 => 400,  // FAILED_PRECONDITION
        10 => 409, // ABORTED
        11 => 400, // OUT_OF_RANGE
        12 => 501, // UNIMPLEMENTED
        13 => 500, // INTERNAL
        14 => 503, // UNAVAILABLE
        15 => 500, // DATA_LOSS
        16 => 401, // UNAUTHENTICATED
        _ => 500,
    }
}

/// 将 HTTP 路径参数、Query 参数与可选 JSON Body 编码为带 5 字节 gRPC 帧头的 Protobuf 请求帧。
pub fn encode_http_request_to_grpc_frame(
    binding: &ResolvedHttpBinding,
    path_params: &[(String, String)],
    query_params: &[(String, String)],
    body_bytes: &[u8],
) -> TranscodeResult<Bytes> {
    let input_desc = binding.method_desc.input();
    let mut root = match binding.body_mapping.as_deref() {
        Some("*") if !body_bytes.is_empty() => {
            let val: Value = serde_json::from_slice(body_bytes).map_err(|err| {
                TranscodeError::RequestEncode {
                    method: binding.full_method.clone(),
                    reason: format!("请求体不是合法 JSON: {err}"),
                }
            })?;
            match val {
                Value::Object(map) => map,
                _ => {
                    return Err(TranscodeError::RequestEncode {
                        method: binding.full_method.clone(),
                        reason: "body=\"*\" 映射要求请求体为 JSON 对象".to_string(),
                    });
                }
            }
        }
        Some(field_name) if !body_bytes.is_empty() => {
            let val: Value = serde_json::from_slice(body_bytes).map_err(|err| {
                TranscodeError::RequestEncode {
                    method: binding.full_method.clone(),
                    reason: format!("请求体不是合法 JSON: {err}"),
                }
            })?;
            let mut map = Map::new();
            insert_nested_json(&mut map, field_name, val);
            map
        }
        _ => Map::new(),
    };

    // 合并 Query 参数（按 Protobuf 字段类型自动转换标量）
    for (k, v) in query_params {
        let typed = coerce_scalar_by_field(&input_desc, k, v);
        insert_nested_json(&mut root, k, typed);
    }

    // 路径参数优先级最高，覆盖同名 Query 字段
    for (k, v) in path_params {
        let typed = coerce_scalar_by_field(&input_desc, k, v);
        insert_nested_json(&mut root, k, typed);
    }

    // 直接将 serde_json::Value 作为 Deserializer 传入，消除 Value -> String -> from_str 二次词法解析。
    let dynamic_msg =
        DynamicMessage::deserialize(input_desc, Value::Object(root)).map_err(|err| {
            TranscodeError::RequestEncode {
                method: binding.full_method.clone(),
                reason: format!("JSON 转 Protobuf 消息失败: {err}"),
            }
        })?;

    let encoded_len = dynamic_msg.encoded_len();
    let encoded_len_u32 =
        u32::try_from(encoded_len).map_err(|_| TranscodeError::RequestEncode {
            method: binding.full_method.clone(),
            reason: format!("Protobuf 请求帧长度超出 u32 上限: {encoded_len}"),
        })?;
    let mut frame = BytesMut::with_capacity(GRPC_FRAME_HEADER_LEN.saturating_add(encoded_len));
    frame.put_u8(0); // compressed = false
    frame.put_u32(encoded_len_u32);
    dynamic_msg
        .encode(&mut frame)
        .map_err(|err| TranscodeError::RequestEncode {
            method: binding.full_method.clone(),
            reason: format!("Protobuf 二进制编码失败: {err}"),
        })?;
    Ok(frame.freeze())
}

/// 将单个 Protobuf 响应字节载荷解码为标准 JSON 字节（支持 `response_body` 字段裁剪）。
pub fn decode_protobuf_payload_to_json(
    output_desc: &MessageDescriptor,
    payload: &[u8],
    response_body: Option<&str>,
    full_method: &str,
) -> TranscodeResult<Vec<u8>> {
    let msg = DynamicMessage::decode(output_desc.clone(), payload).map_err(|err| {
        TranscodeError::ResponseDecode {
            method: full_method.to_string(),
            reason: format!("解码 Protobuf 响应体失败: {err}"),
        }
    })?;

    let opts = SerializeOptions::new().stringify_64_bit_integers(false);
    // 无 response_body 字段裁剪时直接流式写入 Vec<u8>，消除完整 serde_json::Value DOM 中间树。
    let field_filter = response_body.filter(|field| !field.is_empty());
    let Some(field) = field_filter else {
        let mut out = Vec::with_capacity(payload.len().saturating_mul(2).max(64));
        let mut serializer = serde_json::Serializer::new(&mut out);
        msg.serialize_with_options(&mut serializer, &opts)
            .map_err(|err| TranscodeError::ResponseDecode {
                method: full_method.to_string(),
                reason: format!("Protobuf 序列化为 JSON 失败: {err}"),
            })?;
        return Ok(out);
    };

    let json_val: Value = msg
        .serialize_with_options(serde_json::value::Serializer, &opts)
        .map_err(|err| TranscodeError::ResponseDecode {
            method: full_method.to_string(),
            reason: format!("Protobuf 序列化为 JSON 失败: {err}"),
        })?;

    let final_val = json_val.get(field).unwrap_or(&Value::Null);
    serde_json::to_vec(final_val).map_err(|err| TranscodeError::ResponseDecode {
        method: full_method.to_string(),
        reason: format!("输出 JSON 编码失败: {err}"),
    })
}

/// 增量式 gRPC 帧解包状态机：支持跨 HTTP/2 Data Chunk 任意拆包与粘包，
/// 同时服务于 Unary 单帧解包与 Server Streaming 实时逐帧 SSE 输出。
///
/// # 内存安全设计
/// - 先校验帧头声明长度与缓冲上限，再按需分块接纳字节，避免恶意大包先扩容触发 OOM；
/// - 出现协议/帧长错误或主动调用 [`Self::abort`] 后进入终态并立即释放底层缓冲。
pub struct GrpcFrameDecoder {
    buf: BytesMut,
    max_frame_bytes: usize,
    aborted: bool,
}

/// 缓冲高水位收缩阈值（消费完毕后释放多余容量）。
const BUF_SHRINK_THRESHOLD: usize = 64 * 1024;

impl GrpcFrameDecoder {
    pub fn new(max_frame_bytes: usize) -> Self {
        Self {
            buf: BytesMut::with_capacity(4096),
            max_frame_bytes: max_frame_bytes.max(1024),
            aborted: false,
        }
    }

    /// 当前内部缓冲占用字节数（供数据面与全局内存预算精确对齐）。
    #[inline]
    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// 是否已进入终态（出错中止或主动关闭）。
    #[inline]
    pub fn is_aborted(&self) -> bool {
        self.aborted
    }

    /// 主动进入终态并立即归还内部缓冲内存。
    pub fn abort(&mut self) {
        self.aborted = true;
        self.buf = BytesMut::new();
    }

    /// 喂入一段上游 HTTP/2 响应字节，返回当前已完整收齐的全部 Protobuf 帧载荷。
    ///
    /// 通过逐段推进切片，既允许单次 chunk 粘连多帧合法小帧，又保证缓冲绝对不会在
    /// 校验 `max_frame_bytes` 之前无上限膨胀。
    ///
    /// # Errors
    /// 解码器已中止、遇到压缩帧或单帧声明长度超过 `max_frame_bytes` 时返回错误。
    pub fn push_chunk(&mut self, chunk: &[u8]) -> TranscodeResult<Vec<Bytes>> {
        if self.aborted {
            return Err(TranscodeError::DecoderAborted);
        }
        let max_buffered = self.max_frame_bytes.saturating_add(GRPC_FRAME_HEADER_LEN);
        let mut frames = Vec::new();
        let mut remaining = chunk;

        loop {
            // 先尽量把现有缓冲中的完整帧全部吐出，并释放内存
            self.drain_complete_frames(&mut frames)?;

            if remaining.is_empty() {
                break;
            }

            // 计算当前仍需补齐的字节数，绝不允许缓冲超过单帧安全上限
            let max_accept = if self.buf.len() >= GRPC_FRAME_HEADER_LEN {
                let frame_len = self.peek_validated_frame_len()?;
                frame_len
                    .saturating_add(GRPC_FRAME_HEADER_LEN)
                    .saturating_sub(self.buf.len())
            } else {
                // 尚未收齐 5 字节帧头时先只补足帧头，避免在不知长度前盲目复制超大块
                GRPC_FRAME_HEADER_LEN.saturating_sub(self.buf.len())
            };
            let take = remaining.len().min(max_accept).max(1);
            if self.buf.len().saturating_add(take) > max_buffered {
                let actual = self.buf.len().saturating_add(remaining.len());
                self.abort();
                return Err(TranscodeError::FrameTooLarge {
                    actual,
                    limit: self.max_frame_bytes,
                });
            }
            self.buf.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
        }

        // 若缓冲已清空但容量仍高于收缩阈值，释放多余内存
        if self.buf.is_empty() && self.buf.capacity() > BUF_SHRINK_THRESHOLD {
            self.buf = BytesMut::new();
        }
        Ok(frames)
    }

    fn peek_validated_frame_len(&mut self) -> TranscodeResult<usize> {
        let compressed = self.buf[0];
        if compressed != 0 {
            self.abort();
            return Err(TranscodeError::UnsupportedCompression { flag: compressed });
        }
        let frame_len =
            u32::from_be_bytes([self.buf[1], self.buf[2], self.buf[3], self.buf[4]]) as usize;
        if frame_len > self.max_frame_bytes {
            let limit = self.max_frame_bytes;
            self.abort();
            return Err(TranscodeError::FrameTooLarge {
                actual: frame_len,
                limit,
            });
        }
        Ok(frame_len)
    }

    fn drain_complete_frames(&mut self, frames: &mut Vec<Bytes>) -> TranscodeResult<()> {
        while self.buf.len() >= GRPC_FRAME_HEADER_LEN {
            let frame_len = self.peek_validated_frame_len()?;
            let total_needed = GRPC_FRAME_HEADER_LEN.saturating_add(frame_len);
            if self.buf.len() < total_needed {
                break;
            }
            let _ = self.buf.split_to(GRPC_FRAME_HEADER_LEN);
            let payload = self.buf.split_to(frame_len).freeze();
            frames.push(payload);
        }
        Ok(())
    }

    /// 将一个增量字节块直接转换为 Server Streaming SSE 帧文本（每帧一条 `data: <json>\n\n`）。
    pub fn transcode_streaming_chunk_to_sse(
        &mut self,
        chunk: &[u8],
        output_desc: &MessageDescriptor,
        response_body: Option<&str>,
        full_method: &str,
    ) -> TranscodeResult<Bytes> {
        let frames = self.push_chunk(chunk)?;
        if frames.is_empty() {
            return Ok(Bytes::new());
        }
        let mut out = BytesMut::with_capacity(frames.len().saturating_mul(128));
        for frame in frames {
            let json_bytes =
                decode_protobuf_payload_to_json(output_desc, &frame, response_body, full_method)?;
            out.extend_from_slice(b"data: ");
            out.extend_from_slice(&json_bytes);
            out.extend_from_slice(b"\n\n");
        }
        Ok(out.freeze())
    }
}

fn insert_nested_json(root: &mut Map<String, Value>, dot_path: &str, value: Value) {
    let mut parts = dot_path.split('.');
    let Some(first) = parts.next() else {
        return;
    };
    let Some(mut pending) = parts.next() else {
        root.insert(first.to_string(), value);
        return;
    };
    let entry = root
        .entry(first.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    let mut cursor = entry;
    for next_part in parts {
        let Some(obj) = cursor.as_object_mut() else {
            return;
        };
        cursor = obj
            .entry(pending.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !cursor.is_object() {
            *cursor = Value::Object(Map::new());
        }
        pending = next_part;
    }
    if let Some(obj) = cursor.as_object_mut() {
        obj.insert(pending.to_string(), value);
    }
}

fn coerce_scalar_by_field(desc: &MessageDescriptor, dot_path: &str, raw: &str) -> Value {
    let Some(field) = find_nested_field(desc, dot_path) else {
        return Value::String(raw.to_string());
    };
    match field.kind() {
        Kind::Bool => raw
            .parse::<bool>()
            .map(Value::Bool)
            .unwrap_or_else(|_| Value::String(raw.to_string())),
        Kind::Int32 | Kind::Sint32 | Kind::Sfixed32 => raw
            .parse::<i32>()
            .map(|n| Value::Number(n.into()))
            .unwrap_or_else(|_| Value::String(raw.to_string())),
        Kind::Int64 | Kind::Sint64 | Kind::Sfixed64 => raw
            .parse::<i64>()
            .map(|n| Value::Number(n.into()))
            .unwrap_or_else(|_| Value::String(raw.to_string())),
        Kind::Uint32 | Kind::Fixed32 => raw
            .parse::<u32>()
            .map(|n| Value::Number(n.into()))
            .unwrap_or_else(|_| Value::String(raw.to_string())),
        Kind::Uint64 | Kind::Fixed64 => raw
            .parse::<u64>()
            .map(|n| Value::Number(n.into()))
            .unwrap_or_else(|_| Value::String(raw.to_string())),
        Kind::Float | Kind::Double => raw
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(raw.to_string())),
        _ => Value::String(raw.to_string()),
    }
}

fn find_nested_field(desc: &MessageDescriptor, dot_path: &str) -> Option<FieldDescriptor> {
    let mut parts = dot_path.split('.').peekable();
    let mut current_msg = desc.clone();
    while let Some(part) = parts.next() {
        let field = current_msg
            .get_field_by_name(part)
            .or_else(|| current_msg.get_field_by_json_name(part))?;
        if parts.peek().is_none() {
            return Some(field);
        }
        match field.kind() {
            Kind::Message(next_msg) => current_msg = next_msg,
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_decoder_rejects_oversized_header_and_enters_aborted_state() {
        let mut decoder = GrpcFrameDecoder::new(2048);
        let mut bad = BytesMut::new();
        bad.put_u8(0);
        bad.put_u32(10 * 1024 * 1024); // 声明 10 MiB 超出上限 2048
        bad.extend_from_slice(&[0u8; 64]);

        let err = decoder.push_chunk(&bad).expect_err("超大帧必须被拦截");
        assert!(matches!(err, TranscodeError::FrameTooLarge { .. }));
        assert!(decoder.is_aborted());
        assert_eq!(decoder.buffered_len(), 0);

        let err2 = decoder.push_chunk(&[0u8; 8]).expect_err("终态必须拒绝输入");
        assert!(matches!(err2, TranscodeError::DecoderAborted));
    }

    #[test]
    fn frame_decoder_handles_coalesced_multi_frame_chunk() {
        let mut decoder = GrpcFrameDecoder::new(1024);
        let mut wire = BytesMut::new();
        let p = vec![1u8; 700];
        for _ in 0..2 {
            wire.put_u8(0);
            wire.put_u32(p.len() as u32);
            wire.extend_from_slice(&p);
        }
        // 单块总长 > 1024，但两帧各自 <= 1024，逐段消费不应误拒
        let frames = decoder
            .push_chunk(&wire)
            .expect("粘连的多帧合法小帧应成功解出");
        assert_eq!(frames.len(), 2);
        assert_eq!(decoder.buffered_len(), 0);
    }
}
