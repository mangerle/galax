use super::*;
use std::time::Instant;

const SCALE_ROUTE_COUNT: usize = 100_000;

/// 读取 Linux 当前进程常驻内存，单位为 KiB。
#[cfg(target_os = "linux")]
fn current_rss_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        let rest = line.strip_prefix("VmRSS:")?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

#[cfg(not(target_os = "linux"))]
fn current_rss_kib() -> Option<u64> {
    None
}

/// 十万级路由规模基线。
///
/// 该测试默认忽略，避免拖慢常规 CI；路由存储或控制面编译逻辑调整后，可执行：
/// `cargo test -p galax-core build_100k_routes_baseline -- --ignored --nocapture`
#[test]
#[ignore = "十万级路由规模基线，按需执行"]
fn build_100k_routes_baseline() {
    let routes = (0..SCALE_ROUTE_COUNT)
        .map(|index| {
            let mut route = RouteDefinition::new(
                format!("scale-r{index}"),
                "http://127.0.0.1:8080".to_string(),
            );
            route.predicates.path = Some(vec![format!("/api/{index}/**")]);
            route
        })
        .collect();
    let config = RuntimeConfig {
        routes,
        ..Default::default()
    };
    let rss_before = current_rss_kib();
    let started = Instant::now();
    let cache = PluginInstanceCache::default();
    let mut staged = PluginCacheStaged::default();
    let empty_static_sites = HashMap::new();
    let mut build_ctx = RouteBuildContext {
        instance_cache: &cache,
        staged_plugins: &mut staged,
        policy_slots: None,
        static_sites: &empty_static_sites,
        grpc_transcode: None,
    };
    let registry = build_compiled_route_registry(&config, &mut build_ctx, None, false)
        .expect("十万级路由应构建成功")
        .registry;
    let elapsed = started.elapsed();
    let rss_after = current_rss_kib();

    println!(
        "十万级路由基线: routes={}, elapsed_ms={}, rss_before_kib={:?}, rss_after_kib={:?}",
        registry.route_count(),
        elapsed.as_millis(),
        rss_before,
        rss_after
    );
    assert_eq!(registry.route_count(), SCALE_ROUTE_COUNT);
}
