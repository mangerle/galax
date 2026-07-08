//! galax-router 是网关项目的路由与断言核心模块。
//! 它定义了路由定义、运行时路由、断言类型，并利用 `matchit` 实现了高性能的路由匹配。

pub mod predicates;
pub mod registry;
pub mod route;

pub use predicates::{HeaderMatch, Predicates, RegexSpec};
pub use registry::RouteRegistry;
pub use route::{PluginDefinition, Route, RouteDefinition, TimeoutConfig, UpstreamTarget};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn test_route_matching() {
        let def = RouteDefinition {
            id: "user-service".to_string(),
            uri: "lb://user-service".to_string(),
            predicates: Predicates {
                path: Some(vec!["/user/**".to_string()]),
                // 多方法 OR:GET 与 POST 任一命中即通过
                method: Some(vec!["GET".to_string(), "POST".to_string()]),
                header: Some(HashMap::from([(
                    "X-Auth".to_string(),
                    HeaderMatch::Exact("Admin".to_string()),
                )])),
                ..Default::default()
            },
            plugins: vec![],
            strip_prefix: None,
            strip_index: None,
            timeout: None,
        };

        let registry = RouteRegistry::new(vec![def]).unwrap();
        let mut headers = HashMap::new();
        headers.insert("X-Auth".to_string(), "Admin".to_string());

        // 匹配成功(GET 命中 Method 列表)
        let matched = registry.match_route("/user/profile/info", "GET", |n| {
            headers.get(n).map(|s| s.as_str())
        });
        assert!(matched.is_some());
        let (route, params) = matched.unwrap();
        assert_eq!(route.id, "user-service");
        assert_eq!(params.get("path").unwrap(), "profile/info");

        // Method 多方法 OR:POST 也应命中
        let matched_post = registry.match_route("/user/profile/info", "POST", |n| {
            headers.get(n).map(|s| s.as_str())
        });
        assert!(matched_post.is_some());

        // 方法不匹配(PUT 不在列表)
        let matched_wrong_method = registry.match_route("/user/profile/info", "PUT", |n| {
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

    #[test]
    fn test_header_match_modes() {
        // 覆盖 Header 三种匹配方式:精确 / 前缀 / 正则,多键值对之间 AND
        let def = RouteDefinition {
            id: "header-test".to_string(),
            uri: "lb://svc".to_string(),
            predicates: Predicates {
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
            },
            plugins: vec![],
            strip_prefix: None,
            strip_index: None,
            timeout: None,
        };

        let registry = RouteRegistry::new(vec![def]).unwrap();

        // 三个头都满足 → 命中
        let ok = |n: &str| -> Option<&'static str> {
            match n {
                "X-Exact" => Some("v1"),
                "X-Prefix" => Some("Bearer abc123"),
                "X-Version" => Some("v2.3"),
                _ => None,
            }
        };
        assert!(registry.match_route("/api/x", "GET", ok).is_some());

        // 前缀不满足 → 不命中
        let bad_prefix = |n: &str| -> Option<&'static str> {
            match n {
                "X-Exact" => Some("v1"),
                "X-Prefix" => Some("Basic abc"), // 非 Bearer 前缀
                "X-Version" => Some("v2.3"),
                _ => None,
            }
        };
        assert!(registry.match_route("/api/x", "GET", bad_prefix).is_none());

        // 正则不满足 → 不命中
        let bad_regex = |n: &str| -> Option<&'static str> {
            match n {
                "X-Exact" => Some("v1"),
                "X-Prefix" => Some("Bearer abc123"),
                "X-Version" => Some("vX.Y"), // 不匹配 ^v\d+\.\d+$
                _ => None,
            }
        };
        assert!(registry.match_route("/api/x", "GET", bad_regex).is_none());

        // 精确不满足 → 不命中
        let bad_exact = |n: &str| -> Option<&'static str> {
            match n {
                "X-Exact" => Some("v2"), // 非 v1
                "X-Prefix" => Some("Bearer abc123"),
                "X-Version" => Some("v2.3"),
                _ => None,
            }
        };
        assert!(registry.match_route("/api/x", "GET", bad_exact).is_none());
    }

    #[test]
    fn test_header_match_deserialize() {
        // 验证 internally tagged 形态:match 标签 + value 内容,三者写法对齐
        let json = r#"{"Header":{
            "x-test":{"match":"exact","value":"ss"},
            "x-gray":{"match":"prefix","value":"ssss"},
            "x-version":{"match":"regex","value":"^v\\d+$"}
        }}"#;
        let preds: Predicates = serde_json::from_str(json).unwrap();
        let headers = preds.header.unwrap();
        assert!(matches!(headers.get("x-test"), Some(HeaderMatch::Exact(_))));
        assert!(matches!(
            headers.get("x-gray"),
            Some(HeaderMatch::Prefix(_))
        ));
        assert!(matches!(
            headers.get("x-version"),
            Some(HeaderMatch::Regex(_))
        ));

        // 匹配行为
        assert!(headers["x-test"].matches("ss"));
        assert!(!headers["x-test"].matches("ss2"));
        assert!(headers["x-gray"].matches("ssss123"));
        assert!(headers["x-version"].matches("v1"));
        assert!(!headers["x-version"].matches("vX"));
    }

    #[test]
    fn test_invalid_regex_rejected_at_deserialize() {
        // 非法正则在反序列化时即被拒绝,不会延迟到路由构建或请求期
        let json = r#"{"Header":{"X-Bad":{"match":"regex","value":"[invalid"}}}"#;
        let result: Result<Predicates, _> = serde_json::from_str(json);
        assert!(result.is_err(), "非法正则应在反序列化时被拒绝");
    }
}
