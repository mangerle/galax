use crate::traits::{GatewayPlugin, PluginAction};
use async_trait::async_trait;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Deserialize;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BreakerState {
    Closed,
    Open,
    HalfOpen,
}

struct CallRecord {
    is_failure: bool,
    is_slow: bool,
}

struct BreakerRuntime {
    state: BreakerState,
    open_since: Option<Instant>,
    records: VecDeque<CallRecord>,
    half_open_success_count: usize,
}

/// 熔断器配置参数
pub struct CircuitBreakerParams {
    pub failure_rate_threshold: f64,
    pub slow_call_rate_threshold: f64,
    pub slow_call_duration_ms: u64,
    pub sliding_window_size: usize,
    pub minimum_number_of_calls: usize,
    pub wait_duration_in_open_state: Duration,
    pub fallback_status: u16,
    pub fallback_body: String,
}

pub struct CircuitBreakerPlugin {
    failure_rate_threshold: f64,
    slow_call_rate_threshold: f64,
    slow_call_duration_ms: u64,
    sliding_window_size: usize,
    minimum_number_of_calls: usize,
    wait_duration_in_open_state: Duration,

    fallback_status: u16,
    fallback_body: String,

    runtime: Mutex<BreakerRuntime>,
}

impl CircuitBreakerPlugin {
    pub fn new(params: CircuitBreakerParams) -> Self {
        Self {
            failure_rate_threshold: params.failure_rate_threshold,
            slow_call_rate_threshold: params.slow_call_rate_threshold,
            slow_call_duration_ms: params.slow_call_duration_ms,
            sliding_window_size: params.sliding_window_size,
            minimum_number_of_calls: params.minimum_number_of_calls,
            wait_duration_in_open_state: params.wait_duration_in_open_state,
            fallback_status: params.fallback_status,
            fallback_body: params.fallback_body,
            runtime: Mutex::new(BreakerRuntime {
                state: BreakerState::Closed,
                open_since: None,
                records: VecDeque::new(),
                half_open_success_count: 0,
            }),
        }
    }
}

#[async_trait]
impl GatewayPlugin for CircuitBreakerPlugin {
    fn name(&self) -> &str {
        "CircuitBreaker"
    }

    async fn request_filter(&self, session: &mut Session) -> anyhow::Result<PluginAction> {
        let now_instant = Instant::now();
        {
            let mut rt = self.runtime.lock().unwrap();
            if rt.state == BreakerState::Open
                && let Some(open_time) = rt.open_since
            {
                if now_instant.duration_since(open_time) >= self.wait_duration_in_open_state {
                    log::info!(
                        "熔断降级插件: 熔断器冷却时间已到，状态由 [Open] 切换为 [HalfOpen]，开始探测上游服务健康度"
                    );
                    rt.state = BreakerState::HalfOpen;
                    rt.half_open_success_count = 0;
                } else {
                    log::warn!("熔断降级插件: 熔断器正处于 [Open] 开启状态，请求触发降级短路拦截");
                    return Ok(PluginAction::ShortCircuit {
                        status: self.fallback_status,
                        body: self.fallback_body.clone(),
                        headers: None,
                    });
                }
            }
        }

        // 注入当前毫秒时间戳以计算代理耗时
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();

        let _ = session
            .req_header_mut()
            .insert_header("X-Gateway-Start-Time", now_ms.to_string());

        Ok(PluginAction::Continue)
    }

    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
    ) -> anyhow::Result<()> {
        let status = upstream_response.status.as_u16();

        // 1. 获取耗时
        let start_time_ms = session
            .req_header()
            .headers
            .get("X-Gateway-Start-Time")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u128>().ok());

        let duration_ms = if let Some(start) = start_time_ms {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            if now >= start {
                (now - start) as u64
            } else {
                0
            }
        } else {
            0
        };

        // 2. 判定是否为失败 (5xx) 或慢调用
        let is_failure = status >= 500;
        let is_slow = duration_ms >= self.slow_call_duration_ms;

        // 3. 锁更新状态机
        {
            let mut rt = self.runtime.lock().unwrap();
            match rt.state {
                BreakerState::Closed => {
                    rt.records.push_back(CallRecord {
                        is_failure,
                        is_slow,
                    });
                    if rt.records.len() > self.sliding_window_size {
                        rt.records.pop_front();
                    }

                    if rt.records.len() >= self.minimum_number_of_calls {
                        let total = rt.records.len() as f64;
                        let failures = rt.records.iter().filter(|r| r.is_failure).count() as f64;
                        let slow_calls = rt.records.iter().filter(|r| r.is_slow).count() as f64;

                        let fail_rate = failures / total;
                        let slow_rate = slow_calls / total;

                        if fail_rate >= self.failure_rate_threshold
                            || slow_rate >= self.slow_call_rate_threshold
                        {
                            log::warn!(
                                "熔断降级插件: 异常率超限 (当前失败率: {:.2}%, 慢调用率: {:.2}%)，熔断器变迁为 [Open] 状态",
                                fail_rate * 100.0,
                                slow_rate * 100.0
                            );
                            rt.state = BreakerState::Open;
                            rt.open_since = Some(Instant::now());
                            rt.records.clear();
                        }
                    }
                }
                BreakerState::HalfOpen => {
                    if is_failure || is_slow {
                        log::warn!(
                            "熔断降级插件: [HalfOpen] 状态下的探测请求再次遭遇失败或慢调用，重新切回 [Open] 状态"
                        );
                        rt.state = BreakerState::Open;
                        rt.open_since = Some(Instant::now());
                    } else {
                        rt.half_open_success_count += 1;
                        if rt.half_open_success_count >= 3 {
                            log::info!(
                                "熔断降级插件: 探测成功次数达标，熔断器恢复闭合进入 [Closed] 状态"
                            );
                            rt.state = BreakerState::Closed;
                            rt.records.clear();
                        }
                    }
                }
                BreakerState::Open => {}
            }
        }

        Ok(())
    }
}

use crate::traits::{AutoPluginCreator, GatewayPluginWithConfig, PluginCreator};

#[derive(Deserialize)]
pub struct CircuitBreakerConfig {
    pub failure_rate_threshold: Option<f64>,
    pub slow_call_rate_threshold: Option<f64>,
    pub slow_call_duration_ms: Option<u64>,
    pub sliding_window_size: Option<usize>,
    pub minimum_number_of_calls: Option<usize>,
    pub wait_duration_in_open_state: Option<u64>, // 秒
    pub fallback_status: Option<u16>,
    pub fallback_body: Option<String>,
}

impl GatewayPluginWithConfig for CircuitBreakerPlugin {
    type Config = CircuitBreakerConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        let failure_rate_threshold = config.failure_rate_threshold.unwrap_or(0.5);
        let slow_call_rate_threshold = config.slow_call_rate_threshold.unwrap_or(0.5);
        let slow_call_duration_ms = config.slow_call_duration_ms.unwrap_or(1000);
        let sliding_window_size = config.sliding_window_size.unwrap_or(20);
        let minimum_number_of_calls = config.minimum_number_of_calls.unwrap_or(10);
        let wait_duration_in_open_state =
            Duration::from_secs(config.wait_duration_in_open_state.unwrap_or(15));
        let fallback_status = config.fallback_status.unwrap_or(503);
        let fallback_body = config.fallback_body.unwrap_or_else(|| {
            "{\"error\": \"Service Unavailable\", \"message\": \"服务熔断降级中，请稍后再试\"}"
                .to_string()
        });

        Ok(Arc::new(CircuitBreakerPlugin::new(CircuitBreakerParams {
            failure_rate_threshold,
            slow_call_rate_threshold,
            slow_call_duration_ms,
            sliding_window_size,
            minimum_number_of_calls,
            wait_duration_in_open_state,
            fallback_status,
            fallback_body,
        })))
    }
}

inventory::submit! {
    &AutoPluginCreator::<CircuitBreakerPlugin>::new("CircuitBreaker") as &'static dyn PluginCreator
}
