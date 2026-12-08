pub mod builder;
pub mod fallback;
pub mod matcher;
pub mod path_util;

#[cfg(test)]
mod tests;

pub use fallback::RouteChain;

use std::collections::HashMap;
use std::sync::Arc;

use galax_common::RouteDefinition;

use crate::route::Route;
use builder::{HostBucket, build_registry_buckets};
use matcher::match_across_buckets;

/// 路由匹配成功的结果元组：匹配到的运行时路由引用 + 解析出的路径参数对列表
pub type RouteMatch<'a> = (&'a Arc<Route>, Vec<(String, String)>);

/// 多级 Host 分桶 + Radix Tree 路由注册中心。
pub struct RouteRegistry {
    routes: HashMap<String, Arc<Route>>,
    pub(super) exact_buckets: HashMap<String, HostBucket>,
    pub(super) wildcard_buckets: Vec<(String, HostBucket)>,
    pub(super) global_bucket: HostBucket,
}

impl RouteRegistry {
    /// 根据一组路由定义构建多级 Host 分桶路由注册中心。
    pub fn new(definitions: Vec<RouteDefinition>) -> anyhow::Result<Self> {
        let built = build_registry_buckets(definitions)?;
        Ok(Self {
            routes: built.routes,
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
            if let Some(val) = get_header(name) {
                cb(val);
            }
        })
    }

    /// 高性能零分配路由匹配（不提取 `path_params`，供数据面热路径使用）。
    pub fn match_route_fast<F>(
        &self,
        path: &str,
        method: &str,
        query_str: Option<&str>,
        get_headers: F,
    ) -> Option<&Arc<Route>>
    where
        F: FnMut(&str, &mut dyn FnMut(&str) -> bool),
    {
        match_across_buckets(self, path, method, query_str, get_headers, false)
            .map(|(route, _)| route)
    }

    /// 匹配请求（支持多值 Header 遍历）。
    pub fn match_route_multi<F>(
        &self,
        path: &str,
        method: &str,
        query_str: Option<&str>,
        get_headers: F,
    ) -> Option<RouteMatch<'_>>
    where
        F: FnMut(&str, &mut dyn FnMut(&str) -> bool),
    {
        match_across_buckets(self, path, method, query_str, get_headers, true)
    }

    /// 获取所有的路由列表。
    pub fn routes(&self) -> &HashMap<String, Arc<Route>> {
        &self.routes
    }

    /// 统计全局桶内含指定路径后缀的回退条目数量（仅测试辅助使用）。
    #[cfg(test)]
    pub(crate) fn fallback_entries_ending_with(&self, suffix: &str) -> usize {
        self.global_bucket
            .fallbacks
            .iter()
            .filter(|f| f.paths.iter().any(|(p, _)| p.ends_with(suffix)))
            .count()
    }
}
