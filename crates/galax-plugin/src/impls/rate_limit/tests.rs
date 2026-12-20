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
    use mini_moka::sync::ConcurrentCacheExt;

    let template = Limiter::TokenBucket(TokenBucketLimiter::new(10, 1.0));
    let bounded: BoundedLimiterCache<String> = BoundedLimiterCache::new(16);
    for i in 0..128 {
        bounded.get_or_init(format!("k-{i}"), || template.new_instance());
    }
    bounded.cache.sync();
    assert!(
        bounded.cache.entry_count() <= 16,
        "受限缓存条目数 ({}) 不得超过容量上限 16",
        bounded.cache.entry_count()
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
