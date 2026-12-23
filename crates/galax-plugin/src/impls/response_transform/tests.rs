use super::*;
use crate::context::{PluginState, RequestCoreView};
use crate::impls::transform_ops::TransformOp;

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
        sm4_headers: Vec::new(),
    };
    let plugin = ResponseTransformPlugin::new(config).unwrap();

    let mut session = crate::impls::test_support::mock_empty_session();
    let mut ctx_state = PluginState::with_active_slot(0);
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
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
        sm4_headers: Vec::new(),
    };
    let plugin = ResponseTransformPlugin::new(config).unwrap();

    let mut session = crate::impls::test_support::mock_empty_session();
    let mut ctx_state = PluginState::with_active_slot(0);
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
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
    let mut ctx_overflow_state = PluginState::with_active_slot(0);
    let mut ctx_overflow = PluginCtx::new(RequestCoreView::default(), &mut ctx_overflow_state);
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
    let mut session =
        crate::impls::test_support::mock_session(b"GET /big HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;

    // 1. Passthrough: Content-Length 超限直接跳过，保留 Content-Length 且不写入状态
    let pt_plugin = ResponseTransformPlugin::new(ResponseTransformConfig {
        operations: vec![TransformOp::Remove {
            path: "secret".to_string(),
        }],
        status_codes: vec![200],
        max_body_size: 100,
        fail_strategy: FailStrategy::Passthrough,
        sm4_headers: Vec::new(),
    })
    .unwrap();

    let mut resp_pt = ResponseHeader::build(200, None).unwrap();
    resp_pt
        .insert_header("Content-Type", "application/json")
        .unwrap();
    resp_pt.insert_header("Content-Length", "1024").unwrap();

    let mut ctx_pt_state = PluginState::with_active_slot(0);

    let mut ctx_pt = PluginCtx::new(RequestCoreView::default(), &mut ctx_pt_state);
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
        sm4_headers: Vec::new(),
    })
    .unwrap();

    let mut resp_blk = ResponseHeader::build(200, None).unwrap();
    resp_blk
        .insert_header("Content-Type", "application/json")
        .unwrap();
    resp_blk.insert_header("Content-Length", "1024").unwrap();

    let mut ctx_blk_state = PluginState::with_active_slot(0);

    let mut ctx_blk = PluginCtx::new(RequestCoreView::default(), &mut ctx_blk_state);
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
        sm4_headers: Vec::new(),
    })
    .unwrap();

    // 1. 普通 GET JSON 响应：剥离 Content-Length/Accept-Ranges 并补齐 Transfer-Encoding: chunked
    let mut get_session =
        crate::impls::test_support::mock_session(b"GET /data HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;
    let mut resp = ResponseHeader::build(200, None).unwrap();
    resp.set_version(http::Version::HTTP_10);
    resp.insert_header("Content-Type", "application/json")
        .unwrap();
    resp.insert_header("Content-Length", "128").unwrap();
    resp.insert_header("Accept-Ranges", "bytes").unwrap();

    let mut ctx_state = PluginState::with_active_slot(0);

    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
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
    let mut head_session =
        crate::impls::test_support::mock_session(b"HEAD /data HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;
    let mut head_resp = ResponseHeader::build(200, None).unwrap();
    head_resp
        .insert_header("Content-Type", "application/json")
        .unwrap();
    head_resp.insert_header("Content-Length", "128").unwrap();

    let mut head_ctx_state = PluginState::with_active_slot(0);

    let mut head_ctx = PluginCtx::new(RequestCoreView::default(), &mut head_ctx_state);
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
        sm4_headers: Vec::new(),
    })
    .unwrap();
    assert!(passthrough.patch_plan.is_some());

    let input = br#"{"user":{"name":"alice","secret":"xyz"},"items":[1,2,3]}"#;
    let mut session = crate::impls::test_support::mock_empty_session();
    let mut ctx_state = PluginState::with_active_slot(0);
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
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
        sm4_headers: Vec::new(),
    })
    .unwrap();
    let mut ctx_blk_state = PluginState::with_active_slot(0);
    let mut ctx_blk = PluginCtx::new(RequestCoreView::default(), &mut ctx_blk_state);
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
            sm4_headers: Vec::new(),
        };
        assert!(ResponseTransformPlugin::new(config).is_err());
    }
}
