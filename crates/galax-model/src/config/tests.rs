use super::models::{
    DynamicConfig, McpGlobalConfig, McpServiceConfig, OpenapiConfig, OpenapiLocation, RuntimeConfig,
};
use super::validation::validate_route_entity;
use crate::route::RouteDefinition;
use crate::service::ServiceConfig;

#[test]
fn empty_dynamic_config_serializes_to_empty_object() {
    let config = DynamicConfig::default();
    let json = serde_json::to_string(&config).unwrap();
    assert_eq!(json, "{}");

    let parsed: DynamicConfig = serde_json::from_str("{}").unwrap();
    assert!(parsed.routes.is_empty());
    assert!(parsed.global_plugins.is_empty());
    assert!(parsed.services.is_empty());
    assert!(parsed.certificates.is_empty());
    assert!(parsed.domains.is_empty());
    assert_eq!(parsed.mcp, McpGlobalConfig::default());
    assert!(parsed.mcp_services.is_empty());
    assert!(parsed.discovery_sources.is_empty());
}

#[test]
fn dynamic_config_rejects_unknown_top_level_field() {
    let err = serde_json::from_str::<DynamicConfig>(r#"{"unknown_field":1}"#)
        .expect_err("动态配置顶层字段拼写错误必须显式失败");
    assert!(
        err.to_string().contains("unknown field"),
        "错误信息应指出未知字段，实际: {err}"
    );
}

#[test]
fn mcp_service_defaults_match_frontend_form_contract() {
    let parsed: McpServiceConfig = serde_json::from_str(
        r#"{"id":"petstore","openapi":{"source":{"type":"remote","url":"https://example.com/openapi.json"}}}"#,
    )
    .expect("仅填必填项应可反序列化");
    assert!(parsed.enabled, "enabled 默认应为 true");
    assert_eq!(parsed.openapi.include, Vec::<String>::new());
    assert_eq!(parsed.openapi.exclude, Vec::<String>::new());
    match parsed.openapi.source {
        OpenapiLocation::Remote {
            refresh_interval, ..
        } => assert_eq!(refresh_interval, 0, "远程刷新间隔默认 0（禁用定时刷新）"),
        other => panic!("期望 Remote 来源，实际: {other:?}"),
    }
}

#[test]
fn default_mcp_config_is_default_fn() {
    let config = McpGlobalConfig::default();
    assert!(config.is_default());
}

#[test]
fn dynamic_config_with_mcp_services_validates() {
    let mut config = DynamicConfig::default();
    config.services.insert(
        "petstore".to_string(),
        ServiceConfig {
            protocol: crate::upstream::UpstreamProtocol::Http,
            tls: false,
            ..Default::default()
        },
    );
    config.mcp_services.push(McpServiceConfig {
        id: "petstore".to_string(),
        enabled: true,
        description: Some("宠物商店".to_string()),
        base_path: None,
        openapi: OpenapiConfig {
            source: OpenapiLocation::Local {
                path: "tests/fixtures/petstore.json".to_string(),
            },
            include: vec![],
            exclude: vec![],
        },
        upstream: Some("petstore".to_string()),
        tool_governance: Default::default(),
    });
    assert!(config.validate().is_ok());
}

#[test]
fn service_config_rejects_unknown_fields() {
    let err = serde_json::from_str::<ServiceConfig>(
        r#"{"lb_policy":"round_robin","timeoutt":{"read":1}}"#,
    )
    .expect_err("服务配置字段拼写错误必须显式失败");
    assert!(
        err.to_string().contains("unknown field"),
        "错误信息应指出未知字段，实际: {err}"
    );
}

#[test]
fn route_definition_rejects_unknown_fields() {
    let err = serde_json::from_str::<RouteDefinition>(
        r#"{"id":"r1","uri":"http://127.0.0.1:8080","predicate":{}}"#,
    )
    .expect_err("路由配置字段拼写错误必须显式失败");
    assert!(
        err.to_string().contains("unknown field"),
        "错误信息应指出未知字段，实际: {err}"
    );
}

#[test]
fn openapi_location_rejects_unknown_variant_field() {
    let err = serde_json::from_str::<OpenapiLocation>(
        r#"{"type":"remote","url":"https://example.com/openapi.json","refresh_intervall":5}"#,
    )
    .expect_err("OpenAPI 来源字段拼写错误必须显式失败");
    assert!(
        err.to_string().contains("unknown field"),
        "错误信息应指出未知字段，实际: {err}"
    );
}

#[test]
fn dynamic_config_rejects_reserved_mcp_id() {
    for reserved in ["sse", "messages"] {
        let mut config = DynamicConfig::default();
        config.mcp_services.push(McpServiceConfig {
            id: reserved.to_string(),
            enabled: true,
            description: None,
            base_path: None,
            openapi: OpenapiConfig {
                source: OpenapiLocation::Local {
                    path: "tests/fixtures/petstore.json".to_string(),
                },
                include: vec![],
                exclude: vec![],
            },
            upstream: None,
            tool_governance: Default::default(),
        });
        let err = config.validate().unwrap_err();
        assert!(
            format!("{err:?}").contains("保留字"),
            "应拒绝保留字 [{reserved}]: {err:?}"
        );
    }
}

#[test]
fn dynamic_config_rejects_mcp_id_with_underscore() {
    let mut config = DynamicConfig::default();
    config.mcp_services.push(McpServiceConfig {
        id: "pet_store".to_string(),
        enabled: true,
        description: None,
        base_path: None,
        openapi: OpenapiConfig {
            source: OpenapiLocation::Local {
                path: "tests/fixtures/petstore.json".to_string(),
            },
            include: vec![],
            exclude: vec![],
        },
        upstream: None,
        tool_governance: Default::default(),
    });
    let err = config.validate().unwrap_err();
    assert!(
        format!("{err:?}").contains("下划线"),
        "应拒绝含下划线的 id: {err:?}"
    );
}

#[test]
fn dynamic_config_rejects_mcp_id_with_bad_chars() {
    for bad in [
        "pet/store",
        "pet?store",
        "pet#store",
        "pet store",
        "pet%20store",
        "pet.store",
    ] {
        let mut config = DynamicConfig::default();
        config.mcp_services.push(McpServiceConfig {
            id: bad.to_string(),
            enabled: true,
            description: None,
            base_path: None,
            openapi: OpenapiConfig {
                source: OpenapiLocation::Local {
                    path: "tests/fixtures/petstore.json".to_string(),
                },
                include: vec![],
                exclude: vec![],
            },
            upstream: None,
            tool_governance: Default::default(),
        });
        let err = config.validate().unwrap_err();
        assert!(
            format!("{err:?}").contains("非法字符"),
            "应拒绝含非法字符的 id [{bad}]: {err:?}"
        );
    }
}

#[test]
fn dynamic_config_rejects_unknown_upstream() {
    let mut config = DynamicConfig::default();
    config.mcp_services.push(McpServiceConfig {
        id: "petstore".to_string(),
        enabled: true,
        description: None,
        base_path: None,
        openapi: OpenapiConfig {
            source: OpenapiLocation::Local {
                path: "tests/fixtures/petstore.json".to_string(),
            },
            include: vec![],
            exclude: vec![],
        },
        upstream: Some("nonexistent-svc".to_string()),
        tool_governance: Default::default(),
    });
    let err = config.validate().unwrap_err();
    assert!(
        format!("{err:?}").contains("未在 services 段声明"),
        "应拒绝未声明的上游: {err:?}"
    );
}

#[test]
fn dynamic_config_rejects_base_path_conflict_with_prefix() {
    let mut config = DynamicConfig::default();
    config.mcp.path_prefix = "/mcp-servers".to_string();
    config.mcp_services.push(McpServiceConfig {
        id: "petstore".to_string(),
        enabled: true,
        description: None,
        base_path: Some("/mcp-servers".to_string()),
        openapi: OpenapiConfig {
            source: OpenapiLocation::Local {
                path: "tests/fixtures/petstore.json".to_string(),
            },
            include: vec![],
            exclude: vec![],
        },
        upstream: None,
        tool_governance: Default::default(),
    });
    let err = config.validate().unwrap_err();
    assert!(
        format!("{err:?}").contains("冲突"),
        "应拒绝与 path_prefix 相同的 base_path: {err:?}"
    );

    // 互为前缀也应拒绝
    config.mcp_services[0].base_path = Some("/mcp-servers/nested".to_string());
    let err = config.validate().unwrap_err();
    assert!(
        format!("{err:?}").contains("互为前缀"),
        "应拒绝与 path_prefix 互为前缀的 base_path: {err:?}"
    );
}

#[test]
fn dynamic_config_rejects_base_path_duplicate_and_overlap() {
    let mut config = DynamicConfig::default();
    config.mcp_services.push(McpServiceConfig {
        id: "svc1".to_string(),
        enabled: true,
        description: None,
        base_path: Some("/api/tools".to_string()),
        openapi: OpenapiConfig {
            source: OpenapiLocation::Local {
                path: "tests/fixtures/petstore.json".to_string(),
            },
            include: vec![],
            exclude: vec![],
        },
        upstream: None,
        tool_governance: Default::default(),
    });
    config.mcp_services.push(McpServiceConfig {
        id: "svc2".to_string(),
        enabled: true,
        description: None,
        base_path: Some("/api/tools".to_string()),
        openapi: OpenapiConfig {
            source: OpenapiLocation::Local {
                path: "tests/fixtures/petstore.json".to_string(),
            },
            include: vec![],
            exclude: vec![],
        },
        upstream: None,
        tool_governance: Default::default(),
    });
    let err = config.validate().unwrap_err();
    assert!(
        format!("{err:?}").contains("重复"),
        "应拒绝重复的 base_path: {err:?}"
    );

    // 互为前缀也应拒绝
    config.mcp_services[1].base_path = Some("/api/tools/sub".to_string());
    let err = config.validate().unwrap_err();
    assert!(
        format!("{err:?}").contains("互为前缀"),
        "应拒绝互为前缀的 base_path: {err:?}"
    );
}

#[test]
fn modified_mcp_config_serialized() {
    let mut config = DynamicConfig::default();
    config.mcp.path_prefix = "/custom-mcp".to_string();
    let json = serde_json::to_string(&config).unwrap();
    assert!(
        json.contains("\"mcp\":"),
        "修改后的 MCP 配置必须包含在 JSON 中"
    );
    assert!(json.contains("\"path_prefix\":\"/custom-mcp\""));

    let parsed: DynamicConfig = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.mcp.path_prefix, "/custom-mcp");
}

#[test]
fn legacy_admin_users_field_is_rejected_and_not_serialized() {
    let config = DynamicConfig::from_runtime(RuntimeConfig {
        routes: vec![RouteDefinition::new("r1", "lb://svc")],
        ..Default::default()
    });
    let value = serde_json::to_value(&config).expect("序列化应成功");
    assert!(value.get("routes").is_some());
    assert!(value.get("users").is_none(), "管理端数据不得进入动态配置");

    let err = serde_json::from_str::<DynamicConfig>(r#"{"users":[]}"#)
        .expect_err("旧管理面字段必须被拒绝");
    assert!(err.to_string().contains("unknown field"), "实际: {err}");
}

fn mcp_with_prefix(prefix: &str) -> DynamicConfig {
    let mut config = DynamicConfig::default();
    config.mcp.path_prefix = prefix.to_string();
    config
}

#[test]
fn validate_rejects_bad_mcp_path_prefix() {
    let err = mcp_with_prefix("")
        .validate()
        .expect_err("空 path_prefix 应拒绝");
    assert!(format!("{err:?}").contains("不能为空"), "实际: {err:?}");
    let err = mcp_with_prefix("mcp-servers")
        .validate()
        .expect_err("无前导斜杠的 path_prefix 应拒绝");
    assert!(format!("{err:?}").contains("/ 开头"), "实际: {err:?}");
    let err = mcp_with_prefix("/mcp/")
        .validate()
        .expect_err("结尾斜杠应拒绝");
    assert!(format!("{err:?}").contains("/ 结尾"), "实际: {err:?}");
    assert!(mcp_with_prefix("/").validate().is_ok());
    assert!(mcp_with_prefix("/mcp").validate().is_ok());
}

#[test]
fn validate_route_entity_rejects_unknown_scheme() {
    for uri in [
        "lb://user-service",
        "lbs://secure-svc",
        "http://127.0.0.1:8080",
        "https://api.example.com",
        "ws://backend:8080",
        "127.0.0.1:8080",
        "static://web",
    ] {
        let mut def = RouteDefinition::new("r", uri);
        def.predicates.path = Some(vec!["/x/**".to_string()]);
        assert!(
            validate_route_entity(&def).is_ok(),
            "合法 uri [{}] 应通过",
            uri
        );
    }

    for uri in ["ftp://x", "grpc://svc", "file:///tmp/a"] {
        let mut def = RouteDefinition::new("r", uri);
        def.predicates.path = Some(vec!["/x/**".to_string()]);
        let err =
            validate_route_entity(&def).expect_err(&format!("未识别 scheme [{}] 应拒绝", uri));
        assert!(
            format!("{err:?}").contains("未识别的 scheme"),
            "错误信息应指明 scheme 问题,实际: {err:?}"
        );
    }
}

#[test]
fn validate_runtime_rejects_dangling_static_site_reference() {
    let mut def = RouteDefinition::new("frontend", "static://web");
    def.predicates.path = Some(vec!["/**".to_string()]);
    let config = RuntimeConfig {
        routes: vec![def],
        ..Default::default()
    };
    let err = config.validate().expect_err("引用不存在的静态站点应拒绝");
    assert!(
        format!("{err:?}").contains("静态站点 [web] 不存在"),
        "错误信息应指明缺失站点,实际: {err:?}"
    );

    let config = RuntimeConfig {
        routes: vec![RouteDefinition::new("frontend", "static://web")],
        static_sites: vec![galax_model_static_site()],
        ..Default::default()
    };
    assert!(config.validate().is_ok(), "站点存在时路由引用应通过");
}

fn galax_model_static_site() -> crate::static_site::StaticSiteConfig {
    crate::static_site::StaticSiteConfig {
        id: "web".to_string(),
        root: "./dist".to_string(),
        ..Default::default()
    }
}
