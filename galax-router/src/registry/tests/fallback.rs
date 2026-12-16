use galax_model::{Predicates, RouteDefinition};

use crate::registry::RouteRegistry;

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
