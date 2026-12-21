# Galax 实时流量透视（Tap）设计文档

本文档阐述 Galax 实时流量透视（Traffic Tap）功能的架构设计、零开销开关、微秒级阶段耗时瀑布模型、敏感头脱敏、服务端过滤、背压与并发配额控制，以及控制台 SSE 流式交互链路。

---

## 1. 设计目标与架构定位

在网关排障与性能调优场景中，传统的访问日志存在落盘延迟、缺少细粒度插件耗时拆解、难以按临时条件实时抓包等痛点。Galax 在数据面 [tap.rs](../crates/galax-core/src/tap.rs)、共享协议层 [galax-common/src/tap.rs](../crates/galax-common/src/tap.rs) 以及管理端 `galax-console` 之间构建了端到端实时流量透视链路：

- **无订阅者绝对零开销**：数据面通过单个 `AtomicUsize` 追踪在线订阅数；当无活跃订阅者时，热路径仅执行一次 `Ordering::Relaxed` 原子读即短路，**不分配 `TapProfiler`、不调用 `Instant::now()`、不采集请求头**。
- **全链路微秒级瀑布图**：在单次请求生命周期内精准记录路由匹配、每个插件执行、上游新建 TCP/TLS 连接、上游首字节（TTFB）与端到端总耗时，直接在控制台绘制请求耗时瀑布图。
- **严格背压隔离与安全闭环**：数据面采用有界 `broadcast` 非阻塞广播，慢消费者自动跳帧绝不阻塞业务流量；内置敏感头脱敏、管理员 RBAC 鉴权、双层并发信号量与连接最大存活时长限制。

```mermaid
sequenceDiagram
    participant UI as 控制台浏览器 (EventSource)
    participant Console as galax-console (/api/traffic/tap)
    participant Obs as 数据面可观测端口 (/internal/tap)
    participant Hub as TapHub (broadcast 1024)
    participant Proxy as 数据面代理热路径

    UI->>Console: GET /api/traffic/tap?node_id=...&route=...
    Note over Console: 校验 Admin 权限 + 获取信号量 (上限 8)
    Console->>Obs: GET /internal/tap?... (x-galax-node-token)
    Note over Obs: 校验节点令牌 + 获取信号量 (上限 4)
    Obs->>Hub: subscribe() (active_subscribers + 1)
    Proxy->>Hub: has_subscribers() == true -> 启用 TapProfiler
    Proxy->>Hub: logging 阶段非阻塞 publish(TapEvent)
    Hub-->>Obs: 推送事件 (过滤 + 15s keepalive)
    Obs-->>Console: SSE 流式转发
    Console-->>UI: 实时渲染流量列表与耗时瀑布图
```

---

## 2. 数据模型与阶段耗时瀑布图

每个采样事件对应共享结构体 `TapEvent`（`crates/galax-common/src/tap.rs`，JSON 序列化采用 `camelCase` 扁平结构）：

| JSON 字段 | 类型 | 说明 |
| :--- | :--- | :--- |
| `timestampMs` | `u64` | 事件生成的 Unix 毫秒时间戳 |
| `requestId` | `String` | 对齐网关访问日志与 `RequestId` 插件的请求标识 |
| `method` / `uri` / `host` | `String` | 请求方法、经 `access_log_uri` 脱敏后的 URI 与 Host |
| `clientIp` | `String` | 客户端 IP |
| `routeId` | `String` | 命中的路由 ID（未命中时为 `"-"`） |
| `upstreamService` | `String` | 上游服务名或目标标识 |
| `upstreamPeer` | `Option<String>` | 实际转发的上游节点 `ip:port` |
| `status` | `u16` | 最终返回客户端的 HTTP 状态码 |
| `shortCircuitPlugin` | `Option<String>` | 若请求被本地短路，记录短路插件或模块名（如 `RateLimit`、`acme_http01`） |
| `routeMatchUs` | `u64` | 路由匹配耗时（微秒） |
| `plugins` | `Vec<TapPluginTiming>` | 按执行顺序记录每个插件的 `{ name, phase, durationUs }` |
| `upstreamConnectUs` | `Option<u64>` | 上游新建 TCP/TLS 连接耗时（微秒）；连接池复用或本地短路时为 `None` |
| `upstreamTtfbUs` | `Option<u64>` | 上游首字节响应头耗时 TTFB（微秒，仅记录首次） |
| `totalUs` | `u64` | 端到端总耗时（微秒） |
| `requestHeaders` | `Vec<(String, String)>` | 采集并脱敏后的请求头列表（最多前 `32` 个） |

### 敏感头自动脱敏

为避免实时抓包泄露业务凭据，`is_tap_sensitive_header` 对以下 13 类敏感请求头强制替换为 `"***"`（非 UTF-8 值统一替换为 `"<binary>"`）：
- `authorization`、`proxy-authorization`、`proxy-authenticate`、`www-authenticate`
- `cookie`、`set-cookie`
- `x-api-key`、`x-auth-token`、`x-access-token`、`x-csrf-token`、`x-xsrf-token`、`x-session-id`、`x-galax-node-token`

---

## 3. 数据面生命周期埋点

当 `TapHub::has_subscribers()` 返回 `true` 时，代理热路径按顺序在 `ColdCtx` 中记录耗时，无订阅者时全部跳过：

1. **请求入口（`proxy/filter.rs`）**：初始化 `TapProfiler`（`ctx.enable_tap_profiler()`）。
2. **路由匹配（`proxy/filter.rs`）**：通过 `tap_start_route_match` / `tap_finish_route_match` 记录 `routeMatchUs`。
3. **插件执行（`proxy/filter.rs`、`proxy/plugin_runner.rs`）**：在 `request_filter` 阶段逐插件调用 `record_plugin_timing` 记录每个插件的 `durationUs`。
4. **上游建连与首字节（`proxy/filter.rs`、`proxy/mod.rs`）**：
   - 拨号前标记建连起点（`tap_mark_upstream_connect_start`）；
   - `connected_to_upstream` 回调中区分是否连接池复用（`reused`），非复用连接计算 `upstreamConnectUs`，并锚定请求发出时间点；
   - `upstream_response_filter` 首次收到上游响应头时记录 `upstreamTtfbUs`。
5. **收尾广播（`proxy/logging.rs`）**：在 `logging` 阶段调用 `ctx.take_tap_profiler()` 零克隆取出采集器，组装脱敏后的 `TapEvent` 并调用 `TapHub::publish(event)` 非阻塞广播。

---

## 4. 服务端过滤、背压保护与并发限额

### 4.1 服务端多维过滤（`TapFilter`）

数据面节点 `/internal/tap` 支持以下 4 个查询参数（AND 逻辑组合），在节点本地完成过滤减少网络传输：

| 参数名 | 匹配规则 |
| :--- | :--- |
| `route` | 精确匹配 `routeId` |
| `method` | 忽略大小写匹配 HTTP 方法（如 `GET`、`POST`） |
| `status_min` | 匹配 `status >= status_min`（如 `500` 仅观察服务端错误） |
| `header` | 支持 `HeaderName`（头存在性）或 `HeaderName=Substr`（值子串包含），头名忽略大小写 |

### 4.2 背压与安全防护阈值

| 维度 | 限制值 / 机制 | 所在位置 |
| :--- | :--- | :--- |
| 广播通道容量 | `TAP_BROADCAST_CAPACITY = 1024`（有界 `tokio::sync::broadcast`） | `crates/galax-core/src/tap.rs` |
| 慢消费处理 | `RecvError::Lagged(_)` 自动跳过积压旧事件，绝不反压数据面 | `TapSubscription::recv` |
| 订阅计数回收 | `TapSubscription` 实现 RAII `Drop` 自动 `fetch_sub(1, AcqRel)` | `crates/galax-core/src/tap.rs` |
| 数据面端口鉴权 | `GET /internal/tap` 强制校验 `x-galax-node-token`（失败 `401`，非 GET 返回 `405`） | `apps/galax/src/observability.rs` |
| 单节点并发订阅上限 | `MAX_NODE_TAP_SUBSCRIBERS = 4`（超限返回 `429`） | `apps/galax/src/observability.rs` |
| 心跳与写超时 | 每 `15s` 发送 `: keepalive\n\n`；单帧写超时 `TAP_WRITE_TIMEOUT = 5s` | `apps/galax/src/observability.rs` |
| 单连接最大持续时长 | `TAP_MAX_DURATION = 30 分钟`，同时监听 `ShutdownWatch` 平滑退出 | `apps/galax/src/observability.rs` |
| 控制台鉴权与并发上限 | `GET /api/traffic/tap` 强制 `auth_middleware + require_admin`，全局信号量上限 `8`（超限 `429`），经 `PermitGuardedStream` 自动归还 | `apps/galax-console` |

---

## 5. 控制台节点路由与流式透传

实时流量透视采用**单节点直连 SSE 透传模式**（非多节点合并流），以保证单节点内事件时序与微秒瀑布数据的清晰度：

1. 浏览器通过 `EventSource` 请求 `GET /api/traffic/tap?node_id=<可选>&route=...&method=...&status_min=...&header=...`。
2. 控制台 `NodeRuntimeClient::open_tap_stream()` 将 `node_id` 解析为目标节点（若 `node_id` 为空则自动选取最近心跳的在线节点 `nodes[0]`）。
3. 控制台使用专用长连接流式客户端 `stream_client`（建连超时 `5s`、禁用重定向、无整请求超时，握手发送阶段设 `5s` 超时）连接目标节点的 `GET /internal/tap`，附带 `Accept: text/event-stream` 与 `x-galax-node-token`。
4. 节点返回非 2xx 时最多读取 `4 KiB` 错误预览；建连成功后将 `bytes_stream()` 包装于 `PermitGuardedStream` 原样流式转发至浏览器（`Content-Type: text/event-stream; charset=utf-8`、`Cache-Control: no-cache`、`X-Accel-Buffering: no`）。
