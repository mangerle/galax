use super::*;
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
