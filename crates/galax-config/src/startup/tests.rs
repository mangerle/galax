use super::*;
use galax_model::{DiscoveryConfig, TimeoutConfig};
use std::collections::HashMap;
use std::fs;

fn cfg_with_port(port: u16) -> GatewayConfig {
    GatewayConfig {
        http: HttpConfig {
            enabled: true,
            host: HttpConfig::default_host(),
            port,
        },
        tls: TlsConfig::default(),
        l4_listeners: vec![],
        discovery: vec![],
        dynamic_route: false,
        dynamic_route_poll_interval_secs: 1,
        background_threads: 1,
        dynamic_config: DynamicConfigSpec::File {
            path: "x.yaml".to_string(),
        },
        pingora: None,
        timeout: TimeoutConfig::default(),
        log: LogConfig::default(),
        observability: ObservabilityConfig::default(),
        tracing: galax_model::TracingConfig::default(),
        redis: galax_model::RedisConfig::default(),
        console: NodeRegistrationConfig::default(),
    }
}

fn console_server_cfg() -> ConsoleServerConfig {
    ConsoleServerConfig {
        dynamic_config: DynamicConfigSpec::File {
            path: "x.yaml".to_string(),
        },
        log: LogConfig::default(),
        console: ConsoleAdminConfig {
            host: ConsoleAdminConfig::default_host(),
            port: 39001,
            jwt_secret: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                .to_string()
                .into(),
            tls_cert: None,
            tls_key: None,
            database: Some(AdminDatabaseConfig {
                url: "mysql://console:pass@127.0.0.1:3306/galax_console".to_string(),
                tls_sni_servername: None,
            }),
            token: "shared-node-token".to_string().into(),
        },
    }
}

fn secure_temp_key_path() -> String {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "galax-test-key-{}-{}.pem",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&path, "test-key").expect("测试私钥文件应写入成功");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .expect("测试私钥权限应设置成功");
    }
    path.to_string_lossy().into_owned()
}

fn cfg_with_tls_enabled() -> GatewayConfig {
    let existing = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    let mut cfg = cfg_with_port(8000);
    cfg.tls.enabled = true;
    cfg.tls.port = 8443;
    cfg.tls.cert = existing.to_string();
    cfg.tls.key = secure_temp_key_path();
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
fn test_validate_rejects_insecure_private_key_permissions() {
    let mut cfg = cfg_with_tls_enabled();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let key = secure_temp_key_path();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644))
            .expect("测试私钥权限应设置成功");
        cfg.tls.key = key;
        let err = cfg.validate().expect_err("组可读私钥权限必须拒绝启动");
        assert!(format!("{err:?}").contains("权限过于宽松"));
    }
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
fn test_validate_rejects_invalid_nacos_server_addr_format() {
    let mut cfg = cfg_with_port(8000);
    for invalid in [
        "127.0.0.1:notaport",
        "ftp://127.0.0.1:8848",
        "http://127.0.0.1:0",
    ] {
        cfg.dynamic_config = DynamicConfigSpec::Nacos {
            server_addr: invalid.to_string(),
            namespace: None,
            group: None,
            data_id: "gateway.yaml".to_string(),
            username: None,
            password: None,
        };
        assert!(
            cfg.validate().is_err(),
            "非法 Nacos server_addr [{invalid}] 应校验失败"
        );
    }
    for valid in [
        "127.0.0.1:8848",
        "http://127.0.0.1:8848",
        "https://nacos.example.com:8848",
    ] {
        cfg.dynamic_config = DynamicConfigSpec::Nacos {
            server_addr: valid.to_string(),
            namespace: None,
            group: None,
            data_id: "gateway.yaml".to_string(),
            username: None,
            password: None,
        };
        assert!(
            cfg.validate().is_ok(),
            "合法 Nacos server_addr [{valid}] 应通过校验"
        );
    }
}

#[test]
fn test_validate_rejects_invalid_etcd_endpoint_format() {
    let mut cfg = cfg_with_port(8000);
    for invalid in [
        "127.0.0.1:2379",
        "ftp://127.0.0.1:2379",
        "http://127.0.0.1:badport",
        "http://127.0.0.1:2379/path",
    ] {
        cfg.dynamic_config = DynamicConfigSpec::Etcd {
            endpoints: vec![invalid.to_string()],
            key: "/galax/dynamic-config".to_string(),
            username: None,
            password: None,
        };
        assert!(
            cfg.validate().is_err(),
            "非法 etcd endpoint [{invalid}] 应校验失败"
        );
    }
}

#[test]
fn test_gateway_validate_rejects_invalid_console_url_format() {
    let mut cfg = cfg_with_port(8000);
    cfg.console.url = Some("http://".to_string());
    cfg.console.token = "shared-node-token-0123".to_string().into();
    cfg.observability.enabled = true;
    cfg.observability.port = 9000;
    assert!(cfg.validate().is_err(), "缺少主机的 console.url 应校验失败");

    cfg.console.url = Some("http://127.0.0.1:9001?x=1".to_string());
    assert!(cfg.validate().is_err(), "console.url 不应允许查询串");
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
fn test_console_validate_rejects_zero_port() {
    let mut cfg = console_server_cfg();
    cfg.console.port = 0;
    let err = cfg.validate().expect_err("console.port=0 应校验失败");
    assert!(
        format!("{err:?}").contains("console.port"),
        "错误信息应提示 console.port,实际:{err:?}"
    );
}

#[test]
fn test_console_config_is_independent_from_gateway_listener() {
    let mut cfg = console_server_cfg();
    cfg.console.port = 8000;
    assert!(
        cfg.validate().is_ok(),
        "管理端配置不再校验数据面监听端口冲突"
    );

    let mut gateway = cfg_with_port(8000);
    gateway.console.url = Some("http://127.0.0.1:9001".to_string());
    gateway.console.token = "node-token-0123456789".to_string().into();
    gateway.observability.enabled = true;
    gateway.observability.port = 9000;
    assert!(gateway.validate().is_ok(), "网关只校验节点注册配置");
}

#[test]
fn test_console_validate_accepts_valid_server_config() {
    let cfg = console_server_cfg();
    assert!(cfg.validate().is_ok(), "合法独立管理端配置应通过校验");
}

#[test]
fn test_console_validate_rejects_empty_jwt_secret() {
    let mut cfg = console_server_cfg();
    cfg.console.jwt_secret = String::new().into();
    let err = cfg.validate().expect_err("空 jwt_secret 应校验失败");
    assert!(
        format!("{err:?}").contains("jwt_secret"),
        "期望错误信息提示 jwt_secret,实际: {err:?}"
    );
}

#[test]
fn test_console_validate_rejects_invalid_base64_jwt_secret() {
    let mut cfg = console_server_cfg();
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
fn test_console_validate_rejects_short_jwt_secret() {
    let mut cfg = console_server_cfg();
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
fn test_console_validate_requires_database() {
    let mut cfg = console_server_cfg();
    cfg.console.database = None;
    let err = cfg.validate().expect_err("管理端缺少数据库配置应拒绝");
    assert!(format!("{err:?}").contains("console.database"));
}

#[test]
fn test_console_validate_requires_node_token() {
    let mut cfg = console_server_cfg();
    cfg.console.token = String::new().into();
    let err = cfg.validate().expect_err("管理端缺少 console.token 应拒绝");
    assert!(format!("{err:?}").contains("console.token"));

    cfg.console.token = "short-token".to_string().into();
    let err = cfg.validate().expect_err("管理端过短 console.token 应拒绝");
    assert!(format!("{err:?}").contains("长度不足"));

    let mut gateway = cfg_with_port(8000);
    gateway.console.url = Some("http://127.0.0.1:9001".to_string());
    gateway.console.token = "short-token".to_string().into();
    gateway.observability.enabled = true;
    gateway.observability.port = 9000;
    let err = gateway
        .validate()
        .expect_err("网关过短 console.token 应拒绝");
    assert!(format!("{err:?}").contains("长度不足"));
}

#[test]
fn test_gateway_requires_business_listener_even_with_console_registration() {
    let mut cfg = cfg_with_port(8000);
    cfg.http.enabled = false;
    cfg.console.url = Some("http://127.0.0.1:9001".to_string());
    cfg.console.token = "shared-node-token".to_string().into();
    cfg.observability.enabled = true;
    let err = cfg.validate().expect_err("网关必须启用业务监听端口");
    assert!(format!("{err:?}").contains("至少需要启用一个"));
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
fn test_console_config_debug_redacts_jwt_secret() {
    let mut cfg = console_server_cfg();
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
    cfg.console.token = "node-token-0123456789".to_string().into();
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
fn test_console_config_parses_server_fields_and_gateway_only_accepts_registration_fields() {
    let console_yaml = r#"
dynamic_config:
  type: File
  path: dynamic.yaml
console:
  port: 9001
  jwt_secret: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
  database:
    url: "mysql://console:pass@127.0.0.1:3306/galax_console"
  token: "shared-node-token"
"#;
    let cfg: ConsoleServerConfig =
        yaml_serde::from_str(console_yaml).expect("管理端配置应可反序列化");
    assert_eq!(cfg.console.port, 9001);
    assert!(
        cfg.console.host.is_unspecified(),
        "管理端默认监听地址必须为 0.0.0.0 对外监听"
    );
    assert!(cfg.validate().is_ok());

    let gateway_yaml = r#"
http:
  enabled: true
  port: 8000
dynamic_config:
  type: File
  path: dynamic.yaml
console:
  url: "http://127.0.0.1:9001"
  token: "shared-node-token"
"#;
    let gateway: GatewayConfig =
        yaml_serde::from_str(gateway_yaml).expect("网关配置应只包含节点注册字段");
    assert_eq!(
        gateway.console.url.as_deref(),
        Some("http://127.0.0.1:9001")
    );
    assert!(
        gateway.observability.host.is_unspecified(),
        "可观测性端口默认监听地址必须为 0.0.0.0 对外监听"
    );
    assert!(
        yaml_serde::from_str::<GatewayConfig>(
            r#"
http:
  enabled: true
  port: 8000
dynamic_config:
  type: File
  path: dynamic.yaml
console:
  port: 9001
"#
        )
        .is_err(),
        "网关 console 段不应接受管理端服务端口等字段"
    );
}

#[test]
fn test_dynamic_route_poll_interval_defaults_to_one_second() {
    let yaml = r#"
http:
  enabled: true
  port: 8000
dynamic_route: true
dynamic_config:
  type: File
  path: dynamic.yaml
"#;
    let cfg: GatewayConfig =
        yaml_serde::from_str(yaml).expect("缺省 dynamic_route_poll_interval_secs 应使用默认值");
    assert!(cfg.dynamic_route);
    assert_eq!(cfg.dynamic_route_poll_interval_secs, 1);
    assert!(cfg.validate().is_ok(), "默认轮询间隔应通过校验");
}

#[test]
fn test_validate_rejects_invalid_dynamic_route_poll_interval() {
    for interval in [0, 3601] {
        let mut cfg = cfg_with_port(8000);
        cfg.dynamic_route_poll_interval_secs = interval;
        let err = cfg.validate().expect_err("非法动态路由轮询间隔应校验失败");
        assert!(
            format!("{err:?}").contains("dynamic_route_poll_interval_secs"),
            "错误信息应提示 dynamic_route_poll_interval_secs，实际: {err:?}"
        );
    }

    let mut cfg = cfg_with_port(8000);
    cfg.dynamic_route_poll_interval_secs = 3600;
    assert!(cfg.validate().is_ok(), "区间上界 3600 秒应通过校验");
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
