//! 数据面零开销实时流量透视中枢（TapHub + RAII 订阅守卫 + 请求级微秒打点器）。
//!
//! # 设计原理（Why）
//! - 通过 `AtomicUsize` 维护当前活跃 Tap 订阅者计数；无订阅时热路径仅执行一次
//!   `Ordering::Relaxed` 原子读即短路返回，不分配 `TapProfiler`、不调用 `Instant::now()`；
//! - 订阅通道采用固定有界容量（1024）的 `tokio::sync::broadcast`，发布端纯非阻塞，
//!   下游 CLI 消费过慢时自动丢弃旧帧，彻底保证监控工具永不反压或阻塞数据面请求；
//! - 订阅句柄通过 [`TapSubscription`] 的 `Drop` 自动递减活跃计数，杜绝异常断连导致计数泄漏。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use galax_common::tap::{TapEvent, TapPluginTiming};
use tokio::sync::broadcast;

/// 有界 Tap 广播通道容量（满时丢弃最旧事件，绝不阻塞数据面）。
const TAP_BROADCAST_CAPACITY: usize = 1024;

/// 全局数据面 Tap 广播中枢。
pub struct TapHub {
    active_subscribers: Arc<AtomicUsize>,
    tx: broadcast::Sender<Arc<TapEvent>>,
}

impl Default for TapHub {
    fn default() -> Self {
        Self::new()
    }
}

impl TapHub {
    /// 创建新的有界 Tap 广播中枢。
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(TAP_BROADCAST_CAPACITY);
        Self {
            active_subscribers: Arc::new(AtomicUsize::new(0)),
            tx,
        }
    }

    /// 热路径零开销判定：当前是否存在活跃 Tap 订阅者。
    #[inline]
    pub fn has_subscribers(&self) -> bool {
        self.active_subscribers.load(Ordering::Relaxed) > 0
    }

    /// 创建新的 Tap 订阅句柄（RAII 守卫自动维护活跃计数）。
    pub fn subscribe(&self) -> TapSubscription {
        self.active_subscribers.fetch_add(1, Ordering::AcqRel);
        TapSubscription {
            active_subscribers: Arc::clone(&self.active_subscribers),
            rx: self.tx.subscribe(),
        }
    }

    /// 非阻塞发布一条已完成的 [`TapEvent`]（无订阅者时直接跳过）。
    #[inline]
    pub fn publish(&self, event: TapEvent) {
        if !self.has_subscribers() {
            return;
        }
        let _ = self.tx.send(Arc::new(event));
    }
}

/// RAII Tap 订阅句柄：Drop 时自动递减活跃订阅计数，确保无订阅时恢复零开销热路径。
pub struct TapSubscription {
    active_subscribers: Arc<AtomicUsize>,
    rx: broadcast::Receiver<Arc<TapEvent>>,
}

impl TapSubscription {
    /// 异步接收下一条 Tap 事件（若消费过慢自动跳过 Lagged 帧继续接收最新事件）。
    pub async fn recv(&mut self) -> Option<Arc<TapEvent>> {
        loop {
            match self.rx.recv().await {
                Ok(ev) => return Some(ev),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

impl Drop for TapSubscription {
    fn drop(&mut self) {
        self.active_subscribers.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 请求级微秒耗时瀑布采集器（仅在有活跃 Tap 订阅时挂载于 `ColdCtx`）。
#[derive(Debug, Default)]
pub(crate) struct TapProfiler {
    pub route_match_us: u64,
    pub plugins: Vec<TapPluginTiming>,
    pub upstream_connect_start: Option<Instant>,
    pub upstream_connect_us: Option<u64>,
    pub upstream_req_sent_at: Option<Instant>,
    pub upstream_ttfb_us: Option<u64>,
}

impl TapProfiler {
    /// 结束路由匹配计时并写入微秒耗时。
    #[inline]
    pub(crate) fn finish_route_match(&mut self, started: Instant) {
        self.route_match_us = started.elapsed().as_micros() as u64;
    }

    /// 标记开始尝试向上游建连。
    #[inline]
    pub(crate) fn mark_upstream_connect_start(&mut self) {
        self.upstream_connect_start = Some(Instant::now());
    }

    /// 标记上游连接就绪（新建连接记录建连耗时，复用连接跳过）。
    #[inline]
    pub(crate) fn mark_upstream_connected(&mut self, reused: bool) {
        let now = Instant::now();
        if !reused && let Some(start) = self.upstream_connect_start {
            self.upstream_connect_us =
                Some(now.saturating_duration_since(start).as_micros() as u64);
        }
        self.upstream_req_sent_at = Some(now);
    }

    /// 标记收到上游首字节响应头（仅记录首次到达的 TTFB）。
    #[inline]
    pub(crate) fn mark_upstream_first_byte(&mut self) {
        if self.upstream_ttfb_us.is_none()
            && let Some(sent_at) = self.upstream_req_sent_at
        {
            self.upstream_ttfb_us = Some(sent_at.elapsed().as_micros() as u64);
        }
    }

    /// 追加单个插件阶段的微秒级耗时采样。
    #[inline]
    pub(crate) fn record_plugin_timing(
        timings: &mut Vec<TapPluginTiming>,
        name: &str,
        phase: &str,
        started: Instant,
    ) {
        timings.push(TapPluginTiming {
            name: name.to_string(),
            phase: phase.to_string(),
            duration_us: started.elapsed().as_micros() as u64,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tap_hub_raii_tracks_active_subscribers_and_publishes_events() {
        let hub = TapHub::new();
        assert!(!hub.has_subscribers());

        {
            let mut sub = hub.subscribe();
            assert!(hub.has_subscribers());

            hub.publish(TapEvent {
                timestamp_ms: 1,
                request_id: "req-1".to_string(),
                method: "GET".to_string(),
                uri: "/v1/orders".to_string(),
                host: "api.local".to_string(),
                client_ip: "127.0.0.1".to_string(),
                route_id: "r1".to_string(),
                upstream_service: "orders".to_string(),
                upstream_peer: Some("10.0.0.1:8080".to_string()),
                status: 200,
                short_circuit_plugin: None,
                route_match_us: 12,
                plugins: vec![TapPluginTiming {
                    name: "Jwt".to_string(),
                    phase: "request_filter".to_string(),
                    duration_us: 45,
                }],
                upstream_connect_us: Some(300),
                upstream_ttfb_us: Some(1200),
                total_us: 1600,
                request_headers: vec![],
            });

            let ev = sub.recv().await.expect("应收到发布的 TapEvent");
            assert_eq!(ev.route_id, "r1");
            assert_eq!(ev.plugins.len(), 1);
        }

        assert!(
            !hub.has_subscribers(),
            "TapSubscription Drop 后必须恢复零订阅状态"
        );
    }
}
