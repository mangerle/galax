use super::*;
use crate::registry::path_util::format_matchit_path;
use galax_model::{HeaderMatch, Predicates, RegexSpec, RouteDefinition};
use std::collections::HashMap;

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
    def2.order = -10;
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

    let headers = HashMap::from([("X-Env".to_string(), "gray".to_string())]);
    let matched = registry.match_route(
        "/user/profile/info",
        "GET",
        Some("version=v2&debug=true"),
        |n| headers.get(n).map(|s| s.as_str()),
    );
    assert!(matched.is_some());
    let (route, _) = matched.unwrap();
    assert_eq!(route.id.as_ref(), "user-service-gray");

    let matched_prod = registry.match_route("/user/profile/info", "GET", None, |_| None);
    assert!(matched_prod.is_some());
    let (route_prod, _) = matched_prod.unwrap();
    assert_eq!(route_prod.id.as_ref(), "user-service-prod");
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

    let (route, params) = registry
        .match_route("/user/123", "GET", None, |_| None)
        .expect("单段应命中参数路由");
    assert_eq!(route.id.as_ref(), "param-route");
    assert_eq!(params, vec![("id".to_string(), "123".to_string())]);

    let (route, params) = registry
        .match_route("/user/a/b", "GET", None, |_| None)
        .expect("多段应回退到 catch-all 链");
    assert_eq!(route.id.as_ref(), "catch-route");
    assert_eq!(params, vec![("path".to_string(), "a/b".to_string())]);
}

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
    assert_eq!(first.as_deref(), Some("route-a"));
}

#[test]
fn test_invalid_wildcard_pattern_rejected() {
    let mut def = RouteDefinition::new("bad-wildcard", "lb://svc");
    def.predicates.path = Some(vec!["/api/**/detail".to_string()]);
    let err = RouteRegistry::new(vec![def])
        .err()
        .expect("非末尾通配符路径模式必须被拒绝");
    assert!(matches!(
        err,
        crate::RouteRegistryError::InvalidPathPattern { .. }
    ));

    let base = RouteRegistry::new(vec![RouteDefinition::new("ok", "lb://svc")])
        .expect("合法路由应构建成功");
    let mut bad_upsert = RouteDefinition::new("bad", "lb://svc");
    bad_upsert.predicates.path = Some(vec!["/a/{id}*".to_string()]);
    assert!(
        base.with_upserted_route(bad_upsert).is_err(),
        "增量构建同样必须拒绝非法通配符路径模式"
    );
}

#[test]
fn test_extract_formatted_patterns_deduplicates() {
    let mut def = RouteDefinition::new("dup-paths", "lb://svc");
    def.predicates.path = Some(vec![
        "/api/**".to_string(),
        "api/**".to_string(),
        "/api/**".to_string(),
    ]);
    let route = crate::route::Route::from(def);
    let patterns =
        crate::registry::builder::extract_formatted_patterns(&route).expect("路径模式应提取成功");
    assert_eq!(patterns.len(), 1, "格式化后相同的路径模式必须去重");
    assert_eq!(patterns[0].as_ref(), "/api/{*path}");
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

    let matched = registry.match_route(
        "/api/x",
        "GET",
        Some("env=a+b&q=%E4%BD%A0%E5%A5%BD"),
        |_| None,
    );
    assert!(matched.is_some(), "URL 编码的 query 值应正确解码后匹配");

    let matched = registry.match_route("/api/x", "GET", Some("env=a b&q=你好"), |_| None);
    assert!(matched.is_some());

    let matched = registry.match_route("/api/x", "GET", Some("env=a%2Bb"), |_| None);
    assert!(matched.is_none());
}

#[test]
fn test_fallback_path_constraint_prevents_cross_route_matching() {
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

    let (route, params) = registry
        .match_route("/user/123", "POST", None, |_| None)
        .expect("谓词失败应回落到 catch-all 链");
    assert_eq!(route.id.as_ref(), "catch-post");
    assert_eq!(params, vec![("path".to_string(), "123".to_string())]);

    assert!(
        registry
            .match_route("/other/x", "POST", None, |_| None)
            .is_none(),
        "回退链不得对路径模式外的请求放行"
    );
    assert!(
        registry
            .match_route("/user/a/b", "DELETE", None, |_| None)
            .is_none(),
        "路径符合但谓词失败应 404"
    );
}

#[test]
fn test_fallback_path_with_param_segment_catchall() {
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

    let (route, _) = registry
        .match_route("/orgs/42/repos", "GET", None, |_| None)
        .expect("树应命中参数路由");
    assert_eq!(route.id.as_ref(), "repos");

    let (route, params) = registry
        .match_route("/orgs/42/teams", "GET", None, |_| None)
        .expect("回退链应命中参数段 catch-all");
    assert_eq!(route.id.as_ref(), "teams");
    assert_eq!(
        params,
        vec![
            ("org".to_string(), "42".to_string()),
            ("path".to_string(), "teams".to_string()),
        ],
        "回退链 catch-all 必须收集参数段值与 {{*path}} 值,而非空串"
    );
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
    assert!(
        registry
            .match_route("/other/42/teams", "GET", None, |_| None)
            .is_none()
    );
}

#[test]
fn test_named_catchall_route_matches_tree_and_fallback() {
    let mut get_route = RouteDefinition::new("capture-get", "lb://a");
    get_route.predicates = Predicates {
        path: Some(vec!["/orgs/{org}/{*capture}".to_string()]),
        method: Some(vec!["GET".to_string()]),
        ..Default::default()
    };
    let mut post_route = RouteDefinition::new("other-post", "lb://b");
    post_route.predicates = Predicates {
        path: Some(vec!["/orgs/{org}/{*other}".to_string()]),
        method: Some(vec!["POST".to_string()]),
        ..Default::default()
    };
    let registry =
        RouteRegistry::new(vec![get_route, post_route]).expect("命名 catch-all 构建应成功");

    let (route, params) = registry
        .match_route("/orgs/42/teams/x", "GET", None, |_| None)
        .expect("GET 应命中树内 catch-all 路由");
    assert_eq!(route.id.as_ref(), "capture-get");
    assert_eq!(
        params,
        vec![
            ("org".to_string(), "42".to_string()),
            ("capture".to_string(), "teams/x".to_string()),
        ]
    );

    let (route, params) = registry
        .match_route("/orgs/42/teams/x", "POST", None, |_| None)
        .expect("POST 应命中回退链 catch-all 路由");
    assert_eq!(route.id.as_ref(), "other-post");
    assert_eq!(
        params,
        vec![
            ("org".to_string(), "42".to_string()),
            ("other".to_string(), "teams/x".to_string()),
        ],
        "回退链必须按实际参数名收集任意命名 catch-all 值"
    );
}

#[test]
fn test_single_segment_wildcard() {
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
    assert_eq!(route.id.as_ref(), "multi-seg");
    let (route, _) = registry
        .match_route("/user/123", "GET", None, |_| None)
        .expect("单段应命中 /* 路由");
    assert_eq!(route.id.as_ref(), "single-seg");
    let (route, _) = registry
        .match_route("/user/", "GET", None, |_| None)
        .expect("空段应命中 /** 路由");
    assert_eq!(route.id.as_ref(), "multi-seg");
}

#[test]
fn test_predicate_failure_falls_back_to_catchall() {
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

    let (route, params) = registry
        .match_route("/user/123", "POST", None, |_| None)
        .expect("谓词失败应回落到 catch-all 链");
    assert_eq!(route.id.as_ref(), "catch-post");
    assert_eq!(params, vec![("path".to_string(), "123".to_string())]);

    let (route, params) = registry
        .match_route("/user/123", "GET", None, |_| None)
        .expect("GET 应命中参数路由");
    assert_eq!(route.id.as_ref(), "param-get");
    assert_eq!(params, vec![("id".to_string(), "123".to_string())]);

    assert!(
        registry
            .match_route("/user/123", "DELETE", None, |_| None)
            .is_none()
    );
}

#[test]
fn test_fallback_param_pattern_extracts_params() {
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

    let (route, params) = registry
        .match_route("/user/abc", "POST", None, |_| None)
        .expect("POST 应命中 name 参数路由");
    assert_eq!(route.id.as_ref(), "param-name");
    assert_eq!(
        params,
        vec![("name".to_string(), "abc".to_string())],
        "回退链参数路由必须提取 {{name}} 参数值"
    );

    let (route, params) = registry
        .match_route("/user/abc", "GET", None, |_| None)
        .expect("GET 应命中 id 参数路由");
    assert_eq!(route.id.as_ref(), "param-id");
    assert_eq!(params, vec![("id".to_string(), "abc".to_string())]);

    assert!(
        registry
            .match_route("/user/abc/def", "GET", None, |_| None)
            .is_none()
    );
}

#[test]
fn test_fallback_catchall_preserves_raw_remainder() {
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

    let (_, params) = registry
        .match_route("/user/a/b", "GET", None, |_| None)
        .expect("回退链应命中 catch-all");
    assert_eq!(params, vec![("path".to_string(), "a/b".to_string())]);
}

#[test]
fn test_catchall_matches_bare_prefix() {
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
    assert_eq!(format_matchit_path("/**"), "/{*path}");
    assert_eq!(format_matchit_path("/*"), "/{seg}");
    assert_eq!(format_matchit_path("/api/**"), "/api/{*path}");
    assert_eq!(format_matchit_path("/api/*"), "/api/{seg}");
    assert_eq!(format_matchit_path("/api/v1/**"), "/api/v1/{*path}");
    assert_eq!(format_matchit_path("no-slash/**"), "/no-slash/{*path}");
    assert_eq!(format_matchit_path("/user/{id}"), "/user/{id}");
}

#[test]
fn test_bare_prefix_double_conflict_creates_single_fallback_entry() {
    let mut catch_def = RouteDefinition::new("catch", "lb://b");
    catch_def.predicates = Predicates {
        path: Some(vec!["/api/**".to_string()]),
        method: Some(vec!["POST".to_string()]),
        ..Default::default()
    };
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
    let registry =
        RouteRegistry::new(vec![catch_def, exact_def1, exact_def2]).expect("冲突不应使构建失败");

    let catch_entries = registry.fallback_entries_ending_with("{*path}");
    assert_eq!(
        catch_entries, 1,
        "双裸前缀冲突只应产生一条 catch-all 回退条目,实际 {} 条",
        catch_entries
    );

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

#[test]
fn test_query_param_key_percent_decoding() {
    let mut def = RouteDefinition::new("query-key-route", "lb://svc");
    def.predicates = Predicates {
        path: Some(vec!["/api/**".to_string()]),
        query: Some(HashMap::from([(
            "my token".to_string(),
            HeaderMatch::Exact("secret 123".to_string()),
        )])),
        ..Default::default()
    };
    let registry = RouteRegistry::new(vec![def]).unwrap();

    // 客户端发送带编码的 key 与 value: ?my%20token=secret%20123
    let matched = registry.match_route("/api/v1", "GET", Some("my%20token=secret%20123"), |_| None);
    assert!(
        matched.is_some(),
        "URL 编码的 query 键名与键值应均能正确解码并匹配断言"
    );
}

#[test]
fn test_multi_value_header_predicate_matching() {
    let mut def = RouteDefinition::new("multi-header-route", "lb://svc");
    def.predicates = Predicates {
        path: Some(vec!["/api/**".to_string()]),
        header: Some(HashMap::from([(
            "X-Target".to_string(),
            HeaderMatch::Exact("target-val".to_string()),
        )])),
        ..Default::default()
    };
    let registry = RouteRegistry::new(vec![def]).unwrap();

    // 模拟重复 Header，第二个值命中
    let matched = registry.match_route_multi("/api/test", "GET", None, |name, cb| {
        if name == "X-Target" {
            if !cb("first-val") {
                return;
            }
            cb("target-val");
        }
    });
    assert!(matched.is_some(), "多值 Header 中后续值命中应成功匹配路由");

    // 都不命中
    let not_matched = registry.match_route_multi("/api/test", "GET", None, |name, cb| {
        if name == "X-Target" {
            cb("other-val");
        }
    });
    assert!(not_matched.is_none(), "多值 Header 均未命中时不应匹配路由");
}

#[test]
fn test_host_bucketing_cross_bucket_order_priority() {
    // 精确 Host 路由 (order=10) 与全局路由 (order=5) 共享同一路径 /api/**
    let mut host_route = RouteDefinition::new("host-api", "lb://host-svc");
    host_route.order = 10;
    host_route.predicates = Predicates {
        path: Some(vec!["/api/**".to_string()]),
        host: Some(vec!["api.example.com".to_string()]),
        ..Default::default()
    };

    let mut global_route = RouteDefinition::new("global-api", "lb://global-svc");
    global_route.order = 5;
    global_route.predicates = Predicates {
        path: Some(vec!["/api/**".to_string()]),
        ..Default::default()
    };

    let mut wildcard_route = RouteDefinition::new("wild-api", "lb://wild-svc");
    wildcard_route.order = 2;
    wildcard_route.predicates = Predicates {
        path: Some(vec!["/api/**".to_string()]),
        host: Some(vec!["*.example.com".to_string()]),
        ..Default::default()
    };

    let registry = RouteRegistry::new(vec![host_route, global_route, wildcard_route]).unwrap();

    // 命中 *.example.com 桶 (order=2 最优)
    let hit = registry
        .match_route_fast("/api/v1/users", "GET", None, |name, cb| {
            if name.eq_ignore_ascii_case("host") {
                cb("api.example.com:8443");
            }
        })
        .expect("应命中通配桶路由");
    assert_eq!(hit.id.as_ref(), "wild-api");

    // 其他域名仅命中全局桶
    let hit_other = registry
        .match_route_fast("/api/v1/users", "GET", None, |name, cb| {
            if name.eq_ignore_ascii_case("host") {
                cb("other.domain.org");
            }
        })
        .expect("应命中全局桶路由");
    assert_eq!(hit_other.id.as_ref(), "global-api");
}

#[test]
fn test_zero_alloc_query_multi_value_or_semantics() {
    let mut def = RouteDefinition::new("q-multi", "lb://svc");
    def.predicates = Predicates {
        path: Some(vec!["/items".to_string()]),
        query: Some(HashMap::from([(
            "env".to_string(),
            HeaderMatch::Exact("gray".to_string()),
        )])),
        ..Default::default()
    };
    let registry = RouteRegistry::new(vec![def]).unwrap();

    // 重复同名参数满足多值 OR 语义：第二个 env=gray 命中即通过
    assert!(
        registry
            .match_route_fast("/items", "GET", Some("a=1&env=prod&env=gray"), |_, _| {})
            .is_some()
    );
    // 无任一同名参数匹配时返回 None
    assert!(
        registry
            .match_route_fast("/items", "GET", Some("a=1&env=prod&env=canary"), |_, _| {})
            .is_none()
    );
}

#[test]
fn test_incremental_bucket_rebuild_preserves_unaffected_buckets() {
    let mut r_a = RouteDefinition::new("r-a", "lb://svc-a");
    r_a.predicates = Predicates {
        path: Some(vec!["/api/**".to_string()]),
        host: Some(vec!["a.example.com".to_string()]),
        ..Default::default()
    };
    let mut r_b = RouteDefinition::new("r-b", "lb://svc-b");
    r_b.predicates = Predicates {
        path: Some(vec!["/api/**".to_string()]),
        host: Some(vec!["b.example.com".to_string()]),
        ..Default::default()
    };
    let mut r_global = RouteDefinition::new("r-global", "lb://svc-global");
    r_global.order = 100;
    r_global.predicates = Predicates {
        path: Some(vec!["/health".to_string()]),
        ..Default::default()
    };

    let reg1 = RouteRegistry::new(vec![r_a, r_b, r_global]).unwrap();

    // 仅更新 a.example.com 的路由路径
    let mut r_a_v2 = RouteDefinition::new("r-a", "lb://svc-a-v2");
    r_a_v2.predicates = Predicates {
        path: Some(vec!["/v2/**".to_string()]),
        host: Some(vec!["a.example.com".to_string()]),
        ..Default::default()
    };
    let reg2 = reg1.with_upserted_route(r_a_v2).unwrap();

    // 验证未受影响的 b.example.com 桶与 global 桶完全复用同一 Arc 实例
    assert!(Arc::ptr_eq(
        reg1.exact_buckets.get("b.example.com").unwrap(),
        reg2.exact_buckets.get("b.example.com").unwrap()
    ));
    assert!(Arc::ptr_eq(&reg1.global_bucket, &reg2.global_bucket));
    assert!(!Arc::ptr_eq(
        reg1.exact_buckets.get("a.example.com").unwrap(),
        reg2.exact_buckets.get("a.example.com").unwrap()
    ));

    // 验证新路由生效且旧路径不再匹配 r-a
    let hit_v2 = reg2
        .match_route_fast("/v2/orders", "GET", None, |h, cb| {
            if h.eq_ignore_ascii_case("host") {
                cb("a.example.com");
            }
        })
        .expect("应匹配更新后的 /v2/** 路由");
    assert_eq!(hit_v2.uri.as_ref(), "lb://svc-a-v2");

    // 验证移除路由
    let reg3 = reg2.with_removed_route("r-a").unwrap();
    assert!(!reg3.exact_buckets.contains_key("a.example.com"));
    assert!(Arc::ptr_eq(
        reg2.exact_buckets.get("b.example.com").unwrap(),
        reg3.exact_buckets.get("b.example.com").unwrap()
    ));
}

#[test]
fn test_generic_route_registry_with_payload() {
    let mut def = RouteDefinition::new("compiled-r1", "lb://svc-1");
    def.predicates = Predicates {
        path: Some(vec!["/orders/**".to_string()]),
        host: Some(vec!["API.Example.COM".to_string()]),
        ..Default::default()
    };
    let registry: RouteRegistry<usize> =
        RouteRegistry::with_payload(vec![def], |route| Ok(route.id.len())).unwrap();

    let hit = registry
        .match_route_fast_entry("/orders/123", "GET", None, |h, cb| {
            if h.eq_ignore_ascii_case("host") {
                cb("api.example.com:8443");
            }
        })
        .expect("大小写混合+端口的精确 Host 桶应通过栈缓冲零分配命中");
    assert_eq!(hit.route.id.as_ref(), "compiled-r1");
    assert_eq!(hit.data, "compiled-r1".len());
}

#[test]
fn test_host_bucket_multi_host_fallback_matching() {
    let mut def = RouteDefinition::new("multi-host", "lb://svc");
    def.predicates = Predicates {
        path: Some(vec!["/v1/**".to_string()]),
        host: Some(vec!["b.example.com".to_string()]),
        ..Default::default()
    };
    let registry = RouteRegistry::new(vec![def]).unwrap();
    let hit = registry.match_route_fast("/v1/test", "GET", None, |h, cb| {
        if h.eq_ignore_ascii_case("host") && cb("a.example.com") {
            cb("b.example.com");
        }
    });
    assert!(hit.is_some(), "多值 Host 头退化路径应正常匹配");
}

#[test]
fn test_empty_method_predicate_rejected() {
    let mut def = RouteDefinition::new("empty-method", "lb://svc");
    def.predicates.method = Some(vec![]);
    let err = RouteRegistry::new(vec![def])
        .err()
        .expect("空 method 列表必须被拒绝");
    assert!(matches!(
        err,
        crate::RouteRegistryError::InvalidMethod { .. }
    ));

    let mut blank = RouteDefinition::new("blank-method", "lb://svc");
    blank.predicates.method = Some(vec!["  ".to_string()]);
    assert!(
        RouteRegistry::new(vec![blank]).is_err(),
        "空白 method 名必须被拒绝"
    );

    let base = RouteRegistry::new(vec![RouteDefinition::new("ok", "lb://svc")])
        .expect("合法路由应构建成功");
    let mut bad_upsert = RouteDefinition::new("bad", "lb://svc");
    bad_upsert.predicates.method = Some(vec![]);
    assert!(
        base.with_upserted_route(bad_upsert).is_err(),
        "增量构建同样必须拒绝空 method 列表"
    );
}

#[test]
fn test_incremental_duplicate_route_id_keeps_first() {
    let base = RouteDefinition::new("dup", "lb://v1");
    let registry = RouteRegistry::new(vec![base]).expect("初始路由应构建成功");
    let first = RouteDefinition::new("dup", "lb://v2");
    let second = RouteDefinition::new("dup", "lb://v3");
    let updated = registry
        .apply_route_changes(vec![first, second], &[])
        .expect("重复 id 不应使增量构建失败");

    let hit = updated
        .match_route_fast_entry("/", "GET", None, |_, _| {})
        .expect("应命中首个定义");
    assert_eq!(
        hit.route.uri.as_ref(),
        "lb://v2",
        "增量构建应与全量一致,保留先出现的定义并忽略后者"
    );
}

#[test]
fn test_incremental_route_moves_between_host_buckets() {
    let mut route = RouteDefinition::new("moving", "lb://svc-a");
    route.predicates = Predicates {
        path: Some(vec!["/api/**".to_string()]),
        host: Some(vec!["a.example.com".to_string()]),
        ..Default::default()
    };
    let registry = RouteRegistry::new(vec![route]).expect("构建初始路由表");

    let mut moved = RouteDefinition::new("moving", "lb://svc-b");
    moved.predicates = Predicates {
        path: Some(vec!["/v2/**".to_string()]),
        host: Some(vec!["b.example.com".to_string()]),
        ..Default::default()
    };
    let registry = registry.with_upserted_route(moved).expect("移动路由");

    assert!(!registry.exact_buckets.contains_key("a.example.com"));
    assert!(registry.exact_buckets.contains_key("b.example.com"));
    assert!(
        registry
            .match_route_fast("/api/test", "GET", None, |name, cb| {
                if name.eq_ignore_ascii_case("host") {
                    cb("a.example.com");
                }
            })
            .is_none()
    );
    let hit = registry
        .match_route_fast("/v2/test", "GET", None, |name, cb| {
            if name.eq_ignore_ascii_case("host") {
                cb("b.example.com");
            }
        })
        .expect("新 Host 桶应命中");
    assert_eq!(hit.uri.as_ref(), "lb://svc-b");
}

#[test]
fn test_compact_host_bucket_and_promotion_to_sharded() {
    use crate::registry::builder::{COMPACT_BUCKET_PATH_THRESHOLD, HostBucket};

    let mut specific_post = RouteDefinition::new("specific-post", "lb://specific");
    specific_post.order = 10;
    specific_post.predicates = Predicates {
        path: Some(vec!["/api/v1/orders".to_string()]),
        method: Some(vec!["POST".to_string()]),
        ..Default::default()
    };
    let mut catchall_get = RouteDefinition::new("catchall", "lb://catchall");
    catchall_get.order = 20;
    catchall_get.predicates = Predicates {
        path: Some(vec!["/**".to_string()]),
        ..Default::default()
    };
    let mut high_priority_prefix = RouteDefinition::new("prefix-prio", "lb://prefix");
    high_priority_prefix.order = 1;
    high_priority_prefix.predicates = Predicates {
        path: Some(vec!["/static/**".to_string()]),
        ..Default::default()
    };
    let mut static_low_prio = RouteDefinition::new("static-item", "lb://item");
    static_low_prio.order = 50;
    static_low_prio.predicates = Predicates {
        path: Some(vec!["/static/v1/logo".to_string()]),
        ..Default::default()
    };

    let compact_reg = RouteRegistry::new(vec![
        specific_post,
        catchall_get,
        high_priority_prefix,
        static_low_prio,
    ])
    .expect("紧凑桶构建应成功");
    assert!(matches!(
        compact_reg.global_bucket.as_ref(),
        HostBucket::Compact { .. }
    ));

    // POST /api/v1/orders 命中精确高特异路由，GET 失败后回退到 /** 路由
    assert_eq!(
        compact_reg
            .match_route_fast("/api/v1/orders", "POST", None, |_, _| {})
            .expect("POST 应命中 specific-post")
            .id
            .as_ref(),
        "specific-post"
    );
    assert_eq!(
        compact_reg
            .match_route_fast("/api/v1/orders", "GET", None, |_, _| {})
            .expect("GET 应跨层回退命中 catchall")
            .id
            .as_ref(),
        "catchall"
    );
    // 跨层 order 竞争：/static/** (order=1) 必须胜过 /static/v1/logo (order=50)
    assert_eq!(
        compact_reg
            .match_route_fast("/static/v1/logo", "GET", None, |_, _| {})
            .expect("order=1 的前缀桶应胜过更低优先级精确路由")
            .id
            .as_ref(),
        "prefix-prio"
    );

    // 增量追加路径越过 256 阈值后自动升级为 Sharded
    let mut reg = compact_reg;
    for i in 0..COMPACT_BUCKET_PATH_THRESHOLD {
        let mut r = RouteDefinition::new(format!("extra-{i}"), "lb://extra");
        r.order = 5;
        r.predicates = Predicates {
            path: Some(vec![format!("/svc-{i}/v1/items")]),
            ..Default::default()
        };
        reg = reg.with_upserted_route(r).expect("增量扩容路由应成功");
    }
    assert!(matches!(
        reg.global_bucket.as_ref(),
        HostBucket::Sharded { .. }
    ));
    assert_eq!(
        reg.match_route_fast("/svc-42/v1/items", "GET", None, |_, _| {})
            .expect("升级为 Sharded 后原有与新增路由均应命中")
            .id
            .as_ref(),
        "extra-42"
    );
    assert_eq!(
        reg.match_route_fast("/api/v1/orders", "GET", None, |_, _| {})
            .expect("升级为 Sharded 后原有回退路由仍应命中")
            .id
            .as_ref(),
        "catchall"
    );
}

#[test]
fn test_sharded_bucket_demotes_to_compact_after_removals() {
    use crate::registry::builder::{COMPACT_BUCKET_PATH_THRESHOLD, HostBucket};

    let routes: Vec<RouteDefinition> = (0..=COMPACT_BUCKET_PATH_THRESHOLD)
        .map(|i| {
            let mut def = RouteDefinition::new(format!("r-{i}"), "lb://svc");
            def.predicates = Predicates {
                path: Some(vec![format!("/svc-{i}/v1/items")]),
                ..Default::default()
            };
            def
        })
        .collect();
    let registry = RouteRegistry::new(routes).expect("超阈值路由应构建成功");
    assert!(matches!(
        registry.global_bucket.as_ref(),
        HostBucket::Sharded { .. }
    ));

    let removed = registry.with_removed_route("r-0").expect("移除路由应成功");
    assert!(
        matches!(removed.global_bucket.as_ref(), HostBucket::Compact { .. }),
        "路径数回落到阈值以内后应降级为紧凑桶"
    );
    assert!(
        removed
            .match_route_fast_entry("/svc-0/v1/items", "GET", None, |_, _| {})
            .is_none()
    );
    assert!(
        removed
            .match_route_fast_entry("/svc-1/v1/items", "GET", None, |_, _| {})
            .is_some()
    );
}

mod property_tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn catch_all_matches_generated_segment_paths(
            segments in prop::collection::vec("[a-z][a-z0-9-]{0,12}", 0..6),
            method in "[A-Z]{3,7}",
        ) {
            let mut definition = RouteDefinition::new("catch-all", "lb://svc");
            definition.predicates.path = Some(vec!["/api/**".to_string()]);
            let registry = RouteRegistry::new(vec![definition]).expect("测试路由应构建成功");
            let path = if segments.is_empty() {
                "/api".to_string()
            } else {
                format!("/api/{}", segments.join("/"))
            };
            prop_assert!(registry
                .match_route_fast(&path, &method, None, |_, _| ())
                .is_some());
        }
    }
}
