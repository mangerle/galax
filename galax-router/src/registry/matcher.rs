use crate::route::{Route, normalize_host};

use super::builder::{BucketShardKey, HostBucket, LeafBucket, request_lookup_shards};
use super::fallback::matches_fallback_path_opt;
use super::path_util::ParsedQuery;
use super::{RouteEntry, RouteRegistry};

/// 路由桶匹配结果引用 + 可选路径参数列表。
pub(super) type BucketMatch<'a, T> = (&'a Arc<RouteEntry<T>>, Vec<(String, String)>);

use std::sync::Arc;

/// 判断请求路径的首段前缀是否能通过 `FallbackEntry` 的静态首段剪枝。
#[inline]
fn req_first_segment(path: &str) -> Option<&str> {
    path.split('/').find(|s| !s.is_empty())
}

/// 单桶匹配请求上下文参数。
struct MatchReq<'a> {
    path: &'a str,
    method: &'a str,
    need_params: bool,
    skip_host_check: bool,
    best_order: i32,
}

/// 在单个 `HostBucket<T>` 中匹配最优路由（小规模走免分片紧凑快路径，大规模走前缀分片 + `min_order` 剪枝）。
fn match_in_bucket<'a, T, F>(
    bucket: &'a HostBucket<T>,
    req: MatchReq<'_>,
    get_headers: &mut F,
    query: &mut ParsedQuery<'_>,
) -> Option<BucketMatch<'a, T>>
where
    F: FnMut(&str, &mut dyn FnMut(&str) -> bool),
{
    let mut best: Option<BucketMatch<'a, T>> = None;
    let mut best_order = req.best_order;

    match bucket {
        HostBucket::Empty => {}
        HostBucket::Compact { leaves, .. } => {
            for leaf in leaves.iter() {
                if leaf.min_order >= best_order {
                    continue;
                }
                if let Some(hit) =
                    match_in_leaf(leaf, MatchReq { best_order, ..req }, get_headers, query)
                {
                    best_order = hit.0.route.order;
                    best = Some(hit);
                }
            }
        }
        HostBucket::Sharded {
            unprefixed,
            seg1_shards,
            seg2_shards,
            ..
        } => {
            for shard_opt in request_lookup_shards(req.path) {
                let Some(shard_key) = shard_opt else {
                    break;
                };
                let leaf_opt = match shard_key {
                    BucketShardKey::Unprefixed => unprefixed.as_ref(),
                    BucketShardKey::Prefix1(idx) => seg1_shards.get(&idx),
                    BucketShardKey::Prefix2(idx) => seg2_shards.get(&idx),
                };
                let Some(leaf) = leaf_opt else {
                    continue;
                };
                if leaf.min_order >= best_order {
                    continue;
                }
                if let Some(hit) =
                    match_in_leaf(leaf, MatchReq { best_order, ..req }, get_headers, query)
                {
                    best_order = hit.0.route.order;
                    best = Some(hit);
                }
            }
        }
    }

    best
}

/// 在单个分片叶子桶 [`LeafBucket<T>`] 内执行 `matchit` 检索与回退链评估。
fn match_in_leaf<'a, T, F>(
    leaf: &'a LeafBucket<T>,
    req: MatchReq<'_>,
    get_headers: &mut F,
    query: &mut ParsedQuery<'_>,
) -> Option<BucketMatch<'a, T>>
where
    F: FnMut(&str, &mut dyn FnMut(&str) -> bool),
{
    let MatchReq {
        path,
        method,
        need_params,
        skip_host_check,
        best_order,
    } = req;
    let mut eval_route = |route: &Route, get_hdrs: &mut F| -> bool {
        route.matches_predicates_borrowed_ext(
            method,
            get_hdrs,
            |q_name, check| query.matches(q_name, check),
            skip_host_check,
        )
    };

    let mut local_best: Option<BucketMatch<'a, T>> = None;
    let mut local_best_order = best_order;

    // 1. 在桶内 matchit 树中进行路径检索并校验断言
    if let Ok(matched) = leaf.router.at(path) {
        for entry in matched.value.routes.iter() {
            if entry.route.order >= local_best_order {
                break;
            }
            if eval_route(&entry.route, get_headers) {
                let params = if need_params && !matched.params.is_empty() {
                    let mut p = Vec::with_capacity(matched.params.len());
                    for (k, v) in matched.params.iter() {
                        p.push((k.to_string(), v.to_string()));
                    }
                    p
                } else {
                    Vec::new()
                };
                local_best_order = entry.route.order;
                local_best = Some((entry, params));
                break;
            }
        }
    }

    if leaf.fallbacks.is_empty() {
        return local_best;
    }

    let req_first = req_first_segment(path);

    // 2. 评估回退链，仅在首段前缀匹配且 min_order < local_best_order 时进入路径匹配
    for entry in &leaf.fallbacks {
        let min_entry_order = entry
            .chain
            .routes
            .first()
            .map(|e| e.route.order)
            .unwrap_or(i32::MAX);
        if min_entry_order >= local_best_order {
            break;
        }

        let any_prefix_possible = entry.paths.iter().any(|(_, first_seg)| match first_seg {
            None => true,
            Some(seg) => req_first == Some(seg.as_ref()),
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

        for route_entry in entry.chain.routes.iter() {
            if route_entry.route.order >= local_best_order {
                break;
            }
            if eval_route(&route_entry.route, get_headers) {
                local_best_order = route_entry.route.order;
                local_best = Some((route_entry, params));
                break;
            }
        }
    }

    local_best
}

/// 在多级 Host 分桶索引中检索全局最优（最小 `order`）匹配路由。
///
/// 常规单 Host 请求使用栈上 255 字节缓冲区完成小写化与规范化，实现全路径零堆分配；
/// 仅在超长 Host 或多 `Host` 头时按需退化为临时堆向量。
pub(super) fn match_across_buckets<'a, T, F>(
    registry: &'a RouteRegistry<T>,
    path: &str,
    method: &str,
    query_str: Option<&str>,
    mut get_headers: F,
    need_params: bool,
) -> Option<BucketMatch<'a, T>>
where
    F: FnMut(&str, &mut dyn FnMut(&str) -> bool),
{
    let mut best: Option<BucketMatch<'a, T>> = None;
    let mut best_order = i32::MAX;
    let mut query = ParsedQuery::new(query_str);

    // 1. 仅当存在 Host 专属桶时才解析一次请求侧 Host Header
    if !registry.exact_buckets.is_empty() || !registry.wildcard_buckets.is_empty() {
        let mut stack_buf = [0u8; 255];
        let mut stack_len: Option<usize> = None;
        let mut overflow_hosts: Vec<String> = Vec::new();

        get_headers("Host", &mut |raw_host| {
            let norm = normalize_host(raw_host);
            if stack_len.is_none() && overflow_hosts.is_empty() && norm.len() <= stack_buf.len() {
                let len = norm.len();
                stack_buf[..len].copy_from_slice(norm.as_bytes());
                stack_buf[..len].make_ascii_lowercase();
                stack_len = Some(len);
            } else {
                if let Some(prev_len) = stack_len.take() {
                    let prev = std::str::from_utf8(&stack_buf[..prev_len]).unwrap_or_default();
                    overflow_hosts.push(prev.to_string());
                }
                overflow_hosts.push(norm.to_ascii_lowercase());
            }
            true
        });

        let mut match_host = |host_key: &str| {
            if let Some(bucket) = registry.exact_buckets.get(host_key)
                && let Some(hit) = match_in_bucket(
                    bucket,
                    MatchReq {
                        path,
                        method,
                        need_params,
                        skip_host_check: true,
                        best_order,
                    },
                    &mut get_headers,
                    &mut query,
                )
            {
                best_order = hit.0.route.order;
                best = Some(hit);
            }

            if !registry.wildcard_buckets.is_empty()
                && let Some(dot_pos) = host_key.find('.')
                && dot_pos > 0
            {
                let suffix = &host_key[dot_pos + 1..];
                if let Some(bucket) = registry.wildcard_buckets.get(suffix)
                    && let Some(hit) = match_in_bucket(
                        bucket,
                        MatchReq {
                            path,
                            method,
                            need_params,
                            skip_host_check: true,
                            best_order,
                        },
                        &mut get_headers,
                        &mut query,
                    )
                {
                    best_order = hit.0.route.order;
                    best = Some(hit);
                }
            }
        };

        if let Some(len) = stack_len {
            let host_key = std::str::from_utf8(&stack_buf[..len]).unwrap_or_default();
            match_host(host_key);
        } else {
            for host_key in &overflow_hosts {
                match_host(host_key);
            }
        }
    }

    // 2. 检索全局桶（未限制 Host 或配置 `*` 的路由），仅当全局桶存在可能击败当前 best_order 的路由时才执行匹配
    if registry.global_bucket.min_order() < best_order
        && let Some(hit) = match_in_bucket(
            &registry.global_bucket,
            MatchReq {
                path,
                method,
                need_params,
                skip_host_check: false,
                best_order,
            },
            &mut get_headers,
            &mut query,
        )
    {
        best = Some(hit);
    }

    best
}
