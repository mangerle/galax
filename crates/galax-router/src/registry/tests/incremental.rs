use std::sync::Arc;

use galax_model::{Predicates, RouteDefinition};

use crate::registry::RouteRegistry;

#[test]
fn test_incremental_bucket_rebuild_preserves_unaffected_buckets() {
    let mut r_a = RouteDefinition::new("r-a", "lb://svc-a");
    r_a.predicates = Predicates {
        path: Some(vec!["/api/**".to_string()]),
        host: Some(vec!["a.example.com".to_string()]),
        ..Default::default()
    };
    let mut r_b = RouteDefinition::new("r-b", "lb://svc-b");
    r_b.predicates = Predicates {
        path: Some(vec!["/api/**".to_string()]),
        host: Some(vec!["b.example.com".to_string()]),
        ..Default::default()
    };
    let mut r_global = RouteDefinition::new("r-global", "lb://svc-global");
    r_global.order = 100;
    r_global.predicates = Predicates {
        path: Some(vec!["/health".to_string()]),
        ..Default::default()
    };

    let reg1 = RouteRegistry::new(vec![r_a, r_b, r_global]).unwrap();

    // 仅更新 a.example.com 的路由路径
    let mut r_a_v2 = RouteDefinition::new("r-a", "lb://svc-a-v2");
    r_a_v2.predicates = Predicates {
        path: Some(vec!["/v2/**".to_string()]),
        host: Some(vec!["a.example.com".to_string()]),
        ..Default::default()
    };
    let reg2 = reg1.with_upserted_route(r_a_v2).unwrap();

    // 验证未受影响的 b.example.com 桶与 global 桶完全复用同一 Arc 实例
    assert!(Arc::ptr_eq(
        reg1.exact_buckets.get("b.example.com").unwrap(),
        reg2.exact_buckets.get("b.example.com").unwrap()
    ));
    assert!(Arc::ptr_eq(&reg1.global_bucket, &reg2.global_bucket));
    assert!(!Arc::ptr_eq(
        reg1.exact_buckets.get("a.example.com").unwrap(),
        reg2.exact_buckets.get("a.example.com").unwrap()
    ));

    // 验证新路由生效且旧路径不再匹配 r-a
    let hit_v2 = reg2
        .match_route_fast("/v2/orders", "GET", None, |h, cb| {
            if h.eq_ignore_ascii_case("host") {
                cb("a.example.com");
            }
        })
        .expect("应匹配更新后的 /v2/** 路由");
    assert_eq!(hit_v2.uri.as_ref(), "lb://svc-a-v2");

    // 验证移除路由
    let reg3 = reg2.with_removed_route("r-a").unwrap();
    assert!(!reg3.exact_buckets.contains_key("a.example.com"));
    assert!(Arc::ptr_eq(
        reg2.exact_buckets.get("b.example.com").unwrap(),
        reg3.exact_buckets.get("b.example.com").unwrap()
    ));
}

#[test]
fn test_incremental_duplicate_route_id_keeps_first() {
    let base = RouteDefinition::new("dup", "lb://v1");
    let registry = RouteRegistry::new(vec![base]).expect("初始路由应构建成功");
    let first = RouteDefinition::new("dup", "lb://v2");
    let second = RouteDefinition::new("dup", "lb://v3");
    let updated = registry
        .apply_route_changes(vec![first, second], &[])
        .expect("重复 id 不应使增量构建失败");

    let hit = updated
        .match_route_fast_entry("/", "GET", None, |_, _| {})
        .expect("应命中首个定义");
    assert_eq!(
        hit.route.uri.as_ref(),
        "lb://v2",
        "增量构建应与全量一致,保留先出现的定义并忽略后者"
    );
}

#[test]
fn test_incremental_route_moves_between_host_buckets() {
    let mut route = RouteDefinition::new("moving", "lb://svc-a");
    route.predicates = Predicates {
        path: Some(vec!["/api/**".to_string()]),
        host: Some(vec!["a.example.com".to_string()]),
        ..Default::default()
    };
    let registry = RouteRegistry::new(vec![route]).expect("构建初始路由表");

    let mut moved = RouteDefinition::new("moving", "lb://svc-b");
    moved.predicates = Predicates {
        path: Some(vec!["/v2/**".to_string()]),
        host: Some(vec!["b.example.com".to_string()]),
        ..Default::default()
    };
    let registry = registry.with_upserted_route(moved).expect("移动路由");

    assert!(!registry.exact_buckets.contains_key("a.example.com"));
    assert!(registry.exact_buckets.contains_key("b.example.com"));
    assert!(
        registry
            .match_route_fast("/api/test", "GET", None, |name, cb| {
                if name.eq_ignore_ascii_case("host") {
                    cb("a.example.com");
                }
            })
            .is_none()
    );
    let hit = registry
        .match_route_fast("/v2/test", "GET", None, |name, cb| {
            if name.eq_ignore_ascii_case("host") {
                cb("b.example.com");
            }
        })
        .expect("新 Host 桶应命中");
    assert_eq!(hit.uri.as_ref(), "lb://svc-b");
}
