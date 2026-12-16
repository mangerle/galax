//! 实例级插件缓存与锁外事务暂存集：保证插件派生复用、孤儿 GC 与原子提交。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use parking_lot::Mutex;

use galax_model::PluginDefinition;
use galax_plugin::{
    CompiledPluginPipeline, GatewayPlugin, PluginBuildContext, create_plugin_with_context,
};
use galax_router::RouteRegistry;

use super::super::CompiledRoute;

/// 单条路由的插件执行流水线:按阶段预分桶固化的只读共享实例。
pub type PluginChain = Arc<CompiledPluginPipeline>;

/// 插件实例缓存槽位标识。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PluginInstanceKey {
    scope: String,
    ordinal: usize,
    name: String,
}

/// 单个插件缓存槽位。
#[derive(Clone)]
struct PluginInstanceSlot {
    args: Option<serde_json::Value>,
    plugin: Arc<dyn GatewayPlugin>,
}

type PluginSlots = HashMap<PluginInstanceKey, PluginInstanceSlot>;

/// 锁外编译期插件派生暂存集（仅在原子提交成功时合入共享 [`PluginInstanceCache`]）。
#[derive(Default)]
pub(crate) struct PluginCacheStaged {
    entries: HashMap<PluginInstanceKey, PluginInstanceSlot>,
}

impl PluginCacheStaged {
    /// 返回本次编译暂存的新建/派生插件槽位是否为空。
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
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
    inner: Arc<Mutex<PluginSlots>>,
    context: PluginBuildContext,
}

impl PluginInstanceCache {
    /// 使用显式插件构建上下文创建缓存，供网关注入服务端点解析器等运行期依赖。
    pub(crate) fn with_context(context: PluginBuildContext) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            context,
        }
    }

    /// 锁外只读解析或派生插件实例，新实例仅写入调用方局部 `staged`，绝不原地修改共享缓存。
    pub(crate) fn resolve_staged(
        &self,
        staged: &mut PluginCacheStaged,
        scope: &str,
        ordinal: usize,
        def: &PluginDefinition,
    ) -> Result<Arc<dyn GatewayPlugin>> {
        let key = plugin_cache_key_at(scope, ordinal, def);
        if let Some(existing) = staged.entries.get(&key)
            && existing.args == def.args
        {
            return Ok(existing.plugin.clone());
        }

        let committed = self.inner.lock().get(&key).cloned();
        if let Some(existing) = committed.as_ref()
            && existing.args == def.args
        {
            return Ok(existing.plugin.clone());
        }

        let forked = match committed.as_ref() {
            Some(existing) => existing.plugin.fork_with_config(def.args.as_ref())?,
            None => None,
        };
        let plugin = match forked {
            Some(forked) => {
                forked.attach_build_context(&self.context);
                forked
            }
            None => create_plugin_with_context(def, &self.context)?,
        };
        staged.entries.insert(
            key,
            PluginInstanceSlot {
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
        let mut guard = self.inner.lock();
        guard.extend(staged.entries);
    }

    /// 清理未在活跃键集合中的孤儿插件实例。
    pub(crate) fn cleanup_orphans(&self, active_keys: &HashSet<PluginInstanceKey>) {
        let mut guard = self.inner.lock();
        let before = guard.len();
        guard.retain(|key, _| active_keys.contains(key));
        let after = guard.len();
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
        self.inner.lock().len()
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

/// 收集当前配置中全局插件与路由插件的活跃缓存键集合。
pub(crate) fn collect_active_plugin_keys(
    global_plugins: &[PluginDefinition],
    route_registry: &RouteRegistry<CompiledRoute>,
) -> HashSet<PluginInstanceKey> {
    let route_plugin_count = route_registry
        .entries()
        .values()
        .map(|entry| entry.route.plugins.len())
        .sum::<usize>();
    let mut keys = HashSet::with_capacity(global_plugins.len().saturating_add(route_plugin_count));
    for (idx, def) in global_plugins.iter().enumerate() {
        keys.insert(plugin_cache_key_at("global", idx, def));
    }
    for (route_id, entry) in route_registry.entries() {
        for (idx, def) in entry.route.plugins.iter().enumerate() {
            keys.insert(plugin_cache_key_at(route_id, idx, def));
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
