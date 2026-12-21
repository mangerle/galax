# Galax OTLP 分布式追踪与 W3C 上下文透传设计文档

本文档阐述 Galax 网关原生分布式追踪子系统（[tracing_ctx.rs](../crates/galax-core/src/observability/tracing_ctx.rs) 与 [otlp_exporter.rs](../crates/galax-core/src/observability/otlp_exporter.rs)）的设计原则、配置模型、W3C Trace Context 零分配解析与透传、Span 语义属性清单以及有界异步 OTLP/HTTP 批量导出机制。

---

## 1. 设计目标与轻量选型

在微服务调用链中，API 网关处于所有外部流量的最前端，负责创建根 Trace 或承接上游 Trace 上下文并向后端透传。Galax 没有引入庞大的 `opentelemetry-otlp` / `tonic` 依赖树，而是直接复用工作区现有的 `reqwest` 与 `serde_json` 实现轻量化原生追踪：

- **关闭即零开销**：`tracing.enabled: false`（默认）时，不初始化导出队列、不启动后台任务，热路径零额外计算与内存分配。
- **可独立于导出器运行**：当 `enabled: true` 但未配置 `otlp_endpoint` 时，网关仍完整执行 W3C `traceparent` / `tracestate` 解析、生成与上游透传，便于与日志系统联动而不产生外部网络依赖。
- **热路径零堆分配与非阻塞背压**：Trace ID、Span ID 与 `traceparent` 均在定长栈缓冲 `HexArray<N>` 中查表编码；Span 上报通过有界通道 `try_send()` 非阻塞投递，队列打满直接丢弃并计入告警指标，绝不拖慢业务转发。

```mermaid
flowchart LR
    Client["下游请求 (可选 traceparent / tracestate)"] --> Extract["handle_early_request_filter: TraceContext::extract_or_start"]
    Extract -->|"ParentBased 采样 + 栈上 HexArray 编码"| Forward["上游转发: 注入新 traceparent 并透传 tracestate"]
    Forward --> Upstream["上游微服务"]
    Upstream --> Logging["logging 阶段: TracingRuntime::record_span"]
    Logging -->|"有界 mpsc::try_send (满则丢弃)"| Worker["后台 OtlpExportWorker (批量/定时)"]
    Worker -->|"POST OTLP/HTTP JSON (5s 超时)"| Collector["OTel Collector / Jaeger / Tempo"]
```

---

## 2. 启动配置模型（`gateway.yaml`）

配置结构体为 `TracingConfig`（`crates/galax-model/src/tracing.rs`，`#[serde(deny_unknown_fields)]`），位于静态启动配置文件的 `tracing` 段：

```yaml
tracing:
  enabled: true
  service_name: "galax-gateway"
  sample_ratio: 0.1
  otlp_endpoint: "http://127.0.0.1:4318/v1/traces"
  otlp_headers:
    Authorization: "Bearer <OTLP_TOKEN>"
  export_batch_size: 128
  export_interval_ms: 5000
  max_queue_size: 2048
```

| YAML 字段 | 类型 | 默认值 | 校验规则与说明 |
| :--- | :--- | :--- | :--- |
| `enabled` | `bool` | `false` | 追踪总开关 |
| `service_name` | `String` | `"galax-gateway"` | 写入 OTLP `resource.attributes["service.name"]`，不可为空白 |
| `sample_ratio` | `f64` | `0.1` | 根请求采样率，须为有限浮点数且在 `0.0..=1.0` 之间 |
| `otlp_endpoint` | `Option<String>` | `None` | OTLP/HTTP JSON 接收地址（须以 `http://` 或 `https://` 开头）；为空时仅做 W3C 头透传 |
| `otlp_headers` | `HashMap<String, String>` | `{}` | 上报请求附加的自定义 HTTP 请求头（如鉴权令牌、租户头） |
| `export_batch_size` | `usize` | `128` | 单批最大上报 Span 数（范围 `1..=4096`） |
| `export_interval_ms` | `u64` | `5000` | 定时刷出间隔毫秒数（范围 `100..=60000`） |
| `max_queue_size` | `usize` | `2048` | 有界导出队列容量（范围 `64..=65536`） |

---

## 3. W3C Trace Context 解析、采样与透传

### 3.1 入口解析与严格校验

在代理最早入口 `handle_early_request_filter` 中调用 `TraceContext::extract_or_start` 解析 `traceparent` 与 `tracestate`：

- 严格遵循 **W3C Trace Context Level 1** 格式：`version(2hex)-trace_id(32hex)-parent_id(16hex)-flags(2hex)`。
- 仅接受小写十六进制字符；拒绝 `version == "ff"`、全零 `trace_id` 或全零 `parent_id`。
- `version == "00"` 严格要求 4 段；更高版本号按规范前向兼容尾部扩展段。

### 3.2 ParentBased 采样与零堆分配透传

- **命中合法上游 `traceparent`**：继承原 `trace_id`、`sampled = (flags & 0x01) != 0` 及原 `tracestate`，将上游 `parent_id` 记为当前 Span 的 `parentSpanId`，并生成新的 8 字节非零 `span_id`。
- **缺失或格式非法**：生成全新 16 字节非零 `trace_id` 与 8 字节非零 `span_id`（无 `parentSpanId`，清空 `tracestate`），按 `sample_ratio` 执行随机采样决策。
- **向上游转发（`proxy/executor.rs`）**：通过定长栈缓冲 `HexArray<55>` 零堆分配格式化 `00-<trace_id>-<span_id>-0{0|1}` 写入上游请求头 `traceparent`，并在存在 `tracestate` 时原样透传。

---

## 4. OTLP/HTTP JSON 协议与 Span 属性规范

导出器直接构造标准 **OTLP/HTTP JSON** 报文发送至 `POST {otlp_endpoint}`，天然兼容 OpenTelemetry Collector、Jaeger、Grafana Tempo、SkyWalking 等所有标准 OTLP 后端。

### 4.1 Resource 与 Scope 元信息

- `resource.attributes`：`service.name` = 配置的 `service_name`
- `scope`：`name = "galax-gateway"`，`version = env!("CARGO_PKG_VERSION")`

### 4.2 Span 结构与语义属性

| Span 字段 / 属性 | 类型 | 值与说明 |
| :--- | :--- | :--- |
| `name` | `String` | 低基数命名 `"{method} {route_id}"`（原始路径放属性中，防止监控基数爆炸） |
| `kind` | `int` | `2`（`SPAN_KIND_SERVER`） |
| `status.code` | `int` | `status_code >= 500` 时为 `2`（`ERROR`），其余为 `1`（`OK`） |
| `http.request.method` | `stringValue` | HTTP 请求方法 |
| `url.path` | `stringValue` | 请求路径 |
| `http.response.status_code` | `intValue` | 最终响应状态码 |
| `galax.route.id` | `stringValue` | 命中的路由 ID |
| `galax.upstream.service` | `stringValue` | 上游服务标识 |
| `galax.upstream.peer` | `stringValue` | 实际转发的上游节点地址（存在时写入） |
| `galax.retry.count` | `intValue` | 重试次数（仅 `retry_count > 0` 时写入） |
| `galax.short_circuit.plugin` | `stringValue` | 本地短路插件或模块名（仅短路时写入） |

---

## 5. 有界队列、批处理与优雅停机

1. **有界非阻塞投递**：`TracingRuntime` 内部维护容量为 `max_queue_size.max(64)` 的有界 `tokio::sync::mpsc::channel`。在 `proxy/logging.rs` 阶段仅对 `sampled == true` 的请求调用 `try_send()`。
2. **满队列丢弃与低频告警**：当后端采集器不可达导致队列打满时，直接丢弃新 Span 并原子递增 `dropped_spans` 计数器，在第 `1` 次以及每累计 `1000` 次丢弃时打印 `warn!` 日志，避免日志风暴与内存膨胀。
3. **后台批量导出与 Keep-Alive 复用**：`OtlpExportWorker` 由控制面 `CancellationToken` 统一纳管；满足 `batch.len() >= export_batch_size` 或到达 `export_interval_ms` 时触发批量 `POST`，单次请求超时 `OTLP_REQUEST_TIMEOUT = 5s`，并完整消费响应体以保障 HTTP 连接池 Keep-Alive 复用。
4. **停机排空**：收到停机取消信号后，Worker 在 `OTLP_SHUTDOWN_FLUSH_TIMEOUT = 10s` 总预算内尽量将队列中剩余 Span 刷出至采集器后优雅退出。

> 与实例级 Prometheus 指标、健康探针的配合说明请参阅 [observability_design.md](./observability_design.md)。
