use super::*;

#[test]
fn test_compression_config_deserialization() {
    let json = serde_json::json!({
        "algorithms": ["Brotli", "Gzip"],
        "min_length": 512,
        "content_types": ["text/", "application/json"],
        "level": 4
    });
    let config: CompressionConfig = serde_json::from_value(json).unwrap();
    assert_eq!(
        config.algorithms,
        vec![CompressionAlgo::Brotli, CompressionAlgo::Gzip]
    );
    assert_eq!(config.min_length, 512);
    assert_eq!(config.level, 4);

    let plugin = CompressionPlugin::new(config);
    assert!(plugin.is_ok());
}

#[test]
fn test_algorithm_negotiation() {
    let config = CompressionConfig {
        algorithms: vec![CompressionAlgo::Brotli, CompressionAlgo::Gzip],
        min_length: 1024,
        content_types: vec!["text/".to_string()],
        level: 6,
    };
    let plugin = CompressionPlugin::new(config).unwrap();

    // 协商 Brotli
    assert_eq!(
        plugin.negotiate_algorithm(Some("gzip, deflate, br;q=1.0")),
        Some(CompressionAlgo::Brotli)
    );

    // 仅支持 gzip
    assert_eq!(
        plugin.negotiate_algorithm(Some("gzip, deflate")),
        Some(CompressionAlgo::Gzip)
    );

    // 不支持任何配置算法
    assert_eq!(plugin.negotiate_algorithm(Some("identity, deflate")), None);
    assert_eq!(plugin.negotiate_algorithm(None), None);
}

#[test]
fn test_pingora_algo_mapping() {
    assert_eq!(CompressionAlgo::Gzip.to_pingora_algo(), Algorithm::Gzip);
    assert_eq!(CompressionAlgo::Brotli.to_pingora_algo(), Algorithm::Brotli);
    assert_eq!(CompressionAlgo::Zstd.to_pingora_algo(), Algorithm::Zstd);
}

#[tokio::test]
async fn test_compression_skips_head_request() {
    let config = CompressionConfig {
        algorithms: vec![CompressionAlgo::Gzip],
        min_length: 10,
        content_types: vec!["text/".to_string()],
        level: 6,
    };
    let plugin = CompressionPlugin::new(config).unwrap();

    let mut session = crate::impls::test_support::mock_session(
        b"HEAD /test HTTP/1.1\r\nHost: example.com\r\nAccept-Encoding: gzip\r\n\r\n",
    )
    .await;

    let mut resp_header = ResponseHeader::build(200, None).unwrap();
    resp_header
        .insert_header("Content-Type", "text/plain")
        .unwrap();
    resp_header.insert_header("Content-Length", "100").unwrap();

    let mut ctx = PluginCtx::with_active_slot(0);
    plugin
        .response_filter(&mut session, &mut resp_header, &mut ctx)
        .unwrap();

    // 验证针对 HEAD 请求未设置 Content-Encoding，且保留了 Content-Length
    assert!(resp_header.headers.get("Content-Encoding").is_none());
    assert_eq!(
        resp_header
            .headers
            .get("Content-Length")
            .unwrap()
            .to_str()
            .unwrap(),
        "100"
    );
}

#[tokio::test]
async fn test_compression_skips_206_partial_content() {
    let config = CompressionConfig {
        algorithms: vec![CompressionAlgo::Gzip],
        min_length: 10,
        content_types: vec!["text/".to_string()],
        level: 6,
    };
    let plugin = CompressionPlugin::new(config).unwrap();

    let mut session = crate::impls::test_support::mock_session(
        b"GET /video.mp4 HTTP/1.1\r\nHost: example.com\r\nRange: bytes=0-499\r\nAccept-Encoding: gzip\r\n\r\n",
    )
    .await;

    let mut resp_header = ResponseHeader::build(206, None).unwrap();
    resp_header
        .insert_header("Content-Type", "text/plain")
        .unwrap();
    resp_header.insert_header("Content-Length", "500").unwrap();
    resp_header
        .insert_header("Content-Range", "bytes 0-499/10000")
        .unwrap();

    let mut ctx = PluginCtx::with_active_slot(0);
    plugin
        .response_filter(&mut session, &mut resp_header, &mut ctx)
        .unwrap();

    // 验证针对 206 Partial Content 请求未设置 Content-Encoding，且保留了 Content-Length
    assert!(resp_header.headers.get("Content-Encoding").is_none());
    assert_eq!(
        resp_header
            .headers
            .get("Content-Length")
            .unwrap()
            .to_str()
            .unwrap(),
        "500"
    );
}

#[test]
fn test_q_weight_overrides_configured_order_and_is_case_insensitive() {
    let plugin = CompressionPlugin::new(CompressionConfig {
        algorithms: vec![CompressionAlgo::Brotli, CompressionAlgo::Gzip],
        min_length: 1024,
        content_types: vec!["Text/".to_string()],
        level: 6,
    })
    .expect("构造压缩插件");

    assert_eq!(
        plugin.negotiate_algorithm(Some("BR;q=0.4, GZip;Q=1.0")),
        Some(CompressionAlgo::Gzip)
    );
    assert_eq!(
        plugin.negotiate_algorithm(Some("br;q=0.8, gzip;q=0.8")),
        Some(CompressionAlgo::Brotli),
        "q 相同时必须按配置顺序选择"
    );
    assert!(plugin.is_compressible_content_type("TEXT/PLAIN; charset=utf-8"));
    assert!(!plugin.is_compressible_content_type("text/event-stream"));
}

#[tokio::test]
async fn test_compression_actually_compresses_when_downstream_module_initialized_with_zero() {
    use bytes::Bytes;
    use pingora::modules::http::HttpModules;
    use pingora::modules::http::compression::ResponseCompressionBuilder;

    // 1. 测试：客户端携带多种算法 (br, gzip)，插件仅允许 Gzip，且 Pingora 以 level=0 初始化上下文
    let plugin = CompressionPlugin::new(CompressionConfig {
        algorithms: vec![CompressionAlgo::Gzip],
        min_length: 64,
        content_types: vec!["application/json".to_string()],
        level: 4,
    })
    .expect("构造压缩插件失败");

    let mut session = crate::impls::test_support::mock_session(
        b"GET /user1/json HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: br, gzip\r\n\r\n",
    )
    .await;
    let mut modules = HttpModules::new();
    modules.add_module(ResponseCompressionBuilder::enable(0));
    session.downstream_modules_ctx = modules.build_ctx();

    // 模拟 Pingora 在路由前先执行的下游模块 request_header_filter（此时 level=0，!is_enabled()）
    let mut init_req = session.req_header().clone();
    session
        .downstream_modules_ctx
        .request_header_filter(&mut init_req)
        .await
        .expect("request_header_filter 失败");

    let raw_json = serde_json::json!({
        "user": "alice",
        "items": vec!["payload-compressible-repetition"; 32]
    })
    .to_string();
    let mut resp_header = ResponseHeader::build(200, None).unwrap();
    resp_header
        .insert_header("Content-Type", "application/json")
        .unwrap();
    resp_header
        .insert_header("Content-Length", raw_json.len().to_string())
        .unwrap();

    let mut ctx = PluginCtx::with_active_slot(0);
    plugin
        .response_filter(&mut session, &mut resp_header, &mut ctx)
        .expect("response_filter 失败");

    // 模拟 Pingora 在 ProxyHttp::response_filter 之后执行的下行压缩模块头部与 Body 过滤
    session
        .downstream_modules_ctx
        .response_header_filter(&mut resp_header, false)
        .await
        .expect("response_header_filter 失败");

    assert_eq!(
        resp_header
            .headers
            .get("Content-Encoding")
            .and_then(|v| v.to_str().ok()),
        Some("gzip"),
        "即使 Pingora 以 level=0 初始化且请求头首项为 br，也应按插件配置完成 gzip 压缩"
    );
    assert!(resp_header.headers.get("Content-Length").is_none());
    assert_eq!(
        resp_header
            .headers
            .get("Transfer-Encoding")
            .and_then(|v| v.to_str().ok()),
        Some("chunked")
    );

    let mut body = Some(Bytes::from(raw_json.clone()));
    session
        .downstream_modules_ctx
        .response_body_filter(&mut body, true)
        .expect("response_body_filter 失败");
    let compressed = body.expect("压缩输出不能为空");
    assert!(
        compressed.starts_with(&[0x1f, 0x8b]),
        "输出应包含 Gzip 魔数"
    );
    assert!(
        compressed.len() < raw_json.len(),
        "重复 JSON 压缩后体积应显著小于原文 ({} vs {})",
        compressed.len(),
        raw_json.len()
    );
}
