use super::*;
use mini_moka::sync::ConcurrentCacheExt;

#[test]
fn test_replay_cache_detects_replay_and_expires_by_ttl() {
    let plugin =
        ApiSignaturePlugin::with_replay_capacity(1, HashMap::new(), false, BODY_BUFFER_LIMIT, 100);
    let key = "app1\n1700000000\nsig1".to_string();
    assert!(!plugin.check_and_record_replay(key.clone()));
    assert!(plugin.check_and_record_replay(key.clone()));

    std::thread::sleep(Duration::from_millis(1150));
    assert!(
        !plugin.check_and_record_replay(key),
        "超过 TTL 后同 key 应已过期淘汰"
    );
}

#[test]
fn test_replay_cache_bounded_capacity_no_panic() {
    let plugin =
        ApiSignaturePlugin::with_replay_capacity(60, HashMap::new(), false, BODY_BUFFER_LIMIT, 16);
    for i in 0..200 {
        let key = format!("app\n1700000000\nsig-{i}");
        assert!(!plugin.check_and_record_replay(key));
    }
    plugin.replay_cache.sync();
    assert!(
        plugin.replay_cache.entry_count() <= 16,
        "有界防重放缓存应受 max_capacity 约束，实际 {}",
        plugin.replay_cache.entry_count()
    );
}
