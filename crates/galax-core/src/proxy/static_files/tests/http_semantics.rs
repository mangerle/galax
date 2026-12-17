//! 静态资源 HTTP 语义测试：方法/缓存/协商/Range/预压缩/SPA/写回与插件集成。

use std::collections::BTreeMap;

use galax_model::{PluginDefinition, PrecompressedEncoding, StaticCacheRule};
use galax_plugin::{OutcomeInfo, UpstreamInfo};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::super::stream::STATIC_CHUNK_SIZE;

use super::super::*;
use super::support::*;
use tempfile::TempDir;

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
