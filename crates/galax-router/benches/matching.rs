use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use galax_model::{Predicates, RouteDefinition};
use galax_router::{EmptyHeaders, HeaderLookup, RouteRegistry};
use http::header::{HOST, HeaderName};

struct SingleHost<'a>(&'a str);

impl HeaderLookup for SingleHost<'_> {
    #[inline]
    fn for_each_header(&self, name: &HeaderName, visit: &mut dyn FnMut(&str) -> bool) {
        if name == HOST {
            let _ = visit(self.0);
        }
    }

    #[inline]
    fn first_header(&self, name: &HeaderName) -> Option<&str> {
        (name == HOST).then_some(self.0)
    }
}

fn build_registry(route_count: usize) -> RouteRegistry {
    let routes = (0..route_count)
        .map(|index| RouteDefinition {
            id: format!("route-{index}"),
            uri: "lb://svc".to_string(),
            order: index as i32,
            predicates: Predicates {
                path: Some(vec![format!("/svc-{index}/**")]),
                ..Default::default()
            },
            plugins: Vec::new(),
            strip_prefix: None,
            strip_index: None,
            timeout: None,
            retry: None,
            static_mount: None,
            grpc_web: false,
        })
        .collect();
    RouteRegistry::new(routes).expect("基准路由应构建成功")
}

fn build_host_registry(route_count: usize) -> RouteRegistry {
    let routes = (0..route_count)
        .map(|index| RouteDefinition {
            id: format!("host-route-{index}"),
            uri: "lb://svc".to_string(),
            order: index as i32,
            predicates: Predicates {
                path: Some(vec!["/api/**".to_string()]),
                host: Some(vec![format!("svc-{index}.example.com")]),
                ..Default::default()
            },
            plugins: Vec::new(),
            strip_prefix: None,
            strip_index: None,
            timeout: None,
            retry: None,
            static_mount: None,
            grpc_web: false,
        })
        .collect();
    RouteRegistry::new(routes).expect("Host 基准路由应构建成功")
}

fn build_fallback_registry() -> RouteRegistry {
    let mut tree_route = RouteDefinition::new("tree-route", "lb://tree");
    tree_route.order = 10;
    tree_route.predicates = Predicates {
        path: Some(vec!["/user/{id}".to_string()]),
        ..Default::default()
    };
    let mut fallback_route = RouteDefinition::new("fallback-route", "lb://fallback");
    fallback_route.order = 1;
    fallback_route.predicates = Predicates {
        path: Some(vec!["/user/{name}".to_string()]),
        ..Default::default()
    };
    RouteRegistry::new(vec![tree_route, fallback_route]).expect("回退基准路由应构建成功")
}

fn route_matching(c: &mut Criterion) {
    let sharded_registry = build_registry(1_000);
    c.bench_function("route_match_1000_routes", |bencher| {
        bencher.iter(|| {
            let matched = sharded_registry.match_route_fast_entry(
                black_box("/svc-750/orders/42"),
                black_box("GET"),
                None,
                &EmptyHeaders,
            );
            black_box(matched.is_some())
        })
    });

    let compact_registry = build_registry(128);
    c.bench_function("route_match_128_routes_compact", |bencher| {
        bencher.iter(|| {
            let matched = compact_registry.match_route_fast_entry(
                black_box("/svc-64/orders/42"),
                black_box("GET"),
                None,
                &EmptyHeaders,
            );
            black_box(matched.is_some())
        })
    });

    let host_registry = build_host_registry(256);
    c.bench_function("host_bucket_match_256_exact_hosts", |bencher| {
        bencher.iter(|| {
            let host = SingleHost(black_box("svc-128.example.com"));
            let matched = host_registry.match_route_fast_entry(
                black_box("/api/v1/users"),
                black_box("GET"),
                None,
                &host,
            );
            black_box(matched.is_some())
        })
    });

    let fallback_registry = build_fallback_registry();
    c.bench_function("fallback_route_competition", |bencher| {
        bencher.iter(|| {
            let matched = fallback_registry.match_route_fast_entry(
                black_box("/user/42"),
                black_box("GET"),
                None,
                &EmptyHeaders,
            );
            black_box(matched.is_some())
        })
    });

    let updated_def = RouteDefinition {
        id: "route-750".to_string(),
        uri: "lb://svc-v2".to_string(),
        order: 750,
        predicates: Predicates {
            path: Some(vec!["/svc-750/**".to_string()]),
            ..Default::default()
        },
        plugins: Vec::new(),
        strip_prefix: None,
        strip_index: None,
        timeout: None,
        retry: None,
        static_mount: None,
        grpc_web: false,
    };
    c.bench_function("incremental_upsert_1000_routes", |bencher| {
        bencher.iter(|| {
            let updated = sharded_registry.apply_route_changes_with(
                vec![black_box(updated_def.clone())],
                &[],
                |_| Ok::<(), Box<dyn std::error::Error + Send + Sync>>(()),
            );
            black_box(updated.is_ok())
        })
    });
}

criterion_group!(benches, route_matching);
criterion_main!(benches);
