use super::*;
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
