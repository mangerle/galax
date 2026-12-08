use super::store::FileConfigStore;
use super::watcher::effective_parent;
use galax_common::RouteDefinition;
use galax_common::store::{ConfigEvent, ConfigNotification, ConfigStore};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("galax-cfg-test-{}-{}", tag, std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn setup(tag: &str, content: &str) -> (PathBuf, FileConfigStore) {
    let dir = temp_dir(tag);
    let path = dir.join("dynamic.yaml");
    fs::write(&path, content).unwrap();
    let store = FileConfigStore::new(&path).expect("构造应成功");
    (path, store)
}

async fn recv_events(rx: &mut broadcast::Receiver<ConfigNotification>) -> Vec<ConfigEvent> {
    tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("应在超时内收到事件批次")
        .expect("通道未关闭且未 Lagged")
        .events
}

#[tokio::test]
async fn test_loads_complete_config() {
    let (_path, store) = setup(
        "load",
        r#"
routes:
  - id: user-api
    uri: "lb://user-service"
    predicates:
      path:
        - "/user/**"
    strip_prefix: 1
global_plugins:
  - name: Header
    args:
      rules:
        - action: add
          target: response
          name: X-Gateway
          value: "Galax"
    order: -100
services:
  user-service:
    lb_policy: "weighted_round_robin"
"#,
    );

    let config = store.load_config().await.expect("load ok");

    assert_eq!(config.routes.len(), 1);
    assert_eq!(config.routes[0].id, "user-api");
    assert_eq!(config.global_plugins.len(), 1);
    assert_eq!(config.services.len(), 1);
    assert_eq!(
        config.services.get("user-service").unwrap().lb_policy,
        galax_common::LbPolicy::WeightedRoundRobin
    );
}

#[tokio::test]
async fn test_propagates_missing_file_error() {
    let dir = temp_dir("missing");
    let path = dir.join("not-exist.yaml");

    let src = FileConfigStore::new(&path).expect("父目录存在,构造应成功");
    let err = src
        .load_config()
        .await
        .expect_err("missing file should error");
    let msg = format!("{:?}", err);
    assert!(
        msg.contains("读取动态配置单文件") || msg.contains("No such file"),
        "错误信息应提示单文件读取失败,实际:{}",
        msg
    );
}

#[tokio::test]
async fn test_propagates_parse_error() {
    let (_path, src) = setup("bad", "routes: \"not-a-list\"\n");
    let err = src
        .load_config()
        .await
        .expect_err("parse fail should error");
    let msg = format!("{:?}", err);
    assert!(
        msg.contains("加载动态配置单文件"),
        "错误信息应提示单文件加载失败,实际:{}",
        msg
    );
}

#[tokio::test]
async fn test_new_fails_when_parent_dir_missing() {
    let parent_dir = std::env::temp_dir().join(format!(
        "galax-cfg-test-no-parent-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = fs::remove_dir_all(&parent_dir);
    let path = parent_dir.join("x.yaml");

    let err = FileConfigStore::new(&path).expect_err("new should fail when parent missing");
    let msg = format!("{:?}", err);
    assert!(
        msg.contains("父目录") || msg.contains("不存在"),
        "错误信息应提示父目录缺失,实际:{}",
        msg
    );
}

#[tokio::test]
async fn test_subscribe_propagates_file_change() {
    let (path, store) = setup("watch", "routes: []\nglobal_plugins: []\nservices: {}\n");
    let mut rx = store.subscribe().await.expect("subscribe 应成功");

    fs::write(
        &path,
        "routes:\n  - id: x\n    uri: lb://x\n    predicates:\n      path:\n        - \"/x/**\"\nglobal_plugins: []\nservices: {}\n",
    )
    .unwrap();

    let events = recv_events(&mut rx).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ConfigEvent::RouteCreated(r) if r.id == "x")),
        "应收到路由 x 的 RouteCreated 事件,实际:{:?}",
        events
    );
}

#[tokio::test]
async fn test_subscribe_skips_unchanged_content() {
    let (path, store) = setup("dedup", "routes: []\nglobal_plugins: []\nservices: {}\n");
    let mut rx = store.subscribe().await.expect("subscribe 应成功");

    let content_b = "routes:\n  - id: x\n    uri: lb://x\n    predicates:\n      path:\n        - \"/x/**\"\nglobal_plugins: []\nservices: {}\n";

    fs::write(&path, content_b).unwrap();
    let _ = recv_events(&mut rx).await;

    fs::write(&path, content_b).unwrap();
    let no_event = tokio::time::timeout(Duration::from_millis(1000), rx.recv()).await;
    assert!(
        no_event.is_err(),
        "内容未变化时不应重复广播事件,实际:{:?}",
        no_event
    );
}

#[tokio::test]
async fn test_crud_events() {
    let (_path, store) = setup("crud", "routes: []\nglobal_plugins: []\nservices: {}\n");
    let mut rx = store.subscribe().await.expect("subscribe 应成功");

    let is_new = store
        .upsert_route(RouteDefinition::new("a", "lb://a"))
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
        .upsert_route(RouteDefinition::new("a", "lb://a-v2"))
        .await
        .expect("upsert 应成功");
    assert!(!is_new);
    let events = recv_events(&mut rx).await;
    assert!(
        events.iter().any(
            |e| matches!(e, ConfigEvent::RouteUpdated(r) if r.id == "a" && r.uri == "lb://a-v2")
        )
    );

    store.delete_route("a").await.expect("delete 应成功");
    let events = recv_events(&mut rx).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ConfigEvent::RouteDeleted(id) if id == "a"))
    );
}

#[tokio::test]
async fn test_modify_all_closure_error_aborts() {
    let (path, store) = setup("abort", "routes: []\nglobal_plugins: []\nservices: {}\n");
    let before = fs::read_to_string(&path).unwrap();

    let err = store
        .modify_all(Box::new(|config| {
            config.routes.push(RouteDefinition::new("a", "lb://a"));
            anyhow::bail!("业务冲突:模拟先检查后写入的失败");
        }))
        .await
        .expect_err("闭包 Err 应导致整体失败");
    assert!(format!("{:?}", err).contains("业务冲突"));

    let after = fs::read_to_string(&path).unwrap();
    assert_eq!(before, after, "闭包失败时不应落盘");
}

#[tokio::test]
async fn test_modify_all_validates_after_modify() {
    let (path, store) = setup("validate", "routes: []\nglobal_plugins: []\nservices: {}\n");
    let before = fs::read_to_string(&path).unwrap();

    let err = store
        .upsert_route(RouteDefinition::new("bad", ""))
        .await
        .expect_err("空 uri 应校验失败");
    assert!(format!("{:?}", err).contains("uri"));

    let after = fs::read_to_string(&path).unwrap();
    assert_eq!(before, after, "校验失败时不应落盘");
}

#[tokio::test]
async fn test_concurrent_upserts_no_lost_updates() {
    let (_path, store) = setup(
        "concurrent",
        "routes: []\nglobal_plugins: []\nservices: {}\n",
    );
    let store = Arc::new(store);

    let mut handles = Vec::new();
    for i in 0..20 {
        let s = store.clone();
        handles.push(tokio::spawn(async move {
            s.upsert_route(RouteDefinition::new(
                format!("r{}", i),
                format!("lb://svc-{}", i),
            ))
            .await
            .expect("并发 upsert 应成功");
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    let config = store.load_config().await.expect("load ok");
    assert_eq!(config.routes.len(), 20, "并发写入不应丢失更新");
}

#[tokio::test]
async fn test_initial_cache_invalidated_by_external_change() {
    let (path, store) = setup(
        "cache-desync",
        "routes:\n  - id: a\n    uri: lb://a\n    predicates:\n      path:\n        - \"/a/**\"\nglobal_plugins: []\nservices: {}\n",
    );

    fs::write(
        &path,
        "routes:\n  - id: b\n    uri: lb://b\n    predicates:\n      path:\n        - \"/b/**\"\nglobal_plugins: []\nservices: {}\n",
    )
    .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let config = store.load_config().await.unwrap();
        if config.routes[0].id == "b" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "5s 内缓存未失效,load_config 仍返回陈旧内容"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn test_update_route_with() {
    let (_path, store) = setup(
        "update-with",
        "routes:\n  - id: a\n    uri: lb://a\n    predicates:\n      path:\n        - \"/a/**\"\nglobal_plugins: []\nservices: {}\n",
    );

    let found = store
        .update_route_with(
            "a",
            Box::new(|route| {
                route.plugins.push(galax_common::PluginDefinition {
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

    let found = store
        .update_route_with(
            "not-exist",
            Box::new(|route| {
                route.uri = "lb://hacked".to_string();
                Ok(())
            }),
        )
        .await
        .expect("不存在应返回 Ok(false)");
    assert!(!found);
    let config = store.load_config().await.unwrap();
    assert_eq!(config.routes.len(), 1);
    assert_eq!(config.routes[0].uri, "lb://a");
}

#[tokio::test]
async fn test_mcp_global_change_full_reload() {
    let (_path, store) = setup(
        "mcp-global",
        "routes: []\nglobal_plugins: []\nservices: {}\n",
    );
    let mut rx = store.subscribe().await.expect("subscribe 应成功");

    store
        .modify_all(Box::new(|config| {
            config.mcp.path_prefix = "/custom-prefix".to_string();
            Ok(())
        }))
        .await
        .expect("modify_all 应成功");

    let events = recv_events(&mut rx).await;
    assert_eq!(events.len(), 1, "全局配置变更应只产出一个 FullReload");
    assert!(matches!(
        &events[0],
        ConfigEvent::FullReload(cfg) if cfg.mcp.path_prefix == "/custom-prefix"
    ));
}

#[tokio::test]
async fn test_delete_referenced_certificate_fails() {
    let (_path, store) = setup(
        "cert-ref",
        r#"
certificates:
  - id: c1
    cert: /tmp/c.pem
    key: /tmp/c.key
domains:
  - host: a.com
    certificate_id: c1
"#,
    );

    let err = store
        .delete_certificate("c1")
        .await
        .expect_err("删除被引用的证书应失败");
    assert!(format!("{:?}", err).contains("证书"));

    let config = store.load_config().await.unwrap();
    assert_eq!(config.certificates.len(), 1, "校验失败不应落盘");
}

#[test]
fn test_effective_parent_bare_filename_falls_back_to_dot() {
    assert_eq!(
        effective_parent(Path::new("dynamic.yaml")),
        PathBuf::from(".")
    );
}

#[test]
fn test_effective_parent_relative_path() {
    assert_eq!(
        effective_parent(Path::new("config/dynamic.yaml")),
        PathBuf::from("config")
    );
}

#[test]
fn test_effective_parent_absolute_path() {
    assert_eq!(
        effective_parent(Path::new("/etc/galax/dynamic.yaml")),
        PathBuf::from("/etc/galax")
    );
}
