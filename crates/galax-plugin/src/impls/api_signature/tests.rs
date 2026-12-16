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
    plugin.replay_guard.cache.sync();
    assert!(
        plugin.replay_guard.cache.entry_count() <= 16,
        "有界防重放缓存应受 max_capacity 约束，实际 {}",
        plugin.replay_guard.cache.entry_count()
    );
}

#[test]
fn test_replay_guard_is_atomic_under_concurrent_burst() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let plugin = Arc::new(ApiSignaturePlugin::with_replay_capacity(
        60,
        HashMap::new(),
        false,
        BODY_BUFFER_LIMIT,
        1024,
    ));
    for round in 0..64 {
        let threads = 16;
        let barrier = Arc::new(Barrier::new(threads));
        let allowed = Arc::new(AtomicUsize::new(0));
        let sig = format!("burst-sig-{round}");
        std::thread::scope(|s| {
            for _ in 0..threads {
                let p = Arc::clone(&plugin);
                let b = Arc::clone(&barrier);
                let a = Arc::clone(&allowed);
                let sig_ref = sig.as_str();
                s.spawn(move || {
                    b.wait();
                    if !p.check_and_record_replay("app1", "1700000000", sig_ref) {
                        a.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        assert_eq!(
            allowed.load(Ordering::Relaxed),
            1,
            "第 {round} 轮高并发重放必须严格仅放行 1 次"
        );
    }
}
