//! 实例级插件缓存与锁外事务暂存集：保证插件派生复用、孤儿 GC 与原子提交。

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use anyhow::{Context, Result};
use dashmap::DashMap;

use galax_model::{PluginDefinition, RuntimeConfig};

use super::super::MCP_ROUTE_ID;
use galax_plugin::{
    CompiledPluginPipeline, GatewayPlugin, PluginBuildContext, create_plugin_with_context,
};

/// 单条路由的插件执行流水线:按阶段预分桶固化的只读共享实例。
pub type PluginChain = Arc<CompiledPluginPipeline>;

/// 插件实例缓存槽位标识。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PluginInstanceKey {
    scope: String,
    ordinal: usize,
    name: String,
}

/// 单个插件缓存槽位（内嵌完整键字段以便按借用键做哈希桶内精确匹配，避免查询时分配 String）。
#[derive(Clone)]
struct PluginInstanceSlot {
    scope: String,
    ordinal: usize,
    name: String,
    args: Option<serde_json::Value>,
    plugin: Arc<dyn GatewayPlugin>,
}

impl PluginInstanceSlot {
    #[inline]
    fn matches_key(&self, scope: &str, ordinal: usize, name: &str) -> bool {
        self.ordinal == ordinal && self.name == name && self.scope == scope
    }
}

/// 计算插件槽位键的稳定哈希，供分片桶查找与存储定位；桶内仍做完整字段精确比较，碰撞安全。
#[inline]
fn plugin_cache_hash(scope: &str, ordinal: usize, name: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    scope.hash(&mut hasher);
    ordinal.hash(&mut hasher);
    name.hash(&mut hasher);
    hasher.finish()
}

/// 共享插件缓存分片桶映射：键为 64 位探测哈希，值为同一哈希下的槽位列表。
type PluginBucketMap = DashMap<u64, Vec<PluginInstanceSlot>>;

/// 锁外编译期插件派生暂存集（仅在原子提交成功时合入共享 [`PluginInstanceCache`]）。
#[derive(Default)]
pub(crate) struct PluginCacheStaged {
    buckets: HashMap<u64, Vec<PluginInstanceSlot>>,
}

impl PluginCacheStaged {
    /// 返回本次编译暂存的新建/派生插件槽位是否为空。
    pub(crate) fn is_empty(&self) -> bool {
        self.buckets.is_empty()
    }

    fn find(
        &self,
        hash: u64,
        scope: &str,
        ordinal: usize,
        name: &str,
    ) -> Option<&PluginInstanceSlot> {
        self.buckets
            .get(&hash)?
            .iter()
            .find(|slot| slot.matches_key(scope, ordinal, name))
    }

    fn insert(&mut self, hash: u64, slot: PluginInstanceSlot) {
        let bucket = self.buckets.entry(hash).or_default();
        if let Some(existing) = bucket
            .iter_mut()
            .find(|existing| existing.matches_key(&slot.scope, slot.ordinal, &slot.name))
        {
            *existing = slot;
        } else {
            bucket.push(slot);
        }
    }
}

/// 增量插件缓存 GC 计划：仅描述发生变化的作用域，避免路由提交时扫描全量路由表。
///
/// # 设计原理（Why）
/// 增量路由更新只会新增、修改或删除少数路由作用域的插件键；若每次提交都遍历全量
/// 路由注册表构建活跃键集合，在十万/百万级路由场景下这条冷路径会退化为 O(N) 热点。
/// 编译期将变更路由的作用域与其当前插件定义随产物一并带出，提交期仅对受影响作用域
/// 做精确清理；仅全量重建/全局插件变化才执行一次全量配置扫描。
#[derive(Default)]
pub(crate) enum PluginCacheGcPlan {
    /// 无路由/插件维度变化，无需清理。
    #[default]
    None,
    /// 仅清理受影响作用域：未列出的作用域全部保留。
    Scoped {
        /// 发生增删改的作用域及其当前活跃插件定义（空列表表示该路由已无插件）。
        active_scopes: Vec<(String, Vec<PluginDefinition>)>,
        /// 已删除路由的作用域 ID，其缓存键全部回收。
        removed_scopes: Vec<String>,
    },
    /// 全量重建（全量重载或全局插件变化）：按当前配置重新构建活跃键集合。
    Full,
}

impl PluginCacheGcPlan {
    /// 由增量路由差异构建作用域级 GC 计划。
    pub(crate) fn scoped(upserts: &[galax_model::RouteDefinition], removals: &[String]) -> Self {
        if upserts.is_empty() && removals.is_empty() {
            return Self::None;
        }
        let active_scopes = upserts
            .iter()
            .map(|def| (def.id.clone(), def.plugins.clone()))
            .collect();
        Self::Scoped {
            active_scopes,
            removed_scopes: removals.to_vec(),
        }
    }
}

/// 实例级插件缓存：每个“作用域 + 序号 + 插件名”槽位最多保存一个实例。
///
/// # 设计原理（Why）
/// 热更新编译在控制面 `state_mutex` 锁外执行，通过 [`resolve_staged`](Self::resolve_staged)
/// 仅对共享缓存执行只读查找并将新派生实例写入局部 [`PluginCacheStaged`]；待 `state_mutex`
/// 下版本号与基准快照校验通过后，再调用 [`commit_staged`](Self::commit_staged) 一次性提交。
/// 编译失败或并发冲突回滚时直接丢弃暂存集，彻底消除锁外编译污染共享缓存的风险。
#[derive(Clone, Default)]
pub(crate) struct PluginInstanceCache {
    inner: Arc<PluginBucketMap>,
    context: PluginBuildContext,
}

impl PluginInstanceCache {
    /// 使用显式插件构建上下文创建缓存，供网关注入服务端点解析器等运行期依赖。
    pub(crate) fn with_context(context: PluginBuildContext) -> Self {
        Self {
            inner: Arc::new(DashMap::new()),
            context,
        }
    }

    /// 锁外只读解析或派生插件实例，新实例仅写入调用方局部 `staged`，绝不原地修改共享缓存。
    ///
    /// 查找阶段以借用 `scope`/插件名直接探测分片哈希桶，不构造任何拥有型键字符串；
    /// 共享缓存采用 `DashMap` 分段锁且只做短临界区读，消除逐路由逐插件的全局互斥锁竞争。
    pub(crate) fn resolve_staged(
        &self,
        staged: &mut PluginCacheStaged,
        scope: &str,
        ordinal: usize,
        def: &PluginDefinition,
    ) -> Result<Arc<dyn GatewayPlugin>> {
        let hash = plugin_cache_hash(scope, ordinal, &def.name);
        if let Some(existing) = staged.find(hash, scope, ordinal, &def.name)
            && existing.args == def.args
        {
            return Ok(existing.plugin.clone());
        }

        let committed_plugin = match self.inner.get(&hash) {
            Some(bucket) => {
                let existing = bucket
                    .iter()
                    .find(|slot| slot.matches_key(scope, ordinal, &def.name));
                if let Some(slot) = existing
                    && slot.args == def.args
                {
                    return Ok(slot.plugin.clone());
                }
                existing.map(|slot| slot.plugin.clone())
            }
            None => None,
        };

        let forked = match committed_plugin.as_ref() {
            Some(existing) => existing.fork_with_config(def.args.as_ref())?,
            None => None,
        };
        let plugin = match forked {
            Some(forked) => {
                forked.attach_build_context(&self.context);
                forked
            }
            None => create_plugin_with_context(def, &self.context)?,
        };
        staged.insert(
            hash,
            PluginInstanceSlot {
                scope: scope.to_string(),
                ordinal,
                name: def.name.clone(),
                args: def.args.clone(),
                plugin: plugin.clone(),
            },
        );
        log::info!(
            "插件实例已派生新配置代际: scope={}, name={}, ordinal={}",
            scope,
            def.name,
            ordinal
        );
        Ok(plugin)
    }

    /// 在持有控制面 `state_mutex` 的原子提交阶段，将编译期暂存的插件实例合入共享缓存。
    pub(crate) fn commit_staged(&self, staged: PluginCacheStaged) {
        if staged.is_empty() {
            return;
        }
        for (hash, slots) in staged.buckets {
            let mut bucket = self.inner.entry(hash).or_default();
            for slot in slots {
                if let Some(existing) = bucket
                    .iter_mut()
                    .find(|existing| existing.matches_key(&slot.scope, slot.ordinal, &slot.name))
                {
                    *existing = slot;
                } else {
                    bucket.push(slot);
                }
            }
        }
    }

    /// 按谓词原地清理分片桶内槽位并移除清空后的哈希桶，返回清理前后槽位数。
    ///
    /// 迭代 `DashMap` 的 `iter_mut` 时仅修改桶内 `Vec`，不在迭代中重入修改 `DashMap`；
    /// 清空的哈希桶先收集键，迭代结束释放分片守卫后再统一移除，避免分段锁自死锁。
    fn retain_slots<F>(&self, mut keep: F) -> (usize, usize)
    where
        F: FnMut(&PluginInstanceSlot) -> bool,
    {
        let mut before = 0usize;
        let mut after = 0usize;
        let mut empty_hashes = Vec::new();
        for mut bucket in self.inner.iter_mut() {
            let hash = *bucket.key();
            let slots = bucket.value_mut();
            before = before.saturating_add(slots.len());
            slots.retain(|slot| keep(slot));
            after = after.saturating_add(slots.len());
            if slots.is_empty() {
                empty_hashes.push(hash);
            }
        }
        for hash in empty_hashes {
            self.inner.remove_if(&hash, |_, slots| slots.is_empty());
        }
        (before, after)
    }

    /// 按增量作用域计划回收孤儿插件实例，避免路由提交扫描全量路由表。
    pub(crate) fn cleanup_by_plan(&self, plan: PluginCacheGcPlan, config: &RuntimeConfig) {
        match plan {
            PluginCacheGcPlan::None => {}
            PluginCacheGcPlan::Full => {
                let active_keys = collect_active_plugin_keys_from_config(config);
                self.cleanup_orphans(&active_keys);
            }
            PluginCacheGcPlan::Scoped {
                active_scopes,
                removed_scopes,
            } => {
                if active_scopes.is_empty() && removed_scopes.is_empty() {
                    return;
                }
                let active_by_scope: HashMap<&str, HashSet<(usize, &str)>> = active_scopes
                    .iter()
                    .map(|(scope, plugins)| {
                        (
                            scope.as_str(),
                            plugins
                                .iter()
                                .enumerate()
                                .map(|(idx, def)| (idx, def.name.as_str()))
                                .collect(),
                        )
                    })
                    .collect();
                let removed: HashSet<&str> = removed_scopes.iter().map(String::as_str).collect();
                let (before, after) = self.retain_slots(|slot| {
                    if removed.contains(slot.scope.as_str()) {
                        return false;
                    }
                    match active_by_scope.get(slot.scope.as_str()) {
                        Some(active) => active.contains(&(slot.ordinal, slot.name.as_str())),
                        None => true,
                    }
                });
                if before > after {
                    log::debug!(
                        "插件实例缓存增量 GC 完成: 清理了 {} 个废弃孤儿实例, 当前保留 {} 个活跃实例",
                        before - after,
                        after
                    );
                }
            }
        }
    }

    /// 清理未在活跃键集合中的孤儿插件实例。
    pub(crate) fn cleanup_orphans(&self, active_keys: &HashSet<PluginInstanceKey>) {
        let mut lookup_keys = HashSet::with_capacity(active_keys.len());
        for key in active_keys {
            lookup_keys.insert(plugin_cache_hash(&key.scope, key.ordinal, &key.name));
        }
        let (before, after) = self.retain_slots(|slot| {
            let hash = plugin_cache_hash(&slot.scope, slot.ordinal, &slot.name);
            lookup_keys.contains(&hash)
                && active_keys.contains(&PluginInstanceKey {
                    scope: slot.scope.clone(),
                    ordinal: slot.ordinal,
                    name: slot.name.clone(),
                })
        });
        if before > after {
            log::debug!(
                "插件实例缓存 GC 完成: 清理了 {} 个废弃孤儿实例, 当前保留 {} 个活跃实例",
                before - after,
                after
            );
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner.iter().map(|bucket| bucket.len()).sum()
    }
}

/// 生成结构化插件实例缓存键，防止同作用域同名多插件串台。
fn plugin_cache_key_at(scope: &str, ordinal: usize, def: &PluginDefinition) -> PluginInstanceKey {
    PluginInstanceKey {
        scope: scope.to_string(),
        ordinal,
        name: def.name.clone(),
    }
}

/// 基于当前配置构建全量活跃插件键集合（仅全量重建/全局插件变化时使用）。
pub(crate) fn collect_active_plugin_keys_from_config(
    config: &RuntimeConfig,
) -> HashSet<PluginInstanceKey> {
    let route_plugin_count: usize = config.routes.iter().map(|route| route.plugins.len()).sum();
    let mut keys = HashSet::with_capacity(
        config
            .global_plugins
            .len()
            .saturating_add(route_plugin_count),
    );
    for (idx, def) in config.global_plugins.iter().enumerate() {
        keys.insert(plugin_cache_key_at("global", idx, def));
    }
    for route in &config.routes {
        for (idx, def) in route.plugins.iter().enumerate() {
            keys.insert(plugin_cache_key_at(&route.id, idx, def));
        }
    }
    // MCP 聚合路由由编译器按 mcp.plugins 合成，作用域固定为 MCP_ROUTE_ID，
    // 全量 GC 必须将其计入活跃键，避免误删 MCP 路由插件实例。
    if !config.mcp_services.is_empty() {
        for (idx, def) in config.mcp.plugins.iter().enumerate() {
            keys.insert(plugin_cache_key_at(MCP_ROUTE_ID, idx, def));
        }
    }
    keys
}

/// 解析全局插件定义列表为 `(插件实例, 优先级)` 序列。
pub(super) fn resolve_global_plugin_list(
    global_plugins: &[PluginDefinition],
    instance_cache: &PluginInstanceCache,
    staged_plugins: &mut PluginCacheStaged,
) -> Result<Vec<(Arc<dyn GatewayPlugin>, i32)>> {
    let mut list = Vec::with_capacity(global_plugins.len());
    for (idx, def) in global_plugins.iter().enumerate() {
        let plugin = instance_cache
            .resolve_staged(staged_plugins, "global", idx, def)
            .with_context(|| format!("全局插件 [name={}] 构建失败", def.name))?;
        list.push((plugin, def.order));
    }
    Ok(list)
}

/// 构建仅含全局插件的预编译流水线，供自动发现兜底路由共享。
pub(crate) fn build_global_plugin_chain(
    global_plugins: &[PluginDefinition],
    instance_cache: &PluginInstanceCache,
    staged_plugins: &mut PluginCacheStaged,
) -> Result<PluginChain> {
    let mut list = resolve_global_plugin_list(global_plugins, instance_cache, staged_plugins)?;
    list.sort_by_key(|item| item.1);
    let ordered: Vec<Arc<dyn GatewayPlugin>> = list.into_iter().map(|item| item.0).collect();
    Ok(Arc::new(CompiledPluginPipeline::from_plugins(ordered)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_model::RouteDefinition;

    fn plugin_def(name: &str) -> PluginDefinition {
        PluginDefinition {
            name: name.to_string(),
            args: None,
            order: 0,
        }
    }

    #[test]
    fn scoped_gc_plan_prunes_only_affected_and_removed_scopes() {
        let cache = PluginInstanceCache::default();
        let def = plugin_def("RequestId");
        let mut staged = PluginCacheStaged::default();
        for scope in ["route-a", "route-b", "route-c"] {
            cache
                .resolve_staged(&mut staged, scope, 0, &def)
                .expect("RequestId 默认配置应可创建");
        }
        cache.commit_staged(staged);
        assert_eq!(cache.len(), 3);

        let config = RuntimeConfig {
            routes: vec![
                RouteDefinition::new("route-a".to_string(), "lb://a".to_string()),
                RouteDefinition::new("route-b".to_string(), "lb://b".to_string()),
            ],
            ..Default::default()
        };
        let plan = PluginCacheGcPlan::scoped(
            &[RouteDefinition::new(
                "route-a".to_string(),
                "lb://a".to_string(),
            )],
            &["route-c".to_string()],
        );
        cache.cleanup_by_plan(plan, &config);

        assert_eq!(cache.len(), 1, "仅未受影响作用域与当前活跃键应保留");
        assert!(
            cache
                .inner
                .iter()
                .all(|bucket| bucket.iter().all(|slot| slot.scope == "route-b"))
        );
    }
}
