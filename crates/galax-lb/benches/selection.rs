use std::collections::HashMap;
use std::hint::black_box;
use std::sync::Arc;

use criterion::{Criterion, criterion_group, criterion_main};
use galax_lb::{CompiledBackendSet, LbNode, LbPolicy};
use galax_model::ServiceInstance;

fn nodes(count: usize) -> Vec<Arc<LbNode>> {
    (0..count)
        .map(|index| {
            Arc::new(LbNode::new(Arc::new(ServiceInstance {
                instance_id: format!("instance-{index}"),
                service_name: "bench".to_string(),
                ip: format!("10.0.0.{}", index % 250 + 1),
                port: 8080,
                weight: 100,
                metadata: HashMap::new(),
                sni_host: None,
            })))
        })
        .collect()
}

fn selection(c: &mut Criterion) {
    let candidates = nodes(64);
    let round_robin = CompiledBackendSet::compile(candidates.clone(), LbPolicy::RoundRobin);
    let consistent_hash = CompiledBackendSet::compile(candidates, LbPolicy::ConsistentHash);
    let key = b"192.0.2.10";

    let mut group = c.benchmark_group("load_balancer_selection");
    group.bench_function("round_robin_64_nodes", |bencher| {
        bencher.iter(|| black_box(round_robin.choose(None).is_some()))
    });
    group.bench_function("consistent_hash_64_nodes", |bencher| {
        bencher.iter(|| black_box(consistent_hash.choose(Some(key)).is_some()))
    });
    group.finish();
}

criterion_group!(benches, selection);
criterion_main!(benches);
