use super::*;
use crate::context::{PluginState, RequestCoreView};

#[test]
fn test_config_key_defaults_to_none_when_omitted() {
    // 模拟 AutoPluginCreator::create 的反序列化路径(serde_json::from_value)
    let args = serde_json::json!({
        "algorithm": { "type": "TokenBucket", "capacity": 100, "refill_rate": 10 }
    });
    let cfg: RateLimitConfig = serde_json::from_value(args).unwrap();
    assert!(cfg.key.is_none(), "key 省略时应为 None");
    assert_eq!(cfg.rejected_status, 429, "rejected_status 应取默认 429");
}

#[test]
fn test_config_key_parses_ip() {
    let args = serde_json::json!({
        "algorithm": { "type": "SlidingWindow", "window_ms": 1000, "max_requests": 100 },
        "key": { "type": "Ip" }
    });
    let cfg: RateLimitConfig = serde_json::from_value(args).unwrap();
    // 默认不信任代理头:直连场景客户端伪造 X-Forwarded-For 无法绕过限流
    assert_eq!(
        cfg.key,
        Some(KeySpec::Ip {
            trust_x_forwarded_for: false,
            trusted_proxies: Vec::new()
        })
    );
}

#[test]
fn test_config_key_parses_ip_with_trust_flag() {
    let args = serde_json::json!({
        "algorithm": { "type": "SlidingWindow", "window_ms": 1000, "max_requests": 100 },
        "key": {
            "type": "Ip",
            "trust_x_forwarded_for": true,
            "trusted_proxies": ["10.0.0.0/8"]
        }
    });
    let cfg: RateLimitConfig = serde_json::from_value(args).unwrap();
    assert_eq!(
        cfg.key,
        Some(KeySpec::Ip {
            trust_x_forwarded_for: true,
            trusted_proxies: vec!["10.0.0.0/8".to_string()]
        })
    );
}

#[test]
fn test_config_rejects_trust_xff_without_trusted_proxies() {
    let args = serde_json::json!({
        "algorithm": { "type": "SlidingWindow", "window_ms": 1000, "max_requests": 100 },
        "key": { "type": "Ip", "trust_x_forwarded_for": true }
    });
    let cfg: RateLimitConfig = serde_json::from_value(args).unwrap();
    let err = validate_rate_limit_config(&cfg).expect_err("开启信任代理缺少可信代理列表应拒绝");
    assert!(format!("{err:?}").contains("trusted_proxies"));
}

#[test]
fn test_config_key_parses_header() {
    let args = serde_json::json!({
        "algorithm": { "type": "TokenBucket", "capacity": 10, "refill_rate": 1 },
        "key": { "type": "Header", "name": "X-User-Id" }
    });
    let cfg: RateLimitConfig = serde_json::from_value(args).unwrap();
    assert_eq!(
        cfg.key,
        Some(KeySpec::Header {
            name: "X-User-Id".to_string()
        })
    );
}

#[test]
fn test_build_template_rejects_zero_capacity() {
    let spec = AlgorithmSpec::TokenBucket {
        capacity: 0,
        refill_rate: 10,
    };
    assert!(RateLimitPlugin::build_template(&spec).is_err());
}

#[test]
fn test_build_template_rejects_zero_refill_rate() {
    let spec = AlgorithmSpec::TokenBucket {
        capacity: 100,
        refill_rate: 0,
    };
    assert!(RateLimitPlugin::build_template(&spec).is_err());
}

#[test]
fn test_build_template_rejects_zero_window() {
    let spec = AlgorithmSpec::SlidingWindow {
        window_ms: 0,
        max_requests: 10,
    };
    assert!(RateLimitPlugin::build_template(&spec).is_err());
}

/// 回归:限流 Key 缓存必须严格受容量上限约束（通过 mini_moka O(1) 驱逐），
/// 防止随机 Key 攻击导致内存无限膨胀或全表扫描阻塞 Tokio Worker。
#[test]
fn test_bounded_cache_enforces_capacity_limit() {
    let template = Limiter::TokenBucket(TokenBucketLimiter::new(10, 1.0));
    let bounded: ShardedBoundedCache<String, Limiter> = ShardedBoundedCache::new(16, IDLE_TTL);
    for i in 0..128 {
        bounded.get_or_init(format!("k-{i}"), || template.new_instance());
    }
    bounded.sync_pending_tasks();
    assert!(
        bounded.entry_count() <= 16,
        "受限缓存条目数 ({}) 不得超过容量上限 16",
        bounded.entry_count()
    );
}

#[test]
fn test_create_with_config_rejects_2xx_rejected_status() {
    // 2xx 被限流的响应会被客户端当成功,限流语义被掩盖
    let config = RateLimitConfig {
        algorithm: AlgorithmSpec::SlidingWindow {
            window_ms: 1000,
            max_requests: 10,
        },
        key: None,
        storage: RateLimitStorage::Local,
        behavior: RateLimitBehavior::Reject,
        rejected_status: 200,
        rejected_message: default_rejected_message(),
    };
    let err = RateLimitPlugin::create_with_config(config)
        .err()
        .expect("2xx rejected_status 应拒绝");
    assert!(format!("{err}").contains("rejected_status"));

    // 1xx 无 body 语义,同样拒绝;3xx-5xx 通过
    let config = RateLimitConfig {
        algorithm: AlgorithmSpec::SlidingWindow {
            window_ms: 1000,
            max_requests: 10,
        },
        key: None,
        storage: RateLimitStorage::Local,
        behavior: RateLimitBehavior::Reject,
        rejected_status: 100,
        rejected_message: default_rejected_message(),
    };
    assert!(
        RateLimitPlugin::create_with_config(config).is_err(),
        "1xx rejected_status 应拒绝"
    );
    let config = RateLimitConfig {
        algorithm: AlgorithmSpec::SlidingWindow {
            window_ms: 1000,
            max_requests: 10,
        },
        key: None,
        storage: RateLimitStorage::Local,
        behavior: RateLimitBehavior::Reject,
        rejected_status: 429,
        rejected_message: default_rejected_message(),
    };
    assert!(RateLimitPlugin::create_with_config(config).is_ok());
}

#[test]
fn test_build_template_rejects_zero_max_requests() {
    let spec = AlgorithmSpec::SlidingWindow {
        window_ms: 1000,
        max_requests: 0,
    };
    assert!(RateLimitPlugin::build_template(&spec).is_err());
}

#[tokio::test]
async fn test_long_header_key_deterministic_hash() {
    let config = RateLimitConfig {
        algorithm: AlgorithmSpec::SlidingWindow {
            window_ms: 60_000,
            max_requests: 2,
        },
        key: Some(super::KeySpec::Header {
            name: "x-long-key".to_string(),
        }),
        storage: RateLimitStorage::Local,
        behavior: RateLimitBehavior::Reject,
        rejected_status: 429,
        rejected_message: default_rejected_message(),
    };
    let plugin = RateLimitPlugin::create_with_config(config).unwrap();
    let long_val = "a".repeat(300);

    for i in 0..3 {
        let req_bytes =
            format!("GET /api HTTP/1.1\r\nHost: localhost\r\nx-long-key: {long_val}\r\n\r\n");
        let mut session = crate::impls::test_support::mock_session(req_bytes.as_bytes()).await;

        let mut ctx_state = PluginState::with_active_slot(0);

        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
        let action = plugin
            .request_filter(&mut session, &mut ctx)
            .resolve()
            .await
            .unwrap();
        if i < 2 {
            assert!(matches!(action, PluginAction::Continue));
        } else {
            assert!(matches!(
                action,
                PluginAction::ShortCircuit { status: 429, .. }
            ));
        }
    }
}

#[tokio::test]
async fn test_new_config_generation_does_not_mutate_old_instance() {
    let config = RateLimitConfig {
        algorithm: AlgorithmSpec::SlidingWindow {
            window_ms: 10_000,
            max_requests: 2,
        },
        key: Some(super::KeySpec::Header {
            name: "x-user".to_string(),
        }),
        storage: RateLimitStorage::Local,
        behavior: RateLimitBehavior::Reject,
        rejected_status: 429,
        rejected_message: default_rejected_message(),
    };
    let plugin = RateLimitPlugin::create_with_config(config).unwrap();

    let send_req = |plugin: &Arc<dyn GatewayPlugin>, user: &str| {
        let plugin = plugin.clone();
        let user = user.to_string();
        async move {
            let req_bytes =
                format!("GET /api HTTP/1.1\r\nHost: localhost\r\nx-user: {user}\r\n\r\n");
            let mut session = crate::impls::test_support::mock_session(req_bytes.as_bytes()).await;
            let mut ctx_state = PluginState::with_active_slot(0);
            let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
            plugin
                .request_filter(&mut session, &mut ctx)
                .resolve()
                .await
                .unwrap()
        }
    };

    assert!(matches!(
        send_req(&plugin, "alice").await,
        PluginAction::Continue
    ));
    assert!(matches!(
        send_req(&plugin, "alice").await,
        PluginAction::Continue
    ));
    assert!(matches!(
        send_req(&plugin, "alice").await,
        PluginAction::ShortCircuit { status: 429, .. }
    ));

    // 新代际使用独立实例：旧实例继续维持原配置与计数，新实例不继承旧实例的可变配置。
    let updated_config = RateLimitConfig {
        algorithm: AlgorithmSpec::SlidingWindow {
            window_ms: 10_000,
            max_requests: 3,
        },
        key: Some(super::KeySpec::Header {
            name: "x-user".to_string(),
        }),
        storage: RateLimitStorage::Local,
        behavior: RateLimitBehavior::Reject,
        rejected_status: 429,
        rejected_message: default_rejected_message(),
    };
    let new_plugin = RateLimitPlugin::create_with_config(updated_config).unwrap();
    assert!(
        matches!(send_req(&new_plugin, "alice").await, PluginAction::Continue),
        "新配置代际应使用新实例的新窗口"
    );
    assert!(
        matches!(
            send_req(&plugin, "alice").await,
            PluginAction::ShortCircuit { status: 429, .. }
        ),
        "旧实例不得被新代际配置修改"
    );
}

#[tokio::test]
async fn rate_limit_key_expr_isolates_buckets_by_tenant_and_path() {
    let config = RateLimitConfig {
        algorithm: AlgorithmSpec::TokenBucket {
            capacity: 1,
            refill_rate: 1,
        },
        key: Some(super::KeySpec::Expr {
            expr: r#"concat(request.header["X-Tenant"], ":", request.path)"#.to_string(),
        }),
        storage: RateLimitStorage::Local,
        behavior: RateLimitBehavior::Reject,
        rejected_status: 429,
        rejected_message: default_rejected_message(),
    };
    let plugin = RateLimitPlugin::create_with_config(config).expect("编译动态表达式限流应成功");

    async fn call(plugin: &Arc<dyn GatewayPlugin>, path: &str, tenant: &str) -> PluginAction {
        let raw = format!("GET {path} HTTP/1.1\r\nHost: api.local\r\nX-Tenant: {tenant}\r\n\r\n");
        let mut session = crate::impls::test_support::mock_session(raw.as_bytes()).await;
        let mut state = crate::context::PluginState::default();
        let mut ctx =
            crate::context::PluginCtx::new(crate::context::RequestCoreView::default(), &mut state);
        plugin
            .request_filter(&mut session, &mut ctx)
            .resolve()
            .await
            .expect("限流插件执行不应报错")
    }

    assert!(matches!(
        call(&plugin, "/orders", "t1").await,
        PluginAction::Continue
    ));
    assert!(matches!(
        call(&plugin, "/orders", "t1").await,
        PluginAction::ShortCircuit { status: 429, .. }
    ));
    // 同租户不同路径拥有独立限流桶
    assert!(matches!(
        call(&plugin, "/items", "t1").await,
        PluginAction::Continue
    ));
    // 不同租户同路径拥有独立限流桶
    assert!(matches!(
        call(&plugin, "/orders", "t2").await,
        PluginAction::Continue
    ));
}

/// 纯内存 Mock Redis，覆盖分布式限流精确模式、批量预支配额与故障降级策略。
struct MockRedis {
    calls: std::sync::atomic::AtomicUsize,
    remaining: std::sync::atomic::AtomicI64,
    fail: bool,
}

impl MockRedis {
    fn with_quota(quota: i64) -> Self {
        Self {
            calls: std::sync::atomic::AtomicUsize::new(0),
            remaining: std::sync::atomic::AtomicI64::new(quota),
            fail: false,
        }
    }

    fn failing() -> Self {
        Self {
            calls: std::sync::atomic::AtomicUsize::new(0),
            remaining: std::sync::atomic::AtomicI64::new(0),
            fail: true,
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl crate::redis::RedisService for MockRedis {
    fn key_prefix(&self) -> &str {
        "galax:"
    }

    fn is_connected(&self) -> bool {
        !self.fail
    }

    fn get<'a>(
        &'a self,
        _key: &'a str,
        _timeout: Duration,
    ) -> crate::redis::RedisFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }

    fn set_ex<'a>(
        &'a self,
        _key: &'a str,
        _value: &'a str,
        _ttl: Duration,
        _timeout: Duration,
    ) -> crate::redis::RedisFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn del<'a>(&'a self, _key: &'a str, _timeout: Duration) -> crate::redis::RedisFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }

    fn eval_rate_limit<'a>(
        &'a self,
        _script: crate::redis::RedisScript<'a>,
        _key: &'a str,
        args: &'a [i64],
        _timeout: Duration,
    ) -> crate::redis::RedisFuture<'a, crate::redis::RedisRateLimitReply> {
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let cost = args.get(2).copied().unwrap_or(1);
        Box::pin(async move {
            if self.fail {
                return Err(crate::redis::RedisError::Timeout {
                    op: "EVALSHA",
                    timeout_ms: 30,
                });
            }
            let prev = self
                .remaining
                .fetch_sub(cost, std::sync::atomic::Ordering::AcqRel);
            if prev >= cost {
                Ok(crate::redis::RedisRateLimitReply::Allowed {
                    remaining: (prev - cost) as u64,
                })
            } else {
                self.remaining
                    .fetch_add(cost, std::sync::atomic::Ordering::AcqRel);
                Ok(crate::redis::RedisRateLimitReply::Denied {
                    retry_after_ms: 1500,
                    remaining: prev.max(0) as u64,
                })
            }
        })
    }
    fn eval_i64_script<'a>(
        &'a self,
        _script: crate::redis::RedisScript<'a>,
        _key: &'a str,
        _args: &'a [i64],
        _timeout: Duration,
    ) -> crate::redis::RedisFuture<'a, Vec<i64>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

#[tokio::test]
async fn redis_exact_rate_limit_enforces_shared_quota_and_retry_after() {
    let mock = Arc::new(MockRedis::with_quota(2));
    let build_ctx = PluginBuildContext::default().with_redis(mock.clone());
    let config = RateLimitConfig {
        algorithm: AlgorithmSpec::TokenBucket {
            capacity: 2,
            refill_rate: 1,
        },
        key: Some(KeySpec::Header {
            name: "x-tenant".to_string(),
        }),
        storage: RateLimitStorage::Redis {
            namespace: "api".to_string(),
            timeout_ms: 50,
            failure_policy: RedisFailurePolicy::FailClosed,
            mode: RedisRateLimitMode::Exact,
        },
        behavior: RateLimitBehavior::Reject,
        rejected_status: 429,
        rejected_message: default_rejected_message(),
    };
    let plugin = RateLimitPlugin::create_with_config_and_context(config, &build_ctx)
        .expect("构建 Redis 精确限流插件应成功");

    for expected_ok in [true, true, false] {
        let mut session = crate::impls::test_support::mock_session(
            b"GET /v1 HTTP/1.1\r\nHost: api.local\r\nx-tenant: acme\r\n\r\n",
        )
        .await;
        let mut state = PluginState::default();
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut state);
        let action = plugin
            .request_filter(&mut session, &mut ctx)
            .resolve()
            .await
            .expect("执行不应报错");
        if expected_ok {
            assert!(matches!(action, PluginAction::Continue));
        } else {
            assert!(matches!(
                action,
                PluginAction::ShortCircuit {
                    status: 429,
                    headers: Some(_),
                    ..
                }
            ));
        }
    }
    assert_eq!(mock.call_count(), 3);
}

#[tokio::test]
async fn redis_batch_mode_reduces_remote_calls() {
    let mock = Arc::new(MockRedis::with_quota(10));
    let build_ctx = PluginBuildContext::default().with_redis(mock.clone());
    let config = RateLimitConfig {
        algorithm: AlgorithmSpec::TokenBucket {
            capacity: 10,
            refill_rate: 10,
        },
        key: None,
        storage: RateLimitStorage::Redis {
            namespace: "batch".to_string(),
            timeout_ms: 50,
            failure_policy: RedisFailurePolicy::FailClosed,
            mode: RedisRateLimitMode::Batch { batch_size: 5 },
        },
        behavior: RateLimitBehavior::Reject,
        rejected_status: 429,
        rejected_message: default_rejected_message(),
    };
    let plugin = RateLimitPlugin::create_with_config_and_context(config, &build_ctx)
        .expect("构建 Redis 批量限流插件应成功");

    for _ in 0..5 {
        let mut session = crate::impls::test_support::mock_session(
            b"GET /v1 HTTP/1.1\r\nHost: api.local\r\n\r\n",
        )
        .await;
        let mut state = PluginState::default();
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut state);
        let action = plugin
            .request_filter(&mut session, &mut ctx)
            .resolve()
            .await
            .expect("执行不应报错");
        assert!(matches!(action, PluginAction::Continue));
    }
    assert_eq!(
        mock.call_count(),
        1,
        "批量预支 5 个配额仅应发起 1 次 Redis 调用"
    );
}

#[tokio::test]
async fn redis_failure_policies_behave_as_configured() {
    let mock = Arc::new(MockRedis::failing());
    let build_ctx = PluginBuildContext::default().with_redis(mock);

    // FailOpen：故障放行
    let open_cfg = RateLimitConfig {
        algorithm: AlgorithmSpec::TokenBucket {
            capacity: 1,
            refill_rate: 1,
        },
        key: None,
        storage: RateLimitStorage::Redis {
            namespace: "open".to_string(),
            timeout_ms: 20,
            failure_policy: RedisFailurePolicy::FailOpen,
            mode: RedisRateLimitMode::Exact,
        },
        behavior: RateLimitBehavior::Reject,
        rejected_status: 429,
        rejected_message: default_rejected_message(),
    };
    let open_plugin = RateLimitPlugin::create_with_config_and_context(open_cfg, &build_ctx)
        .expect("构建 FailOpen 插件应成功");
    let mut session =
        crate::impls::test_support::mock_session(b"GET /v1 HTTP/1.1\r\nHost: api.local\r\n\r\n")
            .await;
    let mut state = PluginState::default();
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut state);
    assert!(matches!(
        open_plugin
            .request_filter(&mut session, &mut ctx)
            .resolve()
            .await
            .unwrap(),
        PluginAction::Continue
    ));

    // FallbackLocal：回退本地限流，第 1 次放行、第 2 次拦截
    let local_cfg = RateLimitConfig {
        algorithm: AlgorithmSpec::TokenBucket {
            capacity: 1,
            refill_rate: 1,
        },
        key: None,
        storage: RateLimitStorage::Redis {
            namespace: "fb".to_string(),
            timeout_ms: 20,
            failure_policy: RedisFailurePolicy::FallbackLocal,
            mode: RedisRateLimitMode::Exact,
        },
        behavior: RateLimitBehavior::Reject,
        rejected_status: 429,
        rejected_message: default_rejected_message(),
    };
    let local_plugin = RateLimitPlugin::create_with_config_and_context(local_cfg, &build_ctx)
        .expect("构建 FallbackLocal 插件应成功");
    let mut s1 =
        crate::impls::test_support::mock_session(b"GET /v1 HTTP/1.1\r\nHost: api.local\r\n\r\n")
            .await;
    let mut st1 = PluginState::default();
    let mut c1 = PluginCtx::new(RequestCoreView::default(), &mut st1);
    assert!(matches!(
        local_plugin
            .request_filter(&mut s1, &mut c1)
            .resolve()
            .await
            .unwrap(),
        PluginAction::Continue
    ));
    let mut s2 =
        crate::impls::test_support::mock_session(b"GET /v1 HTTP/1.1\r\nHost: api.local\r\n\r\n")
            .await;
    let mut st2 = PluginState::default();
    let mut c2 = PluginCtx::new(RequestCoreView::default(), &mut st2);
    assert!(matches!(
        local_plugin
            .request_filter(&mut s2, &mut c2)
            .resolve()
            .await
            .unwrap(),
        PluginAction::ShortCircuit { status: 429, .. }
    ));
}

#[test]
fn behavior_validation_rejects_sliding_window_and_batch_combinations() {
    let sw = AlgorithmSpec::SlidingWindow {
        window_ms: 1000,
        max_requests: 10,
    };
    let tb = AlgorithmSpec::TokenBucket {
        capacity: 10,
        refill_rate: 10,
    };
    let batch = RateLimitStorage::Redis {
        namespace: "b".to_string(),
        timeout_ms: 30,
        failure_policy: RedisFailurePolicy::FallbackLocal,
        mode: RedisRateLimitMode::Batch { batch_size: 5 },
    };
    assert!(
        validate_behavior_spec(
            &RateLimitBehavior::WarmUp {
                warm_up_secs: 10,
                cold_factor: 3,
            },
            &sw,
            &RateLimitStorage::Local,
        )
        .is_err()
    );
    assert!(
        validate_behavior_spec(
            &RateLimitBehavior::Queueing {
                max_wait_ms: 500,
                max_waiting: 10,
            },
            &sw,
            &RateLimitStorage::Local,
        )
        .is_err()
    );
    assert!(
        validate_behavior_spec(
            &RateLimitBehavior::WarmUp {
                warm_up_secs: 10,
                cold_factor: 3,
            },
            &tb,
            &batch,
        )
        .is_err()
    );
    assert!(
        validate_behavior_spec(
            &RateLimitBehavior::Queueing {
                max_wait_ms: 500,
                max_waiting: 10,
            },
            &tb,
            &batch,
        )
        .is_err()
    );
    assert!(
        validate_behavior_spec(
            &RateLimitBehavior::Queueing {
                max_wait_ms: 500,
                max_waiting: 0,
            },
            &tb,
            &RateLimitStorage::Local,
        )
        .is_err()
    );
}

#[tokio::test]
async fn local_queueing_enforces_max_waiting_and_paces_requests() {
    let config = RateLimitConfig {
        algorithm: AlgorithmSpec::TokenBucket {
            capacity: 1,
            refill_rate: 50, // 20ms/令牌
        },
        key: None,
        storage: RateLimitStorage::Local,
        behavior: RateLimitBehavior::Queueing {
            max_wait_ms: 100,
            max_waiting: 1,
        },
        rejected_status: 429,
        rejected_message: default_rejected_message(),
    };
    let plugin = RateLimitPlugin::create_with_config(config).expect("构建本地匀速排队插件应成功");

    let run_one = |plugin: Arc<dyn GatewayPlugin>| async move {
        let mut s =
            crate::impls::test_support::mock_session(b"GET /q HTTP/1.1\r\nHost: api.local\r\n\r\n")
                .await;
        let mut st = PluginState::default();
        let mut c = PluginCtx::new(RequestCoreView::default(), &mut st);
        plugin
            .request_filter(&mut s, &mut c)
            .resolve()
            .await
            .unwrap()
    };

    // 第 1 个立即放行；第 2、3 个并发到达时至多 1 个排队等待，另一个被 max_waiting 快速失败
    assert!(matches!(
        run_one(plugin.clone()).await,
        PluginAction::Continue
    ));
    let (r1, r2) = tokio::join!(run_one(plugin.clone()), run_one(plugin.clone()));
    let allowed = [r1, r2]
        .iter()
        .filter(|a| matches!(a, PluginAction::Continue))
        .count();
    assert_eq!(allowed, 1, "max_waiting=1 时并发超额请求必须快速失败");
}

struct ScriptCaptureRedis {
    captured_args: parking_lot::Mutex<Vec<Vec<i64>>>,
    wait_ms: u64,
}

impl crate::redis::RedisService for ScriptCaptureRedis {
    fn key_prefix(&self) -> &str {
        "galax:"
    }

    fn is_connected(&self) -> bool {
        true
    }

    fn get<'a>(
        &'a self,
        _key: &'a str,
        _timeout: Duration,
    ) -> crate::redis::RedisFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }

    fn set_ex<'a>(
        &'a self,
        _key: &'a str,
        _value: &'a str,
        _ttl: Duration,
        _timeout: Duration,
    ) -> crate::redis::RedisFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn del<'a>(&'a self, _key: &'a str, _timeout: Duration) -> crate::redis::RedisFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }

    fn eval_rate_limit<'a>(
        &'a self,
        _script: crate::redis::RedisScript<'a>,
        _key: &'a str,
        args: &'a [i64],
        _timeout: Duration,
    ) -> crate::redis::RedisFuture<'a, crate::redis::RedisRateLimitReply> {
        self.captured_args.lock().push(args.to_vec());
        let wait_ms = self.wait_ms;
        Box::pin(async move {
            Ok(if wait_ms > 0 {
                crate::redis::RedisRateLimitReply::Wait {
                    wait_ms,
                    remaining: 0,
                }
            } else {
                crate::redis::RedisRateLimitReply::Allowed { remaining: 0 }
            })
        })
    }
    fn eval_i64_script<'a>(
        &'a self,
        _script: crate::redis::RedisScript<'a>,
        _key: &'a str,
        _args: &'a [i64],
        _timeout: Duration,
    ) -> crate::redis::RedisFuture<'a, Vec<i64>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

#[tokio::test]
async fn redis_warm_up_and_queueing_pass_expected_args_and_sleep() {
    // 1. WarmUp 模式应下发 5 个 Lua 参数：[cap, rate, cost, warm_up_ms, cold_factor]
    let warmup_mock = Arc::new(ScriptCaptureRedis {
        captured_args: parking_lot::Mutex::new(Vec::new()),
        wait_ms: 0,
    });
    let warmup_cfg = RateLimitConfig {
        algorithm: AlgorithmSpec::TokenBucket {
            capacity: 20,
            refill_rate: 100,
        },
        key: None,
        storage: RateLimitStorage::Redis {
            namespace: "wu".to_string(),
            timeout_ms: 50,
            failure_policy: RedisFailurePolicy::FailClosed,
            mode: RedisRateLimitMode::Exact,
        },
        behavior: RateLimitBehavior::WarmUp {
            warm_up_secs: 30,
            cold_factor: 4,
        },
        rejected_status: 429,
        rejected_message: default_rejected_message(),
    };
    let warmup_plugin = RateLimitPlugin::create_with_config_and_context(
        warmup_cfg,
        &PluginBuildContext::default().with_redis(warmup_mock.clone()),
    )
    .expect("构建 Redis WarmUp 插件应成功");
    let mut s =
        crate::impls::test_support::mock_session(b"GET /w HTTP/1.1\r\nHost: api.local\r\n\r\n")
            .await;
    let mut st = PluginState::default();
    let mut c = PluginCtx::new(RequestCoreView::default(), &mut st);
    assert!(matches!(
        warmup_plugin
            .request_filter(&mut s, &mut c)
            .resolve()
            .await
            .unwrap(),
        PluginAction::Continue
    ));
    assert_eq!(
        *warmup_mock.captured_args.lock(),
        vec![vec![20, 100, 1, 30_000, 4]]
    );

    // 2. Queueing 模式应下发 4 个 Lua 参数：[cap, rate, cost, max_wait_ms] 并在 allowed+wait_ms>0 时等待放行
    let queue_mock = Arc::new(ScriptCaptureRedis {
        captured_args: parking_lot::Mutex::new(Vec::new()),
        wait_ms: 15,
    });
    let queue_cfg = RateLimitConfig {
        algorithm: AlgorithmSpec::TokenBucket {
            capacity: 5,
            refill_rate: 50,
        },
        key: None,
        storage: RateLimitStorage::Redis {
            namespace: "qu".to_string(),
            timeout_ms: 50,
            failure_policy: RedisFailurePolicy::FailClosed,
            mode: RedisRateLimitMode::Exact,
        },
        behavior: RateLimitBehavior::Queueing {
            max_wait_ms: 200,
            max_waiting: 4,
        },
        rejected_status: 429,
        rejected_message: default_rejected_message(),
    };
    let queue_plugin = RateLimitPlugin::create_with_config_and_context(
        queue_cfg,
        &PluginBuildContext::default().with_redis(queue_mock.clone()),
    )
    .expect("构建 Redis Queueing 插件应成功");
    let start = std::time::Instant::now();
    let mut s =
        crate::impls::test_support::mock_session(b"GET /q HTTP/1.1\r\nHost: api.local\r\n\r\n")
            .await;
    let mut st = PluginState::default();
    let mut c = PluginCtx::new(RequestCoreView::default(), &mut st);
    assert!(matches!(
        queue_plugin
            .request_filter(&mut s, &mut c)
            .resolve()
            .await
            .unwrap(),
        PluginAction::Continue
    ));
    assert!(
        start.elapsed() >= Duration::from_millis(12),
        "Redis 返回 wait_ms=15 时应异步等待后放行"
    );
    assert_eq!(*queue_mock.captured_args.lock(), vec![vec![5, 50, 1, 200]]);
}

#[tokio::test]
async fn redis_header_keys_do_not_collide_within_same_namespace() {
    struct KeyCaptureRedis(parking_lot::Mutex<Vec<String>>);
    impl crate::redis::RedisService for KeyCaptureRedis {
        fn key_prefix(&self) -> &str {
            "galax:"
        }
        fn is_connected(&self) -> bool {
            true
        }
        fn get<'a>(
            &'a self,
            _key: &'a str,
            _timeout: Duration,
        ) -> crate::redis::RedisFuture<'a, Option<String>> {
            Box::pin(async { Ok(None) })
        }
        fn set_ex<'a>(
            &'a self,
            _key: &'a str,
            _value: &'a str,
            _ttl: Duration,
            _timeout: Duration,
        ) -> crate::redis::RedisFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn del<'a>(
            &'a self,
            _key: &'a str,
            _timeout: Duration,
        ) -> crate::redis::RedisFuture<'a, bool> {
            Box::pin(async { Ok(false) })
        }
        fn eval_rate_limit<'a>(
            &'a self,
            _script: crate::redis::RedisScript<'a>,
            key: &'a str,
            _args: &'a [i64],
            _timeout: Duration,
        ) -> crate::redis::RedisFuture<'a, crate::redis::RedisRateLimitReply> {
            self.0.lock().push(key.to_string());
            Box::pin(async { Ok(crate::redis::RedisRateLimitReply::Allowed { remaining: 9 }) })
        }
        fn eval_i64_script<'a>(
            &'a self,
            _script: crate::redis::RedisScript<'a>,
            _key: &'a str,
            _args: &'a [i64],
            _timeout: Duration,
        ) -> crate::redis::RedisFuture<'a, Vec<i64>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    let mock = Arc::new(KeyCaptureRedis(parking_lot::Mutex::new(Vec::new())));
    let ctx = PluginBuildContext::default().with_redis(mock.clone());
    for header in ["X-User-Id", "X-Tenant-Id"] {
        let plugin = RateLimitPlugin::create_with_config_and_context(
            RateLimitConfig {
                algorithm: AlgorithmSpec::TokenBucket {
                    capacity: 10,
                    refill_rate: 10,
                },
                key: Some(KeySpec::Header {
                    name: header.to_string(),
                }),
                storage: RateLimitStorage::Redis {
                    namespace: "default".to_string(),
                    timeout_ms: 50,
                    failure_policy: RedisFailurePolicy::FailClosed,
                    mode: RedisRateLimitMode::Exact,
                },
                behavior: RateLimitBehavior::Reject,
                rejected_status: 429,
                rejected_message: default_rejected_message(),
            },
            &ctx,
        )
        .expect("构建 Header 维度 Redis 限流插件应成功");
        let raw = format!("GET /api HTTP/1.1\r\nHost: local\r\n{header}: 1001\r\n\r\n");
        let mut s = crate::impls::test_support::mock_session(raw.as_bytes()).await;
        let mut st = PluginState::default();
        let mut c = PluginCtx::new(RequestCoreView::default(), &mut st);
        let _ = plugin.request_filter(&mut s, &mut c).resolve().await;
    }

    let keys = mock.0.lock().clone();
    assert_eq!(
        keys,
        vec![
            "rl:default:x-user-id:1001".to_string(),
            "rl:default:x-tenant-id:1001".to_string()
        ]
    );
}

#[tokio::test]
async fn redis_missing_at_build_fails_closed_or_warns_once_for_fallback() {
    let fail_closed = RateLimitConfig {
        algorithm: AlgorithmSpec::TokenBucket {
            capacity: 1,
            refill_rate: 1,
        },
        key: None,
        storage: RateLimitStorage::Redis {
            namespace: "fc".to_string(),
            timeout_ms: 50,
            failure_policy: RedisFailurePolicy::FailClosed,
            mode: RedisRateLimitMode::Exact,
        },
        behavior: RateLimitBehavior::Reject,
        rejected_status: 429,
        rejected_message: default_rejected_message(),
    };
    assert!(
        RateLimitPlugin::create_with_config_and_context(
            fail_closed,
            &PluginBuildContext::default()
        )
        .is_err(),
        "未启用全局 Redis 时 FailClosed 必须在构建期报错"
    );

    let fallback = RateLimitConfig {
        algorithm: AlgorithmSpec::TokenBucket {
            capacity: 1,
            refill_rate: 1,
        },
        key: None,
        storage: RateLimitStorage::Redis {
            namespace: "fb".to_string(),
            timeout_ms: 50,
            failure_policy: RedisFailurePolicy::FallbackLocal,
            mode: RedisRateLimitMode::Exact,
        },
        behavior: RateLimitBehavior::Reject,
        rejected_status: 429,
        rejected_message: default_rejected_message(),
    };
    let plugin =
        RateLimitPlugin::create_with_config_and_context(fallback, &PluginBuildContext::default())
            .expect("FallbackLocal 在构建期应成功降级");

    let mut s1 =
        crate::impls::test_support::mock_session(b"GET /fb HTTP/1.1\r\nHost: local\r\n\r\n").await;
    let mut st1 = PluginState::default();
    let mut c1 = PluginCtx::new(RequestCoreView::default(), &mut st1);
    assert!(matches!(
        plugin
            .request_filter(&mut s1, &mut c1)
            .resolve()
            .await
            .unwrap(),
        PluginAction::Continue
    ));
    let mut s2 =
        crate::impls::test_support::mock_session(b"GET /fb HTTP/1.1\r\nHost: local\r\n\r\n").await;
    let mut st2 = PluginState::default();
    let mut c2 = PluginCtx::new(RequestCoreView::default(), &mut st2);
    assert!(matches!(
        plugin
            .request_filter(&mut s2, &mut c2)
            .resolve()
            .await
            .unwrap(),
        PluginAction::ShortCircuit { status: 429, .. }
    ));
}
