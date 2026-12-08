use std::borrow::Cow;

use crate::route::{Route, normalize_host};

use super::builder::HostBucket;
use super::fallback::matches_fallback_path_opt;
use super::path_util::match_query_param_zero_alloc;
use super::{RouteMatch, RouteRegistry};

/// 判断请求路径的首段前缀是否能通过 `FallbackEntry` 的静态首段剪枝。
#[inline]
fn req_first_segment(path: &str) -> Option<&str> {
    path.split('/').find(|s| !s.is_empty())
}

/// 在单个 `HostBucket` 中匹配最优路由（仅接收当前已知最优 `best_order` 做提前剪枝）。
pub(super) fn match_in_bucket<'a, F>(
    bucket: &'a HostBucket,
    path: &str,
    method: &str,
    query_str: Option<&str>,
    get_headers: &mut F,
    need_params: bool,
    best_order: i32,
) -> Option<RouteMatch<'a>>
where
    F: FnMut(&str, &mut dyn FnMut(&str) -> bool),
{
    let eval_route = |route: &Route, get_hdrs: &mut F| -> bool {
        route.matches_predicates_borrowed(method, get_hdrs, |q_name, check| match query_str {
            Some(qs) if !qs.is_empty() => match_query_param_zero_alloc(qs, q_name, check),
            _ => false,
        })
    };

    // 1. 在桶内 matchit 树中进行路径检索并校验断言
    let mut local_best: Option<RouteMatch<'a>> = None;
    let mut local_best_order = best_order;

    if let Ok(matched) = bucket.router.at(path) {
        for route in &matched.value.routes {
            if route.order >= local_best_order {
                // 桶内路由链已按 order 升序排列，后续路由不可能超越当前最优解
                break;
            }
            if eval_route(route, get_headers) {
                let params = if need_params && !matched.params.is_empty() {
                    let mut p = Vec::with_capacity(matched.params.len());
                    for (k, v) in matched.params.iter() {
                        p.push((k.to_string(), v.to_string()));
                    }
                    p
                } else {
                    Vec::new()
                };
                local_best_order = route.order;
                local_best = Some((route, params));
                break;
            }
        }
    }

    // 快速返回：若本桶无 fallback 链，或当前最优 order 已优于（或等于）首条 fallback 的 min_order
    if bucket.fallbacks.is_empty() {
        return local_best;
    }

    let req_first = req_first_segment(path);

    // 2. 评估回退链，仅在首段前缀匹配且 min_order < local_best_order 时进入路径匹配
    for entry in &bucket.fallbacks {
        let min_entry_order = entry
            .chain
            .routes
            .first()
            .map(|r| r.order)
            .unwrap_or(i32::MAX);
        if min_entry_order >= local_best_order {
            break;
        }

        // 首段静态前缀快速剪枝：所有模式的静态首段都不匹配当前请求首段时直接跳过
        let any_prefix_possible = entry.paths.iter().any(|(_, first_seg)| match first_seg {
            None => true,
            Some(seg) => req_first == Some(seg.as_str()),
        });
        if !any_prefix_possible {
            continue;
        }

        let Some(params) = entry
            .paths
            .iter()
            .find_map(|(p, _)| matches_fallback_path_opt(path, p, need_params))
        else {
            continue;
        };

        for route in &entry.chain.routes {
            if route.order >= local_best_order {
                break;
            }
            if eval_route(route, get_headers) {
                local_best_order = route.order;
                local_best = Some((route, params));
                break;
            }
        }
    }

    local_best
}

/// 在多级 Host 分桶索引中检索全局最优（最小 `order`）匹配路由。
pub(super) fn match_across_buckets<'a, F>(
    registry: &'a RouteRegistry,
    path: &str,
    method: &str,
    query_str: Option<&str>,
    mut get_headers: F,
    need_params: bool,
) -> Option<RouteMatch<'a>>
where
    F: FnMut(&str, &mut dyn FnMut(&str) -> bool),
{
    let mut best: Option<RouteMatch<'a>> = None;
    let mut best_order = i32::MAX;

    // 1. 仅当存在 Host 专属桶时才解析一次请求侧 Host Header
    if !registry.exact_buckets.is_empty() || !registry.wildcard_buckets.is_empty() {
        let mut normalized_hosts: Vec<String> = Vec::new();
        get_headers("Host", &mut |raw_host| {
            let norm = normalize_host(raw_host);
            let lower: Cow<'_, str> = if norm.bytes().any(|b| b.is_ascii_uppercase()) {
                Cow::Owned(norm.to_ascii_lowercase())
            } else {
                norm
            };
            normalized_hosts.push(lower.into_owned());
            true
        });

        for host_key in &normalized_hosts {
            if let Some(bucket) = registry.exact_buckets.get(host_key.as_str())
                && let Some(hit) = match_in_bucket(
                    bucket,
                    path,
                    method,
                    query_str,
                    &mut get_headers,
                    need_params,
                    best_order,
                )
            {
                best_order = hit.0.order;
                best = Some(hit);
            }

            for (pat, bucket) in &registry.wildcard_buckets {
                if galax_common::matches_wildcard_suffix(pat, host_key)
                    && let Some(hit) = match_in_bucket(
                        bucket,
                        path,
                        method,
                        query_str,
                        &mut get_headers,
                        need_params,
                        best_order,
                    )
                {
                    best_order = hit.0.order;
                    best = Some(hit);
                }
            }
        }
    }

    // 2. 检索全局桶（未限制 Host 或配置 `*` 的路由），按全局最小 order 竞争
    if let Some(hit) = match_in_bucket(
        &registry.global_bucket,
        path,
        method,
        query_str,
        &mut get_headers,
        need_params,
        best_order,
    ) {
        best = Some(hit);
    }

    best
}
