//! API 签名原子防重放守护器（基于 `mini_moka` 有界 TTL 缓存与 64 分片互斥锁）。

use std::time::Duration;

use mini_moka::sync::Cache;
use parking_lot::Mutex;

/// 防重放缓存条目上限：通过 `mini_moka` 有界 TTL 缓存实现 O(1) 驱逐与过期淘汰，
/// 避免缓存满载时扫描全表导致 CPU DoS。
pub(super) const REPLAY_CACHE_LIMIT: u64 = 100_000;

/// 防重放原子查重与写入的分片锁数量（2 的幂，按摘要首字节位与路由）。
const REPLAY_SHARD_COUNT: usize = 64;

/// 原子防重放守护器：保证同一签名摘要的「查重 -> 写入」严格线性化，杜绝高并发 TOCTOU 重放穿透。
pub(super) struct ReplayGuard {
    #[cfg(test)]
    pub(super) cache: Cache<[u8; 32], ()>,
    #[cfg(not(test))]
    cache: Cache<[u8; 32], ()>,
    shards: [Mutex<()>; REPLAY_SHARD_COUNT],
}

impl ReplayGuard {
    pub(super) fn new(capacity: u64, ttl: Duration) -> Self {
        let cache = Cache::builder()
            .max_capacity(capacity)
            .time_to_live(ttl)
            .build();
        let shards = std::array::from_fn(|_| Mutex::new(()));
        Self { cache, shards }
    }

    /// 原子检查并登记签名摘要；返回 `true` 表示窗口内已存在（重放）。
    pub(super) fn check_and_record(&self, key: [u8; 32]) -> bool {
        let shard = &self.shards[(key[0] as usize) & (REPLAY_SHARD_COUNT - 1)];
        let _guard = shard.lock();
        if self.cache.get(&key).is_some() {
            return true;
        }
        self.cache.insert(key, ());
        false
    }
}
