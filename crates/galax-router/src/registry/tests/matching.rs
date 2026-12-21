use std::collections::HashMap;

use galax_model::{HeaderMatch, Predicates, RegexSpec, RouteDefinition};

use crate::RouteRegistryError;
use crate::registry::RouteRegistry;
use crate::registry::builder::extract_formatted_patterns;
use crate::registry::pattern::format_matchit_path;
use crate::route::Route;

#[test]
fn test_route_matching() {
    let mut def = RouteDefinition::new("user-service", "lb://user-service");
    def.predicates = Predicates {
        path: Some(vec!["/user/**".to_string()]),
        // 多方法 OR:GET 与 POST 任一命中即通过
        method: Some(vec!["GET".to_string(), "POST".to_string()]),
        header: Some(HashMap::from([(
            "X-Auth".to_string(),
            HeaderMatch::Exact("Admin".to_string()),
        )])),
        ..Default::default()
    };

    let registry = RouteRegistry::new(vec![def]).unwrap();
    let mut headers = HashMap::new();
    headers.insert("x-auth".to_string(), "Admin".to_string());

    // 匹配成功(GET 命中 Method 列表)
    let matched = registry.match_route("/user/profile/info", "GET", None, |n| {
        headers.get(n).map(|s| s.as_str())
    });
    assert!(matched.is_some());
    let (route, params) = matched.unwrap();
    assert_eq!(route.id.as_ref(), "user-service");
    let path_param = params
        .iter()
        .find(|(k, _)| k == "path")
        .map(|(_, v)| v.as_str())
        .unwrap();
    assert_eq!(path_param, "profile/info");

    // Method 多方法 OR:POST 也应命中
    let matched_post = registry.match_route("/user/profile/info", "POST", None, |n| {
        headers.get(n).map(|s| s.as_str())
    });
    assert!(matched_post.is_some());

    // 方法不匹配(PUT 不在列表)
    let matched_wrong_method = registry.match_route("/user/profile/info", "PUT", None, |n| {
        headers.get(n).map(|s| s.as_str())
    });
    assert!(matched_wrong_method.is_none());

    // 请求头不匹配
    let mut bad_headers = HashMap::new();
    bad_headers.insert("x-auth".to_string(), "User".to_string());
    let matched_wrong_header = registry.match_route("/user/profile/info", "GET", None, |n| {
        bad_headers.get(n).map(|s| s.as_str())
    });
    assert!(matched_wrong_header.is_none());
}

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

    let headers = HashMap::from([("x-env".to_string(), "gray".to_string())]);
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
    // 覆盖 Header 三种匹配方式:精确 / 前缀 / 正则,多键值对之间 AND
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

    // 三个头都满足 → 命中
    let ok = |n: &str| -> Option<&'static str> {
        match n {
            "x-exact" => Some("v1"),
            "x-prefix" => Some("Bearer abc123"),
            "x-version" => Some("v2.3"),
            _ => None,
        }
    };
    assert!(registry.match_route("/api/x", "GET", None, ok).is_some());

    // 前缀不满足 → 不命中
    let bad_prefix = |n: &str| -> Option<&'static str> {
        match n {
            "x-exact" => Some("v1"),
            "x-prefix" => Some("Basic abc"), // 非 Bearer 前缀
            "x-version" => Some("v2.3"),
            _ => None,
        }
    };
    assert!(
        registry
            .match_route("/api/x", "GET", None, bad_prefix)
            .is_none()
    );

    // 正则不满足 → 不命中
    let bad_regex = |n: &str| -> Option<&'static str> {
        match n {
            "x-exact" => Some("v1"),
            "x-prefix" => Some("Bearer abc123"),
            "x-version" => Some("vX.Y"), // 不匹配 ^v\d+\.\d+$
            _ => None,
        }
    };
    assert!(
        registry
            .match_route("/api/x", "GET", None, bad_regex)
            .is_none()
    );

    // 精确不满足 → 不命中
    let bad_exact = |n: &str| -> Option<&'static str> {
        match n {
            "x-exact" => Some("v2"), // 非 v1
            "x-prefix" => Some("Bearer abc123"),
            "x-version" => Some("v2.3"),
            _ => None,
        }
    };
    assert!(
        registry
            .match_route("/api/x", "GET", None, bad_exact)
            .is_none()
    );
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
    assert!(matches!(err, RouteRegistryError::InvalidPathPattern { .. }));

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
    let route = Route::from(def);
    let patterns = extract_formatted_patterns(&route).expect("路径模式应提取成功");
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
fn test_generic_route_registry_with_payload() {
    let mut def = RouteDefinition::new("compiled-r1", "lb://svc-1");
    def.predicates = Predicates {
        path: Some(vec!["/orders/**".to_string()]),
        host: Some(vec!["API.Example.COM".to_string()]),
        ..Default::default()
    };
    let registry: RouteRegistry<usize> =
        RouteRegistry::with_payload(vec![def], |route| Ok(route.id.len())).unwrap();

    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::HOST,
        http::HeaderValue::from_static("api.example.com:8443"),
    );
    let hit = registry
        .match_route_fast_entry("/orders/123", "GET", None, &headers)
        .expect("大小写混合+端口的精确 Host 桶应通过栈缓冲零分配命中");
    assert_eq!(hit.route.id.as_ref(), "compiled-r1");
    assert_eq!(hit.payload, "compiled-r1".len());
}

#[test]
fn test_empty_method_predicate_rejected() {
    let mut def = RouteDefinition::new("empty-method", "lb://svc");
    def.predicates.method = Some(vec![]);
    let err = RouteRegistry::new(vec![def])
        .err()
        .expect("空 method 列表必须被拒绝");
    assert!(matches!(err, RouteRegistryError::InvalidMethod { .. }));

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

mod property_tests {
    use galax_model::RouteDefinition;
    use proptest::prelude::*;

    use crate::registry::RouteRegistry;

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
