use super::*;
use bytes::Bytes;
use std::time::Duration;

#[test]
fn test_grpc_status_code_mapping() {
    assert_eq!(GrpcStatusCode::from_u32(0), GrpcStatusCode::Ok);
    assert_eq!(GrpcStatusCode::from_u32(14), GrpcStatusCode::Unavailable);
    assert_eq!(
        GrpcStatusCode::from_u32(16),
        GrpcStatusCode::Unauthenticated
    );
    assert_eq!(GrpcStatusCode::from_u32(5), GrpcStatusCode::NotFound);

    assert_eq!(GrpcStatusCode::Ok.to_http_status(), 200);
    assert_eq!(GrpcStatusCode::Unavailable.to_http_status(), 503);
    assert_eq!(GrpcStatusCode::Unauthenticated.to_http_status(), 401);
    assert_eq!(GrpcStatusCode::NotFound.to_http_status(), 404);
    assert_eq!(GrpcStatusCode::InvalidArgument.to_http_status(), 400);

    assert_eq!(GrpcStatusCode::Unavailable.as_str(), "UNAVAILABLE");
    assert_eq!(
        GrpcStatusCode::Unavailable.description_zh(),
        "上游服务暂时不可用"
    );
}

#[test]
fn test_grpc_frame_encode_and_decode() {
    let payload = Bytes::from_static(b"hello protobuf");
    let frame = GrpcFrame::new(payload.clone(), false);

    let mut encoded = frame.encode();
    assert_eq!(encoded.len(), 5 + payload.len());

    let decoded = GrpcFrame::decode(&mut encoded).unwrap().unwrap();
    assert!(!decoded.compressed);
    assert_eq!(decoded.payload, payload);

    // 验证截断数据帧返回 None
    let mut incomplete = Bytes::from_static(b"\x00\x00\x00\x00\x05abc");
    assert_eq!(GrpcFrame::decode(&mut incomplete).unwrap(), None);
}

#[test]
fn test_grpc_timeout_parsing_and_formatting() {
    assert_eq!(parse_grpc_timeout("10S"), Some(Duration::from_secs(10)));
    assert_eq!(parse_grpc_timeout("500m"), Some(Duration::from_millis(500)));
    assert_eq!(parse_grpc_timeout("2M"), Some(Duration::from_secs(120)));
    assert_eq!(parse_grpc_timeout("1H"), Some(Duration::from_secs(3600)));
    assert_eq!(parse_grpc_timeout("100u"), Some(Duration::from_micros(100)));
    assert_eq!(parse_grpc_timeout("invalid"), None);

    assert_eq!(format_grpc_timeout(Duration::from_secs(5)), "5S");
    assert_eq!(format_grpc_timeout(Duration::from_millis(250)), "250m");
}

#[tokio::test]
async fn test_grpc_governance_status_mapping() {
    let plugin = GrpcGovernancePlugin::new(GrpcGovernanceConfig {
        status_mapping: true,
        log_details: true,
    })
    .unwrap();

    let mut resp = ResponseHeader::build(200, None).unwrap();
    resp.insert_header("grpc-status", "14").unwrap();
    resp.insert_header("grpc-message", "Service%20Unavailable")
        .unwrap();

    let mut ctx = GatewayCtx::default();
    let (mut client, server) = tokio::io::duplex(1024);
    let stream: pingora::protocols::Stream = Box::new(server);
    let mut session = Session::new_h1(stream);

    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
    });
    session.read_request().await.unwrap();

    plugin
        .response_filter(&mut session, &mut resp, &mut ctx)
        .await
        .unwrap();

    // 验证状态码被转换为 HTTP 503
    assert_eq!(resp.status.as_u16(), 503);
    let grpc = ctx
        .get_state::<crate::GrpcStatusState>()
        .expect("应已写入 GrpcStatusState");
    assert_eq!(grpc.status, 14);
    assert_eq!(grpc.message.as_deref(), Some("Service Unavailable"));
}
