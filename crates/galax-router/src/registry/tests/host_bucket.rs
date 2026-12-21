use galax_model::{Predicates, RouteDefinition};

use crate::registry::RouteRegistry;
use crate::registry::bucket::{COMPACT_BUCKET_PATH_THRESHOLD, HostBucket};

#[test]
fn test_host_bucketing_cross_bucket_order_priority() {
    // 精确 Host 路由 (order=10) 与全局路由 (order=5) 共享同一路径 /api/**
    let mut host_route = RouteDefinition::new("host-api", "lb://host-svc");
    host_route.order = 10;
    host_route.predicates = Predicates {
        path: Some(vec!["/api/**".to_string()]),
        host: Some(vec!["api.example.com".to_string()]),
        ..Default::default()
    };

    let mut global_route = RouteDefinition::new("global-api", "lb://global-svc");
    global_route.order = 5;
    global_route.predicates = Predicates {
        path: Some(vec!["/api/**".to_string()]),
        ..Default::default()
    };

    let mut wildcard_route = RouteDefinition::new("wild-api", "lb://wild-svc");
    wildcard_route.order = 2;
    wildcard_route.predicates = Predicates {
        path: Some(vec!["/api/**".to_string()]),
        host: Some(vec!["*.example.com".to_string()]),
        ..Default::default()
    };

    let registry = RouteRegistry::new(vec![host_route, global_route, wildcard_route]).unwrap();

    // 命中 *.example.com 桶 (order=2 最优)
    let hit = registry
        .match_route_fast("/api/v1/users", "GET", None, |name, cb| {
            if name == http::header::HOST {
                cb("api.example.com:8443");
            }
        })
        .expect("应命中通配桶路由");
    assert_eq!(hit.id.as_ref(), "wild-api");

    // 其他域名仅命中全局桶
    let hit_other = registry
        .match_route_fast("/api/v1/users", "GET", None, |name, cb| {
            if name == http::header::HOST {
                cb("other.domain.org");
            }
        })
        .expect("应命中全局桶路由");
    assert_eq!(hit_other.id.as_ref(), "global-api");
}

#[test]
fn test_host_bucket_multi_host_fallback_matching() {
    let mut def = RouteDefinition::new("multi-host", "lb://svc");
    def.predicates = Predicates {
        path: Some(vec!["/v1/**".to_string()]),
        host: Some(vec!["b.example.com".to_string()]),
        ..Default::default()
    };
    let registry = RouteRegistry::new(vec![def]).unwrap();
    let hit = registry.match_route_fast("/v1/test", "GET", None, |h, cb| {
        if h == http::header::HOST && cb("a.example.com") {
            cb("b.example.com");
        }
    });
    assert!(hit.is_some(), "多值 Host 头退化路径应正常匹配");
}

#[test]
fn test_compact_host_bucket_and_promotion_to_sharded() {
    let mut specific_post = RouteDefinition::new("specific-post", "lb://specific");
    specific_post.order = 10;
    specific_post.predicates = Predicates {
        path: Some(vec!["/api/v1/orders".to_string()]),
        method: Some(vec!["POST".to_string()]),
        ..Default::default()
    };
    let mut catchall_get = RouteDefinition::new("catchall", "lb://catchall");
    catchall_get.order = 20;
    catchall_get.predicates = Predicates {
        path: Some(vec!["/**".to_string()]),
        ..Default::default()
    };
    let mut high_priority_prefix = RouteDefinition::new("prefix-prio", "lb://prefix");
    high_priority_prefix.order = 1;
    high_priority_prefix.predicates = Predicates {
        path: Some(vec!["/static/**".to_string()]),
        ..Default::default()
    };
    let mut static_low_prio = RouteDefinition::new("static-item", "lb://item");
    static_low_prio.order = 50;
    static_low_prio.predicates = Predicates {
        path: Some(vec!["/static/v1/logo".to_string()]),
        ..Default::default()
    };

    let compact_reg = RouteRegistry::new(vec![
        specific_post,
        catchall_get,
        high_priority_prefix,
        static_low_prio,
    ])
    .expect("紧凑桶构建应成功");
    assert!(matches!(
        compact_reg.global_bucket.as_ref(),
        HostBucket::Compact { .. }
    ));

    // POST /api/v1/orders 命中精确高特异路由，GET 失败后回退到 /** 路由
    assert_eq!(
        compact_reg
            .match_route_fast("/api/v1/orders", "POST", None, |_, _| {})
            .expect("POST 应命中 specific-post")
            .id
            .as_ref(),
        "specific-post"
    );
    assert_eq!(
        compact_reg
            .match_route_fast("/api/v1/orders", "GET", None, |_, _| {})
            .expect("GET 应跨层回退命中 catchall")
            .id
            .as_ref(),
        "catchall"
    );
    // 跨层 order 竞争：/static/** (order=1) 必须胜过 /static/v1/logo (order=50)
    assert_eq!(
        compact_reg
            .match_route_fast("/static/v1/logo", "GET", None, |_, _| {})
            .expect("order=1 的前缀桶应胜过更低优先级精确路由")
            .id
            .as_ref(),
        "prefix-prio"
    );

    // 增量追加路径越过 256 阈值后自动升级为 Sharded
    let mut reg = compact_reg;
    for i in 0..COMPACT_BUCKET_PATH_THRESHOLD {
        let mut r = RouteDefinition::new(format!("extra-{i}"), "lb://extra");
        r.order = 5;
        r.predicates = Predicates {
            path: Some(vec![format!("/svc-{i}/v1/items")]),
            ..Default::default()
        };
        reg = reg.with_upserted_route(r).expect("增量扩容路由应成功");
    }
    assert!(matches!(
        reg.global_bucket.as_ref(),
        HostBucket::Sharded { .. }
    ));
    assert_eq!(
        reg.match_route_fast("/svc-42/v1/items", "GET", None, |_, _| {})
            .expect("升级为 Sharded 后原有与新增路由均应命中")
            .id
            .as_ref(),
        "extra-42"
    );
    assert_eq!(
        reg.match_route_fast("/api/v1/orders", "GET", None, |_, _| {})
            .expect("升级为 Sharded 后原有回退路由仍应命中")
            .id
            .as_ref(),
        "catchall"
    );
}

#[test]
fn test_sharded_bucket_demotes_to_compact_after_removals() {
    let routes: Vec<RouteDefinition> = (0..=COMPACT_BUCKET_PATH_THRESHOLD)
        .map(|i| {
            let mut def = RouteDefinition::new(format!("r-{i}"), "lb://svc");
            def.predicates = Predicates {
                path: Some(vec![format!("/svc-{i}/v1/items")]),
                ..Default::default()
            };
            def
        })
        .collect();
    let registry = RouteRegistry::new(routes).expect("超阈值路由应构建成功");
    assert!(matches!(
        registry.global_bucket.as_ref(),
        HostBucket::Sharded { .. }
    ));

    let removed = registry.with_removed_route("r-0").expect("移除路由应成功");
    assert!(
        matches!(removed.global_bucket.as_ref(), HostBucket::Compact { .. }),
        "路径数回落到阈值以内后应降级为紧凑桶"
    );
    assert!(
        removed
            .match_route_fast_entry("/svc-0/v1/items", "GET", None, &crate::EmptyHeaders)
            .is_none()
    );
    assert!(
        removed
            .match_route_fast_entry("/svc-1/v1/items", "GET", None, &crate::EmptyHeaders)
            .is_some()
    );
}
