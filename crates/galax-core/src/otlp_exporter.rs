//! 轻量异步 OTLP/HTTP JSON 链路追踪导出器（有界队列 + 单例连接池 + 优雅停机刷盘）。
//!
//! # 设计原理（Why）
//! 复用工作区已有的 `reqwest::Client` 与 `serde_json` 实现标准 OTLP/HTTP JSON (`POST /v1/traces`)
//! 批量上报，不引入庞大的 `opentelemetry-otlp` / `tonic` 依赖树冲突；
//! 数据面仅通过有界通道 `try_send()` 投递已完成 Span，队列满时直接丢弃并告警，
//! 彻底隔离外部 Collector 慢响应或故障对网关数据面延迟的影响。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use galax_model::TracingConfig;
use reqwest::Client;
use serde::Serialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::tracing_ctx::encode_hex_array;

/// 单次 OTLP HTTP 上报请求超时时间。
const OTLP_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// 优雅停机阶段排空 OTLP 队列的总超时预算，防止 Collector 假死拖垮停机。
const OTLP_SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(10);

/// 单次网关请求的已完成 Span 数据（原始字节传递，将十六进制与 OTLP JSON 格式化推迟到后台导出线程）。
#[derive(Debug, Clone)]
pub(crate) struct GatewaySpan {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub parent_span_id: Option<[u8; 8]>,
    pub start_time_unix_nano: u64,
    pub end_time_unix_nano: u64,
    pub method: String,
    pub path: String,
    pub status_code: u16,
    pub route_id: String,
    pub upstream_service: String,
    pub upstream_peer: Option<String>,
    pub retry_count: u8,
    pub short_circuit_plugin: Option<&'static str>,
}

/// 网关实例级分布式追踪运行时句柄（挂于 `ProxyEngine` 热路径只读读取）。
pub(crate) struct TracingRuntime {
    enabled: bool,
    sample_ratio: f64,
    sender: Option<mpsc::Sender<GatewaySpan>>,
    exporter_alive: Arc<AtomicBool>,
    dropped_spans: AtomicU64,
}

impl TracingRuntime {
    /// 创建关闭态追踪运行时（零队列、零后台任务、热路径零开销）。
    pub(crate) fn disabled() -> Arc<Self> {
        Arc::new(Self {
            enabled: false,
            sample_ratio: 0.0,
            sender: None,
            exporter_alive: Arc::new(AtomicBool::new(false)),
            dropped_spans: AtomicU64::new(0),
        })
    }

    /// 根据启动配置创建追踪运行时及可选的后台 OTLP 导出任务。
    pub(crate) fn from_config(config: &TracingConfig) -> (Arc<Self>, Option<OtlpExportWorker>) {
        if !config.enabled {
            return (Self::disabled(), None);
        }
        let Some(endpoint) = config
            .otlp_endpoint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return (
                Arc::new(Self {
                    enabled: true,
                    sample_ratio: config.sample_ratio,
                    sender: None,
                    exporter_alive: Arc::new(AtomicBool::new(false)),
                    dropped_spans: AtomicU64::new(0),
                }),
                None,
            );
        };

        let (tx, rx) = mpsc::channel(config.max_queue_size.max(64));
        let exporter_alive = Arc::new(AtomicBool::new(true));
        let runtime = Arc::new(Self {
            enabled: true,
            sample_ratio: config.sample_ratio,
            sender: Some(tx),
            exporter_alive: Arc::clone(&exporter_alive),
            dropped_spans: AtomicU64::new(0),
        });
        let worker = OtlpExportWorker {
            endpoint: endpoint.to_string(),
            service_name: config.service_name.clone(),
            headers: config.otlp_headers.clone(),
            batch_size: config.export_batch_size.max(1),
            export_interval: Duration::from_millis(config.export_interval_ms.max(100)),
            rx,
            exporter_alive,
        };
        (runtime, Some(worker))
    }

    #[inline]
    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    #[inline]
    pub(crate) fn sample_ratio(&self) -> f64 {
        self.sample_ratio
    }

    #[inline]
    pub(crate) fn has_exporter(&self) -> bool {
        self.sender.is_some() && self.exporter_alive.load(Ordering::Acquire)
    }

    /// 非阻塞投递已采样 Span；有界队列满时丢弃并递增计数，绝不阻塞数据面。
    pub(crate) fn record_span(&self, span: GatewaySpan) {
        let Some(ref sender) = self.sender else {
            return;
        };
        if let Err(err) = sender.try_send(span) {
            let dropped = self.dropped_spans.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped == 1 || dropped.is_multiple_of(1000) {
                log::warn!(
                    "OTLP 追踪队列已满或已关闭，已丢弃 Span（累计丢弃 {} 条）: {}",
                    dropped,
                    err
                );
            }
        }
    }
}

/// 后台批量 OTLP/HTTP JSON 导出器（由 `ControlPlaneService` 统一纳管生命周期）。
pub(crate) struct OtlpExportWorker {
    endpoint: String,
    service_name: String,
    headers: HashMap<String, String>,
    batch_size: usize,
    export_interval: Duration,
    rx: mpsc::Receiver<GatewaySpan>,
    exporter_alive: Arc<AtomicBool>,
}

impl OtlpExportWorker {
    /// 运行批量导出循环，收到停机信号时在总超时预算内刷出队列中剩余 Span 后退出。
    pub(crate) async fn run(mut self, shutdown: CancellationToken) {
        let client = match Client::builder().timeout(OTLP_REQUEST_TIMEOUT).build() {
            Ok(client) => client,
            Err(error) => {
                self.exporter_alive.store(false, Ordering::Release);
                log::error!("初始化 OTLP HTTP 客户端失败，链路导出已降级关闭: {}", error);
                return;
            }
        };
        log::info!(
            "OTLP 链路追踪导出器已启动 [endpoint={}, service={}, batch_size={}, interval={}ms]",
            self.endpoint,
            self.service_name,
            self.batch_size,
            self.export_interval.as_millis()
        );

        let mut batch = Vec::with_capacity(self.batch_size);
        let mut ticker = tokio::time::interval(self.export_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    self.exporter_alive.store(false, Ordering::Release);
                    let flush_fut = async {
                        while let Ok(span) = self.rx.try_recv() {
                            batch.push(span);
                            if batch.len() >= self.batch_size {
                                self.flush_batch(&client, &mut batch).await;
                            }
                        }
                        self.flush_batch(&client, &mut batch).await;
                    };
                    if tokio::time::timeout(OTLP_SHUTDOWN_FLUSH_TIMEOUT, flush_fut).await.is_err() {
                        log::warn!(
                            "OTLP 链路追踪停机收尾刷盘超出 {:?} 总预算，剩余 {} 条 Span 已放弃",
                            OTLP_SHUTDOWN_FLUSH_TIMEOUT,
                            batch.len()
                        );
                    } else {
                        log::info!("OTLP 链路追踪导出器已完成收尾刷盘并退出");
                    }
                    return;
                }
                maybe_span = self.rx.recv() => {
                    let Some(span) = maybe_span else {
                        self.exporter_alive.store(false, Ordering::Release);
                        self.flush_batch(&client, &mut batch).await;
                        return;
                    };
                    batch.push(span);
                    if batch.len() >= self.batch_size {
                        self.flush_batch(&client, &mut batch).await;
                    }
                }
                _ = ticker.tick() => {
                    if !batch.is_empty() {
                        self.flush_batch(&client, &mut batch).await;
                    }
                }
            }
        }
    }

    async fn flush_batch(&self, client: &Client, batch: &mut Vec<GatewaySpan>) {
        if batch.is_empty() {
            return;
        }
        let payload = build_otlp_payload(&self.service_name, batch);
        let mut req = client.post(&self.endpoint).json(&payload);
        batch.clear();
        for (name, value) in &self.headers {
            req = req.header(name, value);
        }
        match tokio::time::timeout(OTLP_REQUEST_TIMEOUT, req.send()).await {
            Ok(Ok(resp)) => {
                let status = resp.status();
                // 必须消费完 HTTP 响应体，保证 HTTP/1.1 Keep-Alive 连接可归还连接池复用
                let _ = resp.bytes().await;
                if !status.is_success() {
                    log::warn!(
                        "OTLP 链路追踪批量上报返回非成功状态 [endpoint={}, status={}]",
                        self.endpoint,
                        status
                    );
                }
            }
            Ok(Err(error)) => {
                log::warn!(
                    "OTLP 链路追踪批量上报失败 [endpoint={}]: {}",
                    self.endpoint,
                    error
                );
            }
            Err(_) => {
                log::warn!(
                    "OTLP 链路追踪批量上报超时 [endpoint={}, timeout={:?}]",
                    self.endpoint,
                    OTLP_REQUEST_TIMEOUT
                );
            }
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OtlpExportRequest<'a> {
    resource_spans: [OtlpResourceSpans<'a>; 1],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OtlpResourceSpans<'a> {
    resource: OtlpResource<'a>,
    scope_spans: [OtlpScopeSpans<'a>; 1],
}

#[derive(Serialize)]
struct OtlpResource<'a> {
    attributes: [OtlpKeyValue<'a>; 1],
}

#[derive(Serialize)]
struct OtlpScopeSpans<'a> {
    scope: OtlpScope<'a>,
    spans: Vec<OtlpSpan<'a>>,
}

#[derive(Serialize)]
struct OtlpScope<'a> {
    name: &'a str,
    version: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OtlpSpan<'a> {
    trace_id: String,
    span_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_span_id: Option<String>,
    name: String,
    /// OpenTelemetry `SPAN_KIND_SERVER = 2`
    kind: u8,
    start_time_unix_nano: String,
    end_time_unix_nano: String,
    attributes: Vec<OtlpKeyValue<'a>>,
    status: OtlpStatus,
}

#[derive(Serialize)]
struct OtlpStatus {
    /// `1 = OK`, `2 = ERROR`
    code: u8,
}

#[derive(Serialize)]
struct OtlpKeyValue<'a> {
    key: &'a str,
    value: OtlpAnyValue<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum OtlpAnyValue<'a> {
    StringValue(&'a str),
    IntValue(String),
}

fn build_otlp_payload<'a>(
    service_name: &'a str,
    spans: &'a [GatewaySpan],
) -> OtlpExportRequest<'a> {
    let otlp_spans = spans
        .iter()
        .map(|span| {
            let mut attributes = Vec::with_capacity(8);
            attributes.push(OtlpKeyValue {
                key: "http.request.method",
                value: OtlpAnyValue::StringValue(&span.method),
            });
            attributes.push(OtlpKeyValue {
                key: "url.path",
                value: OtlpAnyValue::StringValue(&span.path),
            });
            attributes.push(OtlpKeyValue {
                key: "http.response.status_code",
                value: OtlpAnyValue::IntValue(span.status_code.to_string()),
            });
            attributes.push(OtlpKeyValue {
                key: "galax.route.id",
                value: OtlpAnyValue::StringValue(&span.route_id),
            });
            attributes.push(OtlpKeyValue {
                key: "galax.upstream.service",
                value: OtlpAnyValue::StringValue(&span.upstream_service),
            });
            if let Some(ref peer) = span.upstream_peer {
                attributes.push(OtlpKeyValue {
                    key: "galax.upstream.peer",
                    value: OtlpAnyValue::StringValue(peer),
                });
            }
            if span.retry_count > 0 {
                attributes.push(OtlpKeyValue {
                    key: "galax.retry.count",
                    value: OtlpAnyValue::IntValue(span.retry_count.to_string()),
                });
            }
            if let Some(plugin) = span.short_circuit_plugin {
                attributes.push(OtlpKeyValue {
                    key: "galax.short_circuit.plugin",
                    value: OtlpAnyValue::StringValue(plugin),
                });
            }
            // 使用低基数 `METHOD route_id` 作为 Span Name，原始动态路径放在 `url.path` 属性，避免追踪后端基数爆炸
            OtlpSpan {
                trace_id: encode_hex_array::<16, 32>(&span.trace_id)
                    .as_str()
                    .to_string(),
                span_id: encode_hex_array::<8, 16>(&span.span_id)
                    .as_str()
                    .to_string(),
                parent_span_id: span
                    .parent_span_id
                    .as_ref()
                    .map(|id| encode_hex_array::<8, 16>(id).as_str().to_string()),
                name: format!("{} {}", span.method, span.route_id),
                kind: 2,
                start_time_unix_nano: span.start_time_unix_nano.to_string(),
                end_time_unix_nano: span.end_time_unix_nano.to_string(),
                attributes,
                status: OtlpStatus {
                    code: if span.status_code >= 500 { 2 } else { 1 },
                },
            }
        })
        .collect();

    OtlpExportRequest {
        resource_spans: [OtlpResourceSpans {
            resource: OtlpResource {
                attributes: [OtlpKeyValue {
                    key: "service.name",
                    value: OtlpAnyValue::StringValue(service_name),
                }],
            },
            scope_spans: [OtlpScopeSpans {
                scope: OtlpScope {
                    name: "galax-gateway",
                    version: env!("CARGO_PKG_VERSION"),
                },
                spans: otlp_spans,
            }],
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn otlp_payload_serializes_standard_json_schema() {
        let span = GatewaySpan {
            trace_id: [
                0x4b, 0xf9, 0x2f, 0x35, 0x77, 0xb3, 0x4d, 0xa6, 0xa3, 0xce, 0x92, 0x9d, 0x0e, 0x0e,
                0x47, 0x36,
            ],
            span_id: [0x00, 0xf0, 0x67, 0xaa, 0x0b, 0xa9, 0x02, 0xb7],
            parent_span_id: Some([0x11; 8]),
            start_time_unix_nano: 1_700_000_000_000_000_000,
            end_time_unix_nano: 1_700_000_000_010_000_000,
            method: "GET".to_string(),
            path: "/api/orders/12345".to_string(),
            status_code: 503,
            route_id: "orders-route".to_string(),
            upstream_service: "order-svc".to_string(),
            upstream_peer: Some("10.0.0.1:8080".to_string()),
            retry_count: 2,
            short_circuit_plugin: None,
        };
        let spans = [span];
        let payload = build_otlp_payload("galax-test", &spans);
        let value = serde_json::to_value(&payload).expect("OTLP JSON 应成功序列化");
        let exported = &value["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(exported["traceId"], "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(exported["spanId"], "00f067aa0ba902b7");
        assert_eq!(exported["parentSpanId"], "1111111111111111");
        assert_eq!(exported["name"], "GET orders-route");
        assert_eq!(exported["kind"], 2);
        assert_eq!(exported["status"]["code"], 2);
    }

    #[tokio::test]
    async fn otlp_worker_flushes_span_batch_over_http_on_shutdown() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定测试 OTLP 端口");
        let addr = listener.local_addr().expect("读取监听地址");
        let server_task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("接受 OTLP 上报连接");
            let mut buf = vec![0u8; 8192];
            let n = stream.read(&mut buf).await.expect("读取 OTLP 请求");
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await;
            String::from_utf8_lossy(&buf[..n]).to_string()
        });

        let cfg = TracingConfig {
            enabled: true,
            service_name: "galax-e2e".to_string(),
            sample_ratio: 1.0,
            otlp_endpoint: Some(format!("http://{addr}/v1/traces")),
            otlp_headers: HashMap::from([("X-Otlp-Key".to_string(), "secret".to_string())]),
            export_batch_size: 10,
            export_interval_ms: 5000,
            max_queue_size: 64,
        };
        let (runtime, worker) = TracingRuntime::from_config(&cfg);
        let worker = worker.expect("配置了 otlp_endpoint 应生成导出器");
        let shutdown = CancellationToken::new();
        let worker_handle = tokio::spawn(worker.run(shutdown.clone()));

        runtime.record_span(GatewaySpan {
            trace_id: [
                0x4b, 0xf9, 0x2f, 0x35, 0x77, 0xb3, 0x4d, 0xa6, 0xa3, 0xce, 0x92, 0x9d, 0x0e, 0x0e,
                0x47, 0x36,
            ],
            span_id: [0x00, 0xf0, 0x67, 0xaa, 0x0b, 0xa9, 0x02, 0xb7],
            parent_span_id: None,
            start_time_unix_nano: 100,
            end_time_unix_nano: 200,
            method: "GET".to_string(),
            path: "/ping".to_string(),
            status_code: 200,
            route_id: "ping".to_string(),
            upstream_service: "ping-svc".to_string(),
            upstream_peer: None,
            retry_count: 0,
            short_circuit_plugin: None,
        });
        shutdown.cancel();
        worker_handle.await.expect("导出器应平滑退出");

        let raw_request = server_task.await.expect("服务端应收到 OTLP 请求");
        assert!(raw_request.starts_with("POST /v1/traces HTTP/1.1"));
        assert!(
            raw_request
                .to_ascii_lowercase()
                .contains("x-otlp-key: secret")
        );
        assert!(raw_request.contains("4bf92f3577b34da6a3ce929d0e0e4736"));
        assert!(raw_request.contains("galax-e2e"));
    }
}
