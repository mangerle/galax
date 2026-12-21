# Galax HTTP-to-gRPC 转码设计文档

本文档阐述 Galax 原生 HTTP/JSON 到 gRPC 转码（Transcoding）引擎的架构定位、描述符加载与 `google.api.http` 解析、主路由树一等挂载机制、编解码内存预算、Unary 与 Server Streaming 转换以及控制台安全契约。

---

## 1. 设计目标与架构定位

许多内部微服务采用 gRPC + Protobuf 通信，但浏览器、移动端与第三方合作伙伴仍依赖 RESTful HTTP/JSON。Galax 通过独立库 [galax-grpc-transcode](../crates/galax-grpc-transcode) 与核心运行时 [grpc_transcode.rs](../crates/galax-core/src/grpc_transcode.rs)，在网关层直接完成 HTTP/JSON 与 gRPC Wire 协议的双向转码：

- **纯 Rust 动态反射，零 `protoc` 运行期依赖**：基于 `prost-reflect` 直接加载 `FileDescriptorSet`（`.pb`），无需为每个业务服务重新编译网关。
- **路由一等载荷，全面复用 L7 治理能力**：每条转码绑定在编译期展开为标准 `RouteDefinition` 注入主路由树，通过开放协议内核 `StreamCodecFactory` / `StreamCodecSession` 挂载转码会话。由此天然共享全部全局插件链（鉴权、限流、WAF、CORS、RequestId）、四级超时、负载均衡、`ServiceSlot` 与路由级 Prometheus 指标。
- **数据面零反射网络依赖**：gRPC Server Reflection 探测收归控制面（`galax-console`），拉取并递归组装为完整 `FileDescriptorSet` 后以 `inline_base64` 写入配置中心，保障数据面高并发转发与重启启动的确定性。

```mermaid
flowchart LR
    Client["HTTP/JSON 客户端"] --> Router["主路由树 (galax-router)"]
    Router --> Plugins["全局插件链 (鉴权 / 限流 / WAF / CORS)"]
    Plugins --> ReqCodec["请求转码 (BodyBufferCollector + 路径/Query/Body 合并)"]
    ReqCodec -->|"大于等于 64KiB 卸载 spawn_blocking"| FrameEnc["Protobuf 反射编码 + 5B gRPC 帧头"]
    FrameEnc -->|"POST /{full_method} (HTTP/2)"| Upstream["上游 gRPC 服务"]
    Upstream --> RespCodec["GrpcFrameDecoder (帧头预检 + BodyMemoryBudget)"]
    RespCodec -->|"Unary"| JsonOut["application/json 响应"]
    RespCodec -->|"Server Streaming"| SseOut["text/event-stream (SSE) 逐帧推送"]
```

---

## 2. 配置模型

动态配置声明在 `RuntimeConfig.grpc_transcode_services` 中（`crates/galax-model/src/grpc_transcode.rs`）：

```yaml
grpc_transcode_services:
  - id: "order-grpc"
    enabled: true
    upstream: "lb://order-grpc-svc"
    descriptor:
      type: "file"                  # 支持 file 或 inline_base64
      path: "./configs/order.pb"
    services:                       # 可选白名单；为空则暴露描述符内所有含 HTTP 绑定的服务
      - "demo.order.v1.OrderService"
    custom_bindings:                # 可选：手工补充或覆盖 google.api.http 绑定
      - full_method: "demo.order.v1.OrderService/GetOrder"
        http_method: "GET"
        path: "/v1/orders/{order_id}"
        response_body: "order"
    max_request_body_bytes: 4194304   # 默认 4 MiB，上限 64 MiB
    max_response_frame_bytes: 16777216 # 默认 16 MiB，上限 64 MiB
```

| 字段 | 类型 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- |
| `id` | `String` | 必填 | 转码服务唯一标识 |
| `enabled` | `bool` | `true` | 是否启用 |
| `upstream` | `String` | 必填 | 支持 `lb://service`、`http://host:port`、`https://host:port`，强制 HTTP/2 转发 |
| `descriptor` | `ProtoDescriptorSource` | 必填 | `file { path }`（磁盘 `.pb`）或 `inline_base64 { content }` |
| `services` | `Vec<String>` | `[]` | 全限定 Protobuf 服务名白名单 |
| `custom_bindings` | `Vec<GrpcHttpBindingOverride>` | `[]` | 手工覆盖或新增绑定（含 `full_method`、`http_method`、`path`、`body`、`response_body`） |
| `max_request_body_bytes` | `usize` | `4 MiB` | 单请求最大收集字节数（配置校验范围 `1..=64 MiB`） |
| `max_response_frame_bytes` | `usize` | `16 MiB` | 单响应帧配置上限（配置校验范围 `1..=64 MiB`；同步过滤器受 4 MiB 硬上限钳制） |

---

## 3. 描述符解析、路由模板与主路由树挂载

### 3.1 `google.api.http` 零分配 Wire 扫描

由于标准 `prost_types::MethodOptions` 会丢弃未知扩展字段，`crates/galax-grpc-transcode/src/descriptor.rs` 实现零分配 `LengthDelimitedIter`，直接扫描原始 `FileDescriptorSet` Wire 字节流，提取 `MethodOptions` 扩展号 `72_295_728`（`google.api.http`）：

- 支持 `get`、`put`、`post`、`delete`、`patch` HTTP 方法与 `body`、`response_body` 语义。
- 支持 `additional_bindings` 递归展开，最大递归深度受 `MAX_HTTP_RULE_DEPTH = 8` 限制防恶意构造。
- 描述符硬性体积上限 `MAX_DESCRIPTOR_BYTES = 16 MiB`：`file` 来源通过 `.take(MAX_DESCRIPTOR_BYTES + 1)` 限读，`inline_base64` 在解码前后双重校验长度防 OOM。

### 3.2 路径模板编译与参数解码

`crates/galax-grpc-transcode/src/matcher.rs` 支持完整 `google.api.http` 路径变量语法：
- 标量与嵌套字段：`{id}`、`{order.id}`；
- 多段通配与末尾通配：`{name=projects/*/orders/*}`、`{name=items/**}`；
- `to_router_pattern()` 将模板翻译为 `galax-router` 路由语法（如 `{order.id}` -> `{order_id}`，`{name=projects/*/orders/*}` -> `projects/{_p0}/orders/{_p1}`）；
- 路径参数使用 `percent_decode_preserving_plus` 解码，严格保留路径中的 `+` 号不被误转为空格。

### 3.3 主路由树展开与增量热更新

控制面监听 `ChangeMask::GRPC_TRANSCODE` 触发 `GrpcTranscodeRegistry::compile`，随后由 `build_grpc_transcode_routes()` 将每条有效绑定编译为标准路由注入主路由树：
- 合成路由 ID 格式：`{GRPC_ROUTE_ID_PREFIX}{service_id}:{http_method}:{path_template}`；
- 自动绑定 `GrpcStreamCodecFactory` 至 `CompiledRoute`，并复用 `ProxyEngine::resolve_compiled_upstream_peer(..., Some(UpstreamProtocol::Http2), false)` 强制以 HTTP/2 建连上游。

---

## 4. 编解码流程、内存预算与流式响应

### 4.1 请求侧（HTTP/JSON -> gRPC Wire 帧）

1. **有界内存收集**：通过 `BodyBufferCollector::with_budget(max_request_body_bytes, body_budget)` 接入全局 `galax_plugin::BodyMemoryBudget`（RAII 自动归还配额）：
   - 超过单请求上限 -> 短路返回 `413`（`PAYLOAD_TOO_LARGE`）；
   - 全局内存预算耗尽 -> 短路返回 `503`（`BODY_BUDGET_EXHAUSTED`）；
   - JSON/字段编码失败 -> 短路返回 `400`（`GRPC_TRANSCODE_ENCODE_FAILED`）。
2. **字段合并优先级**：`JSON Body`（`body: "*"` 映射至根对象，`body: "field"` 映射至指定子字段，`None` 忽略请求体） < `Query 参数` < `路径参数`（优先级最高），并按 Protobuf `Kind` 自动转换标量类型与点分嵌套路径。
3. **大请求体异步卸载**：收集后的请求体体积 `>= 64 KiB`（`GRPC_ENCODE_BLOCKING_THRESHOLD_BYTES`）时，自动经 `tokio::task::spawn_blocking` 卸载至阻塞线程池完成反射编码，避免阻塞 Pingora I/O 事件循环。
4. **上游头改写**：封装 5 字节 gRPC 帧头（`compressed=0` + 4B 大端长度）+ Protobuf 字节流，将请求改写为 `POST /{full_method}`、`content-type: application/grpc`、`te: trailers` 并移除 `content-length`。

### 4.2 响应侧（gRPC Wire 帧 -> JSON / SSE）

- **`GrpcFrameDecoder` 增量解帧**：支持跨 HTTP/2 数据帧的任意拆包与粘包；先校验 5 字节帧头长度再接纳负载，拒绝压缩帧（`compressed != 0` 报 `UnsupportedCompression`）；缓冲区清空且容量超过 `BUF_SHRINK_THRESHOLD`（`64 KiB`）时主动收缩；出错或 Unary 完帧后进入 `aborted` 终态立即释放内存。
- **同步过滤器硬上限与全局预算**：受 Pingora 0.9 同步 `response_body_filter` 约束，单帧实际解码上限钳制为 `min(max_response_frame_bytes, 4 MiB)`；解码期间通过 `BodyMemoryReservation` 增量向全局 `BodyMemoryBudget` 申请并在消费后收缩归还，预算耗尽时立即中止并返回错误（`code=8, http_status=503`）。
- **Unary 响应**：设置 `Content-Type: application/json; charset=utf-8`；未配置 `response_body` 裁剪时直写 JSON 字节跳过 `serde_json::Value` DOM，且禁用 64 位整数强制转字符串（`stringify_64_bit_integers(false)`）；空响应且 `grpc-status=0` 时在 Trailer 阶段补发 `{}`。
- **Server Streaming 响应**：调用 `ctx.lifecycle.mark_long_connection()` 豁免短连接读写超时，响应头设为 `Content-Type: text/event-stream; charset=utf-8`、`Cache-Control: no-cache`、`X-Accel-Buffering: no`，每条 Protobuf 消息输出为 `data: <json>\n\n`，流尾错误以 `event: error\ndata: <单行转义JSON>\n\n` 输出。

---

## 5. gRPC Status 与 HTTP 状态码映射

`crates/galax-grpc-transcode/src/codec.rs` 遵循 Google API 规范执行标准映射：

| gRPC Code | 名称 | HTTP 状态码 | gRPC Code | 名称 | HTTP 状态码 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `0` | `OK` | `200` | `9` | `FAILED_PRECONDITION` | `400` |
| `1` | `CANCELLED` | `499` | `10` | `ABORTED` | `409` |
| `2` | `UNKNOWN` | `500` | `11` | `OUT_OF_RANGE` | `400` |
| `3` | `INVALID_ARGUMENT` | `400` | `12` | `UNIMPLEMENTED` | `501` |
| `4` | `DEADLINE_EXCEEDED` | `504` | `13` | `INTERNAL` | `500` |
| `5` | `NOT_FOUND` | `404` | `14` | `UNAVAILABLE` | `503` |
| `6` | `ALREADY_EXISTS` | `409` | `15` | `DATA_LOSS` | `500` |
| `7` | `PERMISSION_DENIED` | `403` | `16` | `UNAUTHENTICATED` | `401` |
| `8` | `RESOURCE_EXHAUSTED` | `429` | 其他 | 未知 | `500` |

- **Trailers-Only 场景**：若响应头直接携带 `grpc-status`，在 `on_response_filter` 阶段直接改写 HTTP 状态码并记录协议状态。
- **常规 Trailers 场景**：在 `on_response_trailer_filter` 阶段解析 `grpc-status` 与百分号解码后的 `grpc-message`，写入 `ctx.plugin.set_protocol_status` 供访问日志记录（不覆写已发出的 HTTP 状态码），非 `0` 时追加 JSON 错误体或 SSE `event: error`。

---

## 6. 控制台管理与 gRPC Reflection 安全契约

独立管理端 `galax-console` 提供全生命周期转码管理 API（均挂在 `/api` 下）：

| 接口 | 权限要求 | 用途 |
| :--- | :--- | :--- |
| `GET / POST /api/grpc-transcode` | 已登录用户（`file` 来源限 Admin） | 查询列表 / 新增转码服务 |
| `PUT / DELETE /api/grpc-transcode/{id}` | 已登录用户（`file` 来源限 Admin） | 更新 / 删除转码服务 |
| `POST /api/grpc-transcode/inspect` | 已登录用户 | 解析描述符并预览全部 HTTP 绑定与方法签名 |
| `POST /api/grpc-transcode/reflect` | **仅管理员（`require_admin`）** | 连接上游 gRPC Server Reflection 拉取并打包 `FileDescriptorSet` |

安全与稳定性防护措施：
1. **Reflection 双版本回退**：优先探测 `/grpc.reflection.v1.ServerReflection/ServerReflectionInfo`，遇 `grpc-status=12` 或 HTTP 404 自动回退 `v1alpha`；自动过滤 `grpc.reflection.*` 与 `grpc.health.*`，递归补齐 `dependency`（上限 `MAX_REFLECTED_FILES = 256`、`MAX_DEPENDENCY_ROUNDS = 16`、单帧 `16 MiB`、建连 `5s`、单次请求 `10s`）。
2. **SSRF 与重定向防护**：Reflection 目标经 `validate_outbound_url` 校验，拦截非 HTTP(S) 协议、带凭证 URL 及云元数据地址（如 `169.254.169.254`）；全局单例 `reqwest::Client` 禁用重定向（`Policy::none()`）。
3. **文件来源 RBAC 隔离**：`ProtoDescriptorSource::File` 仅允许 `UserRole::Admin` 配置，普通用户返回 `403` 并引导使用 `inline_base64` 或 Reflection。
4. **异步卸载防阻塞**：创建、更新与预览时的描述符解析校验全部经 `tokio::task::spawn_blocking` 卸载执行。
