use super::*;
use galax_model::{
    DynamicConfig, LbPolicy, RouteDefinition, RuntimeConfig, ServiceConfig, UpstreamProtocol,
};

fn mysql_url(user: &str, pass: &str, host: &str, port: u16, db: &str) -> String {
    format!("mysql://{user}:{pass}@{host}:{port}/{db}")
}

#[test]
fn test_mask_mysql_url_hides_password() {
    let url = mysql_url("galax", "s3cr3t", "127.0.0.1", 3306, "galax_cfg");
    let masked = mask_mysql_url(&url);
    assert!(!masked.contains("s3cr3t"));
    assert!(masked.contains("******"));
    assert!(masked.contains("galax_cfg"));
}

#[test]
fn test_parse_mysql_url_rejects_missing_db_or_zero_port() {
    assert!(parse_mysql_options("mysql://user:pass@127.0.0.1:3306", None).is_err());
    assert!(parse_mysql_options("mysql://user:pass@127.0.0.1:0/galax", None).is_err());
}

#[test]
fn test_parse_mysql_options_supports_tls_sni_override() {
    let url = "mysql://user:pass@10.0.0.8:3306/galax?ssl-mode=VERIFY_IDENTITY&tls-sni-servername=db.internal.local";
    let opts = parse_mysql_options(url, None).unwrap();
    let debug_str = format!("{opts:?}");
    assert!(
        debug_str.contains("db.internal.local"),
        "URL 查询参数中的 tls-sni-servername 应被正确解析: {debug_str}"
    );

    let overridden = parse_mysql_options(url, Some("custom-cert.example.com")).unwrap();
    let overridden_debug = format!("{overridden:?}");
    assert!(
        overridden_debug.contains("custom-cert.example.com"),
        "显式 tls_sni_servername 应覆盖连接串默认值: {overridden_debug}"
    );

    assert!(
        parse_mysql_options(url, Some("   ")).is_err(),
        "空白 tls_sni_servername 应被拒绝"
    );
}

#[test]
fn test_dynamic_config_spec_mysql_tls_sni_deserialization() {
    let legacy_yaml = r#"
type: Mysql
url: mysql://root:pass@127.0.0.1:3306/galax
"#;
    let legacy: crate::DynamicConfigSpec = yaml_serde::from_str(legacy_yaml).unwrap();
    match legacy {
        crate::DynamicConfigSpec::Mysql {
            tls_sni_servername, ..
        } => assert!(tls_sni_servername.is_none()),
        _ => panic!("应反序列化为 Mysql 配置源"),
    }

    let sni_yaml = r#"
type: Mysql
url: mysql://root:pass@127.0.0.1:3306/galax?ssl-mode=VERIFY_IDENTITY
tls_sni_servername: mysql-gw.example.com
"#;
    let sni_cfg: crate::DynamicConfigSpec = yaml_serde::from_str(sni_yaml).unwrap();
    match sni_cfg {
        crate::DynamicConfigSpec::Mysql {
            tls_sni_servername, ..
        } => assert_eq!(tls_sni_servername.as_deref(), Some("mysql-gw.example.com")),
        _ => panic!("应反序列化为 Mysql 配置源"),
    }
}

#[test]
fn test_snapshot_json_roundtrip() {
    let mut cfg = DynamicConfig::from_runtime(RuntimeConfig {
        routes: vec![RouteDefinition::new("r1", "lb://svc1")],
        ..Default::default()
    });
    cfg.services.insert(
        "svc1".to_string(),
        ServiceConfig {
            lb_policy: LbPolicy::WeightedRoundRobin,
            protocol: UpstreamProtocol::Http2,
            tls: true,
            health_check: None,
            timeout: None,
            retry: None,
            upstream_tls: None,
        },
    );
    let json = serde_json::to_string(&cfg).unwrap();
    let decoded = crate::store::decode_json_snapshot(&json).unwrap();
    assert_eq!(decoded.routes.len(), 1);
    assert_eq!(
        decoded.services.get("svc1").unwrap().lb_policy,
        LbPolicy::WeightedRoundRobin
    );
}

#[tokio::test]
#[ignore = "需要本地运行 MySQL 并导入 sql/mysql.sql"]
async fn test_mysql_snapshot_roundtrip_live() {
    let url = std::env::var("GALAX_TEST_MYSQL_URL")
        .unwrap_or_else(|_| "mysql://root:root@127.0.0.1:3306/galax".to_string());
    let store = MysqlConfigStore::new(&url).await.expect("连接 MySQL 失败");
    store
        .modify_all(Box::new(|cfg| {
            cfg.routes.retain(|r| r.id != "__mysql_test__");
            cfg.routes
                .push(RouteDefinition::new("__mysql_test__", "lb://echo"));
            Ok(())
        }))
        .await
        .expect("modify_all 应成功");
    let loaded = store.load_config().await.expect("load_config 应成功");
    assert!(loaded.routes.iter().any(|r| r.id == "__mysql_test__"));
}
