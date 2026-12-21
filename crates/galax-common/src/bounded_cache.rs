//! 通用有界分片并发缓存原语（`mini_moka` W-TinyLFU 自动驱逐 + 64 分片冷启动锁 + 零分配字符串键查询）。
//!
//! # 设计原理（Why）
//! 网关限流插件（`galax-plugin`）与 MCP 工具级治理（`galax-mcp`）都需要防止高基数伪造 Key 触发 OOM
//! 或打满永久拒绝服务：
//! - 底层采用 `mini_moka::sync::Cache` 提供 O(1) 均摊 W-TinyLFU 容量驱逐与空闲 TTL 过期；
//! - `mini_moka` 不提供原子 `get_with`，通过 64 分片轻量互斥锁仅保护冷启动未命中路径，
//!   既消除并发首建 TOCTOU 竞态与覆盖丢计数，又保证热路径命中完全无锁；
//! - 针对 `String` 键提供线程本地缓冲区查表接口，热路径命中完全零堆分配。

use std::borrow::Cow;
use std::cell::RefCell;
use std::fmt;
use std::hash::{BuildHasher, Hash, RandomState};
use std::sync::Arc;
use std::time::Duration;

use mini_moka::sync::{Cache, ConcurrentCacheExt};
use parking_lot::Mutex;

/// 分片冷启动初始化锁数量（2 的幂，按位掩码分片）。
const INIT_LOCK_SHARDS: usize = 64;

/// 有界并发分片缓存。
pub struct ShardedBoundedCache<K, V> {
    cache: Cache<K, Arc<V>>,
    init_locks: Box<[Mutex<()>; INIT_LOCK_SHARDS]>,
    hasher: RandomState,
}

impl<K, V> fmt::Debug for ShardedBoundedCache<K, V>
where
    K: Eq + Hash + Send + Sync + 'static,
    V: Send + Sync + 'static,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShardedBoundedCache")
            .field("entry_count", &self.cache.entry_count())
            .finish()
    }
}

impl<K, V> ShardedBoundedCache<K, V>
where
    K: Eq + Hash + Send + Sync + 'static,
    V: Send + Sync + 'static,
{
    /// 按最大容量与空闲过期时长构造有界缓存。
    pub fn new(max_capacity: u64, time_to_idle: Duration) -> Self {
        Self {
            cache: Cache::builder()
                .max_capacity(max_capacity)
                .time_to_idle(time_to_idle)
                .build(),
            init_locks: Box::new(std::array::from_fn(|_| Mutex::new(()))),
            hasher: RandomState::new(),
        }
    }

    /// 返回当前近似条目数（用于调试观测）。
    #[inline]
    pub fn entry_count(&self) -> u64 {
        self.cache.entry_count()
    }

    /// 立即同步待处理的驱逐与记账任务（供测试精确断言容量上限）。
    pub fn sync_pending_tasks(&self) {
        self.cache.sync();
    }

    /// 无锁快路径查表，冷启动未命中时按分片锁原子初始化并插入。
    #[inline]
    pub fn get_or_init(&self, key: K, init: impl FnOnce() -> V) -> Arc<V> {
        if let Some(existing) = self.cache.get(&key) {
            return existing;
        }
        let shard = (self.hasher.hash_one(&key) as usize) & (INIT_LOCK_SHARDS - 1);
        let _guard = self.init_locks[shard].lock();
        if let Some(existing) = self.cache.get(&key) {
            return existing;
        }
        let created = Arc::new(init());
        self.cache.insert(key, Arc::clone(&created));
        created
    }
}

impl<V> ShardedBoundedCache<String, V>
where
    V: Send + Sync + 'static,
{
    /// 按 `Cow<'_, str>` 查询或原子初始化；命中路径复用线程本地缓冲零堆分配。
    #[inline]
    pub fn get_or_init_str(&self, key: Cow<'_, str>, init: impl FnOnce() -> V) -> Arc<V> {
        thread_local! {
            static LOOKUP_BUF: RefCell<String> = const { RefCell::new(String::new()) };
        }
        LOOKUP_BUF.with(|buf| {
            let mut lookup = buf.borrow_mut();
            lookup.clear();
            lookup.push_str(key.as_ref());
            if let Some(existing) = self.cache.get(&*lookup) {
                return existing;
            }
            let shard = (self.hasher.hash_one(lookup.as_str()) as usize) & (INIT_LOCK_SHARDS - 1);
            let _guard = self.init_locks[shard].lock();
            if let Some(existing) = self.cache.get(&*lookup) {
                return existing;
            }
            let created = Arc::new(init());
            let owned_key = match key {
                Cow::Owned(owned) => owned,
                Cow::Borrowed(_) => lookup.clone(),
            };
            self.cache.insert(owned_key, Arc::clone(&created));
            created
        })
    }

    /// 通过闭包向线程本地 `String` 缓冲直接写入组合键并查表；命中路径全程零堆分配。
    #[inline]
    pub fn get_or_init_with_buf(
        &self,
        write_key: impl FnOnce(&mut String),
        init: impl FnOnce() -> V,
    ) -> Arc<V> {
        thread_local! {
            static FORMAT_BUF: RefCell<String> = const { RefCell::new(String::new()) };
        }
        FORMAT_BUF.with(|buf| {
            let mut lookup = buf.borrow_mut();
            lookup.clear();
            write_key(&mut lookup);
            if let Some(existing) = self.cache.get(&*lookup) {
                return existing;
            }
            let shard = (self.hasher.hash_one(lookup.as_str()) as usize) & (INIT_LOCK_SHARDS - 1);
            let _guard = self.init_locks[shard].lock();
            if let Some(existing) = self.cache.get(&*lookup) {
                return existing;
            }
            let created = Arc::new(init());
            self.cache.insert(lookup.clone(), Arc::clone(&created));
            created
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn get_or_init_str_and_buf_reuse_existing_entry_atomically() {
        let cache: ShardedBoundedCache<String, AtomicUsize> =
            ShardedBoundedCache::new(16, Duration::from_secs(60));
        let a = cache.get_or_init_str(Cow::Borrowed("k1"), || AtomicUsize::new(1));
        let b = cache.get_or_init_with_buf(|buf| buf.push_str("k1"), || AtomicUsize::new(99));
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(b.load(Ordering::Relaxed), 1);
    }
}
