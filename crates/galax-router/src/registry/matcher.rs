use std::sync::Arc;

use http::header::HOST;

use crate::host::normalize_host;
use crate::registry::HeaderLookup;
use crate::route::{MethodMask, Route};

use super::bucket::{HostBucket, LeafBucket, request_lookup_shards};
use super::fallback::match_fallback_path;
use super::path::first_non_empty_segment;
use super::query::ParsedQuery;
use super::{RouteEntry, RouteRegistry};

/// 路由桶匹配结果引用 + 可选路径参数列表。
pub(super) type BucketMatch<'a, T> = (&'a Arc<RouteEntry<T>>, Vec<(String, String)>);

/// 单桶匹配请求上下文参数。
#[derive(Clone, Copy)]
struct MatchRequest<'a> {
    path: &'a str,
    method: &'a str,
    method_bit: Option<u16>,
    need_params: bool,
    skip_host_check: bool,
    best_order: i32,
}

/// 在单个 `HostBucket<T>` 中匹配最优路由（小规模走免分片紧凑快路径，大规模走前缀分片 + `min_order` 剪枝）。
fn match_in_bucket<'a, T, H>(
    bucket: &'a HostBucket<T>,
    req: MatchRequest<'_>,
    headers: &H,
    query: &ParsedQuery<'_>,
) -> Option<BucketMatch<'a, T>>
where
    H: HeaderLookup + ?Sized,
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
                    match_in_leaf(leaf, MatchRequest { best_order, ..req }, headers, query)
                {
                    best_order = hit.0.route.order;
                    best = Some(hit);
                }
            }
        }
        HostBucket::Sharded { .. } => {
            for shard_opt in request_lookup_shards(req.path) {
                let Some(shard_key) = shard_opt else {
                    break;
                };
                let Some(leaf) = bucket.leaf_for_shard(shard_key) else {
                    continue;
                };
                if leaf.min_order >= best_order {
                    continue;
                }
                if let Some(hit) =
                    match_in_leaf(leaf, MatchRequest { best_order, ..req }, headers, query)
                {
                    best_order = hit.0.route.order;
                    best = Some(hit);
                }
            }
        }
    }

    best
}

/// 在单个分片叶子桶 [`LeafBucket<T>`] 内依次执行树内检索与回退链评估。
fn match_in_leaf<'a, T, H>(
    leaf: &'a LeafBucket<T>,
    mut req: MatchRequest<'_>,
    headers: &H,
    query: &ParsedQuery<'_>,
) -> Option<BucketMatch<'a, T>>
where
    H: HeaderLookup + ?Sized,
{
    let tree_hit = match_in_tree(leaf, req, headers, query);
    if leaf.fallbacks.is_empty() {
        return tree_hit;
    }
    if let Some(hit) = &tree_hit {
        req.best_order = hit.0.route.order;
    }
    match_in_fallbacks(leaf, req, headers, query).or(tree_hit)
}

/// 在 `matchit` 树中检索首个通过断言且 order 最优的候选路由。
fn match_in_tree<'a, T, H>(
    leaf: &'a LeafBucket<T>,
    req: MatchRequest<'_>,
    headers: &H,
    query: &ParsedQuery<'_>,
) -> Option<BucketMatch<'a, T>>
where
    H: HeaderLookup + ?Sized,
{
    let matched = leaf.router.at(req.path).ok()?;
    for entry in matched.value.routes.iter() {
        if entry.route.order >= req.best_order {
            break;
        }
        if route_matches(&entry.route, &req, headers, query) {
            let params = collect_params(matched.params.iter(), req.need_params);
            return Some((entry, params));
        }
    }
    None
}

/// 评估树外冲突路由回退链，仅在首段前缀匹配且 `min_order` 更优时进入路径约束匹配。
fn match_in_fallbacks<'a, T, H>(
    leaf: &'a LeafBucket<T>,
    req: MatchRequest<'_>,
    headers: &H,
    query: &ParsedQuery<'_>,
) -> Option<BucketMatch<'a, T>>
where
    H: HeaderLookup + ?Sized,
{
    let mut local_best: Option<BucketMatch<'a, T>> = None;
    let mut local_best_order = req.best_order;
    let req_first = first_non_empty_segment(req.path);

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

        let prefix_possible = match entry.first_segment.as_ref() {
            None => true,
            Some(seg) => req_first == Some(seg.as_ref()),
        };
        if !prefix_possible {
            continue;
        }

        let Some(params) = match_fallback_path(req.path, &entry.pattern, req.need_params) else {
            continue;
        };

        for route_entry in entry.chain.routes.iter() {
            if route_entry.route.order >= local_best_order {
                break;
            }
            if route_matches(&route_entry.route, &req, headers, query) {
                local_best_order = route_entry.route.order;
                local_best = Some((route_entry, params));
                break;
            }
        }
    }

    local_best
}

/// 评估单条路由的断言谓词，复用同一份只读头视图与惰性 Query 解析器。
fn route_matches<H>(
    route: &Route,
    req: &MatchRequest<'_>,
    headers: &H,
    query: &ParsedQuery<'_>,
) -> bool
where
    H: HeaderLookup + ?Sized,
{
    if !route.matches_predicates_borrowed_ext(
        req.method_bit,
        req.method,
        headers,
        |q_name, check| query.matches(q_name, check),
        req.skip_host_check,
    ) {
        return false;
    }

    // 5. CEL 风格复杂路由表达式断言（仅当路由配置了 predicates.expr 时按需执行，零热路径开销）
    if let Some(expr) = &route.predicates.expr {
        let expr_ctx = RouterExprCtx {
            method: req.method,
            path: req.path,
            route,
            headers,
            query,
        };
        if !expr.matches(&expr_ctx) {
            return false;
        }
    }

    true
}

/// 路由匹配阶段的只读 [`galax_model::ExprContext`] 视图。
///
/// 复用编译期预解析的 `HeaderName` 表与只读 [`HeaderLookup`]，所有单值查询与双动态头比较
/// 均直接零拷贝借用，彻底摆脱 `RefCell` 与回调重入约束。
struct RouterExprCtx<'a, 'q, H: ?Sized> {
    method: &'a str,
    path: &'a str,
    route: &'a Route,
    headers: &'a H,
    query: &'a ParsedQuery<'q>,
}

impl<H> galax_model::ExprContext for RouterExprCtx<'_, '_, H>
where
    H: HeaderLookup + ?Sized,
{
    fn method(&self) -> &str {
        self.method
    }

    fn path(&self) -> &str {
        self.path
    }

    fn host(&self) -> std::borrow::Cow<'_, str> {
        self.headers
            .first_header(&HOST)
            .map(std::borrow::Cow::Borrowed)
            .unwrap_or(std::borrow::Cow::Borrowed(""))
    }

    fn header(&self, lower_name: &str) -> std::borrow::Cow<'_, str> {
        self.route
            .expr_header_name(lower_name)
            .and_then(|name| self.headers.first_header(name))
            .map(std::borrow::Cow::Borrowed)
            .unwrap_or(std::borrow::Cow::Borrowed(""))
    }

    fn query(&self, name: &str) -> std::borrow::Cow<'_, str> {
        self.query
            .first_value(name)
            .unwrap_or(std::borrow::Cow::Borrowed(""))
    }
}

/// 将 `matchit` 路径参数迭代器转换为拥有的参数对列表。
fn collect_params<'k, 'v, I>(params: I, need_params: bool) -> Vec<(String, String)>
where
    I: Iterator<Item = (&'k str, &'v str)>,
{
    if !need_params {
        return Vec::new();
    }
    let (lower, _) = params.size_hint();
    let mut collected = Vec::with_capacity(lower);
    for (key, value) in params {
        collected.push((key.to_string(), value.to_string()));
    }
    collected
}

/// 请求侧规范化 Host 集合：常规单 Host 走栈缓冲区零堆分配，异常多值/超长时退化堆向量。
struct RequestHosts {
    stack_buf: [u8; 255],
    stack_len: Option<usize>,
    overflow: Vec<String>,
}

impl RequestHosts {
    /// 追加一个规范化后的 Host：首个可入栈的 Host 写入栈缓冲，其余退化到堆向量。
    fn push(&mut self, raw_host: &str) {
        let norm = normalize_host(raw_host);
        if self.stack_len.is_none()
            && self.overflow.is_empty()
            && norm.len() <= self.stack_buf.len()
        {
            let len = norm.len();
            self.stack_buf[..len].copy_from_slice(norm.as_bytes());
            self.stack_buf[..len].make_ascii_lowercase();
            self.stack_len = Some(len);
        } else {
            if let Some(prev_len) = self.stack_len.take() {
                let prev = std::str::from_utf8(&self.stack_buf[..prev_len]).unwrap_or_default();
                self.overflow.push(prev.to_string());
            }
            self.overflow.push(norm.to_ascii_lowercase());
        }
    }

    fn collect<H: HeaderLookup + ?Sized>(headers: &H) -> Self {
        let mut hosts = Self {
            stack_buf: [0u8; 255],
            stack_len: None,
            overflow: Vec::new(),
        };
        headers.for_each_header(&HOST, &mut |raw_host| {
            hosts.push(raw_host);
            true
        });
        hosts
    }

    fn for_each(&self, mut visit: impl FnMut(&str)) {
        if let Some(len) = self.stack_len {
            let host_key = std::str::from_utf8(&self.stack_buf[..len]).unwrap_or_default();
            visit(host_key);
        } else {
            for host_key in &self.overflow {
                visit(host_key);
            }
        }
    }
}

/// 单次匹配请求的不可变输入参数。
#[derive(Clone, Copy)]
struct RequestMeta<'a> {
    path: &'a str,
    method: &'a str,
    method_bit: Option<u16>,
    need_params: bool,
}

/// 跨 Host 桶匹配上下文，聚合惰性 Query 解析器、只读头查询视图与当前全局最优结果。
struct RequestMatcher<'r, 'p, 'q, 'h, T, H: ?Sized> {
    registry: &'r RouteRegistry<T>,
    request: RequestMeta<'p>,
    headers: &'h H,
    query: ParsedQuery<'q>,
    best: Option<BucketMatch<'r, T>>,
    best_order: i32,
}

impl<'r, 'p, 'q, 'h, T, H> RequestMatcher<'r, 'p, 'q, 'h, T, H>
where
    H: HeaderLookup + ?Sized,
{
    fn new(
        registry: &'r RouteRegistry<T>,
        request: RequestMeta<'p>,
        query_str: Option<&'q str>,
        headers: &'h H,
    ) -> Self {
        Self {
            registry,
            request,
            headers,
            query: ParsedQuery::new(query_str),
            best: None,
            best_order: i32::MAX,
        }
    }

    fn match_bucket(&mut self, bucket: &'r HostBucket<T>, skip_host_check: bool) {
        let req = MatchRequest {
            path: self.request.path,
            method: self.request.method,
            method_bit: self.request.method_bit,
            need_params: self.request.need_params,
            skip_host_check,
            best_order: self.best_order,
        };
        if let Some(hit) = match_in_bucket(bucket, req, self.headers, &self.query) {
            self.best_order = hit.0.route.order;
            self.best = Some(hit);
        }
    }

    fn match_host_key(&mut self, host_key: &str) {
        let registry = self.registry;
        if let Some(bucket) = registry.exact_buckets.get(host_key) {
            self.match_bucket(bucket, true);
        }
        if !registry.wildcard_buckets.is_empty()
            && let Some(dot_pos) = host_key.find('.')
            && dot_pos > 0
        {
            let suffix = &host_key[dot_pos + 1..];
            if let Some(bucket) = registry.wildcard_buckets.get(suffix) {
                self.match_bucket(bucket, true);
            }
        }
    }

    fn search_hosts(&mut self) {
        let hosts = RequestHosts::collect(self.headers);
        hosts.for_each(|host_key| self.match_host_key(host_key));
    }

    fn search_global(&mut self) {
        let registry = self.registry;
        let bucket = &registry.global_bucket;
        if bucket.min_order() < self.best_order {
            self.match_bucket(bucket, false);
        }
    }
}

/// 在多级 Host 分桶索引中检索全局最优（最小 `order`）匹配路由。
///
/// 常规单 Host 请求使用栈上 255 字节缓冲区完成小写化与规范化，实现全路径零堆分配；
/// 仅在超长 Host 或多 `Host` 头时按需退化为临时堆向量。
pub(super) fn match_across_buckets<'a, T, H>(
    registry: &'a RouteRegistry<T>,
    path: &str,
    method: &str,
    query_str: Option<&str>,
    headers: &H,
    need_params: bool,
) -> Option<BucketMatch<'a, T>>
where
    H: HeaderLookup + ?Sized,
{
    let method_bit = MethodMask::method_bit(method);
    let mut matcher = RequestMatcher::new(
        registry,
        RequestMeta {
            path,
            method,
            method_bit,
            need_params,
        },
        query_str,
        headers,
    );

    if !registry.exact_buckets.is_empty() || !registry.wildcard_buckets.is_empty() {
        matcher.search_hosts();
    }
    matcher.search_global();
    matcher.best
}

#[cfg(test)]
mod expr_tests {
    use crate::RouteRegistry;
    use galax_model::{ExprSpec, Predicates, RouteDefinition};
    use http::{HeaderMap, HeaderValue};

    #[test]
    fn route_predicates_expr_matches_complex_header_or_query_logic() {
        let mut canary_def = RouteDefinition::new("r-canary", "lb://order-canary");
        canary_def.order = 0;
        canary_def.predicates = Predicates {
            path: Some(vec!["/api/**".to_string()]),
            expr: Some(
                ExprSpec::new(
                    r#"request.header["X-Env"] == "canary" || request.query["beta"] == "1""#,
                )
                .expect("合法路由表达式"),
            ),
            ..Default::default()
        };

        let mut stable_def = RouteDefinition::new("r-stable", "lb://order-stable");
        stable_def.order = 10;
        stable_def.predicates = Predicates {
            path: Some(vec!["/api/**".to_string()]),
            ..Default::default()
        };

        let reg = RouteRegistry::new(vec![canary_def, stable_def]).expect("构建路由表");

        // 1. 携带 beta=1 命中灰度路由
        let empty_headers = HeaderMap::new();
        let m1 = reg
            .match_route("/api/orders", "GET", Some("beta=1"), |name| {
                empty_headers.get(name).and_then(|v| v.to_str().ok())
            })
            .expect("应命中路由");
        assert_eq!(m1.0.id.as_ref(), "r-canary");

        // 2. 携带 X-Env: canary 命中灰度路由
        let mut canary_headers = HeaderMap::new();
        canary_headers.insert("x-env", HeaderValue::from_static("canary"));
        let m2 = reg
            .match_route("/api/orders", "GET", None, |name| {
                canary_headers.get(name).and_then(|v| v.to_str().ok())
            })
            .expect("应命中路由");
        assert_eq!(m2.0.id.as_ref(), "r-canary");

        // 3. 普通请求落入稳定路由
        let m3 = reg
            .match_route("/api/orders", "GET", None, |name| {
                empty_headers.get(name).and_then(|v| v.to_str().ok())
            })
            .expect("应命中路由");
        assert_eq!(m3.0.id.as_ref(), "r-stable");
    }

    #[test]
    fn route_predicates_expr_supports_dynamic_header_to_header_comparison() {
        let mut def = RouteDefinition::new("r-same-tenant", "lb://tenant-svc");
        def.predicates = Predicates {
            path: Some(vec!["/t/**".to_string()]),
            expr: Some(
                ExprSpec::new(r#"request.header["X-Tenant"] == request.header["X-Target-Tenant"]"#)
                    .expect("双动态头比较表达式合法"),
            ),
            ..Default::default()
        };
        let reg = RouteRegistry::new(vec![def]).expect("构建路由表");

        let mut headers = HeaderMap::new();
        headers.insert("x-tenant", HeaderValue::from_static("acme"));
        headers.insert("x-target-tenant", HeaderValue::from_static("acme"));
        assert!(
            reg.match_route("/t/1", "GET", None, |name| {
                headers.get(name).and_then(|v| v.to_str().ok())
            })
            .is_some()
        );
    }
}
