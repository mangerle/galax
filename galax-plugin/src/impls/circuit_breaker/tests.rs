use super::state_machine::BreakerRuntimeConfig;
use super::*;
use std::time::{Duration, Instant};

/// 默认阈值:失败率/慢调用率均 50%,滑动窗口 4,最小调用数 4。
fn thresholds() -> BreakerThresholds {
    BreakerThresholds {
        failure_rate_threshold: 0.5,
        slow_call_rate_threshold: 0.5,
        sliding_window_size: 4,
        minimum_number_of_calls: 4,
    }
}

/// 默认运行时:阈值见 [`thresholds`],冷却 15s,慢调用阈值 1000ms,探测超时 1000ms。
fn make_runtime() -> BreakerRuntime {
    BreakerRuntime::new(BreakerRuntimeConfig {
        thresholds: thresholds(),
        wait_duration: Duration::from_secs(15),
        slow_call_duration_ms: 1000,
        probe_timeout: Duration::from_millis(1000),
        half_open_success_threshold: 3,
    })
}

const SLOW_MS: u64 = 2000;
const FAST_MS: u64 = 0;

#[test]
fn test_runtime_new_starts_closed() {
    let rt = make_runtime();
    assert_eq!(rt.state, BreakerState::Closed);
    assert!(rt.recovery.open_since.is_none());
    assert!(rt.window.records.is_empty());
    assert_eq!(rt.recovery.half_open_success_count, 0);
    assert!(!rt.recovery.probe_in_flight);
    assert!(rt.recovery.probe_started_at.is_none());
}

#[test]
fn test_on_request_closed_allows() {
    let mut rt = make_runtime();
    let now = Instant::now();
    assert!(rt.on_request(now), "Closed 状态应放行");
}

#[test]
fn test_on_request_open_before_cooldown_short_circuits() {
    let mut rt = make_runtime();
    let open_time = Instant::now();
    rt.state = BreakerState::Open;
    rt.recovery.open_since = Some(open_time);
    assert!(
        !rt.on_request(open_time + Duration::from_secs(1)),
        "冷却未到应短路"
    );
    assert_eq!(rt.state, BreakerState::Open, "冷却未到时状态不应变迁");
}

#[test]
fn test_on_request_open_after_cooldown_starts_probe() {
    let mut rt = make_runtime();
    let open_time = Instant::now();
    rt.state = BreakerState::Open;
    rt.recovery.open_since = Some(open_time);
    let probe_now = open_time + Duration::from_secs(16);
    assert!(rt.on_request(probe_now), "冷却到期应放行探测");
    assert_eq!(rt.state, BreakerState::HalfOpen);
    assert_eq!(
        rt.recovery.half_open_success_count, 0,
        "进入 HalfOpen 应重置探测成功计数"
    );
    assert!(rt.recovery.probe_in_flight, "进入 HalfOpen 应标记探测在途");
    assert_eq!(rt.recovery.probe_started_at, Some(probe_now));
}

#[test]
fn test_on_request_open_at_cooldown_boundary_starts_probe() {
    let mut rt = make_runtime();
    let open_time = Instant::now();
    rt.state = BreakerState::Open;
    rt.recovery.open_since = Some(open_time);
    assert!(
        rt.on_request(open_time + Duration::from_secs(15)),
        "边界(恰好等于冷却时长)应放行探测"
    );
    assert_eq!(rt.state, BreakerState::HalfOpen);
}

#[test]
fn test_on_request_halfopen_probe_in_flight_short_circuits() {
    let mut rt = make_runtime();
    let started = Instant::now();
    rt.state = BreakerState::HalfOpen;
    rt.recovery.probe_in_flight = true;
    rt.recovery.probe_started_at = Some(started);
    assert!(
        !rt.on_request(started + Duration::from_millis(100)),
        "探测在途应短路"
    );
    assert_eq!(rt.state, BreakerState::HalfOpen, "未超时不应变迁状态");
    assert!(rt.recovery.probe_in_flight, "探测仍在途");
}

#[test]
fn test_on_request_halfopen_probe_timeout_reopens() {
    let mut rt = make_runtime();
    let started = Instant::now();
    rt.state = BreakerState::HalfOpen;
    rt.recovery.probe_in_flight = true;
    rt.recovery.probe_started_at = Some(started);
    let now = started + Duration::from_millis(2000);
    assert!(!rt.on_request(now), "探测超时应短路本次请求");
    assert_eq!(rt.state, BreakerState::Open, "探测超时应回退 Open");
    assert_eq!(rt.recovery.open_since, Some(now));
    assert!(!rt.recovery.probe_in_flight, "回退 Open 应释放探测槽");
    assert!(rt.recovery.probe_started_at.is_none());
}

#[test]
fn test_on_request_halfopen_probe_timeout_independent_of_slow_call_duration() {
    let mut rt = BreakerRuntime::new(BreakerRuntimeConfig {
        thresholds: thresholds(),
        wait_duration: Duration::from_secs(15),
        slow_call_duration_ms: 1000,
        probe_timeout: Duration::from_millis(5000),
        half_open_success_threshold: 3,
    });
    let started = Instant::now();
    rt.state = BreakerState::HalfOpen;
    rt.recovery.probe_in_flight = true;
    rt.recovery.probe_started_at = Some(started);
    assert!(!rt.on_request(started + Duration::from_millis(2000)));
    assert_eq!(
        rt.state,
        BreakerState::HalfOpen,
        "未达 probe_timeout 不应回退,即使已超 slow_call_duration_ms"
    );
    assert!(!rt.on_request(started + Duration::from_millis(5000)));
    assert_eq!(rt.state, BreakerState::Open, "达 probe_timeout 应回退 Open");
}

#[test]
fn test_on_request_halfopen_no_probe_starts_probe() {
    let mut rt = make_runtime();
    rt.state = BreakerState::HalfOpen;
    let now = Instant::now();
    assert!(rt.on_request(now), "无在途探测应放行新探测");
    assert!(rt.recovery.probe_in_flight);
    assert_eq!(rt.recovery.probe_started_at, Some(now));
}

#[test]
fn test_on_response_closed_below_min_calls_stays_closed() {
    let mut rt = make_runtime();
    let now = Instant::now();
    for _ in 0..3 {
        rt.on_response(true, FAST_MS, now, None);
    }
    assert_eq!(rt.state, BreakerState::Closed);
    assert_eq!(rt.window.records.len(), 3);
}

#[test]
fn test_on_response_closed_failure_rate_exceeds_opens() {
    let mut rt = make_runtime();
    let now = Instant::now();
    rt.on_response(true, FAST_MS, now, None);
    rt.on_response(true, FAST_MS, now, None);
    rt.on_response(true, FAST_MS, now, None);
    rt.on_response(false, FAST_MS, now, None);
    assert_eq!(rt.state, BreakerState::Open);
    assert_eq!(
        rt.recovery.open_since,
        Some(now),
        "迁移至 Open 应记录 open_since"
    );
    assert!(rt.window.records.is_empty(), "进入 Open 应清空滑动窗口");
}

#[test]
fn test_on_response_closed_slow_rate_exceeds_opens() {
    let mut rt = make_runtime();
    let now = Instant::now();
    rt.on_response(false, SLOW_MS, now, None);
    rt.on_response(false, SLOW_MS, now, None);
    rt.on_response(false, FAST_MS, now, None);
    rt.on_response(false, FAST_MS, now, None);
    assert_eq!(rt.state, BreakerState::Open);
}

#[test]
fn test_on_response_closed_below_thresholds_stays_closed() {
    let mut rt = make_runtime();
    let now = Instant::now();
    rt.on_response(true, FAST_MS, now, None);
    rt.on_response(false, SLOW_MS, now, None);
    rt.on_response(false, FAST_MS, now, None);
    rt.on_response(false, FAST_MS, now, None);
    assert_eq!(rt.state, BreakerState::Closed);
}

#[test]
fn test_on_response_closed_failure_rate_at_threshold_opens() {
    let mut rt = make_runtime();
    let now = Instant::now();
    rt.on_response(true, FAST_MS, now, None);
    rt.on_response(true, FAST_MS, now, None);
    rt.on_response(false, FAST_MS, now, None);
    rt.on_response(false, FAST_MS, now, None);
    assert_eq!(
        rt.state,
        BreakerState::Open,
        "fail_rate == threshold(>=)应触发迁移"
    );
}

#[test]
fn test_on_response_closed_double_marked_counts_as_failure() {
    let mut rt = BreakerRuntime::new(BreakerRuntimeConfig {
        thresholds: BreakerThresholds {
            failure_rate_threshold: 0.5,
            slow_call_rate_threshold: 0.9,
            sliding_window_size: 4,
            minimum_number_of_calls: 4,
        },
        wait_duration: Duration::from_secs(15),
        slow_call_duration_ms: 1000,
        probe_timeout: Duration::from_millis(1000),
        half_open_success_threshold: 3,
    });
    let now = Instant::now();
    rt.on_response(true, SLOW_MS, now, None);
    rt.on_response(true, SLOW_MS, now, None);
    rt.on_response(false, FAST_MS, now, None);
    rt.on_response(false, FAST_MS, now, None);
    assert_eq!(
        rt.state,
        BreakerState::Open,
        "双标记记录应计入 fail_rate,触发迁移"
    );
}

#[test]
fn test_on_response_closed_double_marked_counts_as_slow() {
    let mut rt = BreakerRuntime::new(BreakerRuntimeConfig {
        thresholds: BreakerThresholds {
            failure_rate_threshold: 0.9,
            slow_call_rate_threshold: 0.5,
            sliding_window_size: 4,
            minimum_number_of_calls: 4,
        },
        wait_duration: Duration::from_secs(15),
        slow_call_duration_ms: 1000,
        probe_timeout: Duration::from_millis(1000),
        half_open_success_threshold: 3,
    });
    let now = Instant::now();
    rt.on_response(true, SLOW_MS, now, None);
    rt.on_response(true, SLOW_MS, now, None);
    rt.on_response(false, FAST_MS, now, None);
    rt.on_response(false, FAST_MS, now, None);
    assert_eq!(
        rt.state,
        BreakerState::Open,
        "双标记记录应计入 slow_rate,触发迁移"
    );
}

#[test]
fn test_on_response_closed_slow_at_boundary_counts_as_slow() {
    let mut rt = make_runtime();
    let now = Instant::now();
    rt.on_response(false, 1000, now, None);
    assert!(
        rt.window.records.back().unwrap().is_slow,
        "duration_ms == 阈值应判为慢"
    );
}

#[test]
fn test_on_response_closed_sliding_window_evicts_oldest() {
    let mut rt = BreakerRuntime::new(BreakerRuntimeConfig {
        thresholds: BreakerThresholds {
            sliding_window_size: 2,
            minimum_number_of_calls: 10,
            failure_rate_threshold: 1.0,
            slow_call_rate_threshold: 1.0,
        },
        wait_duration: Duration::from_secs(15),
        slow_call_duration_ms: 1000,
        probe_timeout: Duration::from_millis(1000),
        half_open_success_threshold: 3,
    });
    let now = Instant::now();
    rt.on_response(true, FAST_MS, now, None);
    rt.on_response(false, FAST_MS, now, None);
    rt.on_response(true, FAST_MS, now, None);
    assert_eq!(rt.window.records.len(), 2, "滑动窗口应淘汰超出部分");
    assert!(
        !rt.window.records.front().unwrap().is_failure,
        "应淘汰最旧记录,front 为第 2 条(成功)"
    );
    assert!(rt.window.records.back().unwrap().is_failure);
}

#[test]
fn test_on_response_halfopen_failure_reopens() {
    let mut rt = make_runtime();
    rt.state = BreakerState::HalfOpen;
    let started = Instant::now();
    rt.recovery.probe_in_flight = true;
    rt.recovery.probe_started_at = Some(started);
    let now = Instant::now();
    rt.on_response(true, FAST_MS, now, Some(started));
    assert_eq!(rt.state, BreakerState::Open);
    assert_eq!(rt.recovery.open_since, Some(now));
    assert!(!rt.recovery.probe_in_flight, "探测返回应释放探测槽");
}

#[test]
fn test_on_response_halfopen_legacy_response_ignored() {
    let mut rt = make_runtime();
    rt.state = BreakerState::HalfOpen;
    let started = Instant::now();
    rt.recovery.probe_in_flight = true;
    rt.recovery.probe_started_at = Some(started);
    rt.recovery.half_open_success_count = 0;
    let now = Instant::now();

    rt.on_response(true, FAST_MS, now, None);
    assert_eq!(rt.state, BreakerState::HalfOpen, "遗留失败不得重开熔断器");
    assert!(
        rt.recovery.probe_in_flight,
        "遗留响应不得释放真实探测的槽位"
    );
    assert_eq!(rt.recovery.half_open_success_count, 0);

    rt.on_response(false, SLOW_MS, now, None);
    assert_eq!(rt.state, BreakerState::HalfOpen, "遗留慢调用不得重开熔断器");
    assert!(rt.recovery.probe_in_flight, "遗留响应不得释放探测槽");

    rt.on_response(false, FAST_MS, now, None);
    assert_eq!(
        rt.recovery.half_open_success_count, 0,
        "遗留成功不得计入探测成功数"
    );
    assert_eq!(rt.state, BreakerState::HalfOpen);

    rt.on_response(false, FAST_MS, now, Some(started));
    assert_eq!(
        rt.recovery.half_open_success_count, 1,
        "真实探测成功应正常计数"
    );
    assert!(!rt.recovery.probe_in_flight, "真实探测返回应释放探测槽");
    assert_eq!(rt.state, BreakerState::HalfOpen);
}

#[test]
fn test_on_response_halfopen_stale_probe_response_ignored() {
    let mut rt = make_runtime();
    rt.state = BreakerState::HalfOpen;
    let stale_started = Instant::now();
    let current_started = stale_started + Duration::from_secs(1);
    rt.recovery.probe_in_flight = true;
    rt.recovery.probe_started_at = Some(current_started);
    rt.recovery.half_open_success_count = 0;
    let now = Instant::now();

    rt.on_response(true, FAST_MS, now, Some(stale_started));
    assert_eq!(rt.state, BreakerState::HalfOpen, "迟到失败不得重开熔断器");
    assert!(
        rt.recovery.probe_in_flight,
        "迟到响应不得释放当前探测 B 的槽位"
    );
    assert_eq!(rt.recovery.half_open_success_count, 0);

    rt.on_response(false, FAST_MS, now, Some(stale_started));
    assert_eq!(
        rt.recovery.half_open_success_count, 0,
        "迟到成功不得计入探测成功数"
    );
    assert!(rt.recovery.probe_in_flight, "迟到响应不得释放探测槽");

    rt.on_response(false, FAST_MS, now, Some(current_started));
    assert_eq!(
        rt.recovery.half_open_success_count, 1,
        "当前探测 B 的响应应正常计数"
    );
    assert!(!rt.recovery.probe_in_flight, "B 返回应释放探测槽");
    assert_eq!(rt.state, BreakerState::HalfOpen);
}

#[test]
fn test_on_response_halfopen_slow_call_reopens() {
    let mut rt = make_runtime();
    rt.state = BreakerState::HalfOpen;
    let started = Instant::now();
    rt.recovery.probe_in_flight = true;
    rt.recovery.probe_started_at = Some(started);
    let now = Instant::now();
    rt.on_response(false, SLOW_MS, now, Some(started));
    assert_eq!(rt.state, BreakerState::Open);
}

#[test]
fn test_abandon_probe_releases_slot_keeps_halfopen() {
    let mut rt = make_runtime();
    let started_at = Instant::now();
    rt.state = BreakerState::HalfOpen;
    rt.recovery.probe_in_flight = true;
    rt.recovery.probe_started_at = Some(started_at);
    let now = Instant::now();

    assert!(!rt.on_request(now), "探测在途应短路");

    rt.abandon_probe(Some(started_at));
    assert!(!rt.recovery.probe_in_flight, "放弃探测应释放探测槽");
    assert_eq!(
        rt.state,
        BreakerState::HalfOpen,
        "放弃探测不计成功/失败,保持 HalfOpen,下个请求成为新探测"
    );

    assert!(rt.on_request(now), "槽位释放后应放行新探测");
    assert!(rt.recovery.probe_in_flight);
}

#[test]
fn test_abandon_probe_noop_outside_halfopen() {
    let mut rt = make_runtime();
    rt.abandon_probe(None);
    assert_eq!(rt.state, BreakerState::Closed);

    rt.state = BreakerState::Open;
    rt.recovery.probe_in_flight = true;
    rt.abandon_probe(Some(Instant::now()));
    assert_eq!(rt.state, BreakerState::Open);
    assert!(
        rt.recovery.probe_in_flight,
        "非 HalfOpen 状态不得触碰探测槽(保持原值)"
    );
}

#[test]
fn test_on_response_halfopen_success_increments_count() {
    let mut rt = make_runtime();
    rt.state = BreakerState::HalfOpen;
    let started = Instant::now();
    rt.recovery.probe_in_flight = true;
    rt.recovery.probe_started_at = Some(started);
    let now = Instant::now();
    rt.on_response(false, FAST_MS, now, Some(started));
    assert_eq!(rt.recovery.half_open_success_count, 1);
    assert_eq!(rt.state, BreakerState::HalfOpen, "未达 3 次应保持 HalfOpen");
    assert!(
        !rt.recovery.probe_in_flight,
        "探测返回应释放探测槽,允许下个探测"
    );
}

#[test]
fn test_on_response_halfopen_success_reaches_threshold_closes() {
    let mut rt = make_runtime();
    rt.state = BreakerState::HalfOpen;
    let now = Instant::now();
    for _ in 0..3 {
        let started = now;
        rt.recovery.probe_in_flight = true;
        rt.recovery.probe_started_at = Some(started);
        rt.on_response(false, FAST_MS, now, Some(started));
    }
    assert_eq!(rt.state, BreakerState::Closed, "3 次探测成功应恢复 Closed");
    assert!(rt.window.records.is_empty(), "恢复 Closed 应清空记录");
}

#[test]
fn test_on_response_halfopen_success_below_threshold_stays_halfopen() {
    let mut rt = make_runtime();
    rt.state = BreakerState::HalfOpen;
    let now = Instant::now();
    for _ in 0..2 {
        let started = now;
        rt.recovery.probe_in_flight = true;
        rt.recovery.probe_started_at = Some(started);
        rt.on_response(false, FAST_MS, now, Some(started));
    }
    assert_eq!(
        rt.state,
        BreakerState::HalfOpen,
        "仅 2 次成功应保持 HalfOpen"
    );
    assert_eq!(rt.recovery.half_open_success_count, 2);
}

#[test]
fn test_on_response_open_is_noop() {
    let mut rt = make_runtime();
    rt.state = BreakerState::Open;
    let open_time = Instant::now();
    rt.recovery.open_since = Some(open_time);
    let now = Instant::now();
    rt.on_response(true, FAST_MS, now, None);
    assert_eq!(rt.state, BreakerState::Open);
    assert_eq!(
        rt.recovery.open_since,
        Some(open_time),
        "Open 状态下 response 不应改动 open_since"
    );
}

#[test]
fn test_full_cycle_closed_open_halfopen_closed() {
    let mut rt = make_runtime();
    let mut now = Instant::now();

    for _ in 0..4 {
        rt.on_response(true, FAST_MS, now, None);
    }
    assert_eq!(rt.state, BreakerState::Open);

    now += Duration::from_secs(16);
    assert!(rt.on_request(now), "冷却到期应放行探测");
    assert!(rt.recovery.probe_in_flight);

    assert!(!rt.on_request(now), "探测在途应短路后续请求");

    rt.on_response(false, FAST_MS, now, Some(now));
    assert!(!rt.recovery.probe_in_flight);

    rt.on_request(now);
    rt.on_response(false, FAST_MS, now, Some(now));
    rt.on_request(now);
    rt.on_response(false, FAST_MS, now, Some(now));
    assert_eq!(rt.state, BreakerState::Closed);
}

#[test]
fn test_halfopen_probe_timeout_reopens_then_recools() {
    let mut rt = make_runtime();
    let mut now = Instant::now();

    for _ in 0..4 {
        rt.on_response(true, FAST_MS, now, None);
    }
    assert_eq!(rt.state, BreakerState::Open);

    now += Duration::from_secs(16);
    assert!(rt.on_request(now));

    now += Duration::from_millis(2000);
    assert!(!rt.on_request(now), "探测超时应短路");
    assert_eq!(rt.state, BreakerState::Open);

    assert!(!rt.on_request(now), "Open 冷却未到应短路");

    now += Duration::from_secs(16);
    assert!(rt.on_request(now), "再次冷却到期应放行探测");
    assert_eq!(rt.state, BreakerState::HalfOpen);
}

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
        let mut ctx = PluginCtx::default();
        plugin.on_proxy_error(&mut ctx).unwrap();
    }

    // 检查熔断器是否已变迁为 Open 并拦截后续请求
    let (_client, server) = tokio::io::duplex(1024);
    let stream: pingora::protocols::Stream = Box::new(server);
    let mut session = Session::new_h1(stream);
    let mut ctx = PluginCtx::default();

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
    let (_client, server) = tokio::io::duplex(1024);
    let stream: pingora::protocols::Stream = Box::new(server);
    let mut session = Session::new_h1(stream);
    let mut ctx = PluginCtx::default();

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
