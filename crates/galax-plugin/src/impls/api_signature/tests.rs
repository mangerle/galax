use super::*;
use mini_moka::sync::ConcurrentCacheExt;

#[test]
fn test_replay_cache_detects_replay_and_expires_by_ttl() {
    let plugin =
        ApiSignaturePlugin::with_replay_capacity(1, HashMap::new(), false, BODY_BUFFER_LIMIT, 100);
    assert!(!plugin.check_and_record_replay("app1", "1700000000", "sig1"));
    assert!(plugin.check_and_record_replay("app1", "1700000000", "sig1"));

    std::thread::sleep(Duration::from_millis(1150));
    assert!(
        !plugin.check_and_record_replay("app1", "1700000000", "sig1"),
        "超过 TTL 后同 key 应已过期淘汰"
    );
}

#[test]
fn test_replay_cache_bounded_capacity_no_panic() {
    let plugin =
        ApiSignaturePlugin::with_replay_capacity(60, HashMap::new(), false, BODY_BUFFER_LIMIT, 16);
    for i in 0..200 {
        let sig = format!("sig-{i}");
        assert!(!plugin.check_and_record_replay("app", "1700000000", &sig));
    }
    plugin.replay_cache.sync();
    assert!(
        plugin.replay_cache.entry_count() <= 16,
        "有界防重放缓存应受 max_capacity 约束，实际 {}",
        plugin.replay_cache.entry_count()
    );
}
