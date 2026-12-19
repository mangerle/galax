use super::*;
use crate::context::{PluginState, RequestCoreView};
#[test]
fn test_create_with_config_rejects_min_above_size() {
    let config = CircuitBreakerConfig {
        failure_rate_threshold: None,
        slow_call_rate_threshold: None,
        slow_call_duration_ms: None,
        sliding_window_size: Some(10),
        minimum_number_of_calls: Some(20),
        wait_duration_in_open_state: None,
        probe_timeout_ms: None,
        half_open_success_threshold: None,
        fallback_status: None,
        fallback_body: None,
    };
    let result = CircuitBreakerPlugin::create_with_config(config);
    let err = result.err().expect("应返回错误");
    assert!(
        format!("{err}").contains("minimum_number_of_calls"),
        "错误信息应指明冲突字段"
    );
}

#[test]
fn test_create_with_config_rejects_invalid_thresholds_and_fallback() {
    let config = CircuitBreakerConfig {
        failure_rate_threshold: Some(1.5),
        slow_call_rate_threshold: None,
        slow_call_duration_ms: None,
        sliding_window_size: None,
        minimum_number_of_calls: None,
        wait_duration_in_open_state: None,
        probe_timeout_ms: None,
        half_open_success_threshold: None,
        fallback_status: None,
        fallback_body: None,
    };
    let err = CircuitBreakerPlugin::create_with_config(config)
        .err()
        .expect("阈值越界应拒绝");
    assert!(format!("{err}").contains("failure_rate_threshold"));

    let config = CircuitBreakerConfig {
        failure_rate_threshold: Some(f64::NAN),
        slow_call_rate_threshold: None,
        slow_call_duration_ms: None,
        sliding_window_size: None,
        minimum_number_of_calls: None,
        wait_duration_in_open_state: None,
        probe_timeout_ms: None,
        half_open_success_threshold: None,
        fallback_status: None,
        fallback_body: None,
    };
    assert!(
        CircuitBreakerPlugin::create_with_config(config).is_err(),
        "NaN 阈值必须拒绝"
    );

    let config = CircuitBreakerConfig {
        failure_rate_threshold: None,
        slow_call_rate_threshold: None,
        slow_call_duration_ms: None,
        sliding_window_size: None,
        minimum_number_of_calls: None,
        wait_duration_in_open_state: None,
        probe_timeout_ms: None,
        half_open_success_threshold: None,
        fallback_status: Some(200),
        fallback_body: None,
    };
    let err = CircuitBreakerPlugin::create_with_config(config)
        .err()
        .expect("2xx fallback_status 应拒绝");
    assert!(format!("{err}").contains("fallback_status"));

    let config = CircuitBreakerConfig {
        failure_rate_threshold: None,
        slow_call_rate_threshold: None,
        slow_call_duration_ms: None,
        sliding_window_size: None,
        minimum_number_of_calls: None,
        wait_duration_in_open_state: None,
        probe_timeout_ms: None,
        half_open_success_threshold: None,
        fallback_status: Some(100),
        fallback_body: None,
    };
    let err = CircuitBreakerPlugin::create_with_config(config)
        .err()
        .expect("1xx fallback_status 应拒绝");
    assert!(format!("{err}").contains("fallback_status"));

    let config = CircuitBreakerConfig {
        failure_rate_threshold: None,
        slow_call_rate_threshold: None,
        slow_call_duration_ms: None,
        sliding_window_size: Some(0),
        minimum_number_of_calls: None,
        wait_duration_in_open_state: None,
        probe_timeout_ms: None,
        half_open_success_threshold: None,
        fallback_status: None,
        fallback_body: None,
    };
    let err = CircuitBreakerPlugin::create_with_config(config)
        .err()
        .expect("sliding_window_size=0 应拒绝");
    assert!(format!("{err}").contains("sliding_window_size"));

    let config = CircuitBreakerConfig {
        failure_rate_threshold: None,
        slow_call_rate_threshold: None,
        slow_call_duration_ms: None,
        sliding_window_size: Some(10),
        minimum_number_of_calls: Some(0),
        wait_duration_in_open_state: None,
        probe_timeout_ms: None,
        half_open_success_threshold: None,
        fallback_status: None,
        fallback_body: None,
    };
    let err = CircuitBreakerPlugin::create_with_config(config)
        .err()
        .expect("minimum_number_of_calls=0 应拒绝");
    assert!(format!("{err}").contains("minimum_number_of_calls"));
}

#[test]
fn test_create_with_config_accepts_min_equal_size() {
    let config = CircuitBreakerConfig {
        failure_rate_threshold: None,
        slow_call_rate_threshold: None,
        slow_call_duration_ms: None,
        sliding_window_size: Some(10),
        minimum_number_of_calls: Some(10),
        wait_duration_in_open_state: None,
        probe_timeout_ms: None,
        half_open_success_threshold: None,
        fallback_status: None,
        fallback_body: None,
    };
    assert!(CircuitBreakerPlugin::create_with_config(config).is_ok());
}

#[tokio::test]
async fn test_plugin_on_proxy_error_triggers_open() {
    let config = CircuitBreakerConfig {
        failure_rate_threshold: Some(0.5),
        slow_call_rate_threshold: None,
        slow_call_duration_ms: None,
        sliding_window_size: Some(4),
        minimum_number_of_calls: Some(4),
        wait_duration_in_open_state: Some(15),
        probe_timeout_ms: None,
        half_open_success_threshold: None,
        fallback_status: Some(503),
        fallback_body: None,
    };
    let plugin = CircuitBreakerPlugin::create_with_config(config).unwrap();

    // 连续触发 4 次 on_proxy_error 代理错误 (100% 失败率)
    for _ in 0..4 {
        let mut ctx_state = PluginState::with_active_slot(0);
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
        plugin.on_proxy_error(&mut ctx).unwrap();
    }

    // 检查熔断器是否已变迁为 Open 并拦截后续请求
    let mut session = crate::impls::test_support::mock_empty_session();
    let mut ctx_state = PluginState::with_active_slot(0);
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);

    let action = plugin
        .request_filter(&mut session, &mut ctx)
        .resolve()
        .await
        .unwrap();
    match action {
        PluginAction::ShortCircuit { status, .. } => {
            assert_eq!(status, 503, "熔断器应触发 503 降级短路");
        }
        _ => panic!("熔断器未开启，请求未被短路拦截"),
    }
}

#[tokio::test]
async fn test_plugin_on_proxy_error_in_half_open_reopens() {
    let params = CircuitBreakerParams {
        failure_rate_threshold: 0.5,
        slow_call_rate_threshold: 0.5,
        slow_call_duration_ms: 1000,
        sliding_window_size: 4,
        minimum_number_of_calls: 4,
        wait_duration_in_open_state: Duration::from_secs(15),
        probe_timeout: Duration::from_secs(5),
        half_open_success_threshold: 3,
        fallback_status: 503,
        fallback_body: "熔断降级".to_string(),
    };
    let plugin = CircuitBreakerPlugin::new(params);

    // 人工切换为 Open 并设置冷却到期
    let open_time = Instant::now() - Duration::from_secs(16);
    {
        let mut rt = plugin.runtime.lock();
        rt.state = BreakerState::Open;
        rt.recovery.open_since = Some(open_time);
        plugin.publish_view(&rt);
    }

    // request_filter 放行半开探测请求
    let mut session = crate::impls::test_support::mock_empty_session();
    let mut ctx_state = PluginState::with_active_slot(0);
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);

    let action = plugin
        .request_filter(&mut session, &mut ctx)
        .resolve()
        .await
        .unwrap();
    assert_eq!(action, PluginAction::Continue);
    assert!(ctx.has_state::<BreakerProbeState>(), "本次请求应为探测请求");

    // 探测请求遭遇连接错误，触发 on_proxy_error
    plugin.on_proxy_error(&mut ctx).unwrap();

    // 验证状态是否立即切回 Open
    let rt = plugin.runtime.lock();
    assert_eq!(rt.state, BreakerState::Open, "探测失败应立即切回 Open 状态");
    assert!(!rt.recovery.probe_in_flight, "探测槽位应已重置释放");
}

#[test]
fn test_abandon_probe_ignores_stale_probe_timestamp() {
    let mut rt = make_runtime();
    let t0 = Instant::now();
    // 第一轮探测 A 放行
    rt.state = BreakerState::Open;
    rt.recovery.open_since = Some(t0 - Duration::from_secs(20));
    assert!(rt.on_request(t0));
    let probe_a_ts = rt.recovery.current_probe_started_at();
    assert!(probe_a_ts.is_some());

    // 探测 A 超时后回退 Open 并经冷却再次进入 HalfOpen 放行新探测 B
    let t1 = t0 + Duration::from_secs(6);
    assert!(!rt.on_request(t1), "探测 A 超时后应回退 Open 拦截");
    let t2 = t1 + Duration::from_secs(20);
    assert!(rt.on_request(t2), "冷却到期后应放行新探测 B");
    let probe_b_ts = rt.recovery.current_probe_started_at();
    assert_ne!(probe_a_ts, probe_b_ts);

    // 迟到的旧探测 A 触发 abandon_probe：不得误释放探测 B 的槽位
    rt.abandon_probe(probe_a_ts);
    assert!(
        rt.recovery.probe_in_flight,
        "探测 B 槽位不应被旧探测 A 误释放"
    );
    assert_eq!(rt.recovery.current_probe_started_at(), probe_b_ts);
}
