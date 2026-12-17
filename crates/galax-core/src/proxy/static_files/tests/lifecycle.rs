//! 静态站点生命周期与集成测试：热更新、插件装饰与日志约束。

use galax_model::{PluginDefinition, PrecompressedEncoding, StaticMountMode};
use tokio::io::AsyncWriteExt;

use std::sync::{Mutex, OnceLock};

use super::super::*;
use super::support::*;
use galax_config::{ChangeMask, DiscoveryDiff};
use tempfile::TempDir;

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
