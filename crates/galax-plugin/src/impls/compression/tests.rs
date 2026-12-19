use super::*;
use crate::context::{PluginState, RequestCoreView};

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

    let mut ctx_state = PluginState::with_active_slot(0);

    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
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

    let mut ctx_state = PluginState::with_active_slot(0);

    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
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
    use flate2::read::GzDecoder;
    use pingora::modules::http::HttpModules;
    use pingora::modules::http::compression::ResponseCompressionBuilder;
    use std::io::Read;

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
    resp_header.insert_header("ETag", "\"v1-strong\"").unwrap();

    let mut ctx_state = PluginState::with_active_slot(0);

    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
    plugin
        .response_filter(&mut session, &mut resp_header, &mut ctx)
        .expect("response_filter 失败");

    // Pingora 下游模块不应二次压缩（已被关闭）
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
        "应由池化 Gzip 路径完成响应头改写"
    );
    assert!(resp_header.headers.get("Content-Length").is_none());
    assert_eq!(
        resp_header
            .headers
            .get("Transfer-Encoding")
            .and_then(|v| v.to_str().ok()),
        Some("chunked")
    );
    assert_eq!(
        resp_header
            .headers
            .get("ETag")
            .and_then(|v| v.to_str().ok()),
        Some("W/\"v1-strong\""),
        "强 ETag 应弱化为弱 ETag"
    );

    let mut body = Some(Bytes::from(raw_json.clone()));
    plugin
        .response_body_filter(&mut session, &mut body, true, &mut ctx)
        .expect("插件 response_body_filter 失败");
    session
        .downstream_modules_ctx
        .response_body_filter(&mut body, true)
        .expect("下游模块 response_body_filter 失败");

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

    // 验证 Gzip 解压后与原文逐字节一致
    let mut decoder = GzDecoder::new(&compressed[..]);
    let mut decoded = String::new();
    decoder.read_to_string(&mut decoded).expect("Gzip 解压失败");
    assert_eq!(decoded, raw_json);
    assert_eq!(
        plugin.gzip_pool.idle_len(),
        0,
        "已知 <= 4096 字节响应应走小响应快路径，不借用 zlib-ng 对象池"
    );
}

#[tokio::test]
async fn test_small_gzip_multichunk_and_overflow_fallback_to_pool() {
    use bytes::Bytes;
    use flate2::read::GzDecoder;
    use std::io::Read;

    let plugin = CompressionPlugin::new(CompressionConfig {
        algorithms: vec![CompressionAlgo::Gzip],
        min_length: 16,
        content_types: vec!["text/".to_string()],
        level: 4,
    })
    .expect("构造压缩插件失败");

    let mut session = crate::impls::test_support::mock_session(
        b"GET /small HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: gzip\r\n\r\n",
    )
    .await;

    // 1. 声明 Content-Length <= 4096 但分多个 chunk 下发：应累积至末尾并在小响应快速路径一次压缩
    let part1 = "hello-small-".repeat(20);
    let part2 = "world-small-".repeat(20);
    let total_len = part1.len() + part2.len();
    let mut resp_header = ResponseHeader::build(200, None).unwrap();
    resp_header
        .insert_header("Content-Type", "text/plain")
        .unwrap();
    resp_header
        .insert_header("Content-Length", total_len.to_string())
        .unwrap();

    let mut ctx_state = PluginState::with_active_slot(0);

    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
    plugin
        .response_filter(&mut session, &mut resp_header, &mut ctx)
        .expect("response_filter 失败");

    let mut b1 = Some(Bytes::from(part1.clone()));
    plugin
        .response_body_filter(&mut session, &mut b1, false, &mut ctx)
        .expect("首分片处理失败");
    assert!(b1.is_none(), "小响应多分片首包未结束前应暂缓输出");

    let mut b2 = Some(Bytes::from(part2.clone()));
    plugin
        .response_body_filter(&mut session, &mut b2, true, &mut ctx)
        .expect("尾分片处理失败");
    let gz = b2.expect("尾分片必须输出完整 Gzip 数据");
    let mut dec = GzDecoder::new(&gz[..]);
    let mut decoded = String::new();
    dec.read_to_string(&mut decoded).expect("解压失败");
    assert_eq!(decoded, format!("{part1}{part2}"));
    assert_eq!(plugin.gzip_pool.idle_len(), 0, "未溢出不应借用对象池");

    // 2. 上游虚报 Content-Length=128，实际发来 > 4096 字节：必须透明切换至 zlib-ng 对象池
    let mut fake_resp = ResponseHeader::build(200, None).unwrap();
    fake_resp
        .insert_header("Content-Type", "text/plain")
        .unwrap();
    fake_resp.insert_header("Content-Length", "128").unwrap();
    let mut ctx2_state = PluginState::with_active_slot(0);
    let mut ctx2 = PluginCtx::new(RequestCoreView::default(), &mut ctx2_state);
    plugin
        .response_filter(&mut session, &mut fake_resp, &mut ctx2)
        .expect("response_filter 失败");

    let c1 = "overflow-chunk-one-".repeat(150); // 2850B
    let c2 = "overflow-chunk-two-".repeat(150); // 2850B -> 累计 5700B > 4096
    let c3 = "overflow-end".to_string();

    let mut out = Vec::new();
    for (i, s) in [&c1, &c2, &c3].iter().enumerate() {
        let mut chunk = Some(Bytes::from((*s).clone()));
        let eos = i == 2;
        plugin
            .response_body_filter(&mut session, &mut chunk, eos, &mut ctx2)
            .expect("溢出分片处理失败");
        if let Some(b) = chunk {
            out.extend_from_slice(&b);
        }
    }

    let mut dec2 = GzDecoder::new(&out[..]);
    let mut decoded2 = String::new();
    dec2.read_to_string(&mut decoded2)
        .expect("溢出回落流解压失败");
    assert_eq!(decoded2, format!("{c1}{c2}{c3}"));
    assert_eq!(
        plugin.gzip_pool.idle_len(),
        1,
        "溢出后必须已无缝切换至对象池并归还"
    );
}

#[tokio::test]
async fn test_gzip_pool_streaming_multichunk_reuse_and_early_drop_raii() {
    use bytes::Bytes;
    use flate2::read::GzDecoder;
    use std::io::Read;

    let plugin = CompressionPlugin::new(CompressionConfig {
        algorithms: vec![CompressionAlgo::Gzip],
        min_length: 16,
        content_types: vec!["text/".to_string()],
        level: 4,
    })
    .expect("构造压缩插件失败");

    let mut session = crate::impls::test_support::mock_session(
        b"GET /stream HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: gzip\r\n\r\n",
    )
    .await;

    // 1. 多分片流式压缩 + 对象池跨请求复用验证
    let chunks = [
        "chunk-one-".repeat(20),
        "chunk-two-".repeat(20),
        "chunk-end".to_string(),
    ];
    let expected = chunks.concat();

    for _ in 0..3 {
        let mut resp_header = ResponseHeader::build(200, None).unwrap();
        resp_header
            .insert_header("Content-Type", "text/plain")
            .unwrap();
        let mut ctx_state = PluginState::with_active_slot(0);
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
        plugin
            .response_filter(&mut session, &mut resp_header, &mut ctx)
            .expect("response_filter 失败");

        let mut out = Vec::new();
        for (i, ch) in chunks.iter().enumerate() {
            let mut body = Some(Bytes::from(ch.clone()));
            let eos = i + 1 == chunks.len();
            plugin
                .response_body_filter(&mut session, &mut body, eos, &mut ctx)
                .expect("response_body_filter 失败");
            if let Some(b) = body {
                out.extend_from_slice(&b);
            }
        }

        let mut decoder = GzDecoder::new(&out[..]);
        let mut decoded = String::new();
        decoder
            .read_to_string(&mut decoded)
            .expect("分片 Gzip 解压失败");
        assert_eq!(decoded, expected);
        assert_eq!(
            plugin.gzip_pool.idle_len(),
            1,
            "连续串行请求应复用同一池化压缩器"
        );
    }

    // 2. 客户端中途断连（未触发 end_of_stream）时，Drop 必须通过 RAII 自动归还压缩器
    {
        let mut resp_header = ResponseHeader::build(200, None).unwrap();
        resp_header
            .insert_header("Content-Type", "text/plain")
            .unwrap();
        let mut ctx_state = PluginState::with_active_slot(0);
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
        plugin
            .response_filter(&mut session, &mut resp_header, &mut ctx)
            .expect("response_filter 失败");
        assert_eq!(
            plugin.gzip_pool.idle_len(),
            0,
            "请求持有期间池内空闲数应为 0"
        );
    }
    assert_eq!(
        plugin.gzip_pool.idle_len(),
        1,
        "PluginCtx 析构后压缩器必须通过 RAII 归还"
    );
}

#[test]
fn response_body_filter_compression_failure_is_fail_closed() {
    use crate::traits::{GatewayPlugin, PluginErrorPolicy, PluginPhase};
    let plugin = CompressionPlugin::new(CompressionConfig {
        algorithms: default_algorithms(),
        min_length: default_1024(),
        content_types: default_compressible_types(),
        level: default_4(),
    })
    .expect("构造压缩插件");
    assert_eq!(
        plugin.error_policy(PluginPhase::ResponseBodyFilter),
        PluginErrorPolicy::FailClosed,
        "响应头已改为 gzip 后压缩失败必须终止响应，避免未压缩体配错误 Content-Encoding"
    );
}
