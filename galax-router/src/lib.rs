//! galax-router 是网关项目的路由与断言核心模块。
//! 它定义了路由定义、运行时路由、断言类型，并利用 `matchit` 实现了高性能的路由匹配。

pub mod predicates;
pub mod registry;
pub mod route;

pub use predicates::Predicate;
pub use registry::RouteRegistry;
pub use route::{PluginDefinition, Route, RouteDefinition, UpstreamTarget};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn test_route_matching() {
        let def = RouteDefinition {
            id: "user-service".to_string(),
            uri: "lb://user-service".to_string(),
            predicates: vec![
                Predicate::Path("/user/**".to_string()),
                Predicate::Method("GET".to_string()),
                Predicate::Header {
                    name: "X-Auth".to_string(),
                    value: "Admin".to_string(),
                },
            ],
            plugins: vec![],
            strip_prefix: None,
            strip_index: None,
            timeout: None,
        };

        let registry = RouteRegistry::new(vec![def]).unwrap();
        let mut headers = HashMap::new();
        headers.insert("X-Auth".to_string(), "Admin".to_string());

        // 匹配成功
        let matched = registry.match_route("/user/profile/info", "GET", |n| {
            headers.get(n).map(|s| s.as_str())
        });
        assert!(matched.is_some());
        let (route, params) = matched.unwrap();
        assert_eq!(route.id, "user-service");
        assert_eq!(params.get("path").unwrap(), "profile/info");

        // 方法不匹配
        let matched_wrong_method = registry.match_route("/user/profile/info", "POST", |n| {
            headers.get(n).map(|s| s.as_str())
        });
        assert!(matched_wrong_method.is_none());

        // 请求头不匹配
        let mut bad_headers = HashMap::new();
        bad_headers.insert("X-Auth".to_string(), "User".to_string());
        let matched_wrong_header = registry.match_route("/user/profile/info", "GET", |n| {
            bad_headers.get(n).map(|s| s.as_str())
        });
        assert!(matched_wrong_header.is_none());
    }
}
