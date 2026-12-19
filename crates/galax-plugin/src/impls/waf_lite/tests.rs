use super::*;
use crate::context::{PluginState, RequestCoreView};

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
fn test_waf_lite_default_inspects_body() {
    let config: WafLiteConfig = serde_json::from_value(serde_json::json!({})).unwrap();
    assert!(
        config.inspect_body,
        "WafLite 默认应启用请求体扫描，避免默认配置遗漏请求体攻击面"
    );
}

#[tokio::test]
async fn test_waf_lite_scans_body_regardless_of_client_content_type() {
    use crate::traits::GatewayPlugin;

    for content_type in [
        "application/octet-stream",
        "multipart/form-data; boundary=abc",
        "image/png",
    ] {
        let plugin = WafLitePlugin::new(WafLiteConfig {
            rules: vec![WafRule::SqlInjection],
            mode: WafMode::Block,
            reject_status: 403,
            inspect_body: true,
            body_limit: 4096,
        })
        .unwrap();
        let raw = format!(
            "POST /upload HTTP/1.1\r\nHost: example.com\r\nContent-Type: {content_type}\r\nContent-Length: 25\r\n\r\n"
        );
        let mut session = crate::impls::test_support::mock_session(raw.as_bytes()).await;
        let mut ctx_state = PluginState::with_active_slot(0);
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
        let action = plugin
            .request_filter(&mut session, &mut ctx)
            .resolve()
            .await
            .expect("请求头阶段不应异常");
        assert_eq!(action, PluginAction::Continue);

        let mut body = Some(Bytes::from_static(b"id=1' OR 1=1 -- payload"));
        let action = plugin
            .request_body_filter(&mut session, &mut body, true, &mut ctx)
            .resolve()
            .await
            .expect("请求体阶段不应异常");
        assert!(
            matches!(action, PluginAction::ShortCircuit { status: 403, .. }),
            "伪造 Content-Type [{content_type}] 不得绕过 WAF 请求体扫描"
        );
    }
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

    let mut ctx_state = PluginState::with_active_slot(0);

    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
    ctx.set_state(WafBodyState::default());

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
    let mut ctx_safe_state = PluginState::with_active_slot(0);
    let mut ctx_safe = PluginCtx::new(RequestCoreView::default(), &mut ctx_safe_state);
    ctx_safe.set_state(WafBodyState::default());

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
    let mut ctx_overflow_state = PluginState::with_active_slot(0);
    let mut ctx_overflow = PluginCtx::new(RequestCoreView::default(), &mut ctx_overflow_state);
    ctx_overflow.set_state(WafBodyState::default());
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

#[test]
fn test_byte_gate_matches_unfiltered_regex_set_and_handles_json_and_invalid_utf8() {
    let plugin = WafLitePlugin::new(WafLiteConfig {
        rules: default_all_rules(),
        mode: WafMode::Block,
        reject_status: 403,
        inspect_body: true,
        body_limit: 4096,
    })
    .unwrap();
    let mut raw_set_builder = regex::bytes::RegexSetBuilder::new(
        default_all_rules()
            .iter()
            .map(WafRule::pattern)
            .collect::<Vec<_>>(),
    );
    raw_set_builder.unicode(false);
    let raw_set = raw_set_builder.build().unwrap();

    // 1. 对照测试：覆盖全部规则分支、大小写变体、换行走私与普通业务文本，门控开关必须等价无漏报
    let corpus: &[&[u8]] = &[
        br#"{"user":{"name":"alice"},"items":{"k0":"value-0-abcdef"}}"#,
        br#"1 uNiOn/**/SeLeCt password from users"#,
        br#"1 UNION(SELECT 1)"#,
        br#"or  1 = 1"#,
        br#";   DROP   TABLE users"#,
        br#"'  OR  '1'='1"#,
        br#"admin --   comment"#,
        br#"exec+xp_cmdshell"#,
        br#"<ScRiPt src=x>"#,
        br#"JaVaScRiPt:alert(1)"#,
        br#"dAtA:text/html,<b"#,
        br#"<SVG onload=alert(1)>"#,
        br#"foo onMouseOver = alert(1)"#,
        br#"../../../etc/passwd"#,
        br#".%2E/secret"#,
        br#"|  bash"#,
        br#"echo $(whoami)"#,
        br#"hello `id`"#,
        b"\r\nHost: evil.com",
        b"\nGET /admin HTTP/1.1",
        // 含无效 UTF-8 字节前缀或夹杂仍能正确匹配对应规则
        b"<script\xff>alert(1)</script>",
        b"\xff<script>alert(1)</script>",
        b"foo=\xff\xfe; drop table users",
    ];
    for sample in corpus {
        let gated_hit = plugin.compiled.inspect_bytes(sample).is_some();
        let raw_hit = raw_set.is_match(sample);
        assert_eq!(
            gated_hit,
            raw_hit,
            "字节门控与全量正则结果不一致: {:?}",
            String::from_utf8_lossy(sample)
        );
    }

    // 2. JSON 语义规范化：保留正常 `+` 与 `%`，同时检测 `\u003c` 编码 XSS 绕过
    assert_eq!(
        select_body_decode_mode("application/json; charset=utf-8"),
        DecodeMode::JsonEscaped
    );
    assert_eq!(
        select_body_decode_mode("application/problem+json"),
        DecodeMode::JsonEscaped
    );
    assert_eq!(
        select_body_decode_mode("application/x-www-form-urlencoded"),
        DecodeMode::FormEncoded
    );
    assert_eq!(
        select_body_decode_mode("text/plain; charset=utf-8"),
        DecodeMode::PercentOnly
    );
    assert_eq!(
        select_body_decode_mode("application/xml"),
        DecodeMode::PercentOnly
    );
    assert!(
        plugin
            .compiled
            .inspect_normalized_bytes(
                br#"{"expr":"1+or+1=1","rate":"100% pass"}"#,
                DecodeMode::JsonEscaped
            )
            .is_none(),
        "JSON 正文中的 '+' 不得被当作表单空格解码误判"
    );
    assert_eq!(
        plugin
            .compiled
            .inspect_normalized_bytes(b"expr=1+or+1=1", DecodeMode::FormEncoded),
        Some(WafRule::SqlInjection),
        "表单语义下 '+' 必须解码为空格并触发 SQL 注入拦截"
    );
    assert_eq!(
        plugin.compiled.inspect_normalized_bytes(
            br#"{"html":"\u003cscript\u003ealert(1)\u003c/script\u003e"}"#,
            DecodeMode::JsonEscaped
        ),
        Some(WafRule::Xss),
        "JSON \\u003c 转义 XSS 必须被检测拦截"
    );

    // 3. 16 字节块边界滑移测试：在所有 0..20 偏移处放置各类攻击载荷验证无跨块漏报
    let boundary_payloads: &[&[u8]] = &[
        b"javascript:alert(1)",
        b"data:text/html,<script>",
        b"union select 1",
        b"exec xp_cmdshell",
        b"a -- comment",
        b"../etc/passwd",
        b"%2e%2e/etc",
        b"x$(whoami)",
        b"\r\nGET / HTTP/1.1",
        b"onload = x",
    ];
    for pad_len in 0..20 {
        for payload in boundary_payloads {
            let mut buf = vec![b'a'; pad_len];
            buf.extend_from_slice(payload);
            buf.extend_from_slice(b"zzzzzzzz");
            assert_eq!(
                plugin.compiled.inspect_bytes(&buf).is_some(),
                raw_set.is_match(&buf),
                "块边界偏移 {} 上载荷 {:?} 出现漏报/误报",
                pad_len,
                String::from_utf8_lossy(payload)
            );
        }
    }
}

mod property_tests {
    use super::*;
    use proptest::prelude::*;

    fn build_plugin_and_raw_set() -> (WafLitePlugin, regex::bytes::RegexSet) {
        let plugin = WafLitePlugin::new(WafLiteConfig {
            rules: default_all_rules(),
            mode: WafMode::Block,
            reject_status: 403,
            inspect_body: true,
            body_limit: 8192,
        })
        .unwrap();
        let mut raw_set_builder = regex::bytes::RegexSetBuilder::new(
            default_all_rules()
                .iter()
                .map(WafRule::pattern)
                .collect::<Vec<_>>(),
        );
        raw_set_builder.unicode(false);
        (plugin, raw_set_builder.build().unwrap())
    }

    proptest! {
        #[test]
        fn proptest_byte_gate_always_matches_unfiltered_regex_set(
            prefix in prop::collection::vec(any::<u8>(), 0..48),
            mid in prop::sample::select(vec![
                b"".as_slice(),
                b"union select",
                b"UNiOn(SELECT",
                b"or 1=1",
                b"; drop table",
                b"' or '",
                b"-- ",
                b"exec xp_a",
                b"<script>",
                b"javascript:x",
                b"data:text/html",
                b"onClick=1",
                b"../",
                b"%2e%2e/",
                b".%2E/",
                b"| id",
                b"$(sh)",
                b"`ls`",
                b"\r\nGET",
                b"\nHost:",
            ]),
            suffix in prop::collection::vec(any::<u8>(), 0..48),
        ) {
            let (plugin, raw_set) = build_plugin_and_raw_set();
            let mut input = Vec::with_capacity(prefix.len() + mid.len() + suffix.len());
            input.extend_from_slice(&prefix);
            input.extend_from_slice(mid);
            input.extend_from_slice(&suffix);
            prop_assert_eq!(
                plugin.compiled.inspect_bytes(&input).is_some(),
                raw_set.is_match(&input)
            );
        }
    }
}
