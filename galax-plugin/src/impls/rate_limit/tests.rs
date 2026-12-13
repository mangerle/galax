use super::*;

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
            trust_x_forwarded_for: false
        })
    );
}

#[test]
fn test_config_key_parses_ip_with_trust_flag() {
    let args = serde_json::json!({
        "algorithm": { "type": "SlidingWindow", "window_ms": 1000, "max_requests": 100 },
        "key": { "type": "Ip", "trust_x_forwarded_for": true }
    });
    let cfg: RateLimitConfig = serde_json::from_value(args).unwrap();
    assert_eq!(
        cfg.key,
        Some(KeySpec::Ip {
            trust_x_forwarded_for: true
        })
    );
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

/// 回归:超限状态下的空闲清理必须降频——若每请求全表 retain,
/// 攻击者保持活跃 key 即可让每次请求触发全表遍历与日志刷屏(二次 DoS)。
#[test]
fn test_evict_idle_rate_limited() {
    let base = Instant::now();
    let plugin = RateLimitPlugin {
        runtime: RateLimitRuntimeConfig {
            template: Arc::new(TokenBucketLimiter::new(10, 1.0)),
            key_spec: None,
            rejected_status: 429,
            rejected_message: bytes::Bytes::from_static(b"x"),
        },
        shared_limiter: None,
        created_at: base,
        entries: DashMap::new(),
        ip_entries: DashMap::new(),
        entry_count: AtomicUsize::new(0),
        last_evict: parking_lot::Mutex::new(None),
    };
    let now = base + Duration::from_secs(1000);
    let idle_ms = 0u64; // 相当于 now - 1000s，安全超期

    // 第一次触发:移除超时条目
    plugin.entries.insert(
        "a".to_string(),
        Entry {
            limiter: plugin.runtime.template.new_instance(),
            last_access_ms: AtomicU64::new(idle_ms),
        },
    );
    plugin.entry_count.store(1, Ordering::Relaxed);
    plugin.evict_idle(now);
    assert!(plugin.entries.is_empty(), "首次清理应移除超时条目");

    // 间隔不足 EVICT_MIN_INTERVAL 的第二次触发:闸门跳过,条目保留
    plugin.entries.insert(
        "b".to_string(),
        Entry {
            limiter: plugin.runtime.template.new_instance(),
            last_access_ms: AtomicU64::new(idle_ms),
        },
    );
    plugin.evict_idle(now + Duration::from_millis(100));
    assert!(
        plugin.entries.contains_key("b"),
        "未到最小间隔的清理应被闸门跳过,不得全表 retain"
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
        let (mut client, server) = tokio::io::duplex(1024);
        let stream: pingora::protocols::Stream = Box::new(server);
        let mut session = Session::new_h1(stream);
        let req_bytes =
            format!("GET /api HTTP/1.1\r\nHost: localhost\r\nx-long-key: {long_val}\r\n\r\n");
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            client.write_all(req_bytes.as_bytes()).await.unwrap();
        });
        session.read_request().await.unwrap();

        let mut ctx = PluginCtx::default();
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
            let (mut client, server) = tokio::io::duplex(1024);
            let stream: pingora::protocols::Stream = Box::new(server);
            let mut session = Session::new_h1(stream);
            let req_bytes =
                format!("GET /api HTTP/1.1\r\nHost: localhost\r\nx-user: {user}\r\n\r\n");
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                client.write_all(req_bytes.as_bytes()).await.unwrap();
            });
            session.read_request().await.unwrap();
            let mut ctx = PluginCtx::default();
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
