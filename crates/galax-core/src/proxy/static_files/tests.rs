//! 静态资源请求级端到端测试：经 Gateway 与真实 HTTP/1.1 Session 驱动，覆盖 HTTP 语义、安全防护与热更新。

use super::*;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use super::open::{OpenedStaticFile, open_static_file_sync};
use super::resolve::{Representation, TargetDecision, resolve_and_open_sync};
use super::stream::STATIC_CHUNK_SIZE;

use galax_config::{ChangeMask, DiscoveryDiff};
use galax_model::{
    PluginDefinition, PrecompressedEncoding, Predicates, RouteDefinition, RuntimeConfig,
    StaticCacheRule, StaticMountMode, StaticSiteConfig, TimeoutConfig,
};
use galax_plugin::{OutcomeInfo, UpstreamInfo};
use http::{HeaderMap, HeaderValue};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::engine::Gateway;
use crate::static_site::StaticSiteRuntime;

/// 测试响应解析结果。
struct TestResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl TestResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

fn write_file(root: &Path, relative: &str, content: &[u8]) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("创建测试目录失败");
    }
    std::fs::write(&path, content).expect("写入测试文件失败");
}

fn static_site_config(root: &Path) -> StaticSiteConfig {
    StaticSiteConfig {
        id: "web".to_string(),
        root: root.to_string_lossy().into_owned(),
        ..Default::default()
    }
}

fn runtime_config(site: StaticSiteConfig) -> RuntimeConfig {
    runtime_config_with_route(site, static_route(Vec::new()))
}

fn runtime_config_with_route(site: StaticSiteConfig, route: RouteDefinition) -> RuntimeConfig {
    RuntimeConfig {
        routes: vec![route],
        static_sites: vec![site],
        ..Default::default()
    }
}

fn static_route_with(
    paths: Vec<&str>,
    static_mount: Option<StaticMountMode>,
    strip_prefix: Option<usize>,
) -> RouteDefinition {
    RouteDefinition {
        id: "static-web".to_string(),
        uri: "static://web".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(paths.into_iter().map(str::to_string).collect()),
            ..Default::default()
        },
        plugins: vec![],
        strip_prefix,
        strip_index: None,
        static_mount,
        timeout: None,
    }
}

fn static_route(plugins: Vec<PluginDefinition>) -> RouteDefinition {
    RouteDefinition {
        id: "static-web".to_string(),
        uri: "static://web".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/**".to_string()]),
            ..Default::default()
        },
        plugins,
        strip_prefix: None,
        strip_index: None,
        static_mount: None,
        timeout: None,
    }
}

fn gateway_for(config: RuntimeConfig) -> Gateway {
    let gateway =
        Gateway::new(config, TimeoutConfig::default(), None).expect("创建静态站点网关失败");
    gateway.mark_ready();
    gateway
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn read_response(client: &mut tokio::io::DuplexStream, method: &str) -> TestResponse {
    let mut buf = Vec::with_capacity(4096);
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        let mut chunk = [0u8; 1024];
        let read = client.read(&mut chunk).await.expect("读取响应头失败");
        assert!(read > 0, "响应在响应头结束前提前关闭");
        buf.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("响应缺少状态行");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .expect("状态行缺少数字状态码");
    let mut headers = Vec::with_capacity(16);
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    let no_body =
        method == "HEAD" || status == 304 || status == 204 || (100..200).contains(&status);
    let expected = if no_body {
        0
    } else {
        headers
            .iter()
            .find(|(key, _)| key == "content-length")
            .and_then(|(_, value)| value.parse::<usize>().ok())
            .unwrap_or(0)
    };
    let mut body = buf[header_end + 4..].to_vec();
    body.truncate(expected);
    while body.len() < expected {
        let mut chunk = vec![0u8; (expected - body.len()).min(64 * 1024)];
        let read = client.read(&mut chunk).await.expect("读取响应体失败");
        assert!(read > 0, "响应体不完整即关闭连接");
        body.extend_from_slice(&chunk[..read]);
    }
    TestResponse {
        status,
        headers,
        body,
    }
}

async fn send_request(
    gateway: &Gateway,
    method: &str,
    target: &str,
    extra_headers: &[(&str, &str)],
) -> (TestResponse, ProxyCtx) {
    let (mut client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let stream: pingora::protocols::Stream = Box::new(server);
    let mut session = Session::new_h1(stream);
    let mut request =
        format!("{method} {target} HTTP/1.1\r\nHost: test.local\r\nConnection: close\r\n");
    for (name, value) in extra_headers {
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    client
        .write_all(request.as_bytes())
        .await
        .expect("写入测试请求失败");
    session.read_request().await.expect("读取测试请求失败");
    let mut ctx = ProxyCtx::default();
    let handled = gateway
        .proxy_engine()
        .handle_request_filter(&mut session, &mut ctx)
        .await
        .expect("静态资源请求处理不应返回内部错误");
    assert!(handled, "静态路由必须在请求过滤阶段完成响应");
    let response = read_response(&mut client, method).await;
    (response, ctx)
}

#[tokio::test]
async fn alias_mount_maps_prefix_to_site_root_and_preserves_client_redirect_location() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "index.html", b"home");
    write_file(dir.path(), "assets/app.js", b"js");
    write_file(dir.path(), "sub/index.html", b"sub-home");
    let route = static_route_with(vec!["/test/**"], Some(StaticMountMode::Alias), None);
    let gateway = gateway_for(runtime_config_with_route(
        static_site_config(dir.path()),
        route,
    ));

    let (index, _) = send_request(&gateway, "GET", "/test", &[]).await;
    assert_eq!(index.status, 200);
    assert_eq!(index.body, b"home");
    assert_eq!(
        index.header("content-type"),
        Some("text/html; charset=utf-8")
    );

    let (index_slash, _) = send_request(&gateway, "GET", "/test/", &[]).await;
    assert_eq!(index_slash.status, 200);
    assert_eq!(index_slash.body, b"home");

    let (asset, _) = send_request(&gateway, "GET", "/test/assets/app.js", &[]).await;
    assert_eq!(asset.status, 200);
    assert_eq!(asset.body, b"js");
    assert_eq!(
        asset.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );

    let (directory, _) = send_request(&gateway, "GET", "/test/sub?tab=1", &[]).await;
    assert_eq!(directory.status, 301);
    assert_eq!(
        directory.header("location"),
        Some("/test/sub/?tab=1"),
        "alias 目录重定向必须保留客户端可见 URL 前缀，不得泄漏内部裁剪路径"
    );

    let (sub_index, _) = send_request(&gateway, "GET", "/test/sub/", &[]).await;
    assert_eq!(sub_index.status, 200);
    assert_eq!(sub_index.body, b"sub-home");

    let (missing, _) = send_request(&gateway, "GET", "/test/missing.js", &[]).await;
    assert_eq!(missing.status, 404);

    let (outside, _) = send_request(&gateway, "GET", "/other", &[]).await;
    assert_eq!(outside.status, 404);
    assert_eq!(
        outside.body,
        r#"{"error":"Not Found","message":"请求匹配失败 path: /other"}"#.as_bytes()
    );
}

#[tokio::test]
async fn root_mount_appends_full_path_and_requires_matching_subdirectory() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "test/index.html", b"root-test-home");
    write_file(dir.path(), "test/a.js", b"root-js");
    let route = static_route_with(vec!["/test/**"], Some(StaticMountMode::Root), None);
    let gateway = gateway_for(runtime_config_with_route(
        static_site_config(dir.path()),
        route,
    ));

    let (redirect, _) = send_request(&gateway, "GET", "/test", &[]).await;
    assert_eq!(redirect.status, 301);
    assert_eq!(redirect.header("location"), Some("/test/"));

    let (index, _) = send_request(&gateway, "GET", "/test/", &[]).await;
    assert_eq!(index.status, 200);
    assert_eq!(index.body, b"root-test-home");

    let (asset, _) = send_request(&gateway, "GET", "/test/a.js", &[]).await;
    assert_eq!(asset.status, 200);
    assert_eq!(asset.body, b"root-js");

    let (index_file, _) = send_request(&gateway, "GET", "/test/index.html", &[]).await;
    assert_eq!(index_file.status, 200);
    assert_eq!(index_file.body, b"root-test-home");
}

#[tokio::test]
async fn alias_mount_prefix_is_stripped_before_generic_strip_rules() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "index.html", b"home");
    write_file(dir.path(), "a.js", b"alias-strip");
    write_file(dir.path(), "b.js", b"alias-only");
    let route = static_route_with(vec!["/test/**"], Some(StaticMountMode::Alias), Some(1));
    let gateway = gateway_for(runtime_config_with_route(
        static_site_config(dir.path()),
        route,
    ));

    let (composed, _) = send_request(&gateway, "GET", "/test/v1/a.js", &[]).await;
    assert_eq!(composed.status, 200);
    assert_eq!(composed.body, b"alias-strip");

    let (stripped_once, _) = send_request(&gateway, "GET", "/test/v1/b.js", &[]).await;
    assert_eq!(stripped_once.status, 200);
    assert_eq!(stripped_once.body, b"alias-only");

    let (root_index, _) = send_request(&gateway, "GET", "/test", &[]).await;
    assert_eq!(root_index.status, 200);
    assert_eq!(root_index.body, b"home");
}

#[tokio::test]
async fn root_mount_with_explicit_strip_prefix_still_supports_legacy_configs() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "index.html", b"home");
    write_file(dir.path(), "a.js", b"legacy-strip");
    let route = static_route_with(vec!["/test/**"], None, Some(1));
    let gateway = gateway_for(runtime_config_with_route(
        static_site_config(dir.path()),
        route,
    ));

    let (index, _) = send_request(&gateway, "GET", "/test", &[]).await;
    assert_eq!(index.status, 200);
    assert_eq!(index.body, b"home");

    let (asset, _) = send_request(&gateway, "GET", "/test/a.js", &[]).await;
    assert_eq!(asset.status, 200);
    assert_eq!(asset.body, b"legacy-strip");
}

#[tokio::test]
async fn serves_static_file_and_head_with_metadata_headers() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "index.html", b"<h1>hello</h1>");
    write_file(dir.path(), "app.js", b"console.log(1);");
    let gateway = gateway_for(runtime_config(static_site_config(dir.path())));

    let (response, ctx) = send_request(&gateway, "GET", "/app.js", &[]).await;
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"console.log(1);");
    assert_eq!(
        response.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(response.header("content-length"), Some("15"));
    assert_eq!(response.header("accept-ranges"), Some("bytes"));
    assert!(response.header("etag").is_some(), "必须输出 ETag");
    assert!(
        response.header("last-modified").is_some(),
        "必须输出 Last-Modified"
    );
    assert_eq!(
        ctx.plugin.upstream_status(),
        Some(200),
        "静态响应必须正常计入状态码指标"
    );
    assert!(
        !ctx.plugin.is_short_circuited(),
        "静态响应不得标记为插件短路"
    );
    assert!(ctx.local_response_written);

    let (head, _) = send_request(&gateway, "HEAD", "/app.js", &[]).await;
    assert_eq!(head.status, 200);
    assert_eq!(head.header("content-length"), Some("15"));
    assert!(head.body.is_empty(), "HEAD 响应不得返回响应体");
}

#[tokio::test]
async fn directory_index_redirects_and_root_index_serving() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "index.html", b"root");
    write_file(dir.path(), "docs/index.html", b"docs-index");
    std::fs::create_dir_all(dir.path().join("empty")).expect("创建空目录失败");
    let gateway = gateway_for(runtime_config(static_site_config(dir.path())));

    let (root, _) = send_request(&gateway, "GET", "/", &[]).await;
    assert_eq!(root.status, 200);
    assert_eq!(root.body, b"root");
    assert_eq!(
        root.header("content-type"),
        Some("text/html; charset=utf-8")
    );

    let (redirect, _) = send_request(&gateway, "GET", "/docs?tab=1", &[]).await;
    assert_eq!(redirect.status, 301);
    assert_eq!(redirect.header("location"), Some("/docs/?tab=1"));

    let (index, _) = send_request(&gateway, "GET", "/docs/?tab=1", &[]).await;
    assert_eq!(index.status, 200);
    assert_eq!(index.body, b"docs-index");

    let (empty, _) = send_request(&gateway, "GET", "/empty/", &[]).await;
    assert_eq!(empty.status, 404, "目录无 index 文件时必须返回 404");
}

#[tokio::test]
async fn rejects_non_get_methods_hidden_paths_and_traversal() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "index.html", b"ok");
    write_file(dir.path(), ".env", b"SECRET=1");
    write_file(dir.path(), "sub/.hidden", b"hidden");
    let outside = TempDir::new().expect("创建外部目录失败");
    write_file(outside.path(), "secret.txt", b"TOP-SECRET");
    let gateway = gateway_for(runtime_config(static_site_config(dir.path())));

    let (method, _) = send_request(&gateway, "POST", "/index.html", &[]).await;
    assert_eq!(method.status, 405);
    assert_eq!(method.header("allow"), Some("GET, HEAD"));

    let (hidden, _) = send_request(&gateway, "GET", "/.env", &[]).await;
    assert_eq!(hidden.status, 404);
    assert!(
        !hidden.body.windows(8).any(|w| w == b"SECRET=1"),
        "隐藏文件不得被静态服务暴露"
    );

    let (nested_hidden, _) = send_request(&gateway, "GET", "/sub/.hidden", &[]).await;
    assert_eq!(nested_hidden.status, 404);

    let (plain_traversal, _) = send_request(&gateway, "GET", "/../secret.txt", &[]).await;
    assert_ne!(plain_traversal.status, 200);
    let (encoded_traversal, _) = send_request(&gateway, "GET", "/..%2fsecret.txt", &[]).await;
    assert_eq!(encoded_traversal.status, 400);
    let (backslash, _) = send_request(&gateway, "GET", "/..%5csecret.txt", &[]).await;
    assert_eq!(backslash.status, 400, "编码反斜杠穿越在全局路径守卫即拒绝");

    let (missing, _) = send_request(&gateway, "GET", "/missing", &[]).await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.header("content-type"), Some("application/json"));
}

#[tokio::test]
async fn conditional_requests_yield_304_for_etag_and_last_modified() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "index.html", b"cached-content");
    let gateway = gateway_for(runtime_config(static_site_config(dir.path())));

    let (initial, _) = send_request(&gateway, "GET", "/index.html", &[]).await;
    assert_eq!(initial.status, 200);
    let etag = initial.header("etag").expect("缺少 ETag").to_string();
    let last_modified = initial
        .header("last-modified")
        .expect("缺少 Last-Modified")
        .to_string();

    let (matched, _) =
        send_request(&gateway, "GET", "/index.html", &[("If-None-Match", &etag)]).await;
    assert_eq!(matched.status, 304);
    assert!(matched.body.is_empty());
    assert_eq!(matched.header("etag"), Some(etag.as_str()));

    let (weak_matched, _) = send_request(
        &gateway,
        "GET",
        "/index.html",
        &[("If-None-Match", &format!("W/{etag}"))],
    )
    .await;
    assert_eq!(weak_matched.status, 304, "If-None-Match 使用弱比较");

    let (mismatched, _) = send_request(
        &gateway,
        "GET",
        "/index.html",
        &[("If-None-Match", "\"other\"")],
    )
    .await;
    assert_eq!(mismatched.status, 200);

    let (ims, _) = send_request(
        &gateway,
        "GET",
        "/index.html",
        &[("If-Modified-Since", &last_modified)],
    )
    .await;
    assert_eq!(ims.status, 304);

    let (head_304, _) =
        send_request(&gateway, "HEAD", "/index.html", &[("If-None-Match", &etag)]).await;
    assert_eq!(head_304.status, 304);
    assert!(head_304.body.is_empty());
}

#[tokio::test]
async fn range_requests_support_single_range_and_reject_unsatisfiable() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "data.txt", b"0123456789");
    let gateway = gateway_for(runtime_config(static_site_config(dir.path())));

    let (full, _) = send_request(&gateway, "GET", "/data.txt", &[]).await;
    let etag = full.header("etag").expect("缺少 ETag").to_string();

    let (partial, _) = send_request(&gateway, "GET", "/data.txt", &[("Range", "bytes=2-5")]).await;
    assert_eq!(partial.status, 206);
    assert_eq!(partial.header("content-range"), Some("bytes 2-5/10"));
    assert_eq!(partial.header("content-length"), Some("4"));
    assert_eq!(partial.body, b"2345");

    let (suffix, _) = send_request(&gateway, "GET", "/data.txt", &[("Range", "bytes=-3")]).await;
    assert_eq!(suffix.status, 206);
    assert_eq!(suffix.header("content-range"), Some("bytes 7-9/10"));
    assert_eq!(suffix.body, b"789");

    let (open_end, _) = send_request(&gateway, "GET", "/data.txt", &[("Range", "bytes=5-")]).await;
    assert_eq!(open_end.status, 206);
    assert_eq!(open_end.body, b"56789");

    let (unsatisfiable, _) =
        send_request(&gateway, "GET", "/data.txt", &[("Range", "bytes=20-")]).await;
    assert_eq!(unsatisfiable.status, 416);
    assert_eq!(unsatisfiable.header("content-range"), Some("bytes */10"));
    assert_eq!(unsatisfiable.header("content-length"), Some("0"));

    let (multi, _) =
        send_request(&gateway, "GET", "/data.txt", &[("Range", "bytes=0-1,4-5")]).await;
    assert_eq!(multi.status, 200, "多区间请求按 RFC 允许忽略并返回完整 200");
    assert_eq!(multi.body, b"0123456789");

    let (if_range_ok, _) = send_request(
        &gateway,
        "GET",
        "/data.txt",
        &[("Range", "bytes=0-1"), ("If-Range", &etag)],
    )
    .await;
    assert_eq!(if_range_ok.status, 206);
    assert_eq!(if_range_ok.body, b"01");

    let (if_range_mismatch, _) = send_request(
        &gateway,
        "GET",
        "/data.txt",
        &[("Range", "bytes=0-1"), ("If-Range", "\"stale\"")],
    )
    .await;
    assert_eq!(if_range_mismatch.status, 200);
    assert_eq!(if_range_mismatch.body, b"0123456789");
}

#[tokio::test]
async fn precompressed_variants_respect_order_q_and_vary() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "app.js", b"raw");
    write_file(dir.path(), "app.js.br", b"brotli");
    write_file(dir.path(), "app.js.gz", b"gzip");
    let mut site = static_site_config(dir.path());
    site.precompressed = vec![PrecompressedEncoding::Br, PrecompressedEncoding::Gzip];
    let gateway = gateway_for(runtime_config(site.clone()));

    let (gzip_only, _) =
        send_request(&gateway, "GET", "/app.js", &[("Accept-Encoding", "gzip")]).await;
    assert_eq!(gzip_only.status, 200);
    assert_eq!(gzip_only.body, b"gzip");
    assert_eq!(gzip_only.header("content-encoding"), Some("gzip"));
    assert_eq!(gzip_only.header("vary"), Some("Accept-Encoding"));
    assert_eq!(
        gzip_only.header("content-type"),
        Some("text/javascript; charset=utf-8"),
        "预压缩变体仍按基础路径推导 MIME"
    );
    assert!(
        gzip_only
            .header("etag")
            .is_some_and(|etag| etag.ends_with("-gzip\"")),
        "预压缩变体 ETag 必须带编码后缀"
    );

    let (both, _) = send_request(
        &gateway,
        "GET",
        "/app.js",
        &[("Accept-Encoding", "gzip, br")],
    )
    .await;
    assert_eq!(both.body, b"brotli", "按站点声明顺序 br 优先于 gzip");
    assert_eq!(both.header("content-encoding"), Some("br"));

    site.precompressed = vec![PrecompressedEncoding::Gzip, PrecompressedEncoding::Br];
    let ordered = gateway_for(runtime_config(site));
    let (declared_order, _) = send_request(
        &ordered,
        "GET",
        "/app.js",
        &[("Accept-Encoding", "br, gzip")],
    )
    .await;
    assert_eq!(declared_order.body, b"gzip", "声明顺序优先于客户端顺序");

    let mut gzip_site = static_site_config(dir.path());
    gzip_site.precompressed = vec![PrecompressedEncoding::Gzip];
    let gzip_gateway = gateway_for(runtime_config(gzip_site));
    let (disabled, _) = send_request(
        &gzip_gateway,
        "GET",
        "/app.js",
        &[("Accept-Encoding", "gzip;q=0")],
    )
    .await;
    assert_eq!(disabled.status, 200);
    assert_eq!(disabled.body, b"raw");
    assert_eq!(disabled.header("content-encoding"), None);
    assert_eq!(disabled.header("vary"), Some("Accept-Encoding"));
}

#[tokio::test]
async fn cache_control_rules_and_custom_headers_apply_in_prefix_order() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "assets/app.js", b"asset");
    write_file(dir.path(), "index.html", b"index");
    let mut site = static_site_config(dir.path());
    site.cache_control = vec![
        StaticCacheRule {
            prefix: "assets/".to_string(),
            value: "public, max-age=31536000, immutable".to_string(),
        },
        StaticCacheRule {
            prefix: String::new(),
            value: "no-cache".to_string(),
        },
    ];
    let mut headers = BTreeMap::new();
    headers.insert("X-Content-Type-Options".to_string(), "nosniff".to_string());
    site.headers = headers;
    let gateway = gateway_for(runtime_config(site));

    let (asset, _) = send_request(&gateway, "GET", "/assets/app.js", &[]).await;
    assert_eq!(asset.status, 200);
    assert_eq!(
        asset.header("cache-control"),
        Some("public, max-age=31536000, immutable")
    );
    assert_eq!(asset.header("x-content-type-options"), Some("nosniff"));

    let (index, _) = send_request(&gateway, "GET", "/index.html", &[]).await;
    assert_eq!(index.header("cache-control"), Some("no-cache"));
    assert_eq!(index.header("x-content-type-options"), Some("nosniff"));
}

#[tokio::test]
async fn cache_rules_match_resolved_index_file_for_spa_and_directory_requests() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "index.html", b"index");
    write_file(dir.path(), "assets/app.js", b"asset");
    write_file(dir.path(), "docs/index.html", b"docs-index");
    write_file(dir.path(), "docs/page.html", b"docs-page");
    let mut site = static_site_config(dir.path());
    site.spa_fallback = true;
    site.cache_control = vec![
        StaticCacheRule {
            prefix: "index.html".to_string(),
            value: "no-cache".to_string(),
        },
        StaticCacheRule {
            prefix: "assets/".to_string(),
            value: "public, max-age=31536000, immutable".to_string(),
        },
        StaticCacheRule {
            prefix: "docs/index.html".to_string(),
            value: "max-age=60".to_string(),
        },
        StaticCacheRule {
            prefix: String::new(),
            value: "no-store".to_string(),
        },
    ];
    let gateway = gateway_for(runtime_config(site));

    let (spa, _) = send_request(&gateway, "GET", "/users/42", &[]).await;
    assert_eq!(spa.status, 200);
    assert_eq!(spa.body, b"index");
    assert_eq!(
        spa.header("cache-control"),
        Some("no-cache"),
        "SPA 回退必须按实际返回的 index.html 匹配缓存规则"
    );

    let (asset, _) = send_request(&gateway, "GET", "/assets/app.js", &[]).await;
    assert_eq!(
        asset.header("cache-control"),
        Some("public, max-age=31536000, immutable")
    );

    let (docs_index, _) = send_request(&gateway, "GET", "/docs/", &[]).await;
    assert_eq!(docs_index.status, 200);
    assert_eq!(
        docs_index.header("cache-control"),
        Some("max-age=60"),
        "目录默认文档必须按实际返回的 docs/index.html 匹配缓存规则"
    );

    let (docs_page, _) = send_request(&gateway, "GET", "/docs/page.html", &[]).await;
    assert_eq!(docs_page.header("cache-control"), Some("no-store"));
}

#[tokio::test]
async fn spa_fallback_only_serves_extensionless_or_html_accept() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "index.html", b"SPA-SHELL");
    write_file(dir.path(), "app.js", b"asset");
    let mut site = static_site_config(dir.path());
    site.spa_fallback = true;
    let gateway = gateway_for(runtime_config(site));

    let (router_path, _) = send_request(&gateway, "GET", "/users/42", &[]).await;
    assert_eq!(router_path.status, 200);
    assert_eq!(router_path.body, b"SPA-SHELL");

    let (missing_asset, _) = send_request(&gateway, "GET", "/assets/missing.js", &[]).await;
    assert_eq!(
        missing_asset.status, 404,
        "带扩展名义缺失资源不得回退 index"
    );

    for accept in ["*/*", "text/javascript", "text/css,*/*;q=0.1", "image/*"] {
        let (browser_asset, _) =
            send_request(&gateway, "GET", "/assets/missing.js", &[("Accept", accept)]).await;
        assert_eq!(
            browser_asset.status, 404,
            "浏览器通配/非 HTML Accept [{accept}] 不得把缺失 .js 回退为 200 HTML"
        );
    }
    let (extensionless_wildcard, _) =
        send_request(&gateway, "GET", "/users/42", &[("Accept", "*/*")]).await;
    assert_eq!(
        extensionless_wildcard.status, 200,
        "无扩展名路径在通配 Accept 下仍应走 SPA 回退"
    );
    assert_eq!(extensionless_wildcard.body, b"SPA-SHELL");

    let (html_accept, _) = send_request(
        &gateway,
        "GET",
        "/assets/missing.js",
        &[("Accept", "text/html,application/xhtml+xml")],
    )
    .await;
    assert_eq!(html_accept.status, 200);
    assert_eq!(html_accept.body, b"SPA-SHELL");

    let (existing, _) = send_request(&gateway, "GET", "/app.js", &[]).await;
    assert_eq!(existing.body, b"asset");
}

#[tokio::test]
async fn custom_not_found_page_and_json_fallback() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "index.html", b"home");
    write_file(dir.path(), "errors/404.html", b"<h1>404 page</h1>");
    let mut site = static_site_config(dir.path());
    site.not_found = Some("errors/404.html".to_string());
    let gateway = gateway_for(runtime_config(site));

    let (response, _) = send_request(&gateway, "GET", "/missing", &[]).await;
    assert_eq!(response.status, 404);
    assert_eq!(response.body, b"<h1>404 page</h1>");
    assert_eq!(
        response.header("content-type"),
        Some("text/html; charset=utf-8")
    );

    let mut broken = static_site_config(dir.path());
    broken.not_found = Some("errors/absent.html".to_string());
    let broken_gateway = gateway_for(runtime_config(broken));
    let (fallback, _) = send_request(&broken_gateway, "GET", "/missing", &[]).await;
    assert_eq!(fallback.status, 404);
    assert_eq!(fallback.header("content-type"), Some("application/json"));
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_escape_is_rejected_for_files_and_precompressed_variants() {
    let dir = TempDir::new().expect("创建临时目录失败");
    let outside = TempDir::new().expect("创建外部目录失败");
    write_file(outside.path(), "secret.txt", b"OUTSIDE-SECRET");
    write_file(dir.path(), "app.js", b"raw");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        dir.path().join("leak.txt"),
    )
    .expect("创建文件符号链接失败");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        dir.path().join("app.js.br"),
    )
    .expect("创建预压缩符号链接失败");
    let mut site = static_site_config(dir.path());
    site.precompressed = vec![PrecompressedEncoding::Br];
    let gateway = gateway_for(runtime_config(site));

    let (leak, _) = send_request(&gateway, "GET", "/leak.txt", &[]).await;
    assert_eq!(leak.status, 404, "指向 root 外部的符号链接必须拒绝");
    assert!(
        !leak.body.windows(14).any(|w| w == b"OUTSIDE-SECRET"),
        "响应体不得包含沙箱外文件内容"
    );

    let (precompressed, _) =
        send_request(&gateway, "GET", "/app.js", &[("Accept-Encoding", "br")]).await;
    assert_eq!(precompressed.status, 200);
    assert_eq!(precompressed.body, b"raw", "逃逸的预压缩变体必须跳过");
    assert_eq!(precompressed.header("content-encoding"), None);
}

#[cfg(unix)]
#[tokio::test]
async fn permission_denied_is_uniform_404_without_path_leak() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "index.html", b"home");
    let secret = dir.path().join("secret.txt");
    write_file(dir.path(), "secret.txt", b"TOP-SECRET");
    let mut permissions = std::fs::metadata(&secret)
        .expect("读取测试文件元数据应成功")
        .permissions();
    permissions.set_mode(0o000);
    std::fs::set_permissions(&secret, permissions).expect("设置测试文件权限应成功");

    let gateway = gateway_for(runtime_config(static_site_config(dir.path())));
    let (response, _) = send_request(&gateway, "GET", "/secret.txt", &[]).await;

    let mut restore = std::fs::metadata(&secret)
        .expect("读取测试文件元数据应成功")
        .permissions();
    restore.set_mode(0o644);
    std::fs::set_permissions(&secret, restore).expect("恢复测试文件权限应成功");

    assert_eq!(
        response.status, 404,
        "权限拒绝按统一不可访问语义返回 404，避免与缺失状态产生存在性差异"
    );
    assert_eq!(response.header("content-type"), Some("application/json"));
    assert!(
        !response.body.windows(10).any(|w| w == b"TOP-SECRET"),
        "错误响应不得泄漏文件内容"
    );
}

#[tokio::test]
async fn accept_ranges_only_declared_on_full_200_response() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "data.txt", b"0123456789");
    let gateway = gateway_for(runtime_config(static_site_config(dir.path())));

    let (full, _) = send_request(&gateway, "GET", "/data.txt", &[]).await;
    assert_eq!(full.status, 200);
    assert_eq!(full.header("accept-ranges"), Some("bytes"));

    let (partial, _) = send_request(&gateway, "GET", "/data.txt", &[("Range", "bytes=0-3")]).await;
    assert_eq!(partial.status, 206);
    assert_eq!(
        partial.header("accept-ranges"),
        None,
        "206 响应由 Content-Range 表达区间，不再重复声明 Accept-Ranges（与 Nginx 对齐）"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn restricted_open_rejects_symlink_final_component() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "ok.txt", b"ok");
    std::os::unix::fs::symlink(dir.path().join("ok.txt"), dir.path().join("link.txt"))
        .expect("创建符号链接失败");
    let runtime =
        StaticSiteRuntime::compile(&static_site_config(dir.path())).expect("合法站点应编译成功");

    let opened = open_static_file_sync(&runtime, &dir.path().join("ok.txt"))
        .expect("打开普通文件不应返回 IO 错误");
    assert!(
        matches!(opened, OpenedStaticFile::File(_)),
        "普通文件应成功打开"
    );

    let rejected = open_static_file_sync(&runtime, &dir.path().join("link.txt"))
        .expect("符号链接拒绝应语义化为资源不可访问");
    assert!(
        matches!(rejected, OpenedStaticFile::Unavailable),
        "O_NOFOLLOW 必须拒绝最终路径段符号链接，即使链接目标位于 root 内"
    );
}

#[tokio::test]
async fn streams_large_files_in_chunks_without_truncation() {
    let dir = TempDir::new().expect("创建临时目录失败");
    let payload: Vec<u8> = (0..(STATIC_CHUNK_SIZE * 3 + 123))
        .map(|index| (index % 251) as u8)
        .collect();
    write_file(dir.path(), "large.bin", &payload);
    let gateway = gateway_for(runtime_config(static_site_config(dir.path())));

    let (response, _) = send_request(&gateway, "GET", "/large.bin", &[]).await;
    assert_eq!(response.status, 200);
    assert_eq!(
        response.header("content-length"),
        Some(payload.len().to_string().as_str())
    );
    assert_eq!(response.body, payload, "大文件分块流式写回不得截断或错位");
}

#[tokio::test]
async fn request_and_safe_header_plugins_run_while_body_plugins_are_skipped() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(
        dir.path(),
        "index.html",
        b"static-payload-without-compression",
    );
    let mut config = runtime_config(static_site_config(dir.path()));
    config.routes[0].plugins = vec![
        PluginDefinition {
            name: "BasicAuth".to_string(),
            order: 0,
            args: Some(serde_json::json!({
                "users": [{ "username": "alice", "password": "secret" }]
            })),
        },
        PluginDefinition {
            name: "Header".to_string(),
            order: 1,
            args: Some(serde_json::json!({
                "rules": [{ "action": "add", "target": "response", "name": "X-Response-Plugin", "value": "1" }]
            })),
        },
        PluginDefinition {
            name: "Compression".to_string(),
            order: 2,
            args: Some(serde_json::json!({
                "algorithms": ["Gzip"],
                "min_size": 1
            })),
        },
    ];
    let gateway = gateway_for(config);

    let (unauthorized, _) = send_request(&gateway, "GET", "/index.html", &[]).await;
    assert_eq!(unauthorized.status, 401, "前置鉴权插件必须在静态响应前生效");
    assert_ne!(unauthorized.body, b"static-payload-without-compression");

    let (authorized, _) = send_request(
        &gateway,
        "GET",
        "/index.html",
        &[
            ("Authorization", "Basic YWxpY2U6c2VjcmV0"),
            ("Accept-Encoding", "gzip"),
        ],
    )
    .await;
    assert_eq!(authorized.status, 200);
    assert_eq!(authorized.body, b"static-payload-without-compression");
    assert_eq!(
        authorized.header("x-response-plugin"),
        Some("1"),
        "纯安全响应头插件应作用于静态响应"
    );
    assert_eq!(
        authorized.header("content-encoding"),
        None,
        "动态压缩等响应体类插件必须跳过静态响应，保持 Content-Length 与流式一致性"
    );
}

#[tokio::test]
async fn static_site_hot_update_and_failed_publish_keep_old_generation() {
    let dir_v1 = TempDir::new().expect("创建 v1 目录失败");
    let dir_v2 = TempDir::new().expect("创建 v2 目录失败");
    write_file(dir_v1.path(), "index.html", b"v1");
    write_file(dir_v2.path(), "index.html", b"v2");
    let gateway = gateway_for(runtime_config(static_site_config(dir_v1.path())));

    let (v1, _) = send_request(&gateway, "GET", "/", &[]).await;
    assert_eq!(v1.status, 200);
    assert_eq!(v1.body, b"v1");

    let registry_before = Arc::clone(gateway.proxy_engine().state.load_full().route_registry());
    let config_v2 = runtime_config(static_site_config(dir_v2.path()));
    gateway
        .apply_config_events(
            Arc::new(config_v2.clone()),
            ChangeMask::STATIC_SITES,
            &DiscoveryDiff::default(),
            0,
        )
        .await;
    let registry_after = Arc::clone(gateway.proxy_engine().state.load_full().route_registry());
    assert!(
        Arc::ptr_eq(&registry_before, &registry_after),
        "仅静态站点配置变更时必须复用现有路由注册表，避免全量重建路由树"
    );
    let (v2, _) = send_request(&gateway, "GET", "/", &[]).await;
    assert_eq!(v2.status, 200);
    assert_eq!(v2.body, b"v2", "站点配置变更后必须切换到新 root");

    let failures_before = gateway.rebuild_fail_count();
    let mut bad_site = static_site_config(dir_v2.path());
    bad_site.root = dir_v2
        .path()
        .join("missing-root")
        .to_string_lossy()
        .into_owned();
    gateway
        .apply_config_events(
            Arc::new(runtime_config(bad_site)),
            ChangeMask::STATIC_SITES,
            &DiscoveryDiff::default(),
            0,
        )
        .await;
    assert!(
        gateway.rebuild_fail_count() > failures_before,
        "无效 root 编译失败必须记录重建失败"
    );
    let (preserved, _) = send_request(&gateway, "GET", "/", &[]).await;
    assert_eq!(preserved.body, b"v2", "编译失败必须保留旧代际继续服务");

    let sites_before = Arc::clone(gateway.proxy_engine().state.load_full().static_sites());
    let mut config_v3 = config_v2;
    config_v3.routes[0].order = 1;
    gateway
        .apply_config_events(
            Arc::new(config_v3),
            ChangeMask::ROUTES,
            &DiscoveryDiff::default(),
            0,
        )
        .await;
    let sites_after = Arc::clone(gateway.proxy_engine().state.load_full().static_sites());
    assert!(
        Arc::ptr_eq(&sites_before, &sites_after),
        "静态站点未变化时应复用已编译站点映射"
    );
    let (after_route_change, _) = send_request(&gateway, "GET", "/", &[]).await;
    assert_eq!(after_route_change.status, 200);
    assert_eq!(after_route_change.body, b"v2");
}

fn hints_with_accept_encoding(site: &StaticSiteRuntime, value: &str) -> NegotiationHints {
    let mut headers = HeaderMap::new();
    if !value.is_empty() {
        headers.insert(
            http::header::ACCEPT_ENCODING,
            HeaderValue::from_str(value).expect("构造 Accept-Encoding 测试头失败"),
        );
    }
    NegotiationHints::from_headers(&headers, site.precompressed(), site.spa_fallback())
}

#[test]
fn fast_path_prepares_regular_file_and_precompressed_variant_with_lightweight_stat() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "app.js", b"raw-js");
    write_file(dir.path(), "app.js.br", b"compressed-br");
    let mut site = static_site_config(dir.path());
    site.precompressed = vec![PrecompressedEncoding::Br];
    let runtime = StaticSiteRuntime::compile(&site).expect("合法站点应编译成功");

    let with_br = hints_with_accept_encoding(&runtime, "br");
    match resolve_and_open_sync(&runtime, "/app.js", false, &with_br).expect("统一解析不应失败")
    {
        TargetDecision::File(opened) => {
            assert_eq!(opened.relative_path, "app.js");
            assert_eq!(
                opened.representation.encoding(),
                Some(PrecompressedEncoding::Br)
            );
            assert_eq!(
                opened.representation.base_path().file_name(),
                Some(std::ffi::OsStr::new("app.js"))
            );
            assert_eq!(opened.stat.len(), b"compressed-br".len() as u64);
        }
        _ => panic!("普通文件应命中统一解析与预压缩受限打开路径"),
    }

    let identity = hints_with_accept_encoding(&runtime, "");
    match resolve_and_open_sync(&runtime, "/app.js", false, &identity).expect("统一解析不应失败")
    {
        TargetDecision::File(opened) => {
            assert_eq!(opened.representation.encoding(), None);
            assert_eq!(opened.stat.len(), b"raw-js".len() as u64);
        }
        _ => panic!("未协商预压缩编码时应命中基础文件"),
    }
}

#[cfg(unix)]
#[test]
fn unified_resolve_handles_internal_symlink_and_directory_targets() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "ok.txt", b"ok");
    write_file(dir.path(), "index.html", b"home");
    std::os::unix::fs::symlink(dir.path().join("ok.txt"), dir.path().join("link.txt"))
        .expect("创建内部符号链接失败");
    let runtime =
        StaticSiteRuntime::compile(&static_site_config(dir.path())).expect("合法站点应编译成功");
    let hints = hints_with_accept_encoding(&runtime, "");

    match resolve_and_open_sync(&runtime, "/link.txt", false, &hints).expect("符号链接解析不应失败")
    {
        TargetDecision::File(opened) => {
            assert!(matches!(
                opened.representation,
                Representation::Identity { ref path } if path.ends_with("ok.txt")
            ));
            assert_eq!(opened.relative_path, "link.txt");
        }
        _ => panic!("内部符号链接必须解析为 root 内真实文件"),
    }

    match resolve_and_open_sync(&runtime, "/", true, &hints).expect("目录解析不应失败") {
        TargetDecision::File(opened) => assert_eq!(opened.relative_path, "index.html"),
        _ => panic!("目录目标必须解析为默认文档"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn internal_symlink_precompressed_and_custom_not_found_stay_consistent() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "app.js", b"raw");
    write_file(dir.path(), "shared/app.br", b"symlinked-br");
    write_file(dir.path(), "shared/404.html", b"<h1>custom-404</h1>");
    std::os::unix::fs::symlink(
        dir.path().join("shared/app.br"),
        dir.path().join("app.js.br"),
    )
    .expect("创建内部预压缩符号链接失败");
    std::os::unix::fs::symlink(
        dir.path().join("shared/404.html"),
        dir.path().join("404.html"),
    )
    .expect("创建内部 404 符号链接失败");

    let mut site = static_site_config(dir.path());
    site.precompressed = vec![PrecompressedEncoding::Br];
    site.not_found = Some("404.html".to_string());
    site.cache_control = vec![StaticCacheRule {
        prefix: String::new(),
        value: "public, max-age=3600".to_string(),
    }];
    let gateway = gateway_for(runtime_config(site));

    let (compressed, _) =
        send_request(&gateway, "GET", "/app.js", &[("Accept-Encoding", "br")]).await;
    assert_eq!(compressed.status, 200);
    assert_eq!(compressed.header("content-encoding"), Some("br"));
    assert_eq!(
        compressed.header("cache-control"),
        Some("public, max-age=3600")
    );
    assert_eq!(compressed.body, b"symlinked-br");

    let (missing, _) = send_request(&gateway, "GET", "/absent", &[]).await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.body, b"<h1>custom-404</h1>");
    assert_eq!(
        missing.header("vary"),
        None,
        "未做预压缩协商的自定义 404 不应附带误导性 Vary: Accept-Encoding"
    );
    assert_eq!(
        missing.header("cache-control"),
        None,
        "自定义 404 不得被兜底 cache_control 规则强缓存"
    );
    assert_eq!(missing.header("etag"), None);
    assert_eq!(missing.header("last-modified"), None);
}

#[tokio::test]
async fn stream_write_failure_marks_local_response_stream_failed() {
    let dir = TempDir::new().expect("创建临时目录失败");
    let large_payload = vec![b'a'; STATIC_CHUNK_SIZE * 4];
    write_file(dir.path(), "large.bin", &large_payload);
    let gateway = gateway_for(runtime_config(static_site_config(dir.path())));
    let (client, server) = tokio::io::duplex(1024);
    let stream: pingora::protocols::Stream = Box::new(server);
    let mut session = Session::new_h1(stream);
    let req = b"GET /large.bin HTTP/1.1\r\nHost: test.local\r\nConnection: close\r\n\r\n";
    let (mut client_read, mut client_write) = tokio::io::split(client);
    client_write.write_all(req).await.unwrap();
    session.read_request().await.unwrap();
    drop(client_write);

    let reader_task = tokio::spawn(async move {
        let mut head_buf = Vec::with_capacity(512);
        let mut chunk = [0u8; 256];
        loop {
            let n = client_read.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            head_buf.extend_from_slice(&chunk[..n]);
            if find_header_end(&head_buf).is_some() {
                break;
            }
        }
        drop(client_read);
    });

    let mut ctx = ProxyCtx::default();
    let result = gateway
        .proxy_engine()
        .handle_request_filter(&mut session, &mut ctx)
        .await;
    reader_task.await.unwrap();
    assert!(result.is_err(), "响应头写出后下游断开应返回写回错误");
    assert!(ctx.local_response_written);
    assert!(
        ctx.local_response_stream_failed,
        "响应头已写出后响应体失败必须标记 local_response_stream_failed 供日志与指标感知"
    );
}

#[tokio::test]
async fn cors_plugin_decorates_static_responses_and_alias_preserves_session_uri() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "assets/app.js", b"console.log(1);");
    let mut site = static_site_config(dir.path());
    site.precompressed = vec![PrecompressedEncoding::Br];
    let mut route = static_route_with(vec!["/test/**"], Some(StaticMountMode::Alias), None);
    route.plugins = vec![PluginDefinition {
        name: "Cors".to_string(),
        order: 0,
        args: Some(serde_json::json!({
            "allow_origins": ["https://app.example.com"],
            "allow_methods": ["GET", "HEAD", "OPTIONS"],
            "allow_headers": ["Content-Type"],
            "allow_credentials": true
        })),
    }];
    let gateway = gateway_for(runtime_config_with_route(site, route));

    let (preflight, _) = send_request(
        &gateway,
        "OPTIONS",
        "/test/assets/app.js",
        &[
            ("Origin", "https://app.example.com"),
            ("Access-Control-Request-Method", "GET"),
        ],
    )
    .await;
    assert_eq!(preflight.status, 204);
    assert_eq!(
        preflight.header("access-control-allow-origin"),
        Some("https://app.example.com")
    );

    let (mut client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let stream: pingora::protocols::Stream = Box::new(server);
    let mut session = Session::new_h1(stream);
    let req = "GET /test/assets/app.js HTTP/1.1\r\nHost: test.local\r\nOrigin: https://app.example.com\r\nConnection: close\r\n\r\n";
    client.write_all(req.as_bytes()).await.unwrap();
    session.read_request().await.unwrap();
    let mut ctx = ProxyCtx::default();
    let handled = gateway
        .proxy_engine()
        .handle_request_filter(&mut session, &mut ctx)
        .await
        .unwrap();
    assert!(handled);
    assert_eq!(
        session.req_header().uri.path(),
        "/test/assets/app.js",
        "alias 挂载路径裁剪不得污染 Session 请求 URI，保证访问日志记录真实客户端路径"
    );
    let ok_resp = read_response(&mut client, "GET").await;
    assert_eq!(ok_resp.status, 200);
    assert_eq!(
        ok_resp.header("access-control-allow-origin"),
        Some("https://app.example.com")
    );
    assert_eq!(
        ok_resp.header("access-control-allow-credentials"),
        Some("true")
    );
    assert!(
        ok_resp
            .headers
            .iter()
            .filter(|(k, _)| k == "vary")
            .any(|(_, v)| v.contains("Origin")),
        "CORS 必须追加 Vary: Origin 而不覆盖静态 Vary"
    );

    let (not_found, _) = send_request(
        &gateway,
        "GET",
        "/test/missing.js",
        &[("Origin", "https://app.example.com")],
    )
    .await;
    assert_eq!(not_found.status, 404);
    assert_eq!(
        not_found.header("access-control-allow-origin"),
        Some("https://app.example.com")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn custom_not_found_rejects_symlink_escape_and_falls_back_to_json() {
    let dir = TempDir::new().expect("创建临时目录失败");
    let outside = TempDir::new().expect("创建外部目录失败");
    write_file(dir.path(), "index.html", b"home");
    write_file(outside.path(), "404.html", b"OUTSIDE-404");
    std::os::unix::fs::symlink(outside.path(), dir.path().join("errors"))
        .expect("创建目录符号链接失败");
    let mut site = static_site_config(dir.path());
    site.not_found = Some("errors/404.html".to_string());
    let gateway = gateway_for(runtime_config(site));

    let (response, _) = send_request(&gateway, "GET", "/missing", &[]).await;
    assert_eq!(response.status, 404);
    assert_eq!(response.header("content-type"), Some("application/json"));
    assert!(
        !response
            .body
            .windows(b"OUTSIDE-404".len())
            .any(|window| window == b"OUTSIDE-404"),
        "越出站点 root 的自定义 404 页面不得被读取或泄露"
    );
}

struct LogCapture;

fn log_records() -> &'static Mutex<Vec<String>> {
    static RECORDS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    RECORDS.get_or_init(|| {
        let _ = log::set_boxed_logger(Box::new(LogCapture));
        log::set_max_level(log::LevelFilter::Warn);
        Mutex::new(Vec::with_capacity(64))
    })
}

impl log::Log for LogCapture {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        if let Ok(mut records) = log_records().lock() {
            records.push(format!("{} {}", record.level(), record.args()));
        }
    }

    fn flush(&self) {}
}

fn count_not_found_warns(site_id: &str) -> usize {
    log_records()
        .lock()
        .expect("读取日志捕获记录失败")
        .iter()
        .filter(|message| message.contains(site_id) && message.contains("not_found"))
        .count()
}

#[tokio::test]
async fn missing_custom_not_found_warns_once_at_compile_and_stays_silent_per_request() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "index.html", b"home");
    log_records().lock().expect("清理日志捕获记录失败").clear();
    let mut site = static_site_config(dir.path());
    site.id = "log-storm-site".to_string();
    site.not_found = Some("errors/absent.html".to_string());
    let mut config = runtime_config(site);
    config.routes[0].uri = "static://log-storm-site".to_string();
    let gateway = gateway_for(config);

    let warns_after_compile = count_not_found_warns("log-storm-site");
    assert_eq!(
        warns_after_compile, 1,
        "不可用的自定义 404 文件仅在代际编译期告警一次"
    );

    for _ in 0..8 {
        let (response, _) = send_request(&gateway, "GET", "/missing", &[]).await;
        assert_eq!(response.status, 404);
        assert_eq!(response.header("content-type"), Some("application/json"));
    }
    assert_eq!(
        count_not_found_warns("log-storm-site"),
        warns_after_compile,
        "重复 404 请求不得在运行期重复输出自定义 404 不可用告警"
    );
}

#[tokio::test]
async fn trailing_slash_is_rejected_for_regular_file_targets() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "app.js", b"asset");
    let gateway = gateway_for(runtime_config(static_site_config(dir.path())));

    let (response, _) = send_request(&gateway, "GET", "/app.js/", &[]).await;
    assert_eq!(
        response.status, 404,
        "普通文件目标携带尾斜杠时不得按文件成功返回（应对齐目录缺失语义）"
    );
    assert_eq!(response.header("content-type"), Some("application/json"));

    let (head, _) = send_request(&gateway, "HEAD", "/app.js/", &[]).await;
    assert_eq!(head.status, 404);
}
