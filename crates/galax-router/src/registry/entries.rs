//! 路由条目分片存储：增量路由更新仅复制受影响分片，避免每次变更全量克隆条目表。

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::registry::RouteEntry;

/// 条目分片数量：固定小规模外层指针数组，单分片更新仅复制 1/64 的条目映射。
const ENTRY_SHARD_COUNT: usize = 64;

type EntryMap<T> = HashMap<Arc<str>, Arc<RouteEntry<T>>>;
type EntryShard<T> = Arc<EntryMap<T>>;

/// 不可变路由条目存储，内部按路由 ID 哈希分片以支持增量结构共享。
///
/// # 设计原理（Why）
/// 路由热路径不直接依赖本存储，但增量重建路由注册表时若每次克隆全量
/// `HashMap`，在十万/百万级路由下会带来 O(N) 指针复制与哈希表重建开销。
/// 将条目切分为固定 64 个不可变分片后，单条路由增删改仅克隆对应分片映射，
/// 其余分片通过 `Arc::clone` 共享，外层仅重建 64 个指针。
pub(crate) struct RouteEntries<T> {
    shards: Box<[EntryShard<T>]>,
    len: usize,
}

impl<T> RouteEntries<T> {
    /// 从完整条目映射构建分片存储。
    pub(crate) fn from_map(entries: HashMap<Arc<str>, Arc<RouteEntry<T>>>) -> Self {
        let mut shards: Vec<HashMap<Arc<str>, Arc<RouteEntry<T>>>> =
            (0..ENTRY_SHARD_COUNT).map(|_| HashMap::new()).collect();
        let len = entries.len();
        for (id, entry) in entries {
            let shard = entry_shard_index(id.as_ref());
            shards[shard].insert(id, entry);
        }
        Self {
            shards: shards
                .into_iter()
                .map(Arc::new)
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            len,
        }
    }

    /// 按路由 ID 查询条目。
    #[inline]
    pub(crate) fn get(&self, route_id: &str) -> Option<&Arc<RouteEntry<T>>> {
        self.shards[entry_shard_index(route_id)].get(route_id)
    }

    /// 返回全量条目键值迭代器（跨分片无特定顺序）。
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&Arc<str>, &Arc<RouteEntry<T>>)> {
        self.shards.iter().flat_map(|shard| shard.iter())
    }

    /// 返回全量条目值迭代器。
    pub(crate) fn values(&self) -> impl Iterator<Item = &Arc<RouteEntry<T>>> {
        self.shards.iter().flat_map(|shard| shard.values())
    }

    /// 返回条目总数。
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// 判断指定路由 ID 是否存在。
    #[inline]
    pub(crate) fn contains_key(&self, route_id: &str) -> bool {
        self.get(route_id).is_some()
    }

    /// 应用一批删除与新增/替换条目，仅克隆被触及的分片映射。
    ///
    /// `removals` 中的 ID 不存在时忽略；相同 ID 先删除再插入的新条目会覆盖旧值；
    /// 返回新存储实例，原实例保持完全不可变。
    pub(crate) fn apply_patch(
        &self,
        removals: &[String],
        upserts: Vec<(Arc<str>, Arc<RouteEntry<T>>)>,
    ) -> Self {
        let mut touched = [false; ENTRY_SHARD_COUNT];
        for id in removals {
            touched[entry_shard_index(id)] = true;
        }
        for (id, _) in &upserts {
            touched[entry_shard_index(id.as_ref())] = true;
        }
        let mut staged: Vec<Option<EntryMap<T>>> = (0..ENTRY_SHARD_COUNT).map(|_| None).collect();
        for shard_idx in 0..ENTRY_SHARD_COUNT {
            if touched[shard_idx] {
                staged[shard_idx] = Some((*self.shards[shard_idx]).clone());
            }
        }
        let mut len = self.len;
        for id in removals {
            let shard_idx = entry_shard_index(id);
            if let Some(shard) = staged[shard_idx].as_mut()
                && shard.remove(id.as_str()).is_some()
            {
                len = len.saturating_sub(1);
            }
        }
        for (id, entry) in upserts {
            let shard_idx = entry_shard_index(id.as_ref());
            if let Some(shard) = staged[shard_idx].as_mut()
                && shard.insert(id, entry).is_none()
            {
                len = len.saturating_add(1);
            }
        }
        let mut shards: Vec<EntryShard<T>> = Vec::with_capacity(ENTRY_SHARD_COUNT);
        for (shard_idx, original) in self.shards.iter().enumerate() {
            match staged[shard_idx].take() {
                Some(updated) => shards.push(Arc::new(updated)),
                None => shards.push(Arc::clone(original)),
            }
        }
        Self {
            shards: shards.into_boxed_slice(),
            len,
        }
    }
}

/// 使用确定性短哈希计算路由 ID 所属分片，保证跨进程与跨版本调用稳定分布。
#[inline]
fn entry_shard_index(route_id: &str) -> usize {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    route_id.hash(&mut hasher);
    (hasher.finish() as usize) % ENTRY_SHARD_COUNT
}
