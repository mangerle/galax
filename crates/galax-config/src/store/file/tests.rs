use super::*;
use crate::store::file::watcher::effective_parent;
use crate::store::{
    ChangeMask, ConfigBackend, ConfigChangeSource, ConfigNotification, ConfigRuntime,
    ConfigStoreResult, StoreError,
};
use galax_model::RouteDefinition;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "galax_file_store_test_{}_{}",
        tag,
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn setup(tag: &str, yaml: &str) -> (PathBuf, FileConfigStore) {
    let dir = temp_dir(tag);
    let path = dir.join("dynamic.yaml");
    fs::write(&path, yaml).unwrap();
    let store = FileConfigStore::new(&path).expect("FileConfigStore::new 应成功");
    (path, store)
}

async fn recv_notif(rx: &mut broadcast::Receiver<ConfigNotification>) -> ConfigNotification {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("等待文件变更事件超时(5s)")
        .expect("broadcast 通道意外关闭或滞后")
}

async fn upsert_route(store: &FileConfigStore, route: RouteDefinition) -> ConfigStoreResult<bool> {
    let is_new = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = is_new.clone();
    store
        .modify_all(Box::new(move |cfg| {
            if let Some(pos) = cfg.routes.iter().position(|r| r.id == route.id) {
                cfg.routes[pos] = route;
            } else {
                cfg.routes.push(route);
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            Ok(())
        }))
        .await?;
    Ok(is_new.load(std::sync::atomic::Ordering::Relaxed))
}

#[tokio::test]
async fn test_loads_single_file() {
    let yaml = r#"
routes:
  - id: user-api
    uri: "lb://user-service"
    predicates:
      path:
        - "/user/**"
global_plugins:
  - name: "RequestId"
services:
  user-service:
    lb_policy: "weighted_round_robin"
"#;
    let (_path, store) = setup("loads", yaml);

    let config = store.load_config().await.expect("load ok");

    assert_eq!(config.routes.len(), 1);
    assert_eq!(config.routes[0].id, "user-api");
    assert_eq!(config.global_plugins.len(), 1);
    assert_eq!(config.services.len(), 1);
    assert_eq!(
        config.services.get("user-service").unwrap().lb_policy,
        galax_model::LbPolicy::WeightedRoundRobin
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
        "应透传缺文件错误,实际:{}",
        msg
    );
}

#[tokio::test]
async fn test_propagates_syntax_error() {
    let dir = temp_dir("syntax");
    let path = dir.join("bad.yaml");
    fs::write(&path, "routes: [unclosed").unwrap();

    let src = FileConfigStore::new(&path).expect("构造只挂载 watcher");
    let err = src.load_config().await.expect_err("bad yaml should error");
    assert!(
        format!("{:?}", err).contains("加载动态配置单文件"),
        "应包含上下文,实际:{:?}",
        err
    );
}

#[tokio::test]
async fn test_subscribe_detects_external_file_write() {
    let (path, backend) = setup("watch", "routes: []\nglobal_plugins: []\nservices: {}\n");
    let backend = Arc::new(backend);
    let source = backend.change_source();
    let store = crate::store::CachedConfigStore::new(backend, Arc::new(source))
        .await
        .expect("CachedConfigStore 构造应成功");
    let mut rx = store.subscribe().await.expect("subscribe 应成功");

    fs::write(
        &path,
        "routes:\n  - id: x\n    uri: lb://x\n    predicates:\n      path:\n        - \"/x/**\"\nglobal_plugins: []\nservices: {}\n",
    )
    .unwrap();

    let notif = recv_notif(&mut rx).await;
    assert!(notif.mask.contains(ChangeMask::ROUTES));
    assert!(notif.config.routes.iter().any(|r| r.id == "x"));
}

#[tokio::test]
async fn test_subscribe_skips_unchanged_content() {
    let (path, backend) = setup("dedup", "routes: []\nglobal_plugins: []\nservices: {}\n");
    let backend = Arc::new(backend);
    let source = backend.change_source();
    let store = crate::store::CachedConfigStore::new(backend, Arc::new(source))
        .await
        .expect("CachedConfigStore 构造应成功");
    let mut rx = store.subscribe().await.expect("subscribe 应成功");

    let content_b = "routes:\n  - id: x\n    uri: lb://x\n    predicates:\n      path:\n        - \"/x/**\"\nglobal_plugins: []\nservices: {}\n";

    fs::write(&path, content_b).unwrap();
    let _ = recv_notif(&mut rx).await;

    fs::write(&path, content_b).unwrap();
    let no_event = tokio::time::timeout(Duration::from_millis(1000), rx.recv()).await;
    assert!(no_event.is_err(), "内容未变化时不应重复广播事件");
}

#[tokio::test]
async fn test_modify_all_events() {
    let (_path, backend) = setup("crud", "routes: []\nglobal_plugins: []\nservices: {}\n");
    let backend = Arc::new(backend);
    let source = backend.change_source();
    let store = crate::store::CachedConfigStore::new(backend, Arc::new(source))
        .await
        .expect("CachedConfigStore 构造应成功");
    let mut rx = store.subscribe().await.expect("subscribe 应成功");

    store
        .modify_all(Box::new(|cfg| {
            cfg.routes.push(RouteDefinition::new("a", "lb://a"));
            Ok(())
        }))
        .await
        .unwrap();
    let notif = recv_notif(&mut rx).await;
    assert!(notif.mask.contains(ChangeMask::ROUTES));
    assert!(notif.config.routes.iter().any(|r| r.id == "a"));

    store
        .modify_all(Box::new(|cfg| {
            cfg.routes[0] = RouteDefinition::new("a", "lb://a-v2");
            Ok(())
        }))
        .await
        .unwrap();
    let notif = recv_notif(&mut rx).await;
    assert!(notif.mask.contains(ChangeMask::ROUTES));
    assert!(
        notif
            .config
            .routes
            .iter()
            .any(|r| r.id == "a" && r.uri == "lb://a-v2")
    );

    store
        .modify_all(Box::new(|cfg| {
            cfg.routes.retain(|r| r.id != "a");
            Ok(())
        }))
        .await
        .unwrap();
    let notif = recv_notif(&mut rx).await;
    assert!(notif.mask.contains(ChangeMask::ROUTES));
    assert!(notif.config.routes.is_empty());
}

#[tokio::test]
async fn test_modify_all_closure_error_aborts_and_preserves_store_error() {
    let (path, store) = setup("abort", "routes: []\nglobal_plugins: []\nservices: {}\n");
    let before = fs::read_to_string(&path).unwrap();

    let err = store
        .modify_all(Box::new(|config| {
            config.routes.push(RouteDefinition::new("a", "lb://a"));
            anyhow::bail!(StoreError::Conflict(
                "业务冲突:模拟先检查后写入的失败".to_string()
            ));
        }))
        .await
        .expect_err("闭包 Err 应导致整体失败");
    assert!(matches!(err, StoreError::Conflict(_)));

    let after = fs::read_to_string(&path).unwrap();
    assert_eq!(before, after, "闭包失败时不应落盘");
}

#[tokio::test]
async fn test_modify_all_validates_after_modify() {
    let (path, store) = setup("validate", "routes: []\nglobal_plugins: []\nservices: {}\n");
    let before = fs::read_to_string(&path).unwrap();

    let err = upsert_route(&store, RouteDefinition::new("bad", ""))
        .await
        .expect_err("空 uri 应校验失败");
    assert!(matches!(err, StoreError::Validation(_)));

    let after = fs::read_to_string(&path).unwrap();
    assert_eq!(before, after, "校验失败时不应落盘");
}

#[tokio::test]
async fn test_concurrent_modifies_no_lost_updates() {
    let (_path, store) = setup(
        "concurrent",
        "routes: []\nglobal_plugins: []\nservices: {}\n",
    );
    let store = Arc::new(store);

    let mut handles = Vec::new();
    for i in 0..20 {
        let s = store.clone();
        handles.push(tokio::spawn(async move {
            upsert_route(
                &s,
                RouteDefinition::new(format!("r{}", i), format!("lb://svc-{}", i)),
            )
            .await
            .expect("并发 modify_all 应成功");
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
async fn test_mcp_global_change_is_selective() {
    let (_path, backend) = setup(
        "mcp-global",
        "routes: []\nglobal_plugins: []\nservices: {}\n",
    );
    let backend = Arc::new(backend);
    let source = backend.change_source();
    let store = crate::store::CachedConfigStore::new(backend, Arc::new(source))
        .await
        .expect("CachedConfigStore 构造应成功");
    let mut rx = store.subscribe().await.expect("subscribe 应成功");

    store
        .modify_all(Box::new(|config| {
            config.mcp.path_prefix = "/custom-prefix".to_string();
            Ok(())
        }))
        .await
        .expect("modify_all 应成功");

    let notif = recv_notif(&mut rx).await;
    assert!(notif.mask.contains(ChangeMask::MCP));
    assert!(!notif.mask.contains(ChangeMask::FULL_RELOAD));
    assert_eq!(notif.config.mcp.path_prefix, "/custom-prefix");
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
        .modify_all(Box::new(|cfg| {
            cfg.certificates.retain(|c| c.id != "c1");
            Ok(())
        }))
        .await
        .expect_err("删除被引用的证书应失败");
    assert!(matches!(err, StoreError::Validation(_)));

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

#[tokio::test]
async fn test_local_modify_suppresses_watcher_self_reread() {
    let (_path, backend) = setup(
        "suppress-self",
        "routes: []\nglobal_plugins: []\nservices: {}\n",
    );
    let backend = Arc::new(backend);
    let source = backend.change_source();
    let store = crate::store::CachedConfigStore::new(backend, Arc::new(source))
        .await
        .expect("CachedConfigStore 构造应成功");
    let mut rx = store.subscribe().await.expect("subscribe 应成功");

    store
        .modify_all(Box::new(|cfg| {
            cfg.routes
                .push(RouteDefinition::new("local-r1", "lb://svc"));
            Ok(())
        }))
        .await
        .expect("modify_all 应成功");

    let notification = recv_notif(&mut rx).await;
    assert!(notification.mask.contains(ChangeMask::ROUTES));
    let echo = tokio::time::timeout(Duration::from_millis(800), rx.recv()).await;
    assert!(
        echo.is_err(),
        "本地写回产生的 watcher 回读事件应被快照 diff 去重，不得重复通知"
    );
}

#[tokio::test]
async fn test_multiple_store_instances_share_file_lock_without_lost_updates() {
    let (_path, store_a) = setup(
        "cross-process-lock",
        "routes: []\nglobal_plugins: []\nservices: {}\n",
    );
    let store_b = FileConfigStore::new(_path.clone()).expect("第二实例构造应成功");
    let store_a = Arc::new(store_a);
    let store_b = Arc::new(store_b);
    let barrier = Arc::new(tokio::sync::Barrier::new(12));
    let mut handles = Vec::with_capacity(12);
    for index in 0..12 {
        let store = if index % 2 == 0 {
            store_a.clone()
        } else {
            store_b.clone()
        };
        let barrier = barrier.clone();
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            let route = RouteDefinition::new(format!("r{index}"), format!("lb://svc-{index}"));
            let is_new = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = is_new.clone();
            store
                .modify_all(Box::new(move |cfg| {
                    if let Some(pos) = cfg.routes.iter().position(|item| item.id == route.id) {
                        cfg.routes[pos] = route;
                    } else {
                        cfg.routes.push(route);
                        flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok(())
                }))
                .await
                .expect("跨实例并发写入应成功");
            assert!(is_new.load(std::sync::atomic::Ordering::Relaxed));
        }));
    }
    for handle in handles {
        handle.await.expect("并发写任务不应 panic");
    }
    let config = store_a.load_config().await.expect("读取最终配置应成功");
    assert_eq!(
        config.routes.len(),
        12,
        "排他文件锁应串行化多实例读改写，避免丢失更新"
    );
}

#[tokio::test]
async fn test_file_change_source_start_fails_when_parent_missing() {
    let dir = temp_dir("source-start-fail");
    let path = dir.join("dynamic.yaml");
    fs::write(&path, "routes: []\nglobal_plugins: []\nservices: {}\n").unwrap();
    let store = FileConfigStore::new(&path).expect("FileConfigStore 应创建成功");
    let source = store.change_source();
    fs::remove_dir_all(&dir).unwrap();

    let error = match source.start(crate::store::ChangeEmitter::new()).await {
        Ok(_) => panic!("监听父目录缺失时推送源启动应失败"),
        Err(error) => error,
    };
    assert!(matches!(error, StoreError::Backend(_)));
    assert!(
        format!("{error}").contains("监听"),
        "启动失败应包含监听上下文: {error}"
    );
}

#[tokio::test]
async fn test_file_change_source_graceful_shutdown_returns_promptly() {
    let (_path, backend) = setup(
        "source-graceful-shutdown",
        "routes: []\nglobal_plugins: []\nservices: {}\n",
    );
    let source = backend.change_source();
    let subscription = source
        .start(crate::store::ChangeEmitter::new())
        .await
        .expect("文件变更源应启动成功");
    tokio::time::timeout(Duration::from_secs(1), subscription.shutdown())
        .await
        .expect("文件变更监听任务应在限定时间内优雅退出");
}

#[tokio::test]
async fn test_file_lock_is_released_after_modify_error() {
    let (_path, store) = setup(
        "lock-release-on-error",
        "routes: []\nglobal_plugins: []\nservices: {}\n",
    );
    let error = store
        .modify_all(Box::new(|_| anyhow::bail!("模拟修改失败")))
        .await
        .expect_err("修改闭包失败应返回错误");
    assert!(matches!(error, StoreError::Backend(_)));

    let error = upsert_route(&store, RouteDefinition::new("bad", ""))
        .await
        .expect_err("校验失败应返回错误");
    assert!(matches!(error, StoreError::Validation(_)));

    upsert_route(&store, RouteDefinition::new("recovered", "lb://svc"))
        .await
        .expect("异常路径返回后文件锁与进程写锁应已释放，可继续写入");
    let config = store.load_config().await.expect("读取最终配置应成功");
    assert!(config.routes.iter().any(|route| route.id == "recovered"));
}
