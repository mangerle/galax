use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use galax_model::{Predicates, RouteDefinition};
use galax_router::RouteRegistry;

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
        })
        .collect();
    RouteRegistry::new(routes).expect("基准路由应构建成功")
}

fn route_matching(c: &mut Criterion) {
    let registry = build_registry(1_000);
    c.bench_function("route_match_1000_routes", |bencher| {
        bencher.iter(|| {
            let matched = registry.match_route_fast_entry(
                black_box("/svc-750/orders/42"),
                black_box("GET"),
                None,
                |_, _| {},
            );
            black_box(matched.is_some())
        })
    });
}

criterion_group!(benches, route_matching);
criterion_main!(benches);
