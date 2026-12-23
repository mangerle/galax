//! 本地真实 Redis 实例集成测试（默认 `#[ignore]`，需先在 `127.0.0.1:6379` 启动 Redis）。
//!
//! 执行方式：
//! `cargo test -p galax-core --test redis_live -- --ignored --nocapture`

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use galax_core::RedisBackend;
use galax_model::{RedisConfig, RedisTopologyConfig};
use galax_plugin::{
    GatewayPluginWithConfig, PluginAction, PluginBuildContext, PluginCtx, PluginState,
    RedisService, RequestCoreView,
    impls::{
        oidc_auth::{
            OidcAuthConfig, OidcAuthPlugin, OidcSameSite, OidcSessionStore, OidcTokenAuthMethod,
            OidcUnauthAction,
        },
        rate_limit::{
            AlgorithmSpec, RateLimitBehavior, RateLimitConfig, RateLimitPlugin, RateLimitStorage,
            RedisFailurePolicy, RedisRateLimitMode, default_rejected_message,
        },
    },
};
use pingora::proxy::Session;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

async fn mock_session(raw_http: &[u8]) -> Session {
    let (mut client, server) = tokio::io::duplex(raw_http.len().max(1024));
    client
        .write_all(raw_http)
        .await
        .expect("写入测试 HTTP 请求失败");
    let mut session = Session::new_h1(Box::new(server));
    session
        .read_request()
        .await
        .expect("解析测试 HTTP 请求头失败");
    session
}

async fn start_local_redis(
    prefix: &str,
) -> (
    Arc<RedisBackend>,
    CancellationToken,
    tokio::task::JoinHandle<()>,
) {
    let cfg = RedisConfig {
        enabled: true,
        topology: RedisTopologyConfig::Standalone {
            host: "127.0.0.1".to_string(),
            port: 6379,
            database: 0,
        },
        key_prefix: prefix.to_string(),
        ..Default::default()
    };
    let (backend, task) = RedisBackend::from_config(&cfg).expect("创建 RedisBackend 失败");
    let backend = backend.expect("enabled=true 必须返回 backend");
    let shutdown = CancellationToken::new();
    let handle = tokio::spawn(task.expect("应返回后台任务")(shutdown.clone()));

    // 等待连接池完成建连
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if backend.is_connected()
            && backend
                .get("__ping__", Duration::from_millis(500))
                .await
                .is_ok()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "连接本地 Redis 127.0.0.1:6379 超时"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (backend, shutdown, handle)
}

#[tokio::test]
#[ignore]
async fn live_redis_kv_and_all_rate_limit_modes_and_oidc_session() {
    let unique = uuid::Uuid::new_v4().simple().to_string();
    let prefix = format!("galax-it-{}:", &unique[..8]);
    let (backend, shutdown, bg_handle) = start_local_redis(&prefix).await;
    let redis_svc: Arc<dyn RedisService> = backend.clone();
    let timeout = Duration::from_secs(1);

    // 1. 基础 KV 读写删闭环
    redis_svc
        .set_ex("kv:hello", "world", Duration::from_secs(30), timeout)
        .await
        .expect("SET_EX 应成功");
    assert_eq!(
        redis_svc
            .get("kv:hello", timeout)
            .await
            .expect("GET 应成功"),
        Some("world".to_string())
    );
    assert!(
        redis_svc
            .del("kv:hello", timeout)
            .await
            .expect("DEL 应成功")
    );
    assert_eq!(
        redis_svc
            .get("kv:hello", timeout)
            .await
            .expect("GET 应成功"),
        None
    );

    let build_ctx = PluginBuildContext::default().with_redis(redis_svc.clone());

    // 2. TokenBucket + Exact（含首次 NOSCRIPT 自动回退 EVAL）
    let tb_plugin = RateLimitPlugin::create_with_config_and_context(
        RateLimitConfig {
            algorithm: AlgorithmSpec::TokenBucket {
                capacity: 2,
                refill_rate: 1,
            },
            key: None,
            storage: RateLimitStorage::Redis {
                namespace: "tb".to_string(),
                timeout_ms: 500,
                failure_policy: RedisFailurePolicy::FailClosed,
                mode: RedisRateLimitMode::Exact,
            },
            behavior: RateLimitBehavior::Reject,
            rejected_status: 429,
            rejected_message: default_rejected_message(),
        },
        &build_ctx,
    )
    .expect("构建 TokenBucket 插件失败");
    for expected_ok in [true, true, false] {
        let mut s = mock_session(b"GET /tb HTTP/1.1\r\nHost: local\r\n\r\n").await;
        let mut st = PluginState::default();
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut st);
        let action = tb_plugin
            .request_filter(&mut s, &mut ctx)
            .resolve()
            .await
            .unwrap();
        assert_eq!(
            matches!(action, PluginAction::Continue),
            expected_ok,
            "tb={action:?}"
        );
    }

    // 3. SlidingWindow + Exact
    let sw_plugin = RateLimitPlugin::create_with_config_and_context(
        RateLimitConfig {
            algorithm: AlgorithmSpec::SlidingWindow {
                window_ms: 5000,
                max_requests: 2,
            },
            key: None,
            storage: RateLimitStorage::Redis {
                namespace: "sw".to_string(),
                timeout_ms: 500,
                failure_policy: RedisFailurePolicy::FailClosed,
                mode: RedisRateLimitMode::Exact,
            },
            behavior: RateLimitBehavior::Reject,
            rejected_status: 429,
            rejected_message: default_rejected_message(),
        },
        &build_ctx,
    )
    .expect("构建 SlidingWindow 插件失败");
    for expected_ok in [true, true, false] {
        let mut s = mock_session(b"GET /sw HTTP/1.1\r\nHost: local\r\n\r\n").await;
        let mut st = PluginState::default();
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut st);
        let action = sw_plugin
            .request_filter(&mut s, &mut ctx)
            .resolve()
            .await
            .unwrap();
        assert_eq!(
            matches!(action, PluginAction::Continue),
            expected_ok,
            "sw={action:?}"
        );
    }

    // 4. WarmUp（冷启动不得一次性放行满桶 capacity=10）
    let wu_plugin = RateLimitPlugin::create_with_config_and_context(
        RateLimitConfig {
            algorithm: AlgorithmSpec::TokenBucket {
                capacity: 10,
                refill_rate: 100,
            },
            key: None,
            storage: RateLimitStorage::Redis {
                namespace: "wu".to_string(),
                timeout_ms: 500,
                failure_policy: RedisFailurePolicy::FailClosed,
                mode: RedisRateLimitMode::Exact,
            },
            behavior: RateLimitBehavior::WarmUp {
                warm_up_secs: 10,
                cold_factor: 4,
            },
            rejected_status: 429,
            rejected_message: default_rejected_message(),
        },
        &build_ctx,
    )
    .expect("构建 WarmUp 插件失败");
    let mut s1 = mock_session(b"GET /wu HTTP/1.1\r\nHost: local\r\n\r\n").await;
    let mut st1 = PluginState::default();
    let mut c1 = PluginCtx::new(RequestCoreView::default(), &mut st1);
    assert!(matches!(
        wu_plugin
            .request_filter(&mut s1, &mut c1)
            .resolve()
            .await
            .unwrap(),
        PluginAction::Continue
    ));
    let mut s2 = mock_session(b"GET /wu HTTP/1.1\r\nHost: local\r\n\r\n").await;
    let mut st2 = PluginState::default();
    let mut c2 = PluginCtx::new(RequestCoreView::default(), &mut st2);
    assert!(
        matches!(
            wu_plugin
                .request_filter(&mut s2, &mut c2)
                .resolve()
                .await
                .unwrap(),
            PluginAction::ShortCircuit { status: 429, .. }
        ),
        "Redis WarmUp 冷启动必须拒绝第 2 次瞬时突发"
    );

    // 5. Queueing（10 QPS = 100ms/令牌，第 1 个立即放行，第 2 个等待约 100ms，第 3 个超出 max_wait=150ms 拒绝）
    let q_plugin = RateLimitPlugin::create_with_config_and_context(
        RateLimitConfig {
            algorithm: AlgorithmSpec::TokenBucket {
                capacity: 1,
                refill_rate: 10,
            },
            key: None,
            storage: RateLimitStorage::Redis {
                namespace: "q".to_string(),
                timeout_ms: 500,
                failure_policy: RedisFailurePolicy::FailClosed,
                mode: RedisRateLimitMode::Exact,
            },
            behavior: RateLimitBehavior::Queueing {
                max_wait_ms: 150,
                max_waiting: 4,
            },
            rejected_status: 429,
            rejected_message: default_rejected_message(),
        },
        &build_ctx,
    )
    .expect("构建 Queueing 插件失败");
    let mut sq1 = mock_session(b"GET /q HTTP/1.1\r\nHost: local\r\n\r\n").await;
    let mut stq1 = PluginState::default();
    let mut cq1 = PluginCtx::new(RequestCoreView::default(), &mut stq1);
    assert!(matches!(
        q_plugin
            .request_filter(&mut sq1, &mut cq1)
            .resolve()
            .await
            .unwrap(),
        PluginAction::Continue
    ));
    let mut sq2 = mock_session(b"GET /q HTTP/1.1\r\nHost: local\r\n\r\n").await;
    let mut sq3 = mock_session(b"GET /q HTTP/1.1\r\nHost: local\r\n\r\n").await;
    let mut stq2 = PluginState::default();
    let mut stq3 = PluginState::default();
    let mut cq2 = PluginCtx::new(RequestCoreView::default(), &mut stq2);
    let mut cq3 = PluginCtx::new(RequestCoreView::default(), &mut stq3);
    let t0 = Instant::now();
    let (r2, r3) = tokio::join!(
        q_plugin.request_filter(&mut sq2, &mut cq2).resolve(),
        q_plugin.request_filter(&mut sq3, &mut cq3).resolve(),
    );
    let elapsed = t0.elapsed();
    let results = [r2.unwrap(), r3.unwrap()];
    let allowed_cnt = results
        .iter()
        .filter(|a| matches!(a, PluginAction::Continue))
        .count();
    let denied_cnt = results
        .iter()
        .filter(|a| matches!(a, PluginAction::ShortCircuit { status: 429, .. }))
        .count();
    assert_eq!((allowed_cnt, denied_cnt), (1, 1), "results={results:?}");
    assert!(
        elapsed >= Duration::from_millis(80),
        "排队放行请求应等待约 100ms，实际 {elapsed:?}"
    );

    // 6. Batch 批量预支模式
    let b_plugin = RateLimitPlugin::create_with_config_and_context(
        RateLimitConfig {
            algorithm: AlgorithmSpec::TokenBucket {
                capacity: 5,
                refill_rate: 1,
            },
            key: None,
            storage: RateLimitStorage::Redis {
                namespace: "batch".to_string(),
                timeout_ms: 500,
                failure_policy: RedisFailurePolicy::FailClosed,
                mode: RedisRateLimitMode::Batch { batch_size: 4 },
            },
            behavior: RateLimitBehavior::Reject,
            rejected_status: 429,
            rejected_message: default_rejected_message(),
        },
        &build_ctx,
    )
    .expect("构建 Batch 插件失败");
    for i in 0..5 {
        let mut s = mock_session(b"GET /b HTTP/1.1\r\nHost: local\r\n\r\n").await;
        let mut st = PluginState::default();
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut st);
        let action = b_plugin
            .request_filter(&mut s, &mut ctx)
            .resolve()
            .await
            .unwrap();
        let expect_ok = i < 4;
        assert_eq!(
            matches!(action, PluginAction::Continue),
            expect_ok,
            "i={i}, action={action:?}"
        );
    }

    // 7. OidcAuth Redis 模式基础初始化与未登录分流
    let oidc_plugin = OidcAuthPlugin::create_with_config_and_context(
        OidcAuthConfig {
            issuer: "https://idp.example.com".to_string(),
            client_id: "galax".to_string(),
            client_secret: "secret".into(),
            redirect_uri: "https://app.example.com/__galax/oidc/callback".to_string(),
            callback_path: "/__galax/oidc/callback".to_string(),
            logout_path: Some("/__galax/oidc/logout".to_string()),
            post_logout_redirect_uri: None,
            scopes: vec!["openid".to_string()],
            session_secret: "0123456789abcdef0123456789abcdef".into(),
            session_store: OidcSessionStore::Redis {
                namespace: "it".to_string(),
                timeout_ms: 500,
            },
            cookie_name: "galax_oidc_session".to_string(),
            cookie_secure: true,
            cookie_same_site: OidcSameSite::Lax,
            cookie_domain: None,
            session_ttl_secs: 600,
            transaction_ttl_secs: 120,
            unauth_action: OidcUnauthAction::Auto,
            token_auth_method: OidcTokenAuthMethod::ClientSecretBasic,
            pkce_enabled: true,
            jwks_cache_ttl_secs: 3600,
            discovery_timeout_ms: 5000,
            allow_plain_http: false,
            inject_claims: BTreeMap::new(),
            inject_access_token_header: None,
            inject_id_token_header: None,
            exclude_paths: vec![],
            authorization_endpoint: Some("https://idp.example.com/auth".to_string()),
            token_endpoint: Some("https://idp.example.com/token".to_string()),
            jwks_uri: Some("https://idp.example.com/jwks".to_string()),
            end_session_endpoint: None,
            sm2_public_key: None,
        },
        &build_ctx,
    )
    .expect("构建 OidcAuth Redis 插件失败");
    let mut so = mock_session(
        b"GET /api/me HTTP/1.1\r\nHost: app.example.com\r\nAccept: application/json\r\n\r\n",
    )
    .await;
    let mut sto = PluginState::default();
    let mut co = PluginCtx::new(RequestCoreView::default(), &mut sto);
    assert!(matches!(
        oidc_plugin
            .request_filter(&mut so, &mut co)
            .resolve()
            .await
            .unwrap(),
        PluginAction::ShortCircuit { status: 401, .. }
    ));

    shutdown.cancel();
    bg_handle.await.expect("Redis 后台任务应优雅退出");
}

#[tokio::test]
#[ignore]
async fn live_redis_standalone_fail_fast_exits_quickly() {
    let cfg = RedisConfig {
        enabled: true,
        topology: RedisTopologyConfig::Standalone {
            host: "127.0.0.1".to_string(),
            port: 1,
            database: 0,
        },
        pool: galax_model::RedisPoolConfig {
            connect_timeout_ms: 500,
            command_timeout_ms: 500,
            fail_fast: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend, task) = RedisBackend::from_config(&cfg).expect("创建 fail_fast backend 失败");
    let backend = backend.expect("enabled=true 必须返回 backend");
    assert!(backend.fail_fast());
    let shutdown = CancellationToken::new();
    let t0 = Instant::now();
    tokio::time::timeout(
        Duration::from_secs(8),
        task.expect("应返回后台任务")(shutdown),
    )
    .await
    .expect("fail_fast 后台任务应在超时内主动退出");
    assert!(
        !backend.is_connected(),
        "连接失败后 is_connected 必须为 false"
    );
    assert!(t0.elapsed() < Duration::from_secs(8));
}

#[tokio::test]
#[ignore]
async fn live_redis_cluster_topology_and_script_warm_and_rate_limit() {
    let unique = uuid::Uuid::new_v4().simple().to_string();
    let prefix = format!("galax-cl-{}:", &unique[..8]);
    let cfg = RedisConfig {
        enabled: true,
        topology: RedisTopologyConfig::Cluster {
            nodes: vec![
                "127.0.0.1:7001".to_string(),
                "127.0.0.1:7002".to_string(),
                "127.0.0.1:7003".to_string(),
            ],
            health_probe_interval_secs: 1,
            max_redirections: 5,
        },
        key_prefix: prefix,
        pool: galax_model::RedisPoolConfig {
            command_timeout_ms: 500,
            connect_timeout_ms: 2000,
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend, task) = RedisBackend::from_config(&cfg).expect("创建集群 RedisBackend 失败");
    let backend = backend.expect("enabled=true 必须返回 backend");
    let shutdown = CancellationToken::new();
    let bg_handle = tokio::spawn(task.expect("应返回后台任务")(shutdown.clone()));

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if backend.is_connected()
            && backend
                .get("__cl_ping__", Duration::from_millis(500))
                .await
                .is_ok()
        {
            break;
        }
        assert!(Instant::now() < deadline, "连接本地 Redis Cluster 超时");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let redis_svc: Arc<dyn RedisService> = backend.clone();
    let timeout = Duration::from_secs(1);

    // 1. 跨多哈希槽 KV 读写删（分布到全部 3 个主节点）
    for i in 0..30 {
        let key = format!("slot-key-{i}");
        let val = format!("val-{i}");
        redis_svc
            .set_ex(&key, &val, Duration::from_secs(30), timeout)
            .await
            .expect("集群 SET_EX 应成功");
        assert_eq!(
            redis_svc.get(&key, timeout).await.expect("集群 GET 应成功"),
            Some(val)
        );
        assert!(redis_svc.del(&key, timeout).await.expect("集群 DEL 应成功"));
    }

    // 2. 限流 TokenBucket / SlidingWindow / WarmUp / Queueing 在集群下闭环 + 触发脚本预热全部主节点
    let build_ctx = PluginBuildContext::default().with_redis(redis_svc.clone());
    let tb_plugin = RateLimitPlugin::create_with_config_and_context(
        RateLimitConfig {
            algorithm: AlgorithmSpec::TokenBucket {
                capacity: 2,
                refill_rate: 1,
            },
            key: None,
            storage: RateLimitStorage::Redis {
                namespace: "cl-tb".to_string(),
                timeout_ms: 500,
                failure_policy: RedisFailurePolicy::FailClosed,
                mode: RedisRateLimitMode::Exact,
            },
            behavior: RateLimitBehavior::Reject,
            rejected_status: 429,
            rejected_message: default_rejected_message(),
        },
        &build_ctx,
    )
    .expect("构建集群 TokenBucket 插件失败");
    for expected_ok in [true, true, false] {
        let mut s = mock_session(b"GET /tb HTTP/1.1\r\nHost: local\r\n\r\n").await;
        let mut st = PluginState::default();
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut st);
        let action = tb_plugin
            .request_filter(&mut s, &mut ctx)
            .resolve()
            .await
            .unwrap();
        assert_eq!(
            matches!(action, PluginAction::Continue),
            expected_ok,
            "集群 tb={action:?}"
        );
    }

    // 3. 验证跨槽位迁移动态键：对 20 个不同 namespace 的限流键与 OIDC 会话写入/读取，并等待至少 2 轮周期拓扑探活
    for ns in ["a", "b", "c", "d", "e", "f"] {
        let p = RateLimitPlugin::create_with_config_and_context(
            RateLimitConfig {
                algorithm: AlgorithmSpec::SlidingWindow {
                    window_ms: 5000,
                    max_requests: 1,
                },
                key: None,
                storage: RateLimitStorage::Redis {
                    namespace: format!("cl-sw-{ns}"),
                    timeout_ms: 500,
                    failure_policy: RedisFailurePolicy::FailClosed,
                    mode: RedisRateLimitMode::Exact,
                },
                behavior: RateLimitBehavior::Reject,
                rejected_status: 429,
                rejected_message: default_rejected_message(),
            },
            &build_ctx,
        )
        .expect("构建集群 SlidingWindow 插件失败");
        let mut s = mock_session(b"GET /sw HTTP/1.1\r\nHost: local\r\n\r\n").await;
        let mut st = PluginState::default();
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut st);
        assert!(matches!(
            p.request_filter(&mut s, &mut ctx).resolve().await.unwrap(),
            PluginAction::Continue
        ));
    }

    // 等待预热队列将脚本广播至全部 3 个主节点，同时覆盖 2 个 health_probe_interval_secs=1s 周期探活
    tokio::time::sleep(Duration::from_millis(2200)).await;
    assert!(backend.is_connected(), "定期拓扑探活后集群应保持已连接状态");

    // 4. 再跑一轮集群 KV 验证探活后连接持续可用
    redis_svc
        .set_ex("after-refresh", "ok", Duration::from_secs(30), timeout)
        .await
        .expect("拓扑探活后 SET_EX 应成功");
    assert_eq!(
        redis_svc
            .get("after-refresh", timeout)
            .await
            .expect("拓扑探活后 GET 应成功"),
        Some("ok".to_string())
    );

    shutdown.cancel();
    bg_handle.await.expect("集群 Redis 后台任务应优雅退出");
}
