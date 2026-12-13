use super::*;

#[test]
fn test_waf_lite_config_deserialization() {
    let json = serde_json::json!({
        "rules": ["SqlInjection", "Xss"],
        "mode": "Detect",
        "reject_status": 400,
        "inspect_body": true,
        "body_limit": 2048
    });
    let config: WafLiteConfig = serde_json::from_value(json).unwrap();
    assert_eq!(config.rules, vec![WafRule::SqlInjection, WafRule::Xss]);
    assert_eq!(config.mode, WafMode::Detect);
    assert_eq!(config.reject_status, 400);
    assert!(config.inspect_body);
    assert_eq!(config.body_limit, 2048);

    let plugin = WafLitePlugin::new(config);
    assert!(plugin.is_ok());
}

#[test]
fn test_waf_lite_detect_sqli() {
    let config = WafLiteConfig {
        rules: vec![WafRule::SqlInjection],
        mode: WafMode::Block,
        reject_status: 403,
        inspect_body: false,
        body_limit: 1024,
    };
    let plugin = WafLitePlugin::new(config).unwrap();

    assert!(
        plugin
            .inspect_text("SELECT * FROM users WHERE 1=1")
            .is_none()
    );
    assert_eq!(
        plugin.inspect_text("admin' OR 1=1 --"),
        Some(WafRule::SqlInjection)
    );
    assert_eq!(
        plugin.inspect_text("1 UNION SELECT username, password FROM users"),
        Some(WafRule::SqlInjection)
    );
}

#[test]
fn test_waf_lite_detect_xss() {
    let config = WafLiteConfig {
        rules: vec![WafRule::Xss],
        mode: WafMode::Block,
        reject_status: 403,
        inspect_body: false,
        body_limit: 1024,
    };
    let plugin = WafLitePlugin::new(config).unwrap();

    assert_eq!(
        plugin.inspect_text("<script>alert(1)</script>"),
        Some(WafRule::Xss)
    );
    assert_eq!(
        plugin.inspect_text("<img src=x onerror=alert('xss')>"),
        Some(WafRule::Xss)
    );
    assert_eq!(
        plugin.inspect_text("javascript:void(0)"),
        Some(WafRule::Xss)
    );
    assert!(plugin.inspect_text("hello normal world").is_none());
}

#[test]
fn test_waf_lite_detect_path_traversal() {
    let config = WafLiteConfig {
        rules: vec![WafRule::PathTraversal],
        mode: WafMode::Block,
        reject_status: 403,
        inspect_body: false,
        body_limit: 1024,
    };
    let plugin = WafLitePlugin::new(config).unwrap();

    assert_eq!(
        plugin.inspect_text("/api/v1/../../etc/passwd"),
        Some(WafRule::PathTraversal)
    );
    assert_eq!(
        plugin.inspect_text("/static/%2e%2e/config.json"),
        Some(WafRule::PathTraversal)
    );
    assert!(plugin.inspect_text("/api/v1/users/list").is_none());
}

/// 回归:URL 编码的 Payload 在经过规范化解码后必须被正确识别拦截(防编码绕过)。
#[test]
fn test_waf_lite_detect_encoded_payloads() {
    let plugin = WafLitePlugin::new(WafLiteConfig {
        rules: vec![WafRule::Xss, WafRule::SqlInjection, WafRule::PathTraversal],
        mode: WafMode::Block,
        reject_status: 403,
        inspect_body: false,
        body_limit: 1024,
    })
    .unwrap();

    // 包含 URL 编码的 Payload 经 inspect_normalized 自动解码识别
    assert_eq!(
        plugin.inspect_normalized("%3Cscript%3Ealert(1)%3C/script%3E"),
        Some(WafRule::Xss)
    );
    // 双重 URL 编码识别 (SEC-5)
    assert_eq!(
        plugin.inspect_normalized("%253Cscript%253Ealert(1)%253C/script%253E"),
        Some(WafRule::Xss)
    );
    assert_eq!(
        plugin.inspect_normalized("1%20union%20select%20*%20from%20users"),
        Some(WafRule::SqlInjection)
    );
    // 注释与函数包裹 SQL 注入变体
    assert_eq!(
        plugin.inspect_normalized("1 union/**/select 1,2,3"),
        Some(WafRule::SqlInjection)
    );
    assert_eq!(
        plugin.inspect_normalized("1 union(select 1,2,3)"),
        Some(WafRule::SqlInjection)
    );
    assert_eq!(
        plugin.inspect_normalized("%2E%2E%2F%2E%2E%2Fetc%2Fpasswd"),
        Some(WafRule::PathTraversal)
    );

    // 普通未编码安全字符串快速放行
    assert!(plugin.inspect_normalized("/api/v1/user/info").is_none());
    assert!(plugin.inspect_normalized("Hello World").is_none());
}

/// 回归:在流式分块场景下，未结束时暂扣分块，安全请求在尾部放行，恶意请求被拦截。
#[test]
fn test_waf_lite_body_chunk_buffering_and_blocking() {
    let plugin = WafLitePlugin::new(WafLiteConfig {
        rules: vec![WafRule::SqlInjection],
        mode: WafMode::Block,
        reject_status: 403,
        inspect_body: true,
        body_limit: 1024,
    })
    .unwrap();

    let mut ctx = PluginCtx::default();
    ctx.set_state(WafBodyState);

    // 构造两个分块的恶意请求：chunk1 = "user=admin' ", chunk2 = "OR 1=1 --"
    let mut chunk1 = Some(Bytes::from_static(b"user=admin' "));
    let act1 = plugin
        .process_body_chunk(&mut chunk1, false, &mut ctx)
        .unwrap();
    assert_eq!(act1, PluginAction::Continue);
    assert!(
        chunk1.as_ref().is_some_and(Bytes::is_empty),
        "未结束时 chunk 必须暂扣为空 Bytes 占位"
    );

    let mut chunk2 = Some(Bytes::from_static(b"OR 1=1 --"));
    let act2 = plugin
        .process_body_chunk(&mut chunk2, true, &mut ctx)
        .unwrap();

    match act2 {
        PluginAction::ShortCircuit { status, .. } => {
            assert_eq!(
                status, 403,
                "包含注入 payload 的完整请求体在 end_of_stream 时必须被短路拦截"
            );
        }
        _ => panic!("预期被短路拦截，实际得到: {:?}", act2),
    }

    // 测试正常分块请求完整放行
    let mut ctx_safe = PluginCtx::default();
    ctx_safe.set_state(WafBodyState);

    let mut safe_chunk1 = Some(Bytes::from_static(b"user=alice&"));
    let act1 = plugin
        .process_body_chunk(&mut safe_chunk1, false, &mut ctx_safe)
        .unwrap();
    assert_eq!(act1, PluginAction::Continue);
    assert!(
        safe_chunk1.as_ref().is_some_and(Bytes::is_empty),
        "未结束时 chunk 必须暂扣为空 Bytes 占位"
    );

    let mut safe_chunk2 = Some(Bytes::from_static(b"action=login"));
    let act2 = plugin
        .process_body_chunk(&mut safe_chunk2, true, &mut ctx_safe)
        .unwrap();
    assert_eq!(act2, PluginAction::Continue);
    assert_eq!(
        safe_chunk2,
        Some(Bytes::from_static(b"user=alice&action=login")),
        "安全请求在 end_of_stream 时必须将拼接后的完整请求体放行发往上游"
    );

    // 测试超限拦截防 DoS
    let small_waf = WafLitePlugin::new(WafLiteConfig {
        mode: WafMode::Block,
        rules: vec![WafRule::SqlInjection, WafRule::Xss],
        reject_status: 403,
        inspect_body: true,
        body_limit: 10,
    })
    .unwrap();
    let mut ctx_overflow = PluginCtx::default();
    ctx_overflow.set_state(WafBodyState);
    let mut big_chunk = Some(Bytes::from_static(b"123456789012345"));
    let act_overflow = small_waf
        .process_body_chunk(&mut big_chunk, false, &mut ctx_overflow)
        .unwrap();
    match act_overflow {
        PluginAction::ShortCircuit { status, .. } => {
            assert_eq!(status, 413, "超限请求必须返回 413 拦截");
        }
        _ => panic!("超限应当返回 ShortCircuit 413"),
    }
}

#[test]
fn test_waf_log_redaction_and_three_round_decode() {
    assert_eq!(
        redact_header_for_log("Authorization", "Bearer secret-jwt-token"),
        "[REDACTED]"
    );
    assert_eq!(
        redact_header_for_log("Cookie", "session=abc; union select 1"),
        "[REDACTED]"
    );
    assert_eq!(
        redact_header_for_log("X-Api-Key", "my-secret-key"),
        "[REDACTED]"
    );
    let long_ua = "a".repeat(200);
    let redacted_ua = redact_header_for_log("User-Agent", &long_ua);
    assert!(redacted_ua.ends_with("...(truncated)"));
    assert!(redacted_ua.len() < 160);

    let plugin = WafLitePlugin::new(WafLiteConfig {
        mode: WafMode::Block,
        rules: default_all_rules(),
        reject_status: 403,
        inspect_body: false,
        body_limit: 1024,
    })
    .unwrap();
    // 双重 URL 编码的 XSS 载荷 (<script> -> %3Cscript%3E -> %253Cscript%253E) 在 3 轮内应命中
    assert_eq!(
        plugin.inspect_normalized("%253Cscript%253Ealert(1)%253C/script%253E"),
        Some(WafRule::Xss)
    );
}

#[test]
fn test_header_mode_preserves_plus_but_form_mode_decodes_it() {
    let plugin = WafLitePlugin::new(WafLiteConfig {
        rules: vec![WafRule::SqlInjection],
        mode: WafMode::Detect,
        reject_status: 403,
        inspect_body: false,
        body_limit: 1024,
    })
    .expect("构造 WAF");
    assert_eq!(
        plugin.inspect_normalized_with_mode("1+union+select+1", DecodeMode::FormEncoded),
        Some(WafRule::SqlInjection)
    );
    assert!(
        plugin
            .inspect_normalized_with_mode("QUJDK2RlZg==", DecodeMode::PercentOnly)
            .is_none()
    );
}
