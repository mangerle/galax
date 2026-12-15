use super::*;
use galax_model::{DiscoveryConfig, TimeoutConfig};
use std::collections::HashMap;

fn cfg_with_port(port: u16) -> GatewayConfig {
    GatewayConfig {
        http: HttpConfig {
            enabled: true,
            port,
        },
        tls: TlsConfig::default(),
        discovery: vec![],
        dynamic_route: false,
        background_threads: 1,
        dynamic_config: DynamicConfigSpec::File {
            path: "x.yaml".to_string(),
        },
        pingora: None,
        timeout: TimeoutConfig::default(),
        log: LogConfig::default(),
        observability: ObservabilityConfig::default(),
        console: AdminConsoleConfig {
            jwt_secret: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                .to_string()
                .into(),
            database: Some(AdminDatabaseConfig {
                url: "mysql://console:pass@127.0.0.1:3306/galax_console".to_string(),
                tls_sni_servername: None,
            }),
            ..Default::default()
        },
    }
}

fn cfg_with_tls_enabled() -> GatewayConfig {
    let existing = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    let mut cfg = cfg_with_port(8000);
    cfg.tls.enabled = true;
    cfg.tls.port = 8443;
    cfg.tls.cert = existing.to_string();
    cfg.tls.key = existing.to_string();
    cfg
}

#[test]
fn test_validate_rejects_zero_port() {
    let cfg = cfg_with_port(0);
    let err = cfg.validate().expect_err("http.port=0 应校验失败");
    assert!(
        format!("{:?}", err).contains("http.port"),
        "错误信息应提示 http.port,实际:{}",
        err
    );
}

#[test]
fn test_validate_accepts_nonzero_port() {
    let cfg = cfg_with_port(8000);
    assert!(cfg.validate().is_ok(), "非零端口应通过校验");
}

#[test]
fn test_gateway_config_rejects_unknown_top_level_field() {
    let mut value = yaml_serde::to_value(cfg_with_port(8000)).expect("测试配置应可序列化");
    let mapping = value.as_mapping_mut().expect("配置序列化后应为映射");
    mapping.insert(
        yaml_serde::Value::String("observabilty".to_string()),
        yaml_serde::Value::Bool(true),
    );

    let err = yaml_serde::from_value::<GatewayConfig>(value)
        .expect_err("顶层配置字段拼写错误必须显式失败");
    assert!(
        err.to_string().contains("unknown field"),
        "错误信息应指出未知字段，实际: {err}"
    );
}

#[test]
fn test_dynamic_config_spec_rejects_unknown_variant_field() {
    let yaml = r#"
type: File
path: dynamic.yaml
pathh: another.yaml
"#;
    let err = yaml_serde::from_str::<DynamicConfigSpec>(yaml)
        .expect_err("动态配置源字段拼写错误必须显式失败");
    assert!(
        err.to_string().contains("unknown field"),
        "错误信息应指出未知字段，实际: {err}"
    );
}

#[test]
fn test_validate_rejects_no_listener() {
    let mut cfg = cfg_with_port(8000);
    cfg.http.enabled = false;
    let err = cfg.validate().expect_err("无任何监听端口应校验失败");
    assert!(
        format!("{:?}", err).contains("至少需要启用一个"),
        "错误信息应提示至少启用一个监听端口,实际:{}",
        err
    );
}

#[test]
fn test_validate_accepts_https_only() {
    let mut cfg = cfg_with_tls_enabled();
    cfg.http.enabled = false;
    assert!(cfg.validate().is_ok(), "纯 HTTPS 模式应通过校验");
}

#[test]
fn test_validate_rejects_tls_enabled_missing_cert() {
    let mut cfg = cfg_with_tls_enabled();
    cfg.tls.cert = String::new();
    let err = cfg.validate().expect_err("TLS 启用但 cert 为空应校验失败");
    assert!(
        format!("{:?}", err).contains("tls.cert"),
        "错误信息应提示 tls.cert,实际:{}",
        err
    );
}

#[test]
fn test_validate_rejects_tls_enabled_nonexistent_cert() {
    let mut cfg = cfg_with_tls_enabled();
    cfg.tls.cert = "/path/does/not/exist.crt".to_string();
    let err = cfg.validate().expect_err("TLS cert 文件不存在应校验失败");
    assert!(
        format!("{:?}", err).contains("不存在"),
        "错误信息应提示文件不存在,实际:{}",
        err
    );
}

#[test]
fn test_validate_rejects_http_tls_port_conflict() {
    let mut cfg = cfg_with_tls_enabled();
    cfg.tls.port = cfg.http.port;
    let err = cfg.validate().expect_err("http/tls 端口冲突应校验失败");
    assert!(
        format!("{:?}", err).contains("不能与 tls.port 相同"),
        "错误信息应提示端口冲突,实际:{}",
        err
    );
}

#[test]
fn test_validate_rejects_empty_file_path() {
    let mut cfg = cfg_with_port(8000);
    cfg.dynamic_config = DynamicConfigSpec::File {
        path: "   ".to_string(),
    };
    let err = cfg.validate().expect_err("空 path 应校验失败");
    assert!(
        format!("{:?}", err).contains("path"),
        "错误信息应提示 path,实际:{}",
        err
    );
}

#[test]
fn test_validate_rejects_empty_nacos_server_addr() {
    let mut cfg = cfg_with_port(8000);
    cfg.dynamic_config = DynamicConfigSpec::Nacos {
        server_addr: "".to_string(),
        namespace: None,
        group: None,
        data_id: "gateway.yaml".to_string(),
        username: None,
        password: None,
    };
    let err = cfg.validate().expect_err("空 server_addr 应校验失败");
    assert!(
        format!("{:?}", err).contains("server_addr"),
        "错误信息应提示 server_addr,实际:{}",
        err
    );
}

#[test]
fn test_validate_rejects_empty_nacos_data_id() {
    let mut cfg = cfg_with_port(8000);
    cfg.dynamic_config = DynamicConfigSpec::Nacos {
        server_addr: "127.0.0.1:8848".to_string(),
        namespace: None,
        group: None,
        data_id: "  ".to_string(),
        username: None,
        password: None,
    };
    let err = cfg.validate().expect_err("空 data_id 应校验失败");
    assert!(
        format!("{:?}", err).contains("data_id"),
        "错误信息应提示 data_id,实际:{}",
        err
    );
}

#[test]
fn test_validate_accepts_etcd_and_masks_secret_in_debug() {
    let mut cfg = cfg_with_port(8000);
    cfg.dynamic_config = DynamicConfigSpec::Etcd {
        endpoints: vec!["http://127.0.0.1:2379".to_string()],
        key: "/galax/dynamic-config".to_string(),
        username: Some("root".to_string()),
        password: Some("s3cr3t".to_string().into()),
    };
    assert!(cfg.validate().is_ok(), "合法 etcd 配置应通过校验");
    let debug = format!("{:?}", cfg.dynamic_config);
    assert!(
        !debug.contains("s3cr3t") && debug.contains("******"),
        "Debug 输出必须脱敏密码: {debug}"
    );
}

#[test]
fn test_validate_rejects_invalid_etcd_config() {
    let mut cfg = cfg_with_port(8000);
    cfg.dynamic_config = DynamicConfigSpec::Etcd {
        endpoints: vec![],
        key: "/galax/dynamic-config".to_string(),
        username: None,
        password: None,
    };
    let err = cfg.validate().expect_err("空 endpoints 应校验失败");
    assert!(format!("{err:?}").contains("endpoints"));

    cfg.dynamic_config = DynamicConfigSpec::Etcd {
        endpoints: vec!["http://127.0.0.1:2379".to_string()],
        key: " ".to_string(),
        username: None,
        password: None,
    };
    let err = cfg.validate().expect_err("空 key 应校验失败");
    assert!(format!("{err:?}").contains("key"));

    cfg.dynamic_config = DynamicConfigSpec::Etcd {
        endpoints: vec!["http://127.0.0.1:2379".to_string()],
        key: "/galax/dynamic-config".to_string(),
        username: Some("root".to_string()),
        password: None,
    };
    let err = cfg.validate().expect_err("凭据未成对应校验失败");
    assert!(format!("{err:?}").contains("成对"));
}

#[test]
fn test_log_file_config_default_max_files() {
    let yaml = r#"
    enabled: true
    path: "logs/test.log"
    "#;
    let cfg: FileLogConfig = yaml_serde::from_str(yaml).unwrap();
    assert_eq!(cfg.max_files, 10);
}

#[test]
fn test_access_log_query_defaults_to_redacted() {
    assert_eq!(
        AccessLogConfig::default().query,
        AccessLogQueryPolicy::Redacted
    );
}

#[test]
fn test_validate_rejects_console_zero_port() {
    let mut cfg = cfg_with_port(8000);
    cfg.console.enabled = true;
    cfg.console.port = 0;
    let err = cfg.validate().expect_err("console.port=0 应校验失败");
    assert!(
        format!("{:?}", err).contains("console.port"),
        "错误信息应提示 console.port,实际:{}",
        err
    );
}

#[test]
fn test_validate_rejects_console_http_port_conflict() {
    let mut cfg = cfg_with_port(8000);
    cfg.console.enabled = true;
    cfg.console.port = 8000;
    let err = cfg
        .validate()
        .expect_err("console.port 与 http.port 冲突应校验失败");
    assert!(
        format!("{:?}", err).contains("console.port"),
        "错误信息应提示 console.port,实际:{}",
        err
    );
}

#[test]
fn test_validate_accepts_console_distinct_port() {
    let mut cfg = cfg_with_port(8000);
    cfg.console.enabled = true;
    cfg.console.port = 39001;
    assert!(cfg.validate().is_ok(), "console 独立端口应通过校验");
}

#[test]
fn test_validate_rejects_empty_jwt_secret_when_enabled() {
    let mut cfg = cfg_with_port(8000);
    cfg.console.enabled = true;
    cfg.console.port = 39002;
    cfg.console.jwt_secret = String::new().into();
    let err = cfg.validate().expect_err("空 jwt_secret 应校验失败");
    assert!(
        format!("{err:?}").contains("jwt_secret"),
        "期望错误信息提示 jwt_secret,实际: {err:?}"
    );
}

#[test]
fn test_validate_rejects_invalid_base64_jwt_secret() {
    let mut cfg = cfg_with_port(8000);
    cfg.console.enabled = true;
    cfg.console.port = 39003;
    cfg.console.jwt_secret = "not valid base64 !!!".to_string().into();
    let err = cfg
        .validate()
        .expect_err("非法 base64 的 jwt_secret 应校验失败");
    assert!(
        format!("{err:?}").contains("base64"),
        "期望错误信息提示 base64,实际: {err:?}"
    );
}

#[test]
fn test_validate_rejects_short_jwt_secret() {
    let mut cfg = cfg_with_port(8000);
    cfg.console.enabled = true;
    cfg.console.port = 39004;
    cfg.console.jwt_secret = "0123456789ab".to_string().into();
    let err = cfg
        .validate()
        .expect_err("解码后 <32 字节的 jwt_secret 应校验失败");
    assert!(
        format!("{err:?}").contains("32"),
        "期望错误信息提示长度不足,实际: {err:?}"
    );
}

#[test]
fn test_validate_requires_console_database_when_enabled() {
    let mut cfg = cfg_with_port(8000);
    cfg.console.enabled = true;
    cfg.console.port = 39005;
    cfg.console.database = None;
    let err = cfg
        .validate()
        .expect_err("启用控制台缺少管理端数据库应拒绝");
    assert!(format!("{err:?}").contains("console.database"));
}

#[test]
fn test_validate_standalone_console_requires_console_token_and_allows_no_listener() {
    let mut cfg = cfg_with_port(8000);
    cfg.http.enabled = false;
    cfg.console.enabled = true;
    cfg.console.standalone = true;
    cfg.console.port = 39006;
    let err = cfg
        .validate()
        .expect_err("独立控制台缺少 console.token 应拒绝");
    assert!(format!("{err:?}").contains("console.token"));

    cfg.console.token = "shared-node-token".to_string().into();
    assert!(
        cfg.validate().is_ok(),
        "配置 console.token 后独立控制台可无业务监听端口: {:?}",
        cfg.validate()
    );
}

#[test]
fn test_validate_rejects_empty_nacos_discovery_server_addr() {
    let mut cfg = cfg_with_port(8000);
    cfg.discovery = vec![DiscoveryConfig::Nacos {
        id: "n1".to_string(),
        enabled: true,
        server_addr: "  ".to_string(),
        namespace: None,
        group: None,
        username: None,
        password: None,
    }];
    let err = cfg.validate().expect_err("空 server_addr 应校验失败");
    assert!(
        format!("{err:?}").contains("server_addr"),
        "期望错误信息提示 server_addr,实际: {err:?}"
    );
}

#[test]
fn test_validate_rejects_duplicate_discovery_ids() {
    let mut cfg = cfg_with_port(8000);
    cfg.discovery = vec![
        DiscoveryConfig::Static {
            id: "".to_string(),
            enabled: true,
            services: HashMap::from([("svc".to_string(), vec![])]),
        },
        DiscoveryConfig::Static {
            id: "".to_string(),
            enabled: true,
            services: HashMap::from([("svc".to_string(), vec![])]),
        },
    ];
    let err = cfg.validate().expect_err("重复发现源 id 应校验失败");
    assert!(
        format!("{err:?}").contains("重复"),
        "期望错误信息提示重复,实际: {err:?}"
    );
}

#[test]
fn test_validate_accepts_valid_discovery() {
    let mut cfg = cfg_with_port(8000);
    cfg.discovery = vec![DiscoveryConfig::Static {
        id: "".to_string(),
        enabled: true,
        services: HashMap::from([("svc".to_string(), vec![])]),
    }];
    assert!(cfg.validate().is_ok(), "合法 discovery 段应通过校验");
}

#[test]
fn test_admin_console_config_debug_redacts_jwt_secret() {
    let mut cfg = cfg_with_port(8000);
    cfg.console.enabled = true;
    cfg.console.jwt_secret = "7KTYe9kTSMg0ck/fSuE7N42S7IAxadxZkWLGGXeVZHY="
        .to_string()
        .into();

    let dbg = format!("{cfg:?}");
    assert!(
        !dbg.contains("7KTYe9kTSMg0ck/fSuE7N42S7IAxadxZkWLGGXeVZHY="),
        "Debug 输出不应包含真实 jwt_secret"
    );
    assert!(dbg.contains("******"), "Debug 输出应包含脱敏占位符");

    let warnings = cfg.collect_security_warnings();
    assert_eq!(warnings.len(), 1, "使用默认密钥时应收集到 1 条安全告警");
}

#[test]
fn test_admin_database_debug_masks_password() {
    let db = AdminDatabaseConfig {
        url: "mysql://console:s3cr3t@127.0.0.1:3306/galax_console".to_string(),
        tls_sni_servername: None,
    };
    let debug = format!("{db:?}");
    assert!(!debug.contains("s3cr3t") && debug.contains("******"));
}

#[test]
fn test_console_url_requires_observability() {
    let mut cfg = cfg_with_port(8000);
    cfg.console.url = Some("http://127.0.0.1:9001".to_string());
    cfg.console.token = "node-token".to_string().into();
    cfg.observability.enabled = false;
    let err = cfg
        .validate()
        .expect_err("缺少 observability 应拒绝心跳节点配置");
    assert!(format!("{err:?}").contains("observability"));
    cfg.observability.enabled = true;
    cfg.observability.port = 39010;
    assert!(cfg.validate().is_ok());
}

#[test]
fn test_standalone_requires_console_enabled() {
    let mut cfg = cfg_with_port(8000);
    cfg.console.enabled = false;
    cfg.console.standalone = true;
    let err = cfg
        .validate()
        .expect_err("standalone=true 但未启用控制台应拒绝");
    assert!(format!("{err:?}").contains("console.standalone"));
}

#[test]
fn test_mysql_poll_policy_defaults_and_custom_deserialization() {
    let default_spec: DynamicConfigSpec =
        yaml_serde::from_str("type: Mysql\nurl: mysql://root:pass@127.0.0.1:3306/galax\n")
            .expect("默认 MySQL 配置应反序列化成功");
    match default_spec {
        DynamicConfigSpec::Mysql { poll, .. } => {
            assert_eq!(poll, PollPolicyConfig::default());
            assert_eq!(poll.interval_ms, 1000);
            assert_eq!(poll.jitter_ms, 200);
        }
        _ => panic!("应反序列化为 Mysql 配置源"),
    }

    let custom_spec: DynamicConfigSpec = yaml_serde::from_str(
        r#"
type: Mysql
url: mysql://root:pass@127.0.0.1:3306/galax
poll:
  interval_ms: 2500
  jitter_ms: 50
"#,
    )
    .expect("自定义 poll 配置应反序列化成功");
    match custom_spec {
        DynamicConfigSpec::Mysql { poll, .. } => {
            assert_eq!(poll.interval_ms, 2500);
            assert_eq!(poll.jitter_ms, 50);
        }
        _ => panic!("应反序列化为 Mysql 配置源"),
    }
}

#[test]
fn test_validate_rejects_invalid_mysql_poll_policy() {
    let mysql_spec = |poll: PollPolicyConfig| DynamicConfigSpec::Mysql {
        url: "mysql://root:pass@127.0.0.1:3306/galax".to_string(),
        tls_sni_servername: None,
        poll,
    };

    let mut cfg = cfg_with_port(8000);
    cfg.dynamic_config = mysql_spec(PollPolicyConfig {
        interval_ms: 99,
        jitter_ms: 0,
    });
    let err = cfg.validate().expect_err("轮询间隔小于下限应校验失败");
    assert!(
        format!("{err:?}").contains("poll.interval_ms"),
        "错误信息应提示 poll.interval_ms，实际: {err:?}"
    );

    cfg.dynamic_config = mysql_spec(PollPolicyConfig {
        interval_ms: 1000,
        jitter_ms: 1001,
    });
    let err = cfg.validate().expect_err("抖动超过轮询间隔应校验失败");
    assert!(
        format!("{err:?}").contains("poll.jitter_ms"),
        "错误信息应提示 poll.jitter_ms，实际: {err:?}"
    );

    cfg.dynamic_config = mysql_spec(PollPolicyConfig {
        interval_ms: 3_600_001,
        jitter_ms: 0,
    });
    let err = cfg.validate().expect_err("轮询间隔超过上限应校验失败");
    assert!(
        format!("{err:?}").contains("poll.interval_ms"),
        "错误信息应提示 poll.interval_ms，实际: {err:?}"
    );
}
