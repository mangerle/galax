use crate::route::Route;
use galax_common::RouteDefinition;
use matchit::Router as MatchitRouter;
use std::collections::HashMap;
use std::sync::Arc;

/// 路由匹配成功的结果元组：匹配到的运行时路由引用 + 解析出的路径参数对列表
pub type RouteMatch<'a> = (&'a Arc<Route>, Vec<(String, String)>);

/// 挂载在 Radix Tree 节点的候选路由链
#[derive(Clone, Debug)]
pub struct RouteChain {
    /// 候选路由列表，按 Order 升序 (数值越小越优先) 排序
    pub routes: Vec<Arc<Route>>,
}

pub struct RouteRegistry {
    // 运行时路由为不可变配置，以 Arc 共享避免每请求深拷贝 predicates/plugins 等字段。
    routes: HashMap<String, Arc<Route>>,
    /// 基于 matchit 的路由检索树，值存储的是候选路由链 RouteChain
    router: MatchitRouter<RouteChain>,
    /// 回退匹配链:与树注册冲突(参数段 vs catch-all)或裸前缀注册冲突的路由链转入,
    /// 树未命中时按最小 order 升序评估,避免单条冲突导致整表构建失败。
    fallbacks: Vec<FallbackEntry>,
}

/// 回退链条目。
///
/// 树外的冲突路由没有 matchit 路径校验,评估时必须用 [`matches_fallback_path`]
/// 对每条模式做路径约束,否则任意路径的请求都可能命中回退路由并被错误转发。
struct FallbackEntry {
    /// 该条目的路径模式列表(matchit 格式化后,如 `/user/{id}`、`/user/{*path}`),
    /// 评估时按 OR 语义做路径约束;路径参数由 [`matches_fallback_path`] 同步收集。
    paths: Vec<String>,
    chain: RouteChain,
}

impl RouteRegistry {
    /// 根据一组路由定义构建注册中心。
    pub fn new(definitions: Vec<RouteDefinition>) -> anyhow::Result<Self> {
        let mut routes = HashMap::new();
        // 临时 HashMap: formatted_path -> Vec<Arc<Route>>
        let mut path_to_routes: HashMap<String, Vec<Arc<Route>>> = HashMap::new();

        for def in definitions {
            let route_id = def.id.clone();
            // 重复 id:拒绝静默覆盖(否则插件缓存/指标按 map 归并,树中却两条并存,
            // 行为与配置不符)。配置层校验遗漏时这里显式告警并跳过重复项。
            if routes.contains_key(&route_id) {
                log::warn!("路由 id [{}] 重复定义,已忽略后出现的定义", route_id);
                continue;
            }
            let route = Arc::new(Route::from(def));

            // 寻找路由中的 Path 断言并注册到 matchit 树中。
            // 多条 Path 之间为 OR:每条模式都注册,命中任一即匹配该路由。
            let mut path_registered = false;
            if let Some(paths) = &route.predicates.path {
                for path_pattern in paths {
                    // matchit 要求的路径格式必须以 '/' 开头。
                    let formatted_pattern = format_matchit_path(path_pattern);
                    // 非末尾通配校验:模式中间的 * / **(如 /a/**/b、/user/**/)
                    // 会被 matchit 按字面量注册,路由永不匹配——静默死路由,
                    // 与 id 冲突/缺路径同级,必须显式告警而非无声吞掉。
                    if !validate_wildcard_placement(path_pattern) {
                        log::warn!(
                            "路由 [{}] 的路径模式 [{}] 含非末尾通配符,将按字面量注册,不会匹配任何请求",
                            route_id,
                            path_pattern
                        );
                    }
                    log::info!(
                        "正在向路由匹配树注册路径: {} -> 路由 ID: {}, Order: {}",
                        formatted_pattern,
                        route_id,
                        route.order
                    );
                    path_to_routes
                        .entry(formatted_pattern)
                        .or_default()
                        .push(route.clone());
                    path_registered = true;
                }
            }

            // 路由必须配置 path 断言,否则构建阶段直接报错,不做静默兜底。
            if !path_registered {
                anyhow::bail!(
                    "路由 [{}] 未配置 path 断言——至少需要指定一条路径模式",
                    route_id
                );
            }

            routes.insert(route_id, route);
        }

        let mut router = MatchitRouter::new();
        let mut fallbacks: Vec<FallbackEntry> = Vec::new();
        // catch-all 模式最后插入:matchit 同层互斥(先注册者获胜),参数段/静态路由
        // 更具体,应优先注册进树;冲突的 catch-all 转入回退链。同时消除 HashMap
        // 迭代序不确定性导致的注册顺序漂移。
        let mut path_entries: Vec<(String, Vec<Arc<Route>>)> = path_to_routes.into_iter().collect();
        // 主键:catch-all 最后(catch-all 更宽泛,后注册入树使更具体的参数/静态
        // 路由优先);次键:模式串字典序——旧实现仅按 catch-all 布尔排序,稳定
        // 排序保留 HashMap 迭代序,冲突参数路由(如 /user/{id} vs /user/{name})
        // 的树/回退分配跨重启漂移,运行行为难以复现与推理。
        path_entries.sort_by(|(a, _), (b, _)| {
            a.ends_with("{*path}")
                .cmp(&b.ends_with("{*path}"))
                .then_with(|| a.cmp(b))
        });
        for (path, mut chain_routes) in path_entries {
            // order 越小越优先匹配
            chain_routes.sort_by_key(|r| r.order);
            let chain = RouteChain {
                routes: chain_routes,
            };
            match router.insert(&path, chain.clone()) {
                Ok(()) => {
                    // catch-all 模式补注册裸前缀路径:matchit 的 {*path} 不匹配空段,
                    // /api/** 必须同时匹配 /api 与 /api/(含服务发现兜底路由 /{svc}/**)。
                    if let Some(bare) = catch_all_bare_prefix(&path) {
                        let candidates = if bare == "/" {
                            vec![bare.clone()]
                        } else {
                            vec![bare.clone(), format!("{bare}/")]
                        };
                        for bare_path in candidates {
                            if router.insert(&bare_path, chain.clone()).is_err() {
                                // 与已有精确路由冲突:转入回退链,按 order 竞争。
                                // 路径约束沿用原 catch-all 模式(/api/{*path} 覆盖 /api 与 /api/)。
                                // 两个裸前缀候选(/api 与 /api/)都冲突时,同一条链会
                                // 被推两次 paths 完全相同的条目,请求每次落到回退链
                                // 都把同一链重复评估一遍——按路径去重。
                                let duplicate = fallbacks.iter().any(|f| {
                                    f.paths.len() == 1
                                        && f.paths.first().is_some_and(|p| p == &path)
                                });
                                if !duplicate {
                                    fallbacks.push(FallbackEntry {
                                        paths: vec![path.clone()],
                                        chain: chain.clone(),
                                    });
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    // 参数段与 catch-all 冲突(matchit 同层互斥,先注册者获胜):
                    // 冲突方转入回退链而非令整表构建失败,保证配置热更新不被整体拒绝。
                    log::warn!(
                        "路径 [{}] 与已注册路由冲突,转入回退匹配链(order 竞争)",
                        path
                    );
                    fallbacks.push(FallbackEntry {
                        paths: vec![path.clone()],
                        chain,
                    });
                }
            }
        }
        // 回退链按最小 order 升序:数值越小越优先。
        // RouteChain.routes 恒非空(链仅由至少注册了一条路径的路由构建,
        // 见上方 path_to_routes 的构建路径),expect 仅表达该不变量——
        // 空链在此 panic 说明构建逻辑被破坏,属不可恢复的编程错误,
        // 不应以 unwrap_or(0) 的静默兜底掩盖。
        fallbacks.sort_by_key(|f| {
            f.chain
                .routes
                .iter()
                .map(|r| r.order)
                .min()
                .expect("RouteChain.routes 恒非空:链仅由注册了路径的路由构建")
        });

        Ok(Self {
            routes,
            router,
            fallbacks,
        })
    }

    /// 匹配请求。
    ///
    /// # 性能设计说明
    /// 为了避免在高并发环境下每次请求路由匹配时都去遍历与克隆整个 HTTP 头部并构建 HashMap，
    /// 本函数采用闭包（get_header）的形式实现【零拷贝与按需延迟获取】。
    /// 只有在当前候选路由明确配置了 Header 断言时，才会触发闭包去提取特定的请求头；
    /// 当配置了 Query 断言时，才会延迟零分配解析 query_str，从而消除了绝大多数普通路由和 404 场景下的无谓堆分配。
    pub fn match_route<'a, F>(
        &self,
        path: &str,
        method: &str,
        query_str: Option<&'a str>,
        mut get_header: F,
    ) -> Option<RouteMatch<'_>>
    where
        F: FnMut(&str) -> Option<&'a str>,
    {
        // query 惰性解析缓存:首个 query 谓词求值时把 query_str 解析为一次
        // HashMap,树链与回退链内全部路由复用同一份解析结果。旧实现每个
        // query 谓词都从零 split('&') 全表扫描 + percent_decode 分配,
        // N 条候选路由 × M 个 query 键 = N×M 次解析与堆分配;有 query 断言
        // 的路由只是少数,大多数请求根本不触发解析(缓存保持 None)。
        let query_cache: std::cell::RefCell<Option<HashMap<String, String>>> =
            std::cell::RefCell::new(None);

        // 1. 首选在 matchit 树中进行路径检索，获取候选路由链
        let matched = self.router.at(path).ok();

        // 2. 按 order 顺序遍历候选路由链，短路校验断言
        if let Some(matched) = matched {
            for route in &matched.value.routes {
                let is_matched = route.matches_predicates(method, &mut get_header, |q_name| {
                    let mut cache = query_cache.borrow_mut();
                    if cache.is_none() {
                        *cache = query_str.map(parse_query_params);
                    }
                    cache.as_ref().and_then(|m| m.get(q_name).cloned())
                });

                if is_matched {
                    // 提取 matchit 的路径参数
                    let mut params = Vec::with_capacity(matched.params.len());
                    for (k, v) in matched.params.iter() {
                        params.push((k.to_string(), v.to_string()));
                    }
                    return Some((route, params));
                }
            }
        }

        // 3. 树未命中(裸前缀/与参数段冲突的 catch-all),或树命中但候选链断言
        //    全部失败(如 GET 路由与 POST 路由分属不同路径模式)时,回溯评估回退链,
        //    按最小 order 升序,首个断言命中的路由胜出。避免谓词不匹配直接 404 不回
        //    落到 catch-all 链。
        //
        //    树外的冲突路由没有 matchit 路径校验,这里必须先做路径模式约束:
        //    matches_predicates 只校验 method/header/host/query,不做路径约束,
        //    否则任意路径的请求都会命中回退路由,被静默转发到错误上游。
        for entry in &self.fallbacks {
            // 路径模式约束先做**无分配**预检(仅判定命中,不收集参数):
            // 谓词全部失败的回退条目不再白白分配路径参数 Vec 与模式段
            // (旧实现先 matches_fallback_path 收集参数,谓词失败即丢弃)。
            // 多模式 OR 语义取首个命中的模式,参数收集延后到路由命中时
            // 用同一模式执行,结果与预检一致。
            let Some(pattern) = entry
                .paths
                .iter()
                .find(|p| matches_fallback_path_constrained(path, p))
            else {
                continue;
            };
            for route in &entry.chain.routes {
                let is_matched = route.matches_predicates(method, &mut get_header, |q_name| {
                    let mut cache = query_cache.borrow_mut();
                    if cache.is_none() {
                        *cache = query_str.map(parse_query_params);
                    }
                    cache.as_ref().and_then(|m| m.get(q_name).cloned())
                });

                if is_matched {
                    // 命中才收集路径参数(参数段值与 {*path} 值);预检已确认
                    // 命中,unwrap_or_default 仅为防御(不可达分支)。
                    let params = matches_fallback_path(path, pattern).unwrap_or_default();
                    return Some((route, params));
                }
            }
        }

        None
    }

    /// 获取所有的路由列表。
    pub fn routes(&self) -> &HashMap<String, Arc<Route>> {
        &self.routes
    }
}

/// 回退链路径模式匹配:判断请求路径是否落在某条 matchit 风格模式的范围内,
/// 命中时同步收集路径参数(参数段的值与 catch-all 的 `{*path}` 值)。
///
/// 返回 `None` 表示不匹配;`Some(params)` 表示命中,params 为 `(参数名, 值)` 列表
/// (无参数模式为空列表)。树外的冲突路由没有 matchit 校验,此函数同时承担
/// 路径约束与参数提取,否则命中回退链的参数路由会丢失 `{id}` 等参数值:
/// - `{*path}` 结尾 → catch-all:前缀(可能含参数段,如 `/orgs/{org}/{*path}`)段级匹配,
///   参数段值写入结果,剩余路径以 `/` 拼接为 `path` 参数
/// - 含 `{param}` → 参数模式:段数一致且静态段逐一相等,参数段值写入结果
/// - 其余 → 静态精确匹配,无参数
///
/// 谓词预检用无分配的 [`matches_fallback_path_constrained`] 先判定命中,
/// 仅当路由谓词实际命中时才调用本函数收集参数。
fn matches_fallback_path(path: &str, pattern: &str) -> Option<Vec<(String, String)>> {
    if let Some(rest) = pattern.strip_suffix("{*path}") {
        let rest = rest.trim_end_matches('/');
        if rest.is_empty() {
            // 根级 catch-all:整个路径(去前导 /)即为 {*path} 参数
            return Some(vec![(
                "path".to_string(),
                path.trim_start_matches('/').to_string(),
            )]);
        }
        // rest 可能含参数段(如 /orgs/{org}/{*path}):按段匹配,静态段字面比较、
        // 参数段通配并收集值;前缀匹配通过后剩余路径任意(catch-all 语义)。
        let rest_segs: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        let path_segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if path_segs.len() < rest_segs.len() {
            return None;
        }
        let mut params = Vec::with_capacity(rest_segs.len() + 1);
        for (p, a) in rest_segs.iter().zip(path_segs.iter()) {
            if p.starts_with('{') && p.ends_with('}') {
                params.push((p[1..p.len() - 1].to_string(), a.to_string()));
            } else if p != a {
                return None;
            }
        }
        // {*path} 值取已匹配前缀之后的**原始剩余字节**(保留空段与尾斜杠):
        // 旧实现按滤空段后 join,`/user/123/` 得 "123"、`/user/a//b/` 得 "a/b",
        // 而 matchit 树内同名 catch-all 得 "123/" 与 "a//b/"——同一条路由在
        // 树内与回退链命中的参数值分叉,下游按 path 重建路径时行为不一致。
        params.push((
            "path".to_string(),
            catch_all_raw_remainder(path, rest_segs.len()),
        ));
        Some(params)
    } else if pattern.contains('{') {
        // 参数段模式按「原始段」(含空段)严格对齐段数,与 matchit 树语义一致:
        // `/user/{id}` 只匹配 `/user/123`,不匹配 `/user/123/`(尾空段)或
        // `/user//123`(中空段)。旧实现两侧滤空段后比段数,`/user/{id}` 会误
        // 匹配 `/user/123/` 等;一条冲突路由把本路由挤进回退链后,同一请求的
        // 命中结果与树内分叉(树内 404、回退链却命中),添加无关路由改变既有
        // 行为。此处与 tree 对齐,不做滤空段放宽。
        let pat_segs: Vec<&str> = pattern.split('/').collect();
        let path_segs: Vec<&str> = path.split('/').collect();
        if pat_segs.len() != path_segs.len() {
            return None;
        }
        let mut params = Vec::new();
        for (p, a) in pat_segs.iter().zip(path_segs.iter()) {
            if p.starts_with('{') && p.ends_with('}') {
                params.push((p[1..p.len() - 1].to_string(), a.to_string()));
            } else if p != a {
                return None;
            }
        }
        Some(params)
    } else if path == pattern {
        Some(Vec::new())
    } else {
        None
    }
}

/// 提取 catch-all 前缀匹配后的原始剩余字节作为 `{*path}` 值。
///
/// `consumed_segments` 为前缀中已消费的非空段数(含参数段);从原始路径的
/// 第 `consumed_segments` 个非空段结束位置(含其后的 '/')起,剩余字节原样
/// 返回——空段(`/a//b/`)与尾斜杠(`/123/`)均保留,与 matchit 树内 catch-all
/// 的参数取值语义一致(见 [`matches_fallback_path`])。偏移量按字节计算,
/// '/' 为单字节 ASCII,切分点恒为字符边界。
fn catch_all_raw_remainder(path: &str, consumed_segments: usize) -> String {
    let bytes = path.as_bytes();
    let mut nonempty = 0usize;
    let mut pos = 0usize;
    while pos < bytes.len() {
        let seg_end = bytes[pos..]
            .iter()
            .position(|&b| b == b'/')
            .map(|p| pos + p)
            .unwrap_or(bytes.len());
        if seg_end > pos {
            nonempty += 1;
            if nonempty == consumed_segments {
                let after = if seg_end < bytes.len() {
                    seg_end + 1 // 跳过该段尾随的 '/'
                } else {
                    seg_end
                };
                return path[after..].to_string();
            }
        }
        pos = seg_end + 1;
    }
    // 防御分支:非空段不足 consumed_segments(调用方已校验段数,理论不可达)
    String::new()
}

/// 回退链路径模式约束的**无分配**判定版:仅返回是否命中,不收集路径参数。
///
/// 与 [`matches_fallback_path`] 的判定逻辑严格一致(同一套模式语义),
/// 但全程使用迭代器,不分配参数 Vec 与模式段 Vec——谓词预检路径上
/// 命中即提前返回,未命中零堆分配。判定语义:
/// - `{*path}` 结尾 → 前缀(可能含参数段)段级匹配,剩余路径任意
/// - 含 `{param}` → 段数一致且静态段逐一相等
/// - 其余 → 静态精确匹配
fn matches_fallback_path_constrained(path: &str, pattern: &str) -> bool {
    let mut path_segs = path.split('/').filter(|s| !s.is_empty());
    if let Some(rest) = pattern.strip_suffix("{*path}") {
        let rest = rest.trim_end_matches('/');
        if rest.is_empty() {
            // 根级 catch-all:匹配任意路径
            return true;
        }
        for p in rest.split('/').filter(|s| !s.is_empty()) {
            let Some(seg) = path_segs.next() else {
                return false; // 路径段数不足前缀长度
            };
            let wildcard = p.starts_with('{') && p.ends_with('}');
            if !wildcard && p != seg {
                return false;
            }
        }
        true // 前缀通过后剩余路径任意(catch-all 语义)
    } else if pattern.contains('{') {
        // 参数段模式:与 matches_fallback_path 严格对齐(见其注释),按原始段
        // (含空段)对齐段数,`/user/123/` 不命中 `/user/{id}`——path 用独立的
        // 原始 split,不占用上方 catch-all 分支的滤空段迭代器。
        let mut pat_segs = pattern.split('/');
        for seg in path.split('/') {
            let Some(p) = pat_segs.next() else {
                return false; // 路径段多于模式段
            };
            let wildcard = p.starts_with('{') && p.ends_with('}');
            if !wildcard && p != seg {
                return false;
            }
        }
        // 段数必须完全一致:模式还有剩余段则不命中
        pat_segs.next().is_none()
    } else {
        path == pattern
    }
}

/// 提取 catch-all 模式的裸前缀:如 `/api/{*path}` -> `/api`,根级 `/{*path}` -> `/`。
fn catch_all_bare_prefix(pattern: &str) -> Option<String> {
    let p = pattern.strip_suffix("{*path}")?;
    let p = p.trim_end_matches('/');
    if p.is_empty() {
        Some("/".to_string())
    } else {
        Some(p.to_string())
    }
}

/// 格式化路径，使之与 matchit 兼容。
/// - `"/api/**"` 转换为多段 catch-all `"/api/{*path}"`(匹配任意层级)
/// - `"/api/*"` 转换为单段参数 `"/api/{seg}"`(仅匹配单段,与 Spring 语义一致,
///   不再与 `/**` 折叠为同一 catch-all)
fn format_matchit_path(pattern: &str) -> String {
    let mut p = pattern.to_string();
    if !p.starts_with('/') {
        p.insert(0, '/');
    }
    // 前缀分段裁剪:rest 为空(裸 /** 或 /*)时返回 None,调用方直接产出
    // 根级 catch-all;否则 trim 尾斜杠后拼上通配段。
    let prefix = |rest: &str| -> Option<String> {
        let rest = rest.trim_end_matches('/');
        if rest.is_empty() {
            None
        } else {
            Some(rest.to_string())
        }
    };
    if let Some(rest) = p.strip_suffix("/**") {
        return match prefix(rest) {
            // 裸 "/**":旧实现 base("") 返回 "/" 再拼出 "//{*path}"(双斜杠),
            // 仅匹配以 "//" 开头的路径,正常路径全部 404——根级 catch-all 直接
            // 产出 "/{*path}"。
            None => "/{*path}".to_string(),
            Some(prefix) => format!("{prefix}/{{*path}}"),
        };
    }
    if let Some(rest) = p.strip_suffix("/*") {
        return match prefix(rest) {
            None => "/{seg}".to_string(),
            Some(prefix) => format!("{prefix}/{{seg}}"),
        };
    }
    p
}

/// 校验路径模式中的裸通配符(花括号外)只能出现在末尾段(/** 或 /*)。
///
/// matchit 只识别 `{param}`/`{*param}` 与末尾段的 `*` 语义;模式中间的
/// `*`/`**`(如 `/a/**/b`、`/user/**/`)会被按字面量注册,路由永不匹配。
/// 返回 false 时调用方应显式告警,避免静默死路由。
fn validate_wildcard_placement(pattern: &str) -> bool {
    let mut in_param = false;
    let bytes = pattern.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'{' => in_param = true,
            b'}' => in_param = false,
            // 裸 * 合法仅当其后缀全为 *(即位于末尾 /** 或 /* 段)
            b'*' if !in_param && bytes[i..].iter().any(|&x| x != b'*') => return false,
            _ => {}
        }
    }
    true
}

/// 把 query 字符串 (例如 "foo=bar&env=gray") 解析为 key → value 映射,
/// 供单个请求内的全部 query 谓词复用(见 `match_route` 的惰性缓存)。
///
/// 语义与旧 `parse_query_param` 逐谓词扫描完全一致:
/// - key 保持原始字节与配置 key 比较(不做解码),重复 key 取首个值;
/// - value 做 URL 解码 (`+` -> 空格, `%xx` -> 字节),使 `Exact("a b")`
///   能匹配 `?x=a+b`, `Exact("你好")` 能匹配 `?x=%E4%BD%A0%E5%A5%BD`;
/// - 无 `=` 的裸对 (如 `?flag`) 值为空串。
fn parse_query_params(query_str: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query_str.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        // or_insert_with 保留首个值(与旧实现「返回第一个匹配对」一致)
        map.entry(k.to_string())
            .or_insert_with(|| galax_common::url_util::percent_decode(v));
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_common::{HeaderMatch, Predicates, RegexSpec};

    #[test]
    fn test_route_matching_with_order_and_predicates() {
        let mut def1 = RouteDefinition::new("user-service-prod", "lb://user-service");
        def1.order = 10;
        def1.predicates = Predicates {
            path: Some(vec!["/user/**".to_string()]),
            method: Some(vec!["GET".to_string()]),
            ..Default::default()
        };

        let mut def2 = RouteDefinition::new("user-service-gray", "lb://user-service-gray");
        def2.order = -10; // 数值越小越优先
        def2.predicates = Predicates {
            path: Some(vec!["/user/**".to_string()]),
            method: Some(vec!["GET".to_string()]),
            header: Some(HashMap::from([(
                "X-Env".to_string(),
                HeaderMatch::Exact("gray".to_string()),
            )])),
            query: Some(HashMap::from([(
                "version".to_string(),
                HeaderMatch::Exact("v2".to_string()),
            )])),
            ..Default::default()
        };

        let registry = RouteRegistry::new(vec![def1, def2]).unwrap();

        // 包含 X-Env=gray 与 version=v2 的请求，应该被 order: -10 的灰度路由命中
        let headers = HashMap::from([("X-Env".to_string(), "gray".to_string())]);
        let matched = registry.match_route(
            "/user/profile/info",
            "GET",
            Some("version=v2&debug=true"),
            |n| headers.get(n).map(|s| s.as_str()),
        );
        assert!(matched.is_some());
        let (route, _) = matched.unwrap();
        assert_eq!(route.id, "user-service-gray");

        // 不包含灰度 Header/Query 的请求，回退被 prod 路由命中
        let matched_prod = registry.match_route("/user/profile/info", "GET", None, |_| None);
        assert!(matched_prod.is_some());
        let (route_prod, _) = matched_prod.unwrap();
        assert_eq!(route_prod.id, "user-service-prod");
    }

    #[test]
    fn test_header_match_modes() {
        let mut def = RouteDefinition::new("header-test", "lb://svc");
        def.predicates = Predicates {
            path: Some(vec!["/api/**".to_string()]),
            method: None,
            header: Some(HashMap::from([
                ("X-Exact".to_string(), HeaderMatch::Exact("v1".to_string())),
                (
                    "X-Prefix".to_string(),
                    HeaderMatch::Prefix("Bearer ".to_string()),
                ),
                (
                    "X-Version".to_string(),
                    HeaderMatch::Regex(RegexSpec::new(r"^v\d+\.\d+$").unwrap()),
                ),
            ])),
            ..Default::default()
        };

        let registry = RouteRegistry::new(vec![def]).unwrap();

        let ok = |n: &str| -> Option<&'static str> {
            match n {
                "X-Exact" => Some("v1"),
                "X-Prefix" => Some("Bearer abc123"),
                "X-Version" => Some("v2.3"),
                _ => None,
            }
        };

        let matched = registry.match_route("/api/test", "GET", None, ok);
        assert!(matched.is_some());
    }

    #[test]
    fn test_param_and_catchall_coexist() {
        // M18: 参数路由与 catch-all 冲突不再使整表构建失败
        let mut param_def = RouteDefinition::new("param-route", "lb://a");
        param_def.predicates = Predicates {
            path: Some(vec!["/user/{id}".to_string()]),
            method: None,
            ..Default::default()
        };
        let mut catch_def = RouteDefinition::new("catch-route", "lb://b");
        catch_def.predicates = Predicates {
            path: Some(vec!["/user/**".to_string()]),
            method: None,
            ..Default::default()
        };
        let registry = RouteRegistry::new(vec![param_def, catch_def]).expect("冲突不应使构建失败");

        // 单段命中参数路由
        let (route, params) = registry
            .match_route("/user/123", "GET", None, |_| None)
            .expect("单段应命中参数路由");
        assert_eq!(route.id, "param-route");
        assert_eq!(params, vec![("id".to_string(), "123".to_string())]);

        // 多段未命中树,回退到 catch-all 链
        let (route, params) = registry
            .match_route("/user/a/b", "GET", None, |_| None)
            .expect("多段应回退到 catch-all 链");
        assert_eq!(route.id, "catch-route");
        assert_eq!(params, vec![("path".to_string(), "a/b".to_string())]);
    }

    /// 回归:冲突参数路由(/user/{id} vs /user/{name})的树/回退分配必须确定。
    /// 旧实现仅按 catch-all 布尔稳定排序,保留 HashMap 迭代序(std HashMap
    /// 每次实例随机种子),树槽位归属跨重启漂移,匹配结果难以复现。
    #[test]
    fn test_conflicting_param_routes_deterministic() {
        let build_and_match = || {
            let mut a = RouteDefinition::new("route-a", "lb://a");
            a.predicates = Predicates {
                path: Some(vec!["/user/{id}".to_string()]),
                ..Default::default()
            };
            let mut b = RouteDefinition::new("route-b", "lb://b");
            b.predicates = Predicates {
                path: Some(vec!["/user/{name}".to_string()]),
                ..Default::default()
            };
            let registry = RouteRegistry::new(vec![a, b]).expect("冲突不应使构建失败");
            registry
                .match_route("/user/123", "GET", None, |_| None)
                .map(|(r, _)| r.id.clone())
        };
        let first = build_and_match();
        let second = build_and_match();
        assert_eq!(
            first, second,
            "两次构建的匹配结果必须一致,不得随 HashMap 迭代序漂移"
        );
        // 契约:字典序更小的模式获得树槽位(确定性归属)
        assert_eq!(first.as_deref(), Some("route-a"));
    }

    /// 回归:模式中间的 ** / *(如 /a/**/b、/user/**/)不得被静默按字面量注册。
    #[test]
    fn test_validate_wildcard_placement() {
        assert!(validate_wildcard_placement("/api/**"));
        assert!(validate_wildcard_placement("/api/*"));
        assert!(validate_wildcard_placement("/api/{id}"));
        assert!(validate_wildcard_placement("/api/{*path}"));
        assert!(!validate_wildcard_placement("/a/**/b"));
        assert!(!validate_wildcard_placement("/user/**/"));
        assert!(!validate_wildcard_placement("/a/*/b"));
    }

    #[test]
    fn test_query_param_url_decoding() {
        let mut def = RouteDefinition::new("query-decode", "lb://svc");
        def.predicates = Predicates {
            path: Some(vec!["/api/**".to_string()]),
            method: None,
            query: Some(HashMap::from([
                ("env".to_string(), HeaderMatch::Exact("a b".to_string())),
                ("q".to_string(), HeaderMatch::Exact("你好".to_string())),
            ])),
            ..Default::default()
        };
        let registry = RouteRegistry::new(vec![def]).unwrap();

        // + 解码为空格;%xx 解码为 UTF-8 字符
        let matched = registry.match_route(
            "/api/x",
            "GET",
            Some("env=a+b&q=%E4%BD%A0%E5%A5%BD"),
            |_| None,
        );
        assert!(matched.is_some(), "URL 编码的 query 值应正确解码后匹配");

        // 未编码值仍按原样匹配
        let matched = registry.match_route("/api/x", "GET", Some("env=a b&q=你好"), |_| None);
        assert!(matched.is_some());

        // 解码后不匹配
        let matched = registry.match_route("/api/x", "GET", Some("env=a%2Bb"), |_| None);
        assert!(matched.is_none());
    }

    #[test]
    fn test_fallback_path_constraint_prevents_cross_route_matching() {
        // 回归:回退链条目必须受路径模式约束——树外的冲突路由没有 matchit 校验,
        // 若不加约束,任意路径(如 /other/x)的请求都会命中回退路由被错误转发。
        let mut param_def = RouteDefinition::new("param-get", "lb://a");
        param_def.predicates = Predicates {
            path: Some(vec!["/user/{id}".to_string()]),
            method: Some(vec!["GET".to_string()]),
            ..Default::default()
        };
        let mut catch_def = RouteDefinition::new("catch-post", "lb://b");
        catch_def.predicates = Predicates {
            path: Some(vec!["/user/**".to_string()]),
            method: Some(vec!["POST".to_string()]),
            ..Default::default()
        };
        let registry = RouteRegistry::new(vec![param_def, catch_def]).unwrap();

        // /user/123 POST:树命中 {id} 链(GET 谓词失败) -> 回退到 /user/** POST 链 ✅
        let (route, params) = registry
            .match_route("/user/123", "POST", None, |_| None)
            .expect("谓词失败应回落到 catch-all 链");
        assert_eq!(route.id, "catch-post");
        assert_eq!(params, vec![("path".to_string(), "123".to_string())]);

        // /other/x POST:不满足任何回退条目的路径模式,必须 404(不得命中 /user/**)
        assert!(
            registry
                .match_route("/other/x", "POST", None, |_| None)
                .is_none(),
            "回退链不得对路径模式外的请求放行"
        );
        // /user/a/b DELETE:路径符合但两链谓词都失败 -> None
        assert!(
            registry
                .match_route("/user/a/b", "DELETE", None, |_| None)
                .is_none(),
            "路径符合但谓词失败应 404"
        );
    }

    #[test]
    fn test_fallback_path_with_param_segment_catchall() {
        // 回归:参数段紧邻 {*path} 的模式(如 /orgs/{org}/**)入回退链后必须可匹配,
        // 否则该回退条目被永久跳过,请求从"可路由"退化为 404。
        let mut param_def = RouteDefinition::new("repos", "lb://a");
        param_def.predicates = Predicates {
            path: Some(vec!["/orgs/{org}/repos".to_string()]),
            method: None,
            ..Default::default()
        };
        let mut catch_def = RouteDefinition::new("teams", "lb://b");
        catch_def.predicates = Predicates {
            path: Some(vec!["/orgs/{org}/**".to_string()]),
            method: None,
            ..Default::default()
        };
        let registry = RouteRegistry::new(vec![param_def, catch_def]).unwrap();

        // 树命中参数路由
        let (route, _) = registry
            .match_route("/orgs/42/repos", "GET", None, |_| None)
            .expect("树应命中参数路由");
        assert_eq!(route.id, "repos");

        // 树未命中,回退链必须命中带参数段的 catch-all,且参数段值不得丢失
        let (route, params) = registry
            .match_route("/orgs/42/teams", "GET", None, |_| None)
            .expect("回退链应命中参数段 catch-all");
        assert_eq!(route.id, "teams");
        assert_eq!(
            params,
            vec![
                ("org".to_string(), "42".to_string()),
                ("path".to_string(), "teams".to_string()),
            ],
            "回退链 catch-all 必须收集参数段值与 {{*path}} 值,而非空串"
        );
        // 更深层级同样命中,{*path} 值拼接全部剩余段
        let (_, params) = registry
            .match_route("/orgs/42/teams/x/y", "GET", None, |_| None)
            .expect("更深层级应命中参数段 catch-all");
        assert_eq!(
            params,
            vec![
                ("org".to_string(), "42".to_string()),
                ("path".to_string(), "teams/x/y".to_string()),
            ]
        );
        // 参数段外的不匹配(org 前缀不同)
        assert!(
            registry
                .match_route("/other/42/teams", "GET", None, |_| None)
                .is_none()
        );
    }

    #[test]
    fn test_single_segment_wildcard() {
        // /* 只匹配单段,不再与 /** 折叠为同一 catch-all
        let mut def = RouteDefinition::new("single-seg", "lb://svc");
        def.predicates = Predicates {
            path: Some(vec!["/user/*".to_string()]),
            method: None,
            ..Default::default()
        };
        let registry = RouteRegistry::new(vec![def.clone()]).unwrap();

        assert!(
            registry
                .match_route("/user/123", "GET", None, |_| None)
                .is_some()
        );
        assert!(
            registry
                .match_route("/user/a/b", "GET", None, |_| None)
                .is_none(),
            "/* 不应匹配多段路径"
        );

        // 与 /user/** 并存:单段与多段各司其职
        let mut def2 = RouteDefinition::new("multi-seg", "lb://svc2");
        def2.predicates = Predicates {
            path: Some(vec!["/user/**".to_string()]),
            method: None,
            ..Default::default()
        };
        let registry = RouteRegistry::new(vec![def.clone(), def2]).unwrap();
        let (route, _) = registry
            .match_route("/user/a/b", "GET", None, |_| None)
            .expect("多段应命中 /** 路由");
        assert_eq!(route.id, "multi-seg");
        let (route, _) = registry
            .match_route("/user/123", "GET", None, |_| None)
            .expect("单段应命中 /* 路由");
        assert_eq!(route.id, "single-seg");
        let (route, _) = registry
            .match_route("/user/", "GET", None, |_| None)
            .expect("空段应命中 /** 路由");
        assert_eq!(route.id, "multi-seg");
    }

    #[test]
    fn test_predicate_failure_falls_back_to_catchall() {
        // M19: 树命中的参数路由谓词失败时,应回落到 catch-all 链而非直接 404
        let mut param_def = RouteDefinition::new("param-get", "lb://a");
        param_def.predicates = Predicates {
            path: Some(vec!["/user/{id}".to_string()]),
            method: Some(vec!["GET".to_string()]),
            ..Default::default()
        };
        let mut catch_def = RouteDefinition::new("catch-post", "lb://b");
        catch_def.predicates = Predicates {
            path: Some(vec!["/user/**".to_string()]),
            method: Some(vec!["POST".to_string()]),
            ..Default::default()
        };
        let registry = RouteRegistry::new(vec![param_def, catch_def]).unwrap();

        // POST /user/123:命中 {id} 链但 GET 谓词失败 -> 回溯到 catch-all POST 链,
        // 回退链必须提取 {*path} 参数(旧实现返回空参数列表)
        let (route, params) = registry
            .match_route("/user/123", "POST", None, |_| None)
            .expect("谓词失败应回落到 catch-all 链");
        assert_eq!(route.id, "catch-post");
        assert_eq!(params, vec![("path".to_string(), "123".to_string())]);

        // GET /user/123:命中参数路由
        let (route, params) = registry
            .match_route("/user/123", "GET", None, |_| None)
            .expect("GET 应命中参数路由");
        assert_eq!(route.id, "param-get");
        assert_eq!(params, vec![("id".to_string(), "123".to_string())]);

        // DELETE:两链谓词都失败 -> None
        assert!(
            registry
                .match_route("/user/123", "DELETE", None, |_| None)
                .is_none()
        );
    }

    #[test]
    fn test_fallback_param_pattern_extracts_params() {
        // 回归:参数模式互相冲突(/user/{id} vs /user/{name})时,冲突方入回退链,
        // 命中后必须提取 {name} 参数值,而不是返回空参数列表。
        let mut id_def = RouteDefinition::new("param-id", "lb://a");
        id_def.predicates = Predicates {
            path: Some(vec!["/user/{id}".to_string()]),
            method: Some(vec!["GET".to_string()]),
            ..Default::default()
        };
        let mut name_def = RouteDefinition::new("param-name", "lb://b");
        name_def.predicates = Predicates {
            path: Some(vec!["/user/{name}".to_string()]),
            method: Some(vec!["POST".to_string()]),
            ..Default::default()
        };
        let registry = RouteRegistry::new(vec![id_def, name_def]).unwrap();

        // POST /user/abc:无论哪个模式在树中(冲突必有一个入回退链),
        // 最终命中 name 路由,且参数值必须为 {name}=abc
        let (route, params) = registry
            .match_route("/user/abc", "POST", None, |_| None)
            .expect("POST 应命中 name 参数路由");
        assert_eq!(route.id, "param-name");
        assert_eq!(
            params,
            vec![("name".to_string(), "abc".to_string())],
            "回退链参数路由必须提取 {{name}} 参数值"
        );

        // GET /user/abc:命中 id 路由,参数值必须为 {id}=abc
        let (route, params) = registry
            .match_route("/user/abc", "GET", None, |_| None)
            .expect("GET 应命中 id 参数路由");
        assert_eq!(route.id, "param-id");
        assert_eq!(params, vec![("id".to_string(), "abc".to_string())]);

        // 多段:两链路径模式都不满足 -> None
        assert!(
            registry
                .match_route("/user/abc/def", "GET", None, |_| None)
                .is_none()
        );
    }

    /// 回归:回退链 catch-all 的 `{*path}` 值必须保留原始剩余字节(尾斜杠与
    /// 空段),与 matchit 树内语义一致——旧实现滤空段后 join,`/user/123/`
    /// 得 "123"(树内 "123/"),`/user/a//b/` 得 "a/b"(树内 "a//b/"),同一条
    /// 路由在树内与回退链命中的参数值分叉。
    #[test]
    fn test_fallback_catchall_preserves_raw_remainder() {
        // 参数路由占树槽位,catch-all 入回退链
        let mut param_def = RouteDefinition::new("param", "lb://a");
        param_def.predicates = Predicates {
            path: Some(vec!["/user/{id}".to_string()]),
            method: None,
            ..Default::default()
        };
        let mut catch_def = RouteDefinition::new("catch", "lb://b");
        catch_def.predicates = Predicates {
            path: Some(vec!["/user/**".to_string()]),
            method: None,
            ..Default::default()
        };
        let registry = RouteRegistry::new(vec![param_def, catch_def]).unwrap();

        let (_, params) = registry
            .match_route("/user/123/", "GET", None, |_| None)
            .expect("回退链应命中 catch-all");
        assert_eq!(
            params,
            vec![("path".to_string(), "123/".to_string())],
            "尾斜杠必须保留(与 matchit 树内一致)"
        );

        let (_, params) = registry
            .match_route("/user/a//b/", "GET", None, |_| None)
            .expect("回退链应命中 catch-all");
        assert_eq!(
            params,
            vec![("path".to_string(), "a//b/".to_string())],
            "空段必须保留(与 matchit 树内一致)"
        );

        // 无尾斜杠的多段路径不受影响(单段会命中树内参数路由,选多段验证回退链)
        let (_, params) = registry
            .match_route("/user/a/b", "GET", None, |_| None)
            .expect("回退链应命中 catch-all");
        assert_eq!(params, vec![("path".to_string(), "a/b".to_string())]);
    }

    #[test]
    fn test_catchall_matches_bare_prefix() {
        // M20: /api/** 必须匹配 /api 与 /api/ 裸前缀
        let mut def = RouteDefinition::new("api-route", "lb://svc");
        def.predicates = Predicates {
            path: Some(vec!["/api/**".to_string()]),
            method: None,
            ..Default::default()
        };
        let registry = RouteRegistry::new(vec![def]).unwrap();

        for path in ["/api", "/api/", "/api/x", "/api/x/y"] {
            let matched = registry.match_route(path, "GET", None, |_| None);
            assert!(matched.is_some(), "路径 [{}] 应命中 catch-all", path);
        }
    }

    #[test]
    fn test_format_matchit_path_bare_catchall() {
        // 回归:裸 "/**" 旧实现产出 "//{*path}"(双斜杠),仅匹配 "//" 开头的
        // 路径,正常路径全部 404。根级 catch-all 必须产出单斜杠 "/{*path}"。
        assert_eq!(format_matchit_path("/**"), "/{*path}");
        assert_eq!(format_matchit_path("/*"), "/{seg}");
        // 带前缀的 catch-all 行为不变
        assert_eq!(format_matchit_path("/api/**"), "/api/{*path}");
        assert_eq!(format_matchit_path("/api/*"), "/api/{seg}");
        assert_eq!(format_matchit_path("/api/v1/**"), "/api/v1/{*path}");
        // 无前导斜杠补全、非通配路径原样返回
        assert_eq!(format_matchit_path("no-slash/**"), "/no-slash/{*path}");
        assert_eq!(format_matchit_path("/user/{id}"), "/user/{id}");
    }

    /// 回归:catch-all 裸前缀的两个候选(/api 与 /api/)都冲突时,回退链只应
    /// 保留一条该 catch-all 的条目——旧实现推两条 paths 完全相同的重复条目,
    /// 请求每次落到回退链都把同一链重复评估一遍。
    #[test]
    fn test_bare_prefix_double_conflict_creates_single_fallback_entry() {
        let mut catch_def = RouteDefinition::new("catch", "lb://b");
        catch_def.predicates = Predicates {
            path: Some(vec!["/api/**".to_string()]),
            method: Some(vec!["POST".to_string()]),
            ..Default::default()
        };
        // 精确路由 /api 与 /api/ 同时存在:裸前缀两个候选都冲突
        let mut exact_def1 = RouteDefinition::new("exact1", "lb://a");
        exact_def1.predicates = Predicates {
            path: Some(vec!["/api".to_string()]),
            method: Some(vec!["GET".to_string()]),
            ..Default::default()
        };
        let mut exact_def2 = RouteDefinition::new("exact2", "lb://c");
        exact_def2.predicates = Predicates {
            path: Some(vec!["/api/".to_string()]),
            method: Some(vec!["GET".to_string()]),
            ..Default::default()
        };
        let registry = RouteRegistry::new(vec![catch_def, exact_def1, exact_def2])
            .expect("冲突不应使构建失败");

        let catch_entries = registry
            .fallbacks
            .iter()
            .filter(|f| f.paths.iter().any(|p| p.ends_with("{*path}")))
            .count();
        assert_eq!(
            catch_entries, 1,
            "双裸前缀冲突只应产生一条 catch-all 回退条目,实际 {} 条",
            catch_entries
        );

        // POST /api 与 POST /api/x 仍能命中 catch-all(去重不改变匹配行为)
        assert!(
            registry
                .match_route("/api", "POST", None, |_| None)
                .is_some()
        );
        assert!(
            registry
                .match_route("/api/x", "POST", None, |_| None)
                .is_some()
        );
    }

    #[test]
    fn test_bare_catchall_route_matches_normal_paths() {
        // 端到端:裸 "/**" 路由必须命中普通路径(而非仅 "//" 双斜杠)
        let mut def = RouteDefinition::new("catchall-route", "lb://svc");
        def.predicates = Predicates {
            path: Some(vec!["/**".to_string()]),
            method: None,
            ..Default::default()
        };
        let registry = RouteRegistry::new(vec![def]).unwrap();
        for path in ["/", "/x", "/x/y", "/a/b/c"] {
            let matched = registry.match_route(path, "GET", None, |_| None);
            assert!(matched.is_some(), "路径 [{}] 应命中根级 catch-all", path);
        }
    }
}
