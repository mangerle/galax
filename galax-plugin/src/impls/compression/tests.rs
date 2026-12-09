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
    use tokio::io::AsyncWriteExt;

    let config = CompressionConfig {
        algorithms: vec![CompressionAlgo::Gzip],
        min_length: 10,
        content_types: vec!["text/".to_string()],
        level: 6,
    };
    let plugin = CompressionPlugin::new(config).unwrap();

    let (mut client, server) = tokio::io::duplex(1024);
    let stream: pingora::protocols::Stream = Box::new(server);
    let mut session = Session::new_h1(stream);

    tokio::spawn(async move {
        client
            .write_all(b"HEAD /test HTTP/1.1\r\nHost: example.com\r\nAccept-Encoding: gzip\r\n\r\n")
            .await
            .unwrap();
    });
    session.read_request().await.unwrap();

    let mut resp_header = ResponseHeader::build(200, None).unwrap();
    resp_header
        .insert_header("Content-Type", "text/plain")
        .unwrap();
    resp_header.insert_header("Content-Length", "100").unwrap();

    let mut ctx = PluginCtx::default();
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
    use tokio::io::AsyncWriteExt;

    let config = CompressionConfig {
        algorithms: vec![CompressionAlgo::Gzip],
        min_length: 10,
        content_types: vec!["text/".to_string()],
        level: 6,
    };
    let plugin = CompressionPlugin::new(config).unwrap();

    let (mut client, server) = tokio::io::duplex(1024);
    let stream: pingora::protocols::Stream = Box::new(server);
    let mut session = Session::new_h1(stream);

    tokio::spawn(async move {
        client
            .write_all(
                b"GET /video.mp4 HTTP/1.1\r\nHost: example.com\r\nRange: bytes=0-499\r\nAccept-Encoding: gzip\r\n\r\n",
            )
            .await
            .unwrap();
    });
    session.read_request().await.unwrap();

    let mut resp_header = ResponseHeader::build(206, None).unwrap();
    resp_header
        .insert_header("Content-Type", "text/plain")
        .unwrap();
    resp_header.insert_header("Content-Length", "500").unwrap();
    resp_header
        .insert_header("Content-Range", "bytes 0-499/10000")
        .unwrap();

    let mut ctx = PluginCtx::default();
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
