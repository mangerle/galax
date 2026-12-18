mod bucket;
mod builder;
mod chain;
mod entries;
mod fallback;
mod matcher;
mod path;
mod pattern;
mod query;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::Arc;

use galax_model::RouteDefinition;
use http::header::HeaderName;

use crate::RouteRegistryError;
use crate::route::Route;
use bucket::HostBucket;
use builder::{
    IncrementalReindexParams, apply_incremental_bucket_changes, build_registry_buckets_from_iter,
};
use entries::RouteEntries;
use matcher::match_across_buckets;

/// 路由树挂载的编译期节点，聚合不可变 [`Route`] 与调用方自定义编译载荷 `T`。
#[derive(Debug)]
pub struct RouteEntry<T = ()> {
    pub route: Arc<Route>,
    pub payload: T,
}

/// 路由匹配成功的结果元组：匹配到的运行时路由引用 + 解析出的路径参数对列表
pub type RouteMatch<'a> = (&'a Arc<Route>, Vec<(String, String)>);

/// 多级 Host 分桶 + Radix Tree 泛型路由注册中心。
pub struct RouteRegistry<T = ()> {
    entries: RouteEntries<T>,
    /// 显式路由 URI 索引：供动态兜底路由去重与冲突检测 O(1) 查询，避免每次服务发现全量扫描路由表。
    route_uris: std::collections::HashSet<Arc<str>>,
    pub(super) exact_buckets: HashMap<String, Arc<HostBucket<T>>>,
    /// 通配符 Host 桶（以去掉 `*.` 前缀后的域名后缀为键，O(1) 查找）
    pub(super) wildcard_buckets: HashMap<String, Arc<HostBucket<T>>>,
    pub(super) global_bucket: Arc<HostBucket<T>>,
}

impl RouteRegistry<()> {
    /// 根据一组路由定义构建无附加编译载荷的路由注册中心。
    ///
    /// # Errors
    /// 当任一路由缺少有效 path 断言或 method 断言配置非法时返回对应 [`RouteRegistryError`]。
    pub fn new(definitions: Vec<RouteDefinition>) -> Result<Self, RouteRegistryError> {
        Self::with_payload(definitions, |_| Ok(()))
    }

    /// 按增量变更局部重建受影响的 `HostBucket`（Cow 复用未受影响的桶，仅测试便捷入口）。
    #[cfg(test)]
    pub(crate) fn apply_route_changes(
        &self,
        upserts: Vec<RouteDefinition>,
        removals: &[String],
    ) -> Result<Self, RouteRegistryError> {
        self.apply_route_changes_with(upserts, removals, |_| Ok(()))
    }

    /// 新增或更新单条路由并返回局部重建后的新注册中心（仅测试便捷入口）。
    #[cfg(test)]
    pub(crate) fn with_upserted_route(
        &self,
        def: RouteDefinition,
    ) -> Result<Self, RouteRegistryError> {
        self.apply_route_changes(vec![def], &[])
    }

    /// 移除指定路由并返回局部重建后的新注册中心（仅测试便捷入口）。
    #[cfg(test)]
    pub(crate) fn with_removed_route(&self, route_id: &str) -> Result<Self, RouteRegistryError> {
        self.apply_route_changes(Vec::new(), &[route_id.to_string()])
    }
}

impl<T> RouteRegistry<T> {
    /// 根据一组路由定义与载荷构建函数创建泛型路由注册中心。
    ///
    /// # Errors
    /// 当任一路由缺少有效 path 断言、method 断言配置非法，或 `build_payload` 返回错误时
    /// 返回对应 [`RouteRegistryError`]。
    pub fn with_payload<F>(
        definitions: Vec<RouteDefinition>,
        build_payload: F,
    ) -> Result<Self, RouteRegistryError>
    where
        F: FnMut(&Arc<Route>) -> Result<T, Box<dyn std::error::Error + Send + Sync>>,
    {
        Self::with_payload_refs(definitions.iter(), build_payload)
    }

    /// 基于只读路由定义迭代器构建泛型路由注册中心，免除调用方全量克隆 `RouteDefinition` 数组。
    ///
    /// # Errors
    /// 当任一路由缺少有效 path 断言、method 断言配置非法，或 `build_payload` 返回错误时
    /// 返回对应 [`RouteRegistryError`]。
    pub fn with_payload_refs<'a, I, F>(
        definitions: I,
        build_payload: F,
    ) -> Result<Self, RouteRegistryError>
    where
        I: IntoIterator<Item = &'a RouteDefinition>,
        F: FnMut(&Arc<Route>) -> Result<T, Box<dyn std::error::Error + Send + Sync>>,
    {
        let built = build_registry_buckets_from_iter(definitions, build_payload)?;
        let route_uris = built
            .entries
            .values()
            .map(|entry| Arc::clone(&entry.route.uri))
            .collect();
        Ok(Self {
            entries: built.entries,
            route_uris,
            exact_buckets: built.exact_buckets,
            wildcard_buckets: built.wildcard_buckets,
            global_bucket: built.global_bucket,
        })
    }

    /// 按增量变更局部重建受影响的 `HostBucket<T>`：未受影响的桶与分片通过 `Arc::clone` 复用，
    /// 但 `entries` 与桶外层映射表仍需浅拷贝，整体为 O(N)（N 为路由与桶数量）。
    ///
    /// # Errors
    /// 当新增/更新路由缺少有效 path 断言、method 断言配置非法，或 `build_payload` 返回错误时
    /// 返回对应 [`RouteRegistryError`]；失败不会修改旧注册中心。
    pub fn apply_route_changes_with<F>(
        &self,
        upserts: Vec<RouteDefinition>,
        removals: &[String],
        build_payload: F,
    ) -> Result<Self, RouteRegistryError>
    where
        F: FnMut(&Arc<Route>) -> Result<T, Box<dyn std::error::Error + Send + Sync>>,
    {
        let built = apply_incremental_bucket_changes(
            IncrementalReindexParams {
                entries: &self.entries,
                exact_buckets: &self.exact_buckets,
                wildcard_buckets: &self.wildcard_buckets,
                global_bucket: &self.global_bucket,
                upserts,
                removals,
            },
            build_payload,
        )?;
        let route_uris = built
            .entries
            .values()
            .map(|entry| Arc::clone(&entry.route.uri))
            .collect();
        Ok(Self {
            entries: built.entries,
            route_uris,
            exact_buckets: built.exact_buckets,
            wildcard_buckets: built.wildcard_buckets,
            global_bucket: built.global_bucket,
        })
    }

    /// 匹配请求（单值 Header 查找便捷方法）。
    pub fn match_route<'a, F>(
        &self,
        path: &str,
        method: &str,
        query_str: Option<&str>,
        mut get_header: F,
    ) -> Option<RouteMatch<'_>>
    where
        F: FnMut(&str) -> Option<&'a str>,
    {
        self.match_route_multi(path, method, query_str, |name, cb| {
            if let Some(val) = get_header(name.as_str()) {
                cb(val);
            }
        })
    }

    /// 高性能零分配路由匹配，直接返回编译期节点 `&Arc<RouteEntry<T>>`（不提取 `path_params`）。
    pub fn match_route_fast_entry<F>(
        &self,
        path: &str,
        method: &str,
        query_str: Option<&str>,
        get_headers: F,
    ) -> Option<&Arc<RouteEntry<T>>>
    where
        F: FnMut(&HeaderName, &mut dyn FnMut(&str) -> bool),
    {
        match_across_buckets(self, path, method, query_str, get_headers, false)
            .map(|(entry, _)| entry)
    }

    /// 高性能零分配路由匹配（不提取 `path_params`，仅测试便捷入口）。
    #[cfg(test)]
    pub(crate) fn match_route_fast<F>(
        &self,
        path: &str,
        method: &str,
        query_str: Option<&str>,
        get_headers: F,
    ) -> Option<&Arc<Route>>
    where
        F: FnMut(&HeaderName, &mut dyn FnMut(&str) -> bool),
    {
        self.match_route_fast_entry(path, method, query_str, get_headers)
            .map(|entry| &entry.route)
    }

    /// 匹配请求（支持多值 Header 遍历）。
    pub(crate) fn match_route_multi<F>(
        &self,
        path: &str,
        method: &str,
        query_str: Option<&str>,
        get_headers: F,
    ) -> Option<RouteMatch<'_>>
    where
        F: FnMut(&HeaderName, &mut dyn FnMut(&str) -> bool),
    {
        match_across_buckets(self, path, method, query_str, get_headers, true)
            .map(|(entry, params)| (&entry.route, params))
    }

    /// 按路由 ID 获取编译节点。
    pub fn get_entry(&self, route_id: &str) -> Option<&Arc<RouteEntry<T>>> {
        self.entries.get(route_id)
    }

    /// 判断是否存在指定路由 ID。
    pub fn contains_route(&self, route_id: &str) -> bool {
        self.entries.contains_key(route_id)
    }

    /// 遍历全量路由编译节点（顺序不保证，跨分片分布）。
    pub fn iter_entries(&self) -> impl Iterator<Item = (&Arc<str>, &Arc<RouteEntry<T>>)> {
        self.entries.iter()
    }

    /// 判断是否已存在指定目标 URI 的显式路由（O(1) 索引查询）。
    pub fn contains_uri(&self, uri: &str) -> bool {
        self.route_uris.contains(uri)
    }

    /// 获取已注册路由条数。
    pub fn route_count(&self) -> usize {
        self.entries.len()
    }

    /// 统计全局桶内含指定路径后缀的回退条目数量（仅测试辅助使用）。
    #[cfg(test)]
    pub(crate) fn fallback_entries_ending_with(&self, suffix: &str) -> usize {
        self.global_bucket
            .iter_leaves()
            .flat_map(|leaf| leaf.fallbacks.iter())
            .filter(|f| f.pattern.ends_with(suffix))
            .count()
    }
}
