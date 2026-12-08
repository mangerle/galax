#![allow(clippy::await_holding_lock)]

use parking_lot::Mutex;
use std::time::Duration;

use super::*;
use galax_common::{
    CertificateConfig, DiscoveryConfig, DomainConfig, HttpsMode, LbPolicy, McpServiceConfig,
    OpenapiConfig, OpenapiLocation, PluginDefinition, RouteDefinition, ServiceConfig,
    ServiceInstance, UpstreamProtocol, UserDefinition, UserRole,
};

/// 格式化为合法 mysql:// 带有可解析的主机/端口与简单密码。
fn mysql_url(user: &str, pass: &str, host: &str, port: u16, db: &str) -> String {
    format!("mysql://{user}:{pass}@{host}:{port}/{db}")
}

// 集成测试有意持有 parking_lot Mutex 闸(DB_LOCK)跨越 await 以串行化全部真库用例——
// 各用例在独立线程的运行时中执行,等锁方只是阻塞线程,不存在同运行时内自死锁。
#[allow(clippy::await_holding_lock)]
static DB_LOCK: Mutex<()> = Mutex::new(());

/// 集成测试专用 setup。
///
/// - `TEST_MYSQL_URL` 未设置:返回 None,各用例静默跳过(集成测试为显式
///   启用的可选套件,`#[ignore]` 标记);
/// - 已设置但连接/清理失败:**panic 使测试真实失败**。旧实现任何失败都
///   返回 None,连接串指错、schema 未初始化、数据库故障时全部用例"通过"
///   (实际被跳过),CI 无法发现配置库回归——运行 `--ignored` 套件的人
///   会拿到全绿的假象。
async fn setup() -> Option<MysqlConfigStore> {
    let Ok(url) = std::env::var("TEST_MYSQL_URL") else {
        eprintln!("TEST_MYSQL_URL 未设置,跳过 MySQL 集成测试");
        return None;
    };
    let store = MysqlConfigStore::new(&url)
        .await
        .unwrap_or_else(|e| panic!("MySQL 集成测试 setup 失败(连接 {url}): {e:?}"));

    // 每次测试前清空非种子表,还原为干净环境
    let mut tx = store
        .pool
        .begin()
        .await
        .expect("MySQL 集成测试 setup: 开启清理事务失败");
    for table in [
        "routes",
        "global_plugins",
        "services",
        "domains",
        "certificates",
        "mcp_global_plugins",
        "mcp_services",
        "discovery_sources",
        "users",
    ] {
        sqlx::query(&format!("DELETE FROM {table}"))
            .execute(&mut *tx)
            .await
            .unwrap_or_else(|e| panic!("MySQL 集成测试 setup: 清理表 {table} 失败: {e:?}"));
    }
    sqlx::query(
        "UPDATE mcp_global SET path_prefix = '/mcp', sse_endpoint_mode = 'separated', response_buffer_limit = 1048576 WHERE id = 1",
    )
    .execute(&mut *tx)
    .await
    .expect("MySQL 集成测试 setup: 重置 mcp_global 失败");
    sqlx::query("UPDATE config_meta SET version = 1 WHERE meta_key = 'global'")
        .execute(&mut *tx)
        .await
        .expect("MySQL 集成测试 setup: 重置 config_meta 失败");
    tx.commit()
        .await
        .expect("MySQL 集成测试 setup: 提交清理事务失败");

    Some(store)
}

fn route(id: &str, uri: &str) -> RouteDefinition {
    RouteDefinition::new(id, uri)
}

fn plugin(name: &str) -> PluginDefinition {
    PluginDefinition {
        name: name.to_string(),
        args: None,
        order: 0,
    }
}

fn service() -> ServiceConfig {
    ServiceConfig {
        lb_policy: LbPolicy::RoundRobin,
        protocol: UpstreamProtocol::Http,
        tls: false,
        health_check: None,
        timeout: None,
    }
}

fn cert(id: &str) -> CertificateConfig {
    CertificateConfig {
        id: id.to_string(),
        cert: "-----BEGIN CERTIFICATE-----\n...\n-----END CERTIFICATE-----".to_string(),
        key: "-----BEGIN PRIVATE KEY-----\n...\n-----END PRIVATE KEY-----".to_string(),
    }
}

fn domain(host: &str, cert_id: Option<&str>) -> DomainConfig {
    DomainConfig {
        host: host.to_string(),
        certificate_id: cert_id.map(str::to_string),
        https_mode: HttpsMode::Off,
    }
}

fn mcp_service(id: &str) -> McpServiceConfig {
    McpServiceConfig {
        id: id.to_string(),
        enabled: true,
        description: None,
        base_path: None,
        openapi: OpenapiConfig {
            source: OpenapiLocation::Local {
                path: "openapi.yaml".to_string(),
            },
            include: vec![],
            exclude: vec![],
        },
        upstream: None,
    }
}

async fn recv_events(rx: &mut broadcast::Receiver<ConfigNotification>) -> Vec<ConfigEvent> {
    tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("期待在 3s 内收到配置事件")
        .expect("接收事件通道应正常")
        .events
}

/// 等待 poller 完成首轮版本读取(1s 退避 + ≤200ms jitter + 余量)。
///
/// 事件断言测试在 subscribe 后必须先调用本函数再写库:若测试写入先于 poller
/// 初始版本读取完成,local_version 直接等于写入后的版本,此后 poller 永远
/// 看不到版本变化、不广播任何事件,`recv_events` 3s 超时失败(慢 CI/负载下
/// 间歇性 flaky)。
async fn wait_poller_initial_round() {
    tokio::time::sleep(Duration::from_millis(1500)).await;
}

/// 等待「满足谓词的第一个事件批次」。
///
/// poller 初始版本读取失败(local_version=-1,mod.rs 显式设计了该路径)时会
/// 先广播一个空配置 FullReload——首个批次不一定是目标事件,`events.len()==1`
/// 与「第一个批次即目标」的断言在此时必挂。按谓词过滤直到命中或超时。
async fn recv_events_until(
    rx: &mut broadcast::Receiver<ConfigNotification>,
    mut pred: impl FnMut(&ConfigEvent) -> bool,
) -> Vec<ConfigEvent> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let events = recv_events(rx).await;
        if events.iter().any(&mut pred) {
            return events;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "10s 内未收到满足谓词的事件"
        );
    }
}

#[test]
fn test_mask_mysql_url() {
    assert_eq!(
        mask_mysql_url("mysql://root:123456@127.0.0.1:3306/galax"),
        "mysql://******@127.0.0.1:3306/galax"
    );
    assert_eq!(
        mask_mysql_url("mysql://user:p%40ss@w%40ord@db.example.com:3306/galax"),
        "mysql://******@db.example.com:3306/galax"
    );
    assert_eq!(
        mask_mysql_url("mysql://localhost:3306/galax"),
        "mysql://localhost:3306/galax"
    );
    assert_eq!(mask_mysql_url("invalid_url"), "invalid_url");
    // 查询串中的敏感参数值也必须遮盖
    assert_eq!(
        mask_mysql_url(
            "mysql://root:123456@127.0.0.1:3306/galax?ssl-ca=/certs/ca.pem&password=leak"
        ),
        "mysql://******@127.0.0.1:3306/galax?ssl-ca=/certs/ca.pem&password=******"
    );
    // 无 userinfo 但查询串带凭据
    assert_eq!(
        mask_mysql_url("mysql://127.0.0.1:3306/galax?password=leak&charset=utf8"),
        "mysql://127.0.0.1:3306/galax?password=******&charset=utf8"
    );
    // url crate 解析失败(密码含未编码 /):兜底按最后一个 @ 脱敏,不得原样返回
    assert_eq!(
        mask_mysql_url("mysql://root:pass/word@db.example.com:3306/galax"),
        "mysql://******@db.example.com:3306/galax"
    );
    assert_eq!(
        mask_mysql_url("mysql://root:pa#ss@h:3306/db"),
        "mysql://******@h:3306/db"
    );
    // 回归:url crate 解析失败(密码含未编码 #)的兜底分支同样必须遮盖
    // query 中的敏感键——旧实现只脱敏 userinfo,?password=leak 原样进日志
    assert_eq!(
        mask_mysql_url("mysql://root:pa#ss@h:3306/db?password=leak&charset=utf8"),
        "mysql://******@h:3306/db?password=******&charset=utf8"
    );
}

#[tokio::test]
#[ignore]
async fn test_mysql_load_config_empty_store() {
    let _guard = DB_LOCK.lock();
    let Some(store) = setup().await else { return };

    let config = store.load_config().await.expect("读取配置应成功");
    assert!(config.routes.is_empty());
    assert!(config.global_plugins.is_empty());
    assert!(config.services.is_empty());
    assert!(config.certificates.is_empty());
    assert!(config.domains.is_empty());
    assert_eq!(config.mcp.path_prefix, "/mcp");
    assert!(config.mcp_services.is_empty());
    assert!(config.discovery_sources.is_empty());
    assert!(config.users.is_empty());
}

#[tokio::test]
#[ignore]
async fn test_mysql_modify_all_roundtrip() {
    let _guard = DB_LOCK.lock();
    let Some(store) = setup().await else { return };

    store
        .modify_all(Box::new(|config| {
            config.routes.push(route("r1", "lb://service1"));
            config.global_plugins.push(plugin("prometheus"));
            config.services.insert("service1".to_string(), service());
            config.certificates.push(cert("cert1"));
            config
                .domains
                .push(domain("api.example.com", Some("cert1")));
            config.mcp.path_prefix = "/mcp-v2".to_string();
            config.mcp_services.push(mcp_service("petstore"));
            // 发现源 config 列是原生 JSON 类型,必须覆盖"非空表读回"路径
            // (空表零行不触发列解码,JSON→String 类型不兼容的回归会被漏掉)
            config.discovery_sources.push(DiscoveryConfig::Static {
                id: "static-1".to_string(),
                enabled: true,
                services: [(
                    "agree".to_string(),
                    vec![ServiceInstance {
                        instance_id: String::new(),
                        service_name: String::new(),
                        ip: "127.0.0.1".to_string(),
                        port: 8031,
                        metadata: Default::default(),
                        weight: 100,
                        active_conns: Default::default(),
                    }],
                )]
                .into_iter()
                .collect(),
            });
            config.users.push(UserDefinition {
                username: "admin".to_string(),
                role: UserRole::Admin,
                password_hash: "$argon2id$test".to_string(),
                created_at: 1000,
                updated_at: 1000,
            });
            Ok(())
        }))
        .await
        .expect("modify_all 应成功");

    let loaded = store.load_config().await.expect("读取配置应成功");
    assert_eq!(loaded.routes.len(), 1);
    assert_eq!(loaded.routes[0].id, "r1");
    assert_eq!(loaded.global_plugins.len(), 1);
    assert_eq!(loaded.global_plugins[0].name, "prometheus");
    assert_eq!(loaded.services.len(), 1);
    assert!(loaded.services.contains_key("service1"));
    assert_eq!(loaded.certificates.len(), 1);
    assert_eq!(loaded.certificates[0].id, "cert1");
    assert_eq!(loaded.domains.len(), 1);
    assert_eq!(loaded.domains[0].host, "api.example.com");
    assert_eq!(loaded.mcp.path_prefix, "/mcp-v2");
    assert_eq!(loaded.mcp_services.len(), 1);
    assert_eq!(loaded.mcp_services[0].id, "petstore");
    assert_eq!(loaded.discovery_sources.len(), 1);
    match &loaded.discovery_sources[0] {
        DiscoveryConfig::Static { id, services, .. } => {
            assert_eq!(id, "static-1");
            assert_eq!(services["agree"][0].ip, "127.0.0.1");
            assert_eq!(services["agree"][0].port, 8031);
        }
        _ => panic!("读回应为 Static 发现源"),
    }
    assert_eq!(loaded.users.len(), 1);
    assert_eq!(loaded.users[0].username, "admin");
    assert_eq!(loaded.users[0].role, UserRole::Admin);

    let version: i64 =
        sqlx::query_scalar("SELECT version FROM config_meta WHERE meta_key = 'global'")
            .fetch_one(&store.pool)
            .await
            .unwrap();
    assert_eq!(version, 2, "全量写入后全局版本自增");
}

#[tokio::test]
#[ignore]
async fn test_mysql_upsert_identical_content_is_not_new() {
    let _guard = DB_LOCK.lock();
    let Some(store) = setup().await else { return };

    let route = route("same", "lb://same");
    let is_new_1 = store
        .upsert_route(route.clone())
        .await
        .expect("首次 upsert 应成功");
    assert!(is_new_1, "首次写入应为新增");

    let is_new_2 = store
        .upsert_route(route.clone())
        .await
        .expect("二次 upsert 应成功");
    assert!(!is_new_2);

    for _ in 0..3 {
        let is_new = store.upsert_route(route.clone()).await.unwrap();
        assert!(!is_new);
    }
}

#[tokio::test]
#[ignore]
async fn test_mysql_route_crud_and_events() {
    let _guard = DB_LOCK.lock();
    let Some(store) = setup().await else { return };
    let mut rx = store.subscribe().await.expect("subscribe 应成功");
    // 等待 poller 完成首轮版本读取,避免测试写入先于初始读取导致事件永不广播
    wait_poller_initial_round().await;

    let is_new = store
        .upsert_route(route("a", "lb://a"))
        .await
        .expect("upsert 应成功");
    assert!(is_new);
    let events = recv_events(&mut rx).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ConfigEvent::RouteCreated(r) if r.id == "a"))
    );

    let is_new = store
        .upsert_route(route("a", "lb://a-v2"))
        .await
        .expect("upsert 应成功");
    assert!(!is_new);
    let events = recv_events(&mut rx).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ConfigEvent::RouteUpdated(r) if r.id == "a"))
    );

    store.delete_route("a").await.expect("delete 应成功");
    let events = recv_events(&mut rx).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ConfigEvent::RouteDeleted(id) if id == "a"))
    );

    store
        .delete_route("not-exist")
        .await
        .expect("幂等删除应成功");
    let no_event = tokio::time::timeout(Duration::from_millis(1500), rx.recv()).await;
    assert!(no_event.is_err());
}

#[tokio::test]
#[ignore]
async fn test_mysql_update_route_with() {
    let _guard = DB_LOCK.lock();
    let Some(store) = setup().await else { return };
    store.upsert_route(route("a", "lb://a")).await.unwrap();
    let mut rx = store.subscribe().await.expect("subscribe 应成功");
    // 等待 poller 完成首轮版本读取(见 wait_poller_initial_round 注释)
    wait_poller_initial_round().await;

    let found = store
        .update_route_with(
            "a",
            Box::new(|r| {
                r.plugins.push(PluginDefinition {
                    name: "RequestId".to_string(),
                    args: None,
                    order: 0,
                });
                Ok(())
            }),
        )
        .await
        .expect("update_route_with 应成功");
    assert!(found);
    let config = store.load_config().await.unwrap();
    assert_eq!(config.routes[0].plugins.len(), 1);
    assert_eq!(config.routes[0].plugins[0].name, "RequestId");
    let events = recv_events(&mut rx).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ConfigEvent::RouteUpdated(r) if r.id == "a"))
    );

    let found = store
        .update_route_with(
            "not-exist",
            Box::new(|r| {
                r.uri = "lb://never".to_string();
                Ok(())
            }),
        )
        .await
        .expect("不存在的路由返回 false");
    assert!(!found);
}

#[tokio::test]
#[ignore]
async fn test_mysql_update_route_rejects_rename() {
    let _guard = DB_LOCK.lock();
    let Some(store) = setup().await else { return };
    store.upsert_route(route("a", "lb://a")).await.unwrap();
    store.upsert_route(route("b", "lb://b")).await.unwrap();

    // 回归:路由 id 是主键,修改闭包改 id 时存储层必须拒绝——
    // 否则 upsert 按新 id INSERT 出复制行(重命名变复制),或覆盖另一条路由。
    let err = store
        .update_route_with(
            "a",
            Box::new(|r| {
                r.id = "a2".to_string();
                Ok(())
            }),
        )
        .await
        .unwrap_err();
    assert!(
        format!("{err:?}").contains("不可修改"),
        "应明确提示禁止重命名,实际: {err:?}"
    );

    // 重命名为已存在路由的 id:同样必须拒绝,不能静默覆盖 b 的内容
    let err = store
        .update_route_with(
            "a",
            Box::new(|r| {
                r.id = "b".to_string();
                Ok(())
            }),
        )
        .await
        .unwrap_err();
    assert!(
        format!("{err:?}").contains("不可修改"),
        "重命名到已存在路由也必须被拒绝,实际: {err:?}"
    );

    // 数据完好:a、b 两条原样保留,无复制行、无覆盖
    let config = store.load_config().await.unwrap();
    let mut ids: Vec<&str> = config.routes.iter().map(|r| r.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec!["a", "b"], "重命名被拒绝后数据不得有任何变化");
}

#[tokio::test]
#[ignore]
async fn test_mysql_global_plugin_crud() {
    let _guard = DB_LOCK.lock();
    let Some(store) = setup().await else { return };

    let p = plugin("cors");
    assert!(store.upsert_global_plugin(p.clone()).await.unwrap());
    assert!(!store.upsert_global_plugin(p.clone()).await.unwrap());

    let config = store.load_config().await.unwrap();
    assert_eq!(config.global_plugins.len(), 1);
    assert_eq!(config.global_plugins[0].name, "cors");

    store.delete_global_plugin("cors").await.unwrap();
    let config = store.load_config().await.unwrap();
    assert!(config.global_plugins.is_empty());
}

#[tokio::test]
#[ignore]
async fn test_mysql_service_crud() {
    let _guard = DB_LOCK.lock();
    let Some(store) = setup().await else { return };

    let s = service();
    assert!(
        store
            .upsert_service("user-svc".to_string(), s.clone())
            .await
            .unwrap()
    );

    let config = store.load_config().await.unwrap();
    assert_eq!(config.services.len(), 1);
    assert!(config.services.contains_key("user-svc"));

    store.delete_service("user-svc").await.unwrap();
    let config = store.load_config().await.unwrap();
    assert!(config.services.is_empty());
}

#[tokio::test]
#[ignore]
async fn test_mysql_certificate_and_domain_crud() {
    let _guard = DB_LOCK.lock();
    let Some(store) = setup().await else { return };

    let c = cert("c1");
    assert!(store.upsert_certificate(c).await.unwrap());

    let d = domain("example.com", Some("c1"));
    assert!(store.upsert_domain(d).await.unwrap());

    let config = store.load_config().await.unwrap();
    assert_eq!(config.certificates.len(), 1);
    assert_eq!(config.domains.len(), 1);
    assert_eq!(config.domains[0].certificate_id.as_deref(), Some("c1"));

    let err = store.delete_certificate("c1").await.unwrap_err();
    assert!(format!("{:?}", err).contains("解绑"));

    store.delete_domain("example.com").await.unwrap();
    store.delete_certificate("c1").await.unwrap();

    let config = store.load_config().await.unwrap();
    assert!(config.certificates.is_empty());
    assert!(config.domains.is_empty());
}

#[tokio::test]
#[ignore]
async fn test_mysql_mcp_service_crud() {
    let _guard = DB_LOCK.lock();
    let Some(store) = setup().await else { return };

    let mut svc = mcp_service("_invalid_id");
    let err = store
        .upsert_mcp_service(svc)
        .await
        .expect_err("下划线 id 应拒绝");
    assert!(format!("{:?}", err).contains("下划线"));

    let mut rx = store.subscribe().await.expect("subscribe 应成功");
    // 等待 poller 完成首轮版本读取(见 wait_poller_initial_round 注释)
    wait_poller_initial_round().await;
    svc = mcp_service("petstore");
    let is_new = store.upsert_mcp_service(svc).await.expect("upsert 应成功");
    assert!(is_new);
    let events = recv_events(&mut rx).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ConfigEvent::McpServiceUpserted(s) if s.id == "petstore"))
    );
    store.delete_mcp_service("petstore").await.unwrap();
    let events = recv_events(&mut rx).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ConfigEvent::McpServiceDeleted(id) if id == "petstore"))
    );
}

#[tokio::test]
#[ignore]
async fn test_mysql_mcp_service_inline_content_roundtrip() {
    let _guard = DB_LOCK.lock();
    let Some(store) = setup().await else { return };

    let inline_svc = McpServiceConfig {
        id: "inline-petstore".to_string(),
        enabled: true,
        description: Some("内联 OpenAPI 测试服务".to_string()),
        base_path: None,
        openapi: OpenapiConfig {
            source: OpenapiLocation::Inline {
                content: "openapi: 3.0.0\ninfo:\n  title: Petstore\n  version: 1.0.0".to_string(),
            },
            include: vec![],
            exclude: vec![],
        },
        upstream: None,
    };

    store
        .upsert_mcp_service(inline_svc.clone())
        .await
        .expect("写入 Inline MCP 服务应成功");

    let loaded = store.load_config().await.expect("读取配置应成功");
    let found = loaded
        .mcp_services
        .iter()
        .find(|s| s.id == "inline-petstore")
        .expect("应能读到写入的 Inline MCP 服务");

    if let OpenapiLocation::Inline { content } = &found.openapi.source {
        assert_eq!(
            content,
            "openapi: 3.0.0\ninfo:\n  title: Petstore\n  version: 1.0.0"
        );
    } else {
        panic!("期望 OpenapiLocation::Inline 模式");
    }

    store.delete_mcp_service("inline-petstore").await.unwrap();
}

#[tokio::test]
#[ignore]
async fn test_mysql_modify_all_full_reload_and_abort() {
    let _guard = DB_LOCK.lock();
    let Some(store) = setup().await else { return };
    let mut rx = store.subscribe().await.expect("subscribe 应成功");

    let version_before: i64 =
        sqlx::query_scalar("SELECT version FROM config_meta WHERE meta_key = 'global'")
            .fetch_one(&store.pool)
            .await
            .unwrap();
    store
        .modify_all(Box::new(|config| {
            config.mcp.path_prefix = "/custom-prefix".to_string();
            Ok(())
        }))
        .await
        .expect("modify_all 应成功");
    // 首个批次不一定是目标事件(poller 初始版本读取失败时会先广播空配置
    // FullReload),按谓词过滤到目标事件再断言(见 recv_events_until 注释)
    let events = recv_events_until(
        &mut rx,
        |e| matches!(e, ConfigEvent::FullReload(c) if c.mcp.path_prefix == "/custom-prefix"),
    )
    .await;
    assert!(
        events.iter().any(
            |e| matches!(e, ConfigEvent::FullReload(c) if c.mcp.path_prefix == "/custom-prefix")
        ),
        "应收到 path_prefix=/custom-prefix 的 FullReload,实际: {:?}",
        events
    );

    let version_after: i64 =
        sqlx::query_scalar("SELECT version FROM config_meta WHERE meta_key = 'global'")
            .fetch_one(&store.pool)
            .await
            .unwrap();
    assert_eq!(version_after, version_before + 1);

    let abort_res = store
        .modify_all(Box::new(|_| anyhow::bail!("模拟底层异常放弃提交")))
        .await;
    assert!(abort_res.is_err(), "闭包 bail 应导致整单中途放弃");

    let version_aborted: i64 =
        sqlx::query_scalar("SELECT version FROM config_meta WHERE meta_key = 'global'")
            .fetch_one(&store.pool)
            .await
            .unwrap();
    assert_eq!(version_aborted, version_after, "中途放弃时不应自增版本号");
}

#[tokio::test]
#[ignore]
async fn test_mysql_invalid_domain_refers_nonexist_cert() {
    let _guard = DB_LOCK.lock();
    let Some(store) = setup().await else { return };

    let d = domain("invalid.example.com", Some("cert-not-exist"));
    let err = store
        .upsert_domain(d)
        .await
        .expect_err("引用不存在的证书应拒绝");
    assert!(format!("{:?}", err).contains("不存在"));
}

#[tokio::test]
#[ignore]
async fn test_mysql_new_invalid_url_fails() {
    let empty_url = mysql_url("root", "", "127.0.0.1", 3306, "nonexist_db");
    let err = MysqlConfigStore::new(&empty_url)
        .await
        .expect_err("非法/不可达数据库连接应 fail-fast");
    assert!(
        format!("{:?}", err).contains("连接 MySQL 配置库失败"),
        "期望含脱敏后的连接提示,实际为: {err:?}"
    );
}

#[tokio::test]
#[ignore]
async fn test_mysql_user_crud() {
    let _guard = DB_LOCK.lock();
    let Some(store) = setup().await else { return };

    // 新增用户
    let is_new = store
        .upsert_user(UserDefinition {
            username: "admin".to_string(),
            role: UserRole::Admin,
            password_hash: "$argon2id$v=19$test".to_string(),
            created_at: 1000,
            updated_at: 1000,
        })
        .await
        .expect("upsert_user 应成功");
    assert!(is_new, "首次 upsert 应为新增");

    let loaded = store.load_config().await.expect("读取配置应成功");
    assert_eq!(loaded.users.len(), 1);
    assert_eq!(loaded.users[0].username, "admin");
    assert_eq!(loaded.users[0].role, UserRole::Admin);

    // 更新用户(改密码,保持 admin 角色)
    let is_new_2 = store
        .upsert_user(UserDefinition {
            username: "admin".to_string(),
            role: UserRole::Admin,
            password_hash: "$argon2id$v=19$new".to_string(),
            created_at: 1000,
            updated_at: 2000,
        })
        .await
        .expect("二次 upsert 应成功");
    assert!(!is_new_2, "二次 upsert 应为更新");

    let loaded = store.load_config().await.expect("读取配置应成功");
    assert_eq!(loaded.users.len(), 1);
    assert_eq!(loaded.users[0].role, UserRole::Admin);
    assert_eq!(loaded.users[0].password_hash, "$argon2id$v=19$new");
    assert_eq!(loaded.users[0].updated_at, 2000);

    // 把唯一 admin 降级为 user 应被 validate 拒绝(users 非空时至少一个 admin)
    let err = store
        .upsert_user(UserDefinition {
            username: "admin".to_string(),
            role: UserRole::User,
            password_hash: "$argon2id$v=19$new".to_string(),
            created_at: 1000,
            updated_at: 2000,
        })
        .await
        .expect_err("降级唯一 admin 应被校验拒绝");
    assert!(
        format!("{err:?}").contains("admin"),
        "期望错误信息提示至少一个 admin,实际: {err:?}"
    );

    // 新增第二个用户(普通 user)
    store
        .upsert_user(UserDefinition {
            username: "viewer".to_string(),
            role: UserRole::User,
            password_hash: "$argon2id$v=19$viewer".to_string(),
            created_at: 3000,
            updated_at: 3000,
        })
        .await
        .unwrap();

    let loaded = store.load_config().await.expect("读取配置应成功");
    assert_eq!(loaded.users.len(), 2);

    // 删除非最后一个 admin 的用户(viewer)应成功
    store.delete_user("viewer").await.expect("删除应成功");
    let loaded = store.load_config().await.expect("读取配置应成功");
    assert_eq!(loaded.users.len(), 1);
    assert_eq!(loaded.users[0].username, "admin");

    // 删除最后一个 admin 后 users 为空,进入「未初始化」状态——这是设计语义
    // (users 为空时可调 /api/setup/init 重建管理员,见 docs/console_auth_design.md),
    // validate 的「至少一个 admin」约束只作用于非空 users。
    store
        .delete_user("admin")
        .await
        .expect("删除最后一个 admin 应成功(users 为空即未初始化状态)");
    let loaded = store.load_config().await.expect("读取配置应成功");
    assert!(loaded.users.is_empty(), "删除后应回到未初始化(users 为空)");

    // 未初始化状态下重建两个 admin,再删其一:仍有另一 admin 在场,应成功
    store
        .upsert_user(UserDefinition {
            username: "temp".to_string(),
            role: UserRole::Admin,
            password_hash: "$argon2id$v=19$temp".to_string(),
            created_at: 4000,
            updated_at: 4000,
        })
        .await
        .unwrap();
    store
        .upsert_user(UserDefinition {
            username: "admin".to_string(),
            role: UserRole::Admin,
            password_hash: "$argon2id$v=19$admin".to_string(),
            created_at: 4001,
            updated_at: 4001,
        })
        .await
        .unwrap();
    store
        .delete_user("admin")
        .await
        .expect("删除 admin 应成功(仍有 temp admin)");
    let loaded = store.load_config().await.expect("读取配置应成功");
    assert_eq!(loaded.users.len(), 1);
    assert_eq!(loaded.users[0].username, "temp");
}
