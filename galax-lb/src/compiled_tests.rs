use super::*;
use galax_model::ServiceInstance;
use std::collections::HashMap;

fn make_node(id: &str, weight: u32, active: usize) -> Arc<LbNode> {
    let inst = Arc::new(ServiceInstance {
        instance_id: id.to_string(),
        service_name: "svc".to_string(),
        ip: "127.0.0.1".to_string(),
        port: 8080,
        metadata: HashMap::new(),
        weight,
        sni_host: None,
    });
    Arc::new(LbNode::with_active_conns(inst, active))
}

#[test]
fn test_weighted_round_robin_distribution_and_smoothness() {
    let nodes = vec![
        make_node("a", 5, 0),
        make_node("b", 1, 0),
        make_node("c", 1, 0),
    ];
    let compiled = CompiledBackendSet::compile(nodes, LbPolicy::WeightedRoundRobin);
    let mut seq = Vec::new();
    for _ in 0..7 {
        seq.push(compiled.choose(None).unwrap().instance.instance_id.clone());
    }
    assert_eq!(seq.iter().filter(|id| *id == "a").count(), 5);
    assert_eq!(seq.iter().filter(|id| *id == "b").count(), 1);
    assert_eq!(seq.iter().filter(|id| *id == "c").count(), 1);
    assert_eq!(seq, vec!["a", "a", "b", "a", "c", "a", "a"]);
}

#[test]
fn test_weighted_round_robin_huge_weights_scaled_within_bounds() {
    let nodes = vec![make_node("a", 100_000, 0), make_node("b", 50_000, 0)];
    let compiled = CompiledBackendSet::compile(nodes, LbPolicy::WeightedRoundRobin);
    let mut a_count = 0usize;
    let mut b_count = 0usize;
    for _ in 0..300 {
        let id = compiled.choose(None).unwrap().instance.instance_id.clone();
        if id == "a" {
            a_count += 1;
        } else {
            b_count += 1;
        }
    }
    assert_eq!(a_count, 200);
    assert_eq!(b_count, 100);
}

#[test]
fn test_weighted_random_huge_weights_do_not_starve_tail() {
    let nodes = vec![make_node("a", 100_000, 0), make_node("b", 100_000, 0)];
    let compiled = CompiledBackendSet::compile(nodes, LbPolicy::WeightedRandom);
    let mut b_count = 0usize;
    for _ in 0..1000 {
        if compiled.choose(None).unwrap().instance.instance_id == "b" {
            b_count += 1;
        }
    }
    assert!(b_count > 350 && b_count < 650, "b_count={b_count}");
}

#[test]
fn test_least_connections_respects_weights_and_tie_break() {
    let nodes = vec![make_node("a", 100, 2), make_node("b", 200, 2)];
    let compiled = CompiledBackendSet::compile(nodes, LbPolicy::LeastConnections);
    assert_eq!(compiled.choose(None).unwrap().instance.instance_id, "b");

    let zero_nodes = vec![make_node("a", 100, 0), make_node("b", 100, 0)];
    let zero_compiled = CompiledBackendSet::compile(zero_nodes, LbPolicy::LeastConnections);
    let mut seen = HashMap::new();
    for _ in 0..200 {
        let id = zero_compiled
            .choose(None)
            .unwrap()
            .instance
            .instance_id
            .clone();
        *seen.entry(id).or_insert(0) += 1;
    }
    assert!(seen.get("a").copied().unwrap_or(0) > 20);
    assert!(seen.get("b").copied().unwrap_or(0) > 20);
}

#[test]
fn test_p2c_prefers_lower_weighted_load_and_avoids_zero_weight() {
    let nodes = vec![make_node("heavy", 100, 50), make_node("light", 100, 1)];
    let compiled = CompiledBackendSet::compile(nodes, LbPolicy::PowerOfTwoChoices);
    for _ in 0..50 {
        assert_eq!(compiled.choose(None).unwrap().instance.instance_id, "light");
    }

    let zw_nodes = vec![make_node("zero", 0, 0), make_node("ok", 100, 10)];
    let zw_compiled = CompiledBackendSet::compile(zw_nodes, LbPolicy::PowerOfTwoChoices);
    for _ in 0..50 {
        assert_eq!(zw_compiled.choose(None).unwrap().instance.instance_id, "ok");
    }
}

#[test]
fn test_consistent_hash_pins_same_key_and_minimal_remapping() {
    let nodes = vec![
        make_node("n1", 100, 0),
        make_node("n2", 100, 0),
        make_node("n3", 100, 0),
    ];
    let compiled = CompiledBackendSet::compile(nodes.clone(), LbPolicy::ConsistentHash);
    let first = compiled
        .choose(Some(b"10.0.0.42"))
        .unwrap()
        .instance
        .instance_id
        .clone();
    for _ in 0..20 {
        assert_eq!(
            compiled
                .choose(Some(b"10.0.0.42"))
                .unwrap()
                .instance
                .instance_id,
            first
        );
    }

    let reduced = CompiledBackendSet::compile(nodes[..2].to_vec(), LbPolicy::ConsistentHash);
    let mut kept = 0usize;
    for i in 0..200u32 {
        let key = format!("user-{i}");
        let before = compiled
            .choose(Some(key.as_bytes()))
            .unwrap()
            .instance
            .instance_id
            .clone();
        let after = reduced
            .choose(Some(key.as_bytes()))
            .unwrap()
            .instance
            .instance_id
            .clone();
        if before != "n3" && before == after {
            kept += 1;
        }
    }
    assert!(
        kept > 80,
        "移除单节点后未命中节点应大多保持稳定, kept={kept}"
    );
}

#[test]
fn test_choose_by_indices_works_without_cache_panic() {
    let nodes = vec![
        make_node("n1", 100, 0),
        make_node("n2", 200, 0),
        make_node("n3", 300, 0),
    ];
    for policy in [
        LbPolicy::RoundRobin,
        LbPolicy::Random,
        LbPolicy::WeightedRoundRobin,
        LbPolicy::WeightedRandom,
        LbPolicy::LeastConnections,
        LbPolicy::PowerOfTwoChoices,
        LbPolicy::ConsistentHash,
    ] {
        let compiled = CompiledBackendSet::compile(nodes.clone(), policy);
        let indices = [0usize, 2usize];
        let picked = compiled
            .choose_by_indices(&indices, Some(b"1.2.3.4"))
            .unwrap();
        assert!(
            picked.instance.instance_id == "n1" || picked.instance.instance_id == "n3",
            "子集选择只能命中子集成员"
        );
    }
}

#[test]
fn test_least_connections_zero_tie_is_unbiased() {
    let nodes = vec![make_node("a", 100, 0), make_node("b", 100, 0)];
    let compiled = CompiledBackendSet::compile(nodes, LbPolicy::LeastConnections);
    let mut a_count = 0usize;
    let mut b_count = 0usize;
    for _ in 0..2000 {
        let id = &compiled.choose(None).unwrap().instance.instance_id;
        if id == "a" {
            a_count += 1;
        } else {
            b_count += 1;
        }
    }
    assert!(
        a_count > 800 && b_count > 800,
        "零在途连接抽签不得偏向首节点: a={a_count}, b={b_count}"
    );
}

#[test]
fn test_choose_by_bitmask_respects_selected_nodes_for_all_policies() {
    let nodes = vec![
        make_node("n1", 100, 0),
        make_node("n2", 200, 0),
        make_node("n3", 300, 0),
    ];
    for policy in [
        LbPolicy::RoundRobin,
        LbPolicy::Random,
        LbPolicy::WeightedRoundRobin,
        LbPolicy::WeightedRandom,
        LbPolicy::LeastConnections,
        LbPolicy::PowerOfTwoChoices,
        LbPolicy::ConsistentHash,
    ] {
        let compiled = CompiledBackendSet::compile(nodes.clone(), policy);
        for _ in 0..100 {
            let picked = compiled
                .choose_by_bitmask(0b101, Some(b"1.2.3.4"))
                .expect("位图选点应成功");
            assert!(
                picked.instance.instance_id == "n1" || picked.instance.instance_id == "n3",
                "策略 {policy:?} 越界选中了未勾选节点: {}",
                picked.instance.instance_id
            );
        }
    }
}
