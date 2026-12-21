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
    /// 显式路由 URI 引用计数索引：供动态兜底路由去重 O(1) 查询，且增量变更时按差集维护而非全表 O(N) 重建。
    route_uris: HashMap<Arc<str>, usize>,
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
        let mut route_uris: HashMap<Arc<str>, usize> = HashMap::with_capacity(built.entries.len());
        for entry in built.entries.values() {
            *route_uris.entry(Arc::clone(&entry.route.uri)).or_insert(0) += 1;
        }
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
        let incremental = apply_incremental_bucket_changes(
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
        let mut route_uris = self.route_uris.clone();
        for uri in incremental.removed_uris {
            if let Some(count) = route_uris.get_mut(uri.as_ref()) {
                if *count <= 1 {
                    route_uris.remove(uri.as_ref());
                } else {
                    *count -= 1;
                }
            }
        }
        for uri in incremental.inserted_uris {
            *route_uris.entry(uri).or_insert(0) += 1;
        }
        let built = incremental.buckets;
        Ok(Self {
            entries: built.entries,
            route_uris,
            exact_buckets: built.exact_buckets,
            wildcard_buckets: built.wildcard_buckets,
            global_bucket: built.global_bucket,
        })
    }
}

/// 路由匹配阶段的只读请求头查询契约。
///
/// # 设计原理（Why）
/// 相比旧版 `FnMut(&HeaderName, &mut dyn FnMut(&str) -> bool)` 可变二阶回调：
/// - 真实请求头数据源（`http::HeaderMap` / Pingora `RequestHeader`）天然支持共享只读借用；
/// - `first_header` 直接返回零拷贝借用切片 `Option<&str>`，使路由表达式求值完全摆脱
///   `RefCell`、重入限制与 `ExprContext` 上重复的回调镜像接口；
/// - `for_each_header` 保留多值 Header / Host 断言的零分配遍历能力。
pub trait HeaderLookup {
    /// 遍历指定头名的全部合法 UTF-8 值；回调返回 `false` 时提前终止遍历。
    fn for_each_header(&self, name: &HeaderName, visit: &mut dyn FnMut(&str) -> bool);

    /// 返回指定头名的首个合法 UTF-8 值（零拷贝借用）。
    fn first_header(&self, name: &HeaderName) -> Option<&str>;
}

/// 空请求头视图（用于无头断言的基准测试与单测）。
#[derive(Debug, Clone, Copy, Default)]
pub struct EmptyHeaders;

impl HeaderLookup for EmptyHeaders {
    #[inline]
    fn for_each_header(&self, _name: &HeaderName, _visit: &mut dyn FnMut(&str) -> bool) {}

    #[inline]
    fn first_header(&self, _name: &HeaderName) -> Option<&str> {
        None
    }
}

impl HeaderLookup for http::HeaderMap {
    #[inline]
    fn for_each_header(&self, name: &HeaderName, visit: &mut dyn FnMut(&str) -> bool) {
        for val in self.get_all(name) {
            if let Ok(s) = val.to_str()
                && !visit(s)
            {
                return;
            }
        }
    }

    #[inline]
    fn first_header(&self, name: &HeaderName) -> Option<&str> {
        self.get(name).and_then(|v| v.to_str().ok())
    }
}

impl<H: HeaderLookup + ?Sized> HeaderLookup for &H {
    #[inline]
    fn for_each_header(&self, name: &HeaderName, visit: &mut dyn FnMut(&str) -> bool) {
        (**self).for_each_header(name, visit);
    }

    #[inline]
    fn first_header(&self, name: &HeaderName) -> Option<&str> {
        (**self).first_header(name)
    }
}

struct SingleHeaderFn<'a, F>(F, std::marker::PhantomData<&'a ()>);

impl<'a, F> HeaderLookup for SingleHeaderFn<'a, F>
where
    F: Fn(&str) -> Option<&'a str>,
{
    #[inline]
    fn for_each_header(&self, name: &HeaderName, visit: &mut dyn FnMut(&str) -> bool) {
        if let Some(val) = (self.0)(name.as_str()) {
            let _ = visit(val);
        }
    }

    #[inline]
    fn first_header(&self, name: &HeaderName) -> Option<&str> {
        (self.0)(name.as_str())
    }
}

#[cfg(test)]
struct MultiHeaderFn<F>(F);

#[cfg(test)]
impl<F> HeaderLookup for MultiHeaderFn<F>
where
    F: Fn(&HeaderName, &mut dyn FnMut(&str) -> bool),
{
    #[inline]
    fn for_each_header(&self, name: &HeaderName, visit: &mut dyn FnMut(&str) -> bool) {
        (self.0)(name, visit);
    }

    #[inline]
    fn first_header(&self, _name: &HeaderName) -> Option<&str> {
        None
    }
}

impl<T> RouteRegistry<T> {
    /// 匹配请求（单值 Header 查找便捷方法）。
    pub fn match_route<'a, F>(
        &self,
        path: &str,
        method: &str,
        query_str: Option<&str>,
        get_header: F,
    ) -> Option<RouteMatch<'_>>
    where
        F: Fn(&str) -> Option<&'a str>,
    {
        let headers = SingleHeaderFn(get_header, std::marker::PhantomData);
        match_across_buckets(self, path, method, query_str, &headers, true)
            .map(|(entry, params)| (&entry.route, params))
    }

    /// 高性能零分配路由匹配，直接返回编译期节点 `&Arc<RouteEntry<T>>`（不提取 `path_params`）。
    pub fn match_route_fast_entry<H>(
        &self,
        path: &str,
        method: &str,
        query_str: Option<&str>,
        headers: &H,
    ) -> Option<&Arc<RouteEntry<T>>>
    where
        H: HeaderLookup + ?Sized,
    {
        match_across_buckets(self, path, method, query_str, headers, false).map(|(entry, _)| entry)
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
        F: Fn(&HeaderName, &mut dyn FnMut(&str) -> bool),
    {
        let headers = MultiHeaderFn(get_headers);
        self.match_route_fast_entry(path, method, query_str, &headers)
            .map(|entry| &entry.route)
    }

    /// 匹配请求（支持多值 Header 遍历，仅测试便捷入口）。
    #[cfg(test)]
    pub(crate) fn match_route_multi<F>(
        &self,
        path: &str,
        method: &str,
        query_str: Option<&str>,
        get_headers: F,
    ) -> Option<RouteMatch<'_>>
    where
        F: Fn(&HeaderName, &mut dyn FnMut(&str) -> bool),
    {
        let headers = MultiHeaderFn(get_headers);
        match_across_buckets(self, path, method, query_str, &headers, true)
            .map(|(entry, params)| (&entry.route, params))
    }
}

impl<T> RouteRegistry<T> {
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
        self.route_uris.contains_key(uri)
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
