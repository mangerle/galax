use super::watch::watch_start_revision;
use super::*;
use crate::parse_dynamic_config;
use crate::store::{CachedConfigStore, ChangeMask, ConfigRuntime, RetryBackoff};
use galax_model::{RouteDefinition, RuntimeConfig};
use std::sync::Arc;
use std::time::Duration;

fn test_params(
    endpoints: &[&str],
    key: &str,
    username: Option<&str>,
    password: Option<&str>,
) -> EtcdConfigParams {
    EtcdConfigParams {
        endpoints: endpoints.iter().map(|item| (*item).to_string()).collect(),
        key: key.to_string(),
        username: username.map(str::to_string),
        password: password.map(str::to_string),
    }
}

/// 纯单元测试(不连网):验证 etcd 写路径的 YAML 序列化与解析往返无损。
#[test]
fn test_modify_all_serialize_roundtrip() {
    let mut config = DynamicConfig::from_runtime(RuntimeConfig {
        routes: vec![RouteDefinition::new("user-api", "lb://user-service")],
        ..Default::default()
    });
    config
        .routes
        .push(RouteDefinition::new("order-api", "lb://order-service"));
    config.validate().expect("修改后配置应通过语义校验");

    let content = yaml_serde::to_string(&config).expect("序列化配置内容为 YAML 应成功");
    let restored = parse_dynamic_config(&content).expect("解析回读应成功");
    assert_eq!(
        format!("{restored:?}"),
        format!("{config:?}"),
        "序列化往返必须无损还原"
    );
}

#[test]
fn test_params_validate_rejects_empty_endpoints() {
    assert!(matches!(
        test_params(&[], "/galax/config", None, None).validate(),
        Err(StoreError::Validation(_))
    ));
    assert!(matches!(
        test_params(
            &["http://127.0.0.1:2379", "  "],
            "/galax/config",
            None,
            None
        )
        .validate(),
        Err(StoreError::Validation(_))
    ));
}

#[test]
fn test_params_validate_rejects_empty_key() {
    let error = test_params(&["http://127.0.0.1:2379"], "   ", None, None)
        .validate()
        .expect_err("空 key 必须校验失败");
    assert!(format!("{error:?}").contains("key"));
}

#[test]
fn test_params_validate_rejects_unpaired_credentials() {
    let error = test_params(
        &["http://127.0.0.1:2379"],
        "/galax/config",
        Some("root"),
        None,
    )
    .validate()
    .expect_err("仅有 username 必须校验失败");
    assert!(format!("{error:?}").contains("成对"));

    let error = test_params(
        &["http://127.0.0.1:2379"],
        "/galax/config",
        None,
        Some("secret"),
    )
    .validate()
    .expect_err("仅有 password 必须校验失败");
    assert!(format!("{error:?}").contains("成对"));
}

#[test]
fn test_params_validate_accepts_valid_config() {
    assert!(
        test_params(&["http://127.0.0.1:2379"], "/galax/config", None, None)
            .validate()
            .is_ok()
    );
    assert!(
        test_params(
            &["http://127.0.0.1:2379"],
            "/galax/config",
            Some("root"),
            Some("secret"),
        )
        .validate()
        .is_ok()
    );
}

#[test]
fn test_normalize_endpoints_trims_and_deduplicates() {
    let normalized = normalize_endpoints(vec![
        " http://127.0.0.1:2379/ ".to_string(),
        "http://127.0.0.1:2379".to_string(),
        "http://127.0.0.1:2380/".to_string(),
    ]);
    assert_eq!(
        normalized,
        vec![
            "http://127.0.0.1:2379".to_string(),
            "http://127.0.0.1:2380".to_string()
        ]
    );
}

#[test]
fn test_watch_start_revision_handles_unknown_and_known_revision() {
    assert_eq!(watch_start_revision(0), 0);
    assert_eq!(watch_start_revision(-1), 0);
    assert_eq!(watch_start_revision(42), 43);
}

#[test]
fn test_reconnect_backoff_grows_bounded_with_jitter_and_resets() {
    let mut backoff = RetryBackoff::new(Duration::from_secs(1), Duration::from_secs(30), 500);
    let first = backoff.next_delay();
    assert!(
        first >= Duration::from_secs(1) && first < Duration::from_millis(1500),
        "首次退避应在 1s 基础上叠加 0..500ms 抖动: {first:?}"
    );
    let second = backoff.next_delay();
    assert!(
        second >= Duration::from_secs(2) && second < Duration::from_millis(2500),
        "连续失败应指数增长: {second:?}"
    );
    for _ in 0..10 {
        let _ = backoff.next_delay();
    }
    let capped = backoff.next_delay();
    assert!(
        capped >= Duration::from_secs(30) && capped < Duration::from_millis(30_500),
        "退避应封顶在 30s 加抖动范围内: {capped:?}"
    );
    backoff.reset();
    let reset = backoff.next_delay();
    assert!(
        reset < Duration::from_millis(1500),
        "reset 后应回到最小退避档位: {reset:?}"
    );
}

#[tokio::test]
async fn test_new_rejects_empty_endpoints_without_network() {
    let error = EtcdConfigStore::new(test_params(&[], "/galax/config", None, None))
        .await
        .err()
        .expect("空 endpoints 应在连接前返回校验错误");
    assert!(matches!(error, StoreError::Validation(_)));
}

fn live_endpoints() -> Vec<String> {
    std::env::var("GALAX_TEST_ETCD_ENDPOINTS")
        .unwrap_or_else(|_| "http://127.0.0.1:2379".to_string())
        .split(',')
        .map(|item| item.trim().to_string())
        .collect()
}

fn route_config(route_id: &str) -> DynamicConfig {
    DynamicConfig::from_runtime(RuntimeConfig {
        routes: vec![RouteDefinition::new(route_id, "lb://echo")],
        ..Default::default()
    })
}

#[tokio::test]
#[ignore = "需要本地 etcd 3.x，默认连接 http://127.0.0.1:2379"]
async fn test_etcd_modify_load_live() {
    let key = std::env::var("GALAX_TEST_ETCD_KEY")
        .unwrap_or_else(|_| "/galax-test/dynamic-config".to_string());
    let store = EtcdConfigStore::new(EtcdConfigParams {
        endpoints: live_endpoints(),
        key,
        username: None,
        password: None,
    })
    .await
    .expect("连接 etcd 失败");

    store
        .modify_all(Box::new(|config| {
            config.routes.retain(|route| route.id != "__etcd_test__");
            config
                .routes
                .push(RouteDefinition::new("__etcd_test__", "lb://echo"));
            Ok(())
        }))
        .await
        .expect("modify_all 应成功");

    let loaded = store.load_config().await.expect("load_config 应成功");
    assert!(
        loaded
            .routes
            .iter()
            .any(|route| route.id == "__etcd_test__")
    );
}

#[tokio::test]
#[ignore = "需要本地 etcd 3.x，默认连接 http://127.0.0.1:2379"]
async fn test_etcd_missing_key_uses_default_config_live() {
    let key = format!("/galax-test/missing-{}", std::process::id());
    let store = EtcdConfigStore::new(EtcdConfigParams {
        endpoints: live_endpoints(),
        key,
        username: None,
        password: None,
    })
    .await
    .expect("连接 etcd 失败");
    let loaded = store.load_config().await.expect("空配置应加载成功");
    assert!(loaded.routes.is_empty());
}

#[tokio::test]
#[ignore = "需要本地 etcd 3.x，默认连接 http://127.0.0.1:2379"]
async fn test_etcd_watch_external_put_live() {
    let key = format!("/galax-test/watch-{}", std::process::id());
    let backend = EtcdConfigStore::new(EtcdConfigParams {
        endpoints: live_endpoints(),
        key: key.clone(),
        username: None,
        password: None,
    })
    .await
    .expect("连接 etcd 失败");
    let source = backend.change_source();
    let store = CachedConfigStore::new(Arc::new(backend), Arc::new(source))
        .await
        .expect("构造快照装饰器失败");
    let mut rx = store.subscribe().await.expect("subscribe 应成功");

    let external = route_config("watch-route");
    let content = yaml_serde::to_string(&external).expect("序列化外部配置应成功");
    let mut raw = Client::connect(live_endpoints(), None)
        .await
        .expect("创建原始 etcd 客户端失败");
    raw.put(key, content, None).await.expect("外部写入失败");

    let notification = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("等待 etcd Watch 事件超时")
        .expect("广播通道关闭");
    assert!(notification.mask.contains(ChangeMask::ROUTES));
    assert!(
        notification
            .config
            .routes
            .iter()
            .any(|route| route.id == "watch-route")
    );
}

#[tokio::test]
#[ignore = "需要本地 etcd 3.x，默认连接 http://127.0.0.1:2379"]
async fn test_etcd_cas_conflict_and_create_live() {
    let client = Client::connect(live_endpoints(), None)
        .await
        .expect("创建原始 etcd 客户端失败");
    let key = format!("/galax-test/cas-{}", std::process::id());
    let v1 = yaml_serde::to_string(&route_config("cas-v1")).expect("序列化 v1 应成功");
    let v2 = yaml_serde::to_string(&route_config("cas-v2")).expect("序列化 v2 应成功");

    let mut raw = client.clone();
    raw.put(key.clone(), v1.clone(), None)
        .await
        .expect("初始化键失败");
    let state = fetch_key_state(&client, &key)
        .await
        .expect("读取初始状态失败");
    let stale_revision = state.value.expect("键应存在").mod_revision;
    raw.put(key.clone(), v2.clone(), None)
        .await
        .expect("外部更新键失败");

    let error = commit_with_cas(&client, &key, &v1, Some(stale_revision))
        .await
        .expect_err("基于旧 revision 的 CAS 必须冲突");
    assert!(matches!(error, StoreError::Conflict(_)));

    let state = fetch_key_state(&client, &key)
        .await
        .expect("读取最新状态失败");
    let fresh_revision = state.value.expect("键应存在").mod_revision;
    commit_with_cas(&client, &key, &v1, Some(fresh_revision))
        .await
        .expect("基于最新 revision 的 CAS 应成功");
    let state = fetch_key_state(&client, &key)
        .await
        .expect("读取写后状态失败");
    assert!(state.value.expect("键应存在").content.contains("cas-v1"));

    let absent_key = format!("/galax-test/cas-absent-{}", std::process::id());
    commit_with_cas(&client, &absent_key, &v1, None)
        .await
        .expect("键不存在时创建 CAS 应成功");
    let error = commit_with_cas(&client, &absent_key, &v2, None)
        .await
        .expect_err("键已存在时创建 CAS 必须冲突");
    assert!(matches!(error, StoreError::Conflict(_)));
}
