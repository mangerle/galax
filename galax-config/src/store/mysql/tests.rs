use super::*;
use galax_common::{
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
    assert!(parse_mysql_url("mysql://user:pass@127.0.0.1:3306").is_err());
    assert!(parse_mysql_url("mysql://user:pass@127.0.0.1:0/galax").is_err());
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
        },
    );
    let json = serde_json::to_string(&cfg).unwrap();
    let decoded = decode_snapshot(&json).unwrap();
    assert_eq!(decoded.routes.len(), 1);
    assert_eq!(
        decoded.services.get("svc1").unwrap().lb_policy,
        LbPolicy::WeightedRoundRobin
    );
}

#[tokio::test]
#[ignore = "需要本地运行 MySQL 并导入 docs/sql/mysql.sql"]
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
