use super::route::*;
use galax_common::{HeaderMatch, RegexSpec, RouteDefinition};
use validator::Validate;

fn make_valid_route() -> FrontendRoute {
    FrontendRoute {
        name: "test_route".to_string(),
        order: Some(0),
        domains: vec![],
        host_matcher: None,
        paths: vec!["/api".to_string()],
        methods: vec![],
        headers: vec![],
        queries: vec![],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
        upstream_type: "lb".to_string(),
        service_name: Some("test-service".to_string()),
        direct_host: None,
        is_websocket: false,
        scheme: None,
        tls: None,
    }
}

#[test]
fn test_frontend_route_validation_success() {
    let route = make_valid_route();
    assert!(route.validate().is_ok());
}

#[test]
fn test_frontend_route_validation_empty_name() {
    let mut route = make_valid_route();
    route.name = "".to_string();
    let res = route.validate();
    assert!(res.is_err());
    let errs = res.unwrap_err();
    assert!(errs.field_errors().contains_key("name"));
}

#[test]
fn test_frontend_route_validation_invalid_name_chars() {
    let mut route = make_valid_route();
    route.name = "test\u{1}route".to_string();
    let res = route.validate();
    assert!(res.is_err());
    let errs = res.unwrap_err();
    assert!(errs.field_errors().contains_key("name"));
}

#[test]
fn test_frontend_route_validation_accepts_storage_valid_ids() {
    let mut route = make_valid_route();
    route.name = "user.api.v2".to_string();
    assert!(
        route.validate().is_ok(),
        "含点 id 必须通过校验(存储层仅要求非空)"
    );
    route.name =
        "v1_internal_gateway_route_with_a_very_long_name_over_fifty_chars_1234567890".to_string();
    assert!(
        route.validate().is_ok(),
        "超 50 字符的存储层合法 id 必须通过校验"
    );
    route.name = "用户服务-路由".to_string();
    assert!(route.validate().is_ok());
}

#[test]
fn test_frontend_route_validation_empty_paths() {
    let mut route = make_valid_route();
    route.paths = vec![];
    let res = route.validate();
    assert!(res.is_err());
    let errs = res.unwrap_err();
    assert!(errs.field_errors().contains_key("paths"));
}

#[test]
fn test_frontend_to_route_def_error_formatting() {
    let mut route = make_valid_route();
    route.name = "invalid\u{1}name".to_string();
    route.paths = vec![];
    let res = frontend_to_route_def(&route);
    assert!(res.is_err());
    let err_msg = res.err().unwrap();
    assert!(err_msg.contains("name"));
    assert!(err_msg.contains("paths"));
}

#[test]
fn test_frontend_to_route_def_escapes_domain_dots() {
    let mut route = make_valid_route();
    route.domains = vec![
        "api.example.com".to_string(),
        "api2.example.com".to_string(),
    ];
    let def = frontend_to_route_def(&route).unwrap();
    let host = def
        .predicates
        .header
        .as_ref()
        .and_then(|h| h.get("Host"))
        .unwrap();
    match host {
        HeaderMatch::Regex(spec) => {
            assert!(spec.is_match("api.example.com"));
            assert!(spec.is_match("api2.example.com"));
            assert!(!spec.is_match("apiXexampleXcom"));
        }
        _ => panic!("多域名应生成 Regex 匹配"),
    }
}

#[test]
fn test_route_def_host_roundtrip_wildcard() {
    let mut route = make_valid_route();
    route.domains = vec!["*.example.com".to_string()];
    let def = frontend_to_route_def(&route).unwrap();
    assert_eq!(def.predicates.host, Some(vec!["*.example.com".to_string()]));
    assert!(
        def.predicates
            .header
            .as_ref()
            .and_then(|h| h.get("Host"))
            .is_none()
    );

    let frontend = route_def_to_frontend(&def);
    assert_eq!(frontend.domains, vec!["*.example.com".to_string()]);
}

#[test]
fn test_route_def_host_roundtrip_plain_domains() {
    let mut route = make_valid_route();
    route.domains = vec![
        "api.example.com".to_string(),
        "api2.example.com".to_string(),
    ];
    let def = frontend_to_route_def(&route).unwrap();
    assert_eq!(
        def.predicates.host,
        Some(vec![
            "api.example.com".to_string(),
            "api2.example.com".to_string()
        ])
    );
    assert!(
        def.predicates
            .header
            .as_ref()
            .and_then(|h| h.get("Host"))
            .is_some()
    );

    let frontend = route_def_to_frontend(&def);
    assert_eq!(
        frontend.domains,
        vec![
            "api.example.com".to_string(),
            "api2.example.com".to_string()
        ]
    );
}

fn route_with_host_header(matcher: HeaderMatch) -> RouteDefinition {
    let route = make_valid_route();
    let def = frontend_to_route_def(&route).unwrap();
    let mut pred = def.predicates;
    let mut header = pred.header.unwrap_or_default();
    header.insert("Host".to_string(), matcher);
    pred.header = Some(header);
    RouteDefinition {
        id: pred_path_route_id(),
        uri: "lb://test-service".to_string(),
        order: 0,
        predicates: pred,
        plugins: vec![],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
    }
}

fn pred_path_route_id() -> String {
    "test_route".to_string()
}

#[test]
fn test_host_regex_roundtrip_preserved() {
    let re = RegexSpec::new(r"^(api|web)\.example\.com$").unwrap();
    let frontend = route_def_to_frontend(&route_with_host_header(HeaderMatch::Regex(re)));
    assert!(
        frontend.domains.is_empty(),
        "非平凡正则不得拆成假域名,实际 domains: {:?}",
        frontend.domains
    );
    let HostMatcherRaw::Regex { pattern } = frontend.host_matcher.clone().unwrap() else {
        panic!("应保留原始正则");
    };
    assert_eq!(pattern, r"^(api|web)\.example\.com$");

    let def = frontend_to_route_def(&frontend).unwrap();
    let host = def
        .predicates
        .header
        .as_ref()
        .and_then(|h| h.get("Host"))
        .unwrap();
    match host {
        HeaderMatch::Regex(spec) => {
            assert!(spec.is_match("api.example.com"));
            assert!(spec.is_match("web.example.com"));
            assert!(!spec.is_match("apiXexampleXcom"));
        }
        _ => panic!("非平凡正则应原样保留为 Regex"),
    }
}

#[test]
fn test_host_regex_any_prefix_roundtrip_preserved() {
    let re = RegexSpec::new(r"^.*\.example\.com$").unwrap();
    let frontend = route_def_to_frontend(&route_with_host_header(HeaderMatch::Regex(re)));
    assert!(frontend.domains.is_empty());
    let HostMatcherRaw::Regex { pattern } = frontend.host_matcher.clone().unwrap() else {
        panic!("应保留原始正则");
    };
    assert_eq!(pattern, r"^.*\.example\.com$");
    let def = frontend_to_route_def(&frontend).unwrap();
    let host = def
        .predicates
        .header
        .as_ref()
        .and_then(|h| h.get("Host"))
        .unwrap();
    match host {
        HeaderMatch::Regex(spec) => {
            assert!(spec.is_match("a.example.com"));
            assert!(spec.is_match("a.b.example.com"));
        }
        _ => panic!("应保留为 Regex"),
    }
}

#[test]
fn test_host_prefix_roundtrip_preserved() {
    let frontend = route_def_to_frontend(&route_with_host_header(HeaderMatch::Prefix(
        "api.".to_string(),
    )));
    let HostMatcherRaw::Prefix { value } = frontend.host_matcher.clone().unwrap() else {
        panic!("前缀匹配应原样往返");
    };
    assert_eq!(value, "api.");

    let def = frontend_to_route_def(&frontend).unwrap();
    let host = def
        .predicates
        .header
        .as_ref()
        .and_then(|h| h.get("Host"))
        .unwrap();
    match host {
        HeaderMatch::Prefix(v) => assert_eq!(v, "api."),
        _ => panic!("前缀匹配应保留为 Prefix,实际: {:?}", host),
    }
}

#[test]
fn test_host_regex_simple_alternation_still_domains() {
    let re = RegexSpec::new(r"^(a\.com|b\.com)$").unwrap();
    let frontend = route_def_to_frontend(&route_with_host_header(HeaderMatch::Regex(re)));
    assert_eq!(frontend.domains, vec!["a.com", "b.com"]);
    assert!(frontend.host_matcher.is_none());
}

#[test]
fn test_host_regex_unanchored_preserved_raw() {
    let re = RegexSpec::new(r"api|web").unwrap();
    let frontend = route_def_to_frontend(&route_with_host_header(HeaderMatch::Regex(re)));
    assert!(
        frontend.domains.is_empty(),
        "未锚定正则不得拆解为域名,实际: {:?}",
        frontend.domains
    );
    assert!(
        matches!(
            frontend.host_matcher,
            Some(HostMatcherRaw::Regex { ref pattern }) if pattern == "api|web"
        ),
        "未锚定正则必须原样往返,实际: {:?}",
        frontend.host_matcher
    );
}

#[test]
fn test_host_regex_top_level_alternation_preserved_raw() {
    let re = RegexSpec::new(r"^api|web$").unwrap();
    let frontend = route_def_to_frontend(&route_with_host_header(HeaderMatch::Regex(re)));
    assert!(
        frontend.domains.is_empty(),
        "顶层交替正则不得拆解为域名,实际: {:?}",
        frontend.domains
    );
    assert!(
        matches!(
            frontend.host_matcher,
            Some(HostMatcherRaw::Regex { ref pattern }) if pattern == "^api|web$"
        ),
        "顶层交替正则必须原样往返,实际: {:?}",
        frontend.host_matcher
    );
}

#[test]
fn test_wildcard_host_with_exact_header_preserved() {
    let route = make_valid_route();
    let mut def = frontend_to_route_def(&route).unwrap();
    let mut pred = def.predicates;
    pred.host = Some(vec!["*.example.com".to_string()]);
    let mut header = pred.header.unwrap_or_default();
    header.insert(
        "Host".to_string(),
        HeaderMatch::Exact("api.example.com".to_string()),
    );
    pred.header = Some(header);
    def.predicates = pred;

    let frontend = route_def_to_frontend(&def);
    assert_eq!(
        frontend.domains,
        vec!["*.example.com".to_string()],
        "精确值不得并入 domains,否则任意子域被放行"
    );
    let HostMatcherRaw::Regex { pattern } = frontend.host_matcher.clone().unwrap() else {
        panic!("通配+精确并存时应生成 Regex host_matcher");
    };
    assert_eq!(pattern, r"(?i)^api\.example\.com(?::\d{1,5})?$");

    let def2 = frontend_to_route_def(&frontend).unwrap();
    assert_eq!(
        def2.predicates.host,
        Some(vec!["*.example.com".to_string()])
    );
    match def2.predicates.header.as_ref().and_then(|h| h.get("Host")) {
        Some(HeaderMatch::Regex(spec)) => {
            assert!(spec.is_match("api.example.com"));
            assert!(spec.is_match("API.Example.Com"));
            assert!(spec.is_match("api.example.com:8080"));
            assert!(!spec.is_match("evil.example.com"));
            assert!(!spec.is_match("notapi.example.com"));
        }
        other => panic!("应保留精确约束为 Regex,实际: {:?}", other),
    }
}

#[test]
fn test_derived_host_header_matches_host_predicate_semantics() {
    let mut route = make_valid_route();
    route.domains = vec!["Api.Example.com".to_string()];
    let def = frontend_to_route_def(&route).unwrap();

    assert_eq!(
        def.predicates.host,
        Some(vec!["Api.Example.com".to_string()])
    );
    match def.predicates.header.as_ref().and_then(|h| h.get("Host")) {
        Some(HeaderMatch::Regex(spec)) => {
            assert!(spec.is_match("api.example.com"));
            assert!(spec.is_match("API.EXAMPLE.COM"));
            assert!(spec.is_match("api.example.com:8080"));
            assert!(!spec.is_match("apiXexampleXcom"));
            assert!(!spec.is_match("evil.example.com"));
        }
        other => panic!("派生断言应为 Regex,实际: {:?}", other),
    }
}

#[test]
fn test_generic_host_header_rule_folded() {
    let mut route = make_valid_route();
    route.headers.push(FrontendHeader {
        key: "host".to_string(),
        match_type: "EQUAL".to_string(),
        match_value: "api.example.com".to_string(),
    });
    let def = frontend_to_route_def(&route).unwrap();
    let header = def.predicates.header.unwrap();
    assert_eq!(
        header
            .keys()
            .filter(|k| k.eq_ignore_ascii_case("host"))
            .count(),
        1,
        "header_map 中只能有一个 Host 条目(大小写不敏感)"
    );
    match header.get("Host") {
        Some(HeaderMatch::Regex(spec)) => {
            assert!(spec.is_match("api.example.com"));
            assert!(spec.is_match("API.EXAMPLE.COM"));
            assert!(spec.is_match("api.example.com:8080"));
        }
        other => panic!("派生断言应为 Regex,实际: {:?}", other),
    }
}

#[test]
fn test_parse_domains_from_regex() {
    assert_eq!(
        parse_domains_from_regex("^(example.com|api.example.com)$"),
        vec!["example.com", "api.example.com"]
    );

    assert_eq!(
        parse_domains_from_regex("^(a\\.com|b\\.com)$"),
        vec!["a.com", "b.com"]
    );

    assert_eq!(parse_domains_from_regex("^a\\.com$"), vec!["a.com"]);

    assert_eq!(
        parse_domains_from_regex("\"^(a.com|b.com)$\""),
        vec!["a.com", "b.com"]
    );
}
