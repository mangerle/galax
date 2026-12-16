use super::*;
use std::time::Duration;

#[test]
fn test_config_deserialization_defaults() {
    let json = serde_json::json!({});
    let cfg: AdaptiveConcurrencyConfig = serde_json::from_value(json).unwrap();
    assert_eq!(cfg.min_concurrency, 5);
    assert_eq!(cfg.max_concurrency, 1000);
    assert_eq!(cfg.initial_concurrency, 20);
    assert_eq!(cfg.sample_window_requests, 100);
    assert_eq!(cfg.reject_status, 503);
    assert_eq!(cfg.priority_header, "X-Request-Priority");
}

#[test]
fn test_priority_parsing() {
    assert_eq!(
        RequestPriority::from_header_value("high"),
        RequestPriority::High
    );
    assert_eq!(
        RequestPriority::from_header_value("Critical"),
        RequestPriority::High
    );
    assert_eq!(
        RequestPriority::from_header_value("P0"),
        RequestPriority::High
    );
    assert_eq!(
        RequestPriority::from_header_value("low"),
        RequestPriority::Low
    );
    assert_eq!(
        RequestPriority::from_header_value("background"),
        RequestPriority::Low
    );
    assert_eq!(
        RequestPriority::from_header_value("unknown"),
        RequestPriority::Medium
    );
}

#[test]
fn test_adaptive_controller_acquire_and_release() {
    let config = ControllerConfig {
        min_concurrency: 2,
        max_concurrency: 10,
        initial_concurrency: 2,
        sample_window_requests: 5,
        min_rtt_probe_interval: Duration::from_secs(60),
        min_rtt_probe_duration: Duration::from_secs(1),
        headroom: 1.0,
        cpu_threshold: None,
    };

    let controller = AdaptiveController::new(config);

    // 初始限额 2
    assert_eq!(controller.current_limit(), 2);
    assert_eq!(controller.current_concurrency(), 0);

    // 成功获取 2 个槽位
    assert!(controller.try_acquire(RequestPriority::Medium).is_ok());
    assert_eq!(controller.current_concurrency(), 1);

    assert!(controller.try_acquire(RequestPriority::Medium).is_ok());
    assert_eq!(controller.current_concurrency(), 2);

    // 第 3 个 Medium 请求超出 limit 拒绝
    assert!(controller.try_acquire(RequestPriority::Medium).is_err());

    // High 优先级允许借用 20% 余量（2 * 1.2 = 2.4 => ceil 为 3）
    assert!(controller.try_acquire(RequestPriority::High).is_ok());
    assert_eq!(controller.current_concurrency(), 3);

    // 释放
    controller.release_and_record(Duration::from_millis(5));
    assert_eq!(controller.current_concurrency(), 2);

    controller.release_and_record(Duration::from_millis(5));
    assert_eq!(controller.current_concurrency(), 1);

    controller.release_and_record(Duration::from_millis(5));
    assert_eq!(controller.current_concurrency(), 0);
}

#[test]
fn test_adaptive_controller_gradient_scale_up_and_down() {
    let config = ControllerConfig {
        min_concurrency: 2,
        max_concurrency: 50,
        initial_concurrency: 10,
        sample_window_requests: 2,
        min_rtt_probe_interval: Duration::from_secs(60),
        min_rtt_probe_duration: Duration::from_secs(1),
        headroom: 2.0,
        cpu_threshold: None,
    };

    let controller = AdaptiveController::new(config);
    assert_eq!(controller.current_limit(), 10);

    // 模拟采样窗口耗时非常低（1ms），小于基准 10ms，梯度 >= 1.0 => 扩容 + headroom
    controller.release_and_record(Duration::from_millis(1));
    controller.release_and_record(Duration::from_millis(1));

    // 触发窗口结算：10 + 2 = 12
    assert_eq!(controller.current_limit(), 12);

    // 模拟排队延迟突增（如 100ms），min_rtt 此时为 1ms
    // sample_rtt = 100ms, gradient = 1 / 100 = 0.01
    // new_limit = (12 * 0.01).max(2) = 2
    controller.release_and_record(Duration::from_millis(100));
    controller.release_and_record(Duration::from_millis(100));

    // 触发窗口结算：快速缩容到底线 min_concurrency = 2
    assert_eq!(controller.current_limit(), 2);
}

#[test]
fn test_adaptive_controller_cpu_load_shedding() {
    let config = ControllerConfig {
        min_concurrency: 5,
        max_concurrency: 50,
        initial_concurrency: 20,
        sample_window_requests: 10,
        min_rtt_probe_interval: Duration::from_secs(60),
        min_rtt_probe_duration: Duration::from_secs(1),
        headroom: 1.0,
        cpu_threshold: Some(80.0),
    };

    let controller = AdaptiveController::new(config);

    // 正常状态 (CPU 50%)
    controller.update_cpu_usage(50.0);
    assert!(controller.try_acquire(RequestPriority::Low).is_ok());
    assert!(controller.try_acquire(RequestPriority::Medium).is_ok());
    assert!(controller.try_acquire(RequestPriority::High).is_ok());

    // 重置
    controller.release_and_record(Duration::from_millis(5));
    controller.release_and_record(Duration::from_millis(5));
    controller.release_and_record(Duration::from_millis(5));

    // 一般过载状态 (CPU 82%)：丢弃 Low，放行 Medium 与 High
    controller.update_cpu_usage(82.0);
    assert!(controller.try_acquire(RequestPriority::Low).is_err());
    assert!(controller.try_acquire(RequestPriority::Medium).is_ok());
    assert!(controller.try_acquire(RequestPriority::High).is_ok());

    controller.release_and_record(Duration::from_millis(5));
    controller.release_and_record(Duration::from_millis(5));

    // 严重过载状态 (CPU 92% >= 80 + 10%)：丢弃 Low 与 Medium，仅放行 High
    controller.update_cpu_usage(92.0);
    assert!(controller.try_acquire(RequestPriority::Low).is_err());
    assert!(controller.try_acquire(RequestPriority::Medium).is_err());
    assert!(controller.try_acquire(RequestPriority::High).is_ok());
}

#[test]
fn cpu_sampler_starts_and_stops_with_leases() {
    let first = acquire_cpu_sampler().expect("CPU 采样器应能启动");
    let second = acquire_cpu_sampler().expect("CPU 采样器应能复用");
    assert!(CPU_SAMPLER.lock().handle.is_some());

    drop(first);
    assert!(
        CPU_SAMPLER.lock().handle.is_some(),
        "仍持有租约时不得停止采样器"
    );

    drop(second);
    assert!(
        CPU_SAMPLER.lock().handle.is_none(),
        "最后一个租约释放后采样器必须退出并回收线程"
    );
}
