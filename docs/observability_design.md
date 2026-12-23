# Galax 可观测性设计文档

本文档说明 Galax 网关的运维可观测性体系:健康检查端点、Prometheus 指标暴露,以及核心引擎的埋点采集机制。配置对应 `configs/gateway.yaml` 的 `observability` 段,类型定义见 `galax-config::startup::ObservabilityConfig`。

> 相关专题文档：W3C Trace Context 透传与轻量 OTLP/HTTP 分布式追踪导出请参阅 [OTLP 分布式追踪设计文档](./otlp_tracing_design.md)；基于 `/internal/tap` 的实时流量透视与微秒级耗时瀑布图请参阅 [实时流量透视（Tap）设计文档](./traffic_tap_design.md)。

---

## 1. 架构概述

Galax 复用 Pingora 内置的 `prometheus` 依赖与 `ServeHttp` 应用框架,以**独立管理端口**承载健康检查与指标暴露,实现管理面与数据面隔离:

| 组件 | 作用 |
| :--- | :--- |
| `GatewayMetrics`（实例级 `prometheus::Registry`） | 指标定义与实例级隔离注册，避免多实例/测试间共享全局可变状态 |
| `ObservabilityApp`(`galax::observability`) | 实现 Pingora `ServeHttp`,按路径分发 `/live` `/ready` `/health` `/metrics` |
| `/metrics` 聚合采集 | 在 `tokio::task::spawn_blocking` 中合并 `prometheus::gather()`（进程级与 Pingora 默认指标）+ `runtime.metric_families()` + `config_store.metric_families()` |
| `ProxyCtx` + `PluginCtx` 埋点字段 | 跨 `ProxyHttp` 阶段传递请求起始时间、状态码、短路标记与 `RouteMetricCache` 预绑定槽位等 |

**关键特性**:

- **管理面与数据面隔离**:管理端口独立于 `http.port` / `tls.port` / `console.port`,不在代理热路径增加路径判断,可通过网络策略限定仅 K8s 节点与监控系统可达。
- **实例级隔离与聚合暴露**:网关核心与配置存储各自持有独立 `Registry`,`/metrics` 在 `spawn_blocking` 中合并默认 `prometheus::gather()` 与实例级 `metric_families()`,避免阻塞异步工作线程。
- **核心引擎内建埋点**:指标采集写在 `ProxyHttp` 切面里,始终生效,不依赖用户挂载插件。

---

## 2. 管理端口与端点

管理端口由 `observability.port` 配置(默认 9000),必须与 `http.port` / `tls.port` / `console.port` 均不冲突。所有端点由 `ObservabilityApp` 统一分发:

| 端点 | 方法 | 语义 | 响应 |
| :--- | :--- | :--- | :--- |
| `/live` | GET | 进程存活,能响应即 200 | `200 ok` / `text/plain` |
| `/ready` | GET | 网关就绪(已成功应用配置) | `200 ready` / `503 not ready` |
| `/health` | GET | 综合健康快照 | `200` JSON |
| `/metrics` | GET | Prometheus 指标 | `200` Prometheus 文本格式 |
| `/internal/tap` | GET | 实时流量透视 SSE 流（需 `x-galax-node-token` 鉴权） | `200` `text/event-stream` |

### 2.1 `/health` JSON 结构

```json
{
  "live": true,
  "ready": true,
  "lifecycle": "ready",
  "version": "1.5.0",
  "route_count": 12,
  "rebuild_failures": 0,
  "applied_local_revision": 3
}
```

### 2.2 就绪判定

- `/live`:进程能响应即 200,不检查任何状态(K8s livenessProbe,失败才重启)。
- `/ready`:`Gateway` 内部 `ready: AtomicBool`,首次成功应用动态配置(`apply_dynamic`)或服务发现变更(`replace_discovered_services`)后置 true。`ready=false` 返回 503(K8s readinessProbe / startupProbe,失败则从负载均衡摘除)。
- **不做上游探活**:上游可达性是服务发现/LB 的职责(已有健康检查),网关 ready 只代表"自身已加载配置、可接受流量"。

---

## 3. 指标清单

所有指标以 `galax_` 为前缀,与 Pingora 自身指标(若存在)一同经 `/metrics` 暴露。

### 3.1 请求核心指标

| 指标 | 类型 | 标签 | 说明 |
| :--- | :--- | :--- | :--- |
| `galax_requests_total` | Counter | `route`, `method`, `status` | 请求总数(含短路与代理错误) |
| `galax_request_duration_seconds` | Histogram | `route`, `method` | 端到端耗时分布(秒)。**WebSocket 不记** |

Histogram 桶(定制,适配网关延迟分布):

```
[0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0]
```

### 3.2 错误与拦截指标

| 指标 | 类型 | 标签 | 说明 |
| :--- | :--- | :--- | :--- |
| `galax_upstream_errors_total` | Counter | `route`, `error_type` | 上游代理错误。`error_type`: `connect_upstream_failed`(502) / `upstream_timeout`(504) / `no_available_instance`(503) / `internal_error`(500) |
| `galax_route_match_failures_total` | Counter | 无 | 路由未命中(404) |
| `galax_plugin_short_circuits_total` | Counter | `route`, `plugin`, `status` | 插件短路拦截数 |

### 3.3 连接与运行时指标

| 指标 | 类型 | 标签 | 说明 |
| :--- | :--- | :--- | :--- |
| `galax_active_requests` | Gauge | 无 | 当前并发处理的请求数(in-flight)。`request_filter` +1,`logging` -1(有 `request_start` 守卫,防 gauge 变负) |
| `galax_ws_active_connections` | Gauge | 无 | 已升级的 WS 连接数。`response_filter` 收到 101 后 +1,`logging` -1(有 `has_incremented_ws_active` 守卫) |
| `galax_config_rebuild_failures` | Counter | 无 | 配置热更新重建失败累计次数(失败分支 `inc()`,与 `rebuild_fail_count` 并行原子递增) |
| `galax_routes_count` | Gauge | 无 | 当前生效路由总数,配置热更新成功后同步 |
| `galax_applied_local_revision` | Gauge | 无 | 当前数据面已应用的配置实例本地修订号 |
| `galax_upstream_connections_total` | Counter | `reused` | 上游连接建立与复用计数（`reused` 标识是否命中连接池复用） |

### 3.3.1 MCP 指标族

| 指标 | 类型 | 标签 | 说明 |
| :--- | :--- | :--- | :--- |
| `galax_mcp_requests_total` | Counter | `service`, `method`, `transport` | MCP 协议请求计数（含控制面、SSE 建连与 503 拒绝） |
| `galax_mcp_tool_calls_total` | Counter | `service`, `tool`, `status` | MCP `tools/call` 调用计数与状态分布 |
| `galax_mcp_tool_call_duration_seconds` | Histogram | `service`, `tool` | MCP 工具调用耗时分布（秒） |
| `galax_mcp_active_sessions` | Gauge | `transport` | 当前活跃 MCP 会话数（按传输模式统计） |

### 3.3.2 控制台实例级指标与 `/api/system/metrics` 采集契约

- **控制台实例级指标**：`ConsoleMetrics` 持有独立 `Registry`，包含 `galax_console_auth_fail_closed_total`（鉴权 fail-closed 拒绝计数）等控制台指标。
- **`/api/system/metrics` 采集机制**：采用异步采集 + **1 秒共享快照缓存**（`metrics_cache`），避免高频控制台轮询反复扫描指标树；针对高基数路由/维度标签执行 **Top-200 + `__other__` 折叠桶**收敛，防止前端图表与内存膨胀。

### 3.4 进程级指标(由 ProcessCollector 自动采集)

启用 `prometheus` crate 的 `process` feature 后,其 `DEFAULT_REGISTRY` 在 Linux 下会**自动注册** `ProcessCollector`(见 prometheus 0.13 `src/registry.rs` 的 `DEFAULT_REGISTRY` 定义),经 `/metrics` 暴露,无需也不可手动重复注册(否则 `AlreadyReg`):

| 指标 | 说明 |
| :--- | :--- |
| `process_resident_memory_bytes` | RSS 常驻内存(字节) |
| `process_cpu_seconds_total` | 累计 CPU 时间(秒),PromQL `rate()` 算使用率 |
| `process_open_fds` | 打开文件描述符数 |
| `process_max_fds` | FD 上限 |
| `process_virtual_memory_bytes` | 虚拟内存(字节) |
| `process_start_time_seconds` | 进程启动时间(算 uptime) |
| `process_threads` | OS 线程数 |

> 仅 Linux 平台可用(依赖 `/proc`);其他平台跳过,不影响网关运行。
> **"使用率"不由应用计算**:应用暴露绝对值,CPU 使用率用 `rate(process_cpu_seconds_total[1m])`,内存占比用 `process_resident_memory_bytes / node_memory_MemTotal_bytes`(后者由 node_exporter 提供)。

### 3.5 标签基数原则

- **受控标签**:`route`(配置定义,数量有限)、`method`(固定 ~7)、`status`(固定 ~50)、`error_type`(4)、`plugin`(内置 29 个)。
- **严禁做标签**:`path`、`client_ip`、`request_id`、`upstream_instance_ip`(高基数,会撑爆 Prometheus)。
- 404 / 未命中路由的 `route` 标签用 `"unmatched"` 占位。

---

## 4. 埋点位置与生命周期

埋点在 `galax-core` 的 `ProxyHttp` 切面完成,`ProxyCtx`（热路径状态与 `RouteMetricCache` 预绑定槽位）与 `PluginCtx`（插件上下文）协同携带跨阶段埋点状态:

```mermaid
graph TD
    RF[request_filter] -->|记录 start + active_requests+1| M1[埋点]
    RF -->|404 短路| M2[ROUTE_MATCH_FAILURES + REQUESTS status=404]
    RF -->|插件短路 itoa| M3[PLUGIN_SHORT_CIRCUITS + REQUESTS]
    RF -->|标记 is_websocket| Ctx[GatewayCtx]
    UP[upstream_peer] --> Ctx
    RF --> UP
    UP -->|失败| FTP[fail_to_proxy]
    FTP -->|UPSTREAM_ERRORS + upstream_status| M4[埋点]
    Resp[response_filter] -->|upstream_status + WS 101 则 ws_active+1| Ctx
    Log[logging 统一收口] -->|active_requests-1 守卫| M5[埋点]
    Log -->|ws_active-1 守卫| M5
    Log -->|非短路: REQUESTS itoa| M5
    Log -->|非 WS: REQUEST_DURATION| M5
    Engine[engine 失败分支] -->|CONFIG_REBUILD_FAILURES+1| M6[埋点]
```

### 4.1 `ProxyCtx` 与 `PluginCtx` 埋点字段

| 字段 | 归属与写入位置 | 用途 |
| :--- | :--- | :--- |
| `request_start: Option<Instant>` | `ProxyCtx` / `request_filter` 开头 | `logging` 计算端到端耗时 |
| `upstream_status: Option<u16>` | `ProxyCtx` / `response_filter` 或 `fail_to_proxy` | `logging` 提交 `REQUESTS` 的 status 标签 |
| `short_circuited: bool` | `ProxyCtx` / `request_filter` 短路分支 | `logging` 去重:短路请求已计过 `REQUESTS` |
| `is_websocket: bool` | `ProxyCtx` / `request_filter` 路由匹配后 | `logging` 决定是否记 `REQUEST_DURATION` |
| `has_incremented_ws_active: bool` | `ProxyCtx` / `response_filter` 收到 101 后 | `logging` 据此 dec `WS_ACTIVE_CONNECTIONS`,保证 inc/dec 精确配对 |
| `RouteMetricCache` 预绑定槽位 | 路由构建期预绑定，`ProxyCtx` 引用命中 | 热路径免哈希查表，直接递增对应路由的 Counter/Histogram 句柄 |

### 4.2 去重语义

`logging` 是 Pingora 保证的统一收口点(正常完成、短路、`fail_to_proxy` 均会调用):

- **短路请求**(404 / 插件短路 / 插件异常 500):在 `request_filter` 已计 `REQUESTS` 并置 `short_circuited=true`,`logging` 跳过 `REQUESTS` 计数,避免重复。
- **非短路请求**(正常代理 / `fail_to_proxy`):`logging` 统一计 `REQUESTS`,status 来自 `upstream_status`(无上游响应时记 `0`)。
- **Gauge 守卫**:`ACTIVE_REQUESTS.dec()` 与 `WS_ACTIVE_CONNECTIONS.dec()` 均有守卫(`request_start.is_some()` / `has_incremented_ws_active`),即使 Pingora 内置下游过滤器失败导致 `request_filter` 未执行但 `logging` 被调,gauge 也不会变负。
- **热路径零侵入**:`CONFIG_REBUILD_FAILURES` 在 `engine` 失败分支更新(非每请求);热路径通过 `RouteMetricCache` 预绑定指标槽位减少重复标签查找,`status` 标签用 `itoa` 栈格式化(零堆分配)。

---

## 5. 配置项

`observability` 段所有字段均带默认值,省略整个段时 `enabled = false`(不启用管理端口,向后兼容)。

| 字段 | 类型 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- |
| `enabled` | bool | `false` | 是否启用管理端口 |
| `host` | IpAddr | `0.0.0.0` | 监听主机地址；默认对外监听，仅需本机访问时显式配置 `127.0.0.1` |
| `port` | u16 | `9000` | 管理端口,必须与 `http.port` / `tls.port` / `console.port` 不同 |
| `metrics_path` | String | `/metrics` | Prometheus 指标路径 |
| `live_path` | String | `/live` | liveness 路径 |
| `ready_path` | String | `/ready` | readiness 路径 |
| `health_path` | String | `/health` | 健康快照路径 |

该配置为启动期一次性读取的静态配置,不支持运行时热更新,修改后需重启生效。`validate()` 会校验 `port != 0` 且与启用的 `http.port` / `tls.port` / `console.port` 两两不同。

---

## 6. K8s 探针对接

```yaml
livenessProbe:
  httpGet:
    path: /live
    port: 9000
  initialDelaySeconds: 10
  periodSeconds: 10
readinessProbe:
  httpGet:
    path: /ready
    port: 9000
  initialDelaySeconds: 5
  periodSeconds: 5
startupProbe:
  httpGet:
    path: /ready
    port: 9000
  failureThreshold: 30
  periodSeconds: 10
```

Prometheus 抓取配置:

```yaml
scrape_configs:
  - job_name: "galax"
    static_configs:
      - targets: ["<网关地址>:9000"]
    metrics_path: /metrics
```

---

## 7. 关键约束:prometheus 版本对齐

**最重要的一点**:网关直接依赖的 `prometheus` 版本**必须与 `pingora-core` 依赖的版本完全一致**(当前 0.13.4)。

`prometheus` crate 的全局静态 registry 是**按 crate 版本隔离**的:若网关引 `0.14` 或 `0.12`,会出现两个独立的全局 registry,自定义指标注册在网关的 registry,而 `prometheus::gather()` 收集的是 `pingora-core` 依赖版本的 registry,导致 `/metrics` 中只出现 Pingora 自身指标,自定义指标丢失。

因此 workspace `Cargo.toml` 中固定 `prometheus = "0.13"`,不可升不可降。

---

## 8. 设计决策

### 8.1 为什么用独立管理端口而非同端口拦截

- **安全**:管理端点(`/metrics` 暴露内部指标、`/health` 暴露就绪状态)不应被业务调用方访问。独立端口可通过 NetworkPolicy 限定仅 K8s 节点与监控系统可达;同端口意味着管理端点暴露在业务入口。
- **零侵入热路径**:同端口需在 `request_filter` 开头做路径判断,每个业务请求都付出开销;独立端口完全不影响代理热路径。
- **复用 Pingora 原生**:`/metrics` 直接调 `prometheus::gather()`,无需自写编码逻辑。
- 业界惯例:Envoy(admin 15000)、Kong(admin 8001)、APISIX 均采用管理端口独立。

### 8.2 为什么埋点是核心引擎内建而非插件

- 指标是运维基础设施,不是可选业务逻辑;用户忘挂插件就没指标不符合运维诉求。
- 插件 `logging` 钩子现已通过 `GatewayCtx` 拿到路由/状态码等结构化信息,但埋点还需在 `early_request_filter`(插件链之前)与 `fail_to_proxy`(错误路径)等插件钩子无法覆盖的切面执行,故内建于核心引擎。
- 埋点需跨 `request_filter` → `logging` 传递状态,天然适合放在 `GatewayCtx`,而非插件。
- 插件框架保持不动;后续若需"业务自定义指标",可单独扩展(本期不做)。

### 8.3 为什么 WebSocket 不记 duration

WebSocket 在 `logging` 阶段的 `elapsed` 是**连接时长**(可能数分钟至数小时),与 HTTP 请求耗时语义完全不同,混入 histogram 会严重扭曲延迟分布。WS 请求仅记 `galax_requests_total`(连接建立计数),不记 `galax_request_duration_seconds`。

---

## 9. 代码位置

| 位置 | 职责 |
| :--- | :--- |
| `crates/galax-core/src/metrics.rs` | 实例级 `GatewayMetrics`（独立 `Registry`）与 `RouteMetricCache` 预绑定槽位定义 |
| `crates/galax-core/src/proxy/context.rs` / `crates/galax-plugin/src/context.rs` | `ProxyCtx`（热路径埋点状态）与 `PluginCtx`（插件回调上下文） |
| `crates/galax-core/src/proxy/` | `ProxyHttp` 切面埋点实现 |
| `crates/galax-core/src/engine/mod.rs` | `Gateway` 生命周期、`is_ready` / `route_count` / `applied_local_revision` 与 `metric_families()` |
| `crates/galax-config/src/startup.rs` | `ObservabilityConfig` 配置定义与端口冲突校验 |
| `apps/galax/src/observability.rs` | `ObservabilityApp: ServeHttp`,端点分发与 `spawn_blocking` 聚合 `/metrics` |
| `apps/galax/src/lib.rs` | 管理端口 Service 装配 |

### 9.1 插件耗时与 PROXY protocol 拦截维度

- `galax_plugin_execution_duration_seconds{plugin, phase, outcome}`：直方图，覆盖 `request_filter`、`request_body_filter`、`response_filter`、`response_body_filter` 四个阶段与 `ok` / `short_circuit` / `error` 三种结果（严格低基数静态标签）。
- `galax_plugin_short_circuits_total{route, plugin, status}`：已记录 WAF / 限流 / 国密 / 鉴权等全部插件拦截计数。
- `galax_proxy_protocol_rejections_total{layer, reason}`：记录 HTTPS 与 L4 入站 PROXY protocol 拒绝次数（`layer`: `https` / `l4`；`reason`: `missing_peer` / `untrusted` / `parse_error`）。
- OTLP Tracing Span 已携带 `galax.short_circuit.plugin` 属性，可直接按拦截插件定位链路。
