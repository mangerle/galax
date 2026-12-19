use super::*;
use crate::context::{PluginState, RequestCoreView, UpstreamInfo};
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
fn test_grpc_timeout_parsing_is_panic_safe() {
    assert_eq!(parse_grpc_timeout("10S"), Some(Duration::from_secs(10)));
    assert_eq!(parse_grpc_timeout("500m"), Some(Duration::from_millis(500)));
    assert_eq!(parse_grpc_timeout("2M"), Some(Duration::from_secs(120)));
    assert_eq!(parse_grpc_timeout("1H"), Some(Duration::from_secs(3600)));
    assert_eq!(parse_grpc_timeout("100u"), Some(Duration::from_micros(100)));
    assert_eq!(parse_grpc_timeout("invalid"), None);
    // 非 ASCII 多字节输入不得因 split_at 切片触发 panic
    assert_eq!(parse_grpc_timeout("5秒"), None);
}

#[tokio::test]
async fn test_grpc_governance_applies_grpc_timeout_to_ctx() {
    use crate::traits::GatewayPlugin;

    let plugin = GrpcGovernancePlugin::new(GrpcGovernanceConfig {
        status_mapping: false,
        log_details: false,
    })
    .unwrap();
    assert!(plugin.phases().contains(PluginPhases::REQUEST_FILTER));

    let mut session = crate::impls::test_support::mock_session(
        b"POST /pkg.Svc/Call HTTP/1.1\r\nHost: localhost\r\ngrpc-timeout: 750m\r\n\r\n",
    )
    .await;
    let mut ctx_state = PluginState::with_active_slot(0);
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
    let action = plugin
        .request_filter(&mut session, &mut ctx)
        .resolve()
        .await
        .unwrap();
    assert_eq!(action, PluginAction::Continue);
    assert_eq!(
        ctx.upstream_read_timeout(),
        Some(Duration::from_millis(750))
    );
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

    let mut ctx_state = PluginState::with_active_slot(0);
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
    let mut session =
        crate::impls::test_support::mock_session(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;

    plugin
        .response_filter(&mut session, &mut resp, &mut ctx)
        .unwrap();

    // 验证状态码被转换为 HTTP 503
    assert_eq!(resp.status.as_u16(), 503);
    let grpc = ctx
        .extension::<GrpcStatusState>()
        .expect("应已写入 grpc_status");
    assert_eq!(grpc.status(), 14);
    assert_eq!(grpc.message(), Some("Service Unavailable"));
}
