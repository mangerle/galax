//! Galax HTTP/JSON ↔ gRPC 自动转码引擎（支持 Unary 一元调用与 Server Streaming 流式转 SSE）。

pub mod codec;
pub mod descriptor;
pub mod error;
pub mod matcher;

pub use codec::{
    GRPC_FRAME_HEADER_LEN, GrpcFrameDecoder, decode_protobuf_payload_to_json,
    encode_http_request_to_grpc_frame, grpc_status_to_http_status,
};
pub use descriptor::{
    DescriptorInspection, InspectedHttpBinding, InspectedRpcMethod, ResolvedHttpBinding,
    inspect_descriptor,
};
pub use error::{TranscodeError, TranscodeResult};
pub use matcher::{
    CompiledTranscodeBinding, GrpcTranscodeRegistry, TranscodeMatch, to_router_pattern,
};

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use bytes::BufMut;
    use galax_model::{GrpcHttpBindingOverride, GrpcTranscodeServiceConfig, ProtoDescriptorSource};
    use prost::Message as _;
    use prost_reflect::prost_types::{
        DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet,
        MethodDescriptorProto, ServiceDescriptorProto,
        field_descriptor_proto::{Label, Type},
    };

    /// 在内存中直接构造标准 `FileDescriptorSet`（含 Unary GetOrder 与 Server Streaming WatchOrders），
    /// 无需外部 `protoc` 即可完成全链路转码验证。
    fn build_sample_descriptor_b64() -> String {
        let get_req = DescriptorProto {
            name: Some("GetOrderRequest".to_string()),
            field: vec![
                FieldDescriptorProto {
                    name: Some("id".to_string()),
                    number: Some(1),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::Int64 as i32),
                    json_name: Some("id".to_string()),
                    ..Default::default()
                },
                FieldDescriptorProto {
                    name: Some("note".to_string()),
                    number: Some(2),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::String as i32),
                    json_name: Some("note".to_string()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let order_resp = DescriptorProto {
            name: Some("OrderReply".to_string()),
            field: vec![
                FieldDescriptorProto {
                    name: Some("id".to_string()),
                    number: Some(1),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::Int64 as i32),
                    json_name: Some("id".to_string()),
                    ..Default::default()
                },
                FieldDescriptorProto {
                    name: Some("status".to_string()),
                    number: Some(2),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::String as i32),
                    json_name: Some("status".to_string()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let service = ServiceDescriptorProto {
            name: Some("OrderService".to_string()),
            method: vec![
                MethodDescriptorProto {
                    name: Some("GetOrder".to_string()),
                    input_type: Some(".orders.v1.GetOrderRequest".to_string()),
                    output_type: Some(".orders.v1.OrderReply".to_string()),
                    server_streaming: Some(false),
                    ..Default::default()
                },
                MethodDescriptorProto {
                    name: Some("WatchOrders".to_string()),
                    input_type: Some(".orders.v1.GetOrderRequest".to_string()),
                    output_type: Some(".orders.v1.OrderReply".to_string()),
                    server_streaming: Some(true),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let fds = FileDescriptorSet {
            file: vec![FileDescriptorProto {
                name: Some("orders.proto".to_string()),
                package: Some("orders.v1".to_string()),
                syntax: Some("proto3".to_string()),
                message_type: vec![get_req, order_resp],
                service: vec![service],
                ..Default::default()
            }],
        };
        STANDARD.encode(fds.encode_to_vec())
    }

    #[test]
    fn unary_and_server_streaming_transcode_end_to_end() {
        let cfg = GrpcTranscodeServiceConfig {
            id: "orders".to_string(),
            enabled: true,
            upstream: "lb://order-grpc".to_string(),
            descriptor: ProtoDescriptorSource::InlineBase64 {
                content: build_sample_descriptor_b64(),
            },
            services: vec![],
            custom_bindings: vec![
                GrpcHttpBindingOverride {
                    full_method: "orders.v1.OrderService/GetOrder".to_string(),
                    http_method: "POST".to_string(),
                    path: "/v1/orders/{id}".to_string(),
                    body: Some("*".to_string()),
                    response_body: None,
                },
                GrpcHttpBindingOverride {
                    full_method: "orders.v1.OrderService/WatchOrders".to_string(),
                    http_method: "GET".to_string(),
                    path: "/v1/orders/{id}/watch".to_string(),
                    body: None,
                    response_body: None,
                },
            ],
            max_request_body_bytes: 1024 * 1024,
            max_response_frame_bytes: 1024 * 1024,
        };

        let registry = GrpcTranscodeRegistry::compile(&[cfg]).expect("编译转码注册表应成功");
        assert_eq!(registry.len(), 2);

        // 1. Unary 请求匹配 + 编码为 5 字节帧头 gRPC 请求
        let m_unary = registry
            .match_request("POST", "/v1/orders/42")
            .expect("应匹配 Unary 路由");
        assert!(!m_unary.binding.is_server_streaming);
        assert_eq!(
            m_unary.binding.grpc_path,
            "/orders.v1.OrderService/GetOrder"
        );

        let grpc_frame = encode_http_request_to_grpc_frame(
            &m_unary.binding,
            &m_unary.path_params,
            &[],
            br#"{"note":"urgent"}"#,
        )
        .expect("编码 gRPC 请求帧应成功");
        assert_eq!(grpc_frame[0], 0);
        let payload_len =
            u32::from_be_bytes([grpc_frame[1], grpc_frame[2], grpc_frame[3], grpc_frame[4]])
                as usize;
        assert_eq!(grpc_frame.len(), 5 + payload_len);

        // 2. Server Streaming 跨 chunk 拆包 + 粘包增量解码为 SSE 帧
        let m_stream = registry
            .match_request("GET", "/v1/orders/42/watch")
            .expect("应匹配 Server Streaming 路由");
        assert!(m_stream.binding.is_server_streaming);

        // 构造两条 OrderReply 响应帧并拼在一起，再故意从中间拆包喂入解码器
        let out_desc = m_stream.binding.method_desc.output();
        let mut msg1 = prost_reflect::DynamicMessage::new(out_desc.clone());
        msg1.set_field_by_name("id", prost_reflect::Value::I64(42));
        msg1.set_field_by_name("status", prost_reflect::Value::String("PAID".to_string()));
        let mut msg2 = prost_reflect::DynamicMessage::new(out_desc.clone());
        msg2.set_field_by_name("id", prost_reflect::Value::I64(42));
        msg2.set_field_by_name(
            "status",
            prost_reflect::Value::String("SHIPPED".to_string()),
        );

        let b1 = msg1.encode_to_vec();
        let b2 = msg2.encode_to_vec();
        let mut wire = bytes::BytesMut::new();
        wire.put_u8(0);
        wire.put_u32(b1.len() as u32);
        wire.extend_from_slice(&b1);
        wire.put_u8(0);
        wire.put_u32(b2.len() as u32);
        wire.extend_from_slice(&b2);

        let mut decoder = GrpcFrameDecoder::new(1024 * 1024);
        let split_at = 7; // 故意在第一帧中间切断
        let sse_part1 = decoder
            .transcode_streaming_chunk_to_sse(
                &wire[..split_at],
                &out_desc,
                None,
                &m_stream.binding.full_method,
            )
            .expect("半帧不应报错");
        assert!(sse_part1.is_empty());

        let sse_part2 = decoder
            .transcode_streaming_chunk_to_sse(
                &wire[split_at..],
                &out_desc,
                None,
                &m_stream.binding.full_method,
            )
            .expect("补齐后应一次性产出两帧 SSE");
        let sse_text = std::str::from_utf8(&sse_part2).expect("SSE 应为合法 UTF-8");
        assert!(sse_text.contains(r#"data: {"id":42,"status":"PAID"}"#));
        assert!(sse_text.contains(r#"data: {"id":42,"status":"SHIPPED"}"#));

        // 3. 验证标准 gRPC -> HTTP 状态码映射
        assert_eq!(grpc_status_to_http_status(0), 200);
        assert_eq!(grpc_status_to_http_status(3), 400);
        assert_eq!(grpc_status_to_http_status(5), 404);
        assert_eq!(grpc_status_to_http_status(7), 403);
        assert_eq!(grpc_status_to_http_status(16), 401);
    }
}
