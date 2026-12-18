# MCP (Model Context Protocol) 模块设计与重构文档 (v2.2 生产级精细化终极版)

## 1. 背景与重构动机

当前 `galax` 的 MCP 实现虽然已具备 Streamable HTTP 与 SSE 传输功能，但在代码架构与模块设计层面存在以下明显痛点：

1. **核心代理钩子强耦合**：`crates/galax-core/src/lib.rs` 中的 Pingora `ProxyHttp` 钩子（`request_filter` / `upstream_peer` / `upstream_request_filter` / `request_body_filter` / `response_filter` / `response_body_filter` / `fail_to_proxy`）充斥着大量 `if let Some(mcp)` 条件分支（代码量达 650+ 行，涉及 10 处 `ctx.mcp` 条件分支、3 处 `UpstreamTarget::Mcp` 匹配及 7 个专属处理函数），严重违背了单一职责原则 (SRP) 和开闭原则 (OCP)。
2. **上下文强耦合与跨 Crate 侵入**：`GatewayCtx`（定义于 `crates/galax-plugin/src/context.rs`）直接挂载了包含 12+ 字段的 `pub mcp: Option<McpCtx>`，破坏了插件层的独立性，且导致所有普通 HTTP 请求均需传送该结构体。
3. **路由分发逻辑撕裂**：`__mcp_servers__` 路由在 matchit 树中通过 `{*path}` 通配符挂载，但由于 matchit 通配符无法匹配 `/mcp-servers` 与 `/mcp-servers/` 根端点，导致在 `request_filter` 中必须书写二次补漏逻辑；同时 `handle_mcp_request` 内部又进行了二次手工分发。
4. **重复造协议轮子**：`galax-mcp` 中手写维护了 `jsonrpc.rs`、`protocol.rs`、`tools.rs` 等格式定义，未接入 Rust 官方 SDK `rmcp`（`modelcontextprotocol/rust-sdk`）。
5. **架构约束澄清（全量缓冲与协议局限）**：JSON-RPC-over-HTTP 转换要求在网关侧解析完整 JSON-RPC 信封并封装 `CallToolResult`。现状下请求侧全量读取缺乏上限守卫，响应侧缓冲超过 16MB 截断。本次重构定位为**架构解耦与协议标准化**，保留必要的全量缓冲（并增加请求/响应双侧安全上限），分块流式传输列为 Future Work。

---

## 2. 整体架构与双传输模式设计

```
                                +---------------------------------------+
                                |           Downstream Client           |
                                +---------------------------------------+
                                                    |
                                                    v
                                +---------------------------------------+
                                |       galax-router 统一路由匹配       |
                                +---------------------------------------+
                                                    |
                      +-----------------------------+-----------------------------+
                      |                                                           |
  [传输模式 A: Streamable HTTP]                                       [传输模式 B: SSE Transport]
  - POST /mcp-servers/{service}                                     - GET  /mcp-servers/{service}/sse
  - POST /mcp-servers (聚合入口)                                    - POST /mcp-servers/{service}/messages?session_id=x
  - 支持 Mcp-Session-Id 报头                                        - 支持 GET URL Query ?token= 鉴权
                      |                                                           |
                      v                                                           v
   +---------------------------------------+                   +---------------------------------------+
   |   Streamable Handler                  |                   |   SSE Transport Handler               |
   | - 前置插件链校验 (Jwt 鉴权/Cors/限流) |                   | - 前置插件链校验 (Jwt 鉴权/Cors/限流) |
   | - 控制面: 同步回 200 JSON-RPC Response  |                   | - GET: 建立 SSE 长连接，推 endpoint   |
   | - 数据面: 同步转发并回填 200 Body      |                   | - POST: 回 202，异步推送结果到 SSE 流 |
   +---------------------------------------+                   +---------------------------------------+
                      |                                                           |
                      +-----------------------------+-----------------------------+
                                                    |
                                                    v
                                +---------------------------------------+
                                |    McpProtocolAdapter 协议适配层      |
                                |  - 结合 rmcp::model 模型库            |
                                |  - OpenAPI -> rmcp::model::Tool 映射  |
                                |  - 工具名 ^[a-zA-Z0-9_-]{1,64}$ 净化  |
                                |  - 单服务与聚合入口工具反查路由       |
                                |  - tools/call 请求与响应双向转换      |
                                +---------------------------------------+
                                                    |
                                                    v
                                +---------------------------------------+
                                |      Pingora Upstream HTTP Proxy      |
                                +---------------------------------------+
```

---

## 3. 27 个关键细节点与微观设计规范

### 3.1 插件治理链的前置拦截与 Body 防护说明
*   **前置拦截**：所有 MCP 请求（无论控制面还是数据面）在 `request_filter` 阶段必须完整执行全局与路由挂载的前置插件链。插件注册名必须精确对齐（如 Jwt 鉴权插件为 `"Jwt"`，跨域插件为 `"Cors"`）。
*   **CORS 预检**：`OPTIONS` 预检请求由 `Cors` 插件拦截并返回 200/204，携带 `Access-Control-Allow-*` 报头。
*   **Body 级防护**：由于 MCP 请求短路/数据面转换发生于 `request_filter`，跳过了后续 `request_body_filter` 插件，因此 **MCP 适配层内部必须自行承担 Body 尺寸拦截**（默认请求上限 10MB，响应上限 16MB）。

### 3.2 聚合入口工具命名净化与唯一反查机制
*   **命名规范净化**：MCP 规范严格要求工具名匹配 `^[a-zA-Z0-9_-]{1,64}$`。从 OpenAPI `operationId` 生成工具名时，必须自动将非法字符（如 `.`、中文、空格）替换为 `_`，并做 64 字符截断。
*   **服务 ID 校验与管理端契约**：`mcp_service.id` 必须非空、不得为保留字 `sse` / `messages`、严禁包含下划线 `_` 与路径危险字符（如 `/`、`\`、`..` 等），防止与聚合前缀 `{service_id}_` 或端点路径产生解析歧义；控制台前端进一步限制格式为 `/^[A-Za-z0-9-]{1,63}$/`。管理端 `POST /api/mcp/services` 创建成功返回 `201 Created`；涉及宿主机路径访问的 `Local` OpenAPI 源仅允许 `admin` 角色配置。
*   **反查算法**：聚合入口收到 `tools/call` 的 `name: "petstore_getPetById"` 时，通过最长匹配或精确服务 Map 反查剥离前缀 `petstore_`，精准定位目标服务与上游 `upstream_service`。

### 3.3 `OpenapiLocation::Inline` 在存储层、后端与 Web 控制台的完整适配
*   **配置层 (`galax-model`)**：
    ```rust
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(tag = "type", rename_all = "lowercase")]
    pub enum OpenapiLocation {
        Local { path: String },
        Remote { url: String, #[serde(default = "default_refresh_interval")] refresh_interval: u64 },
        Inline { content: String }, // 内联模式
    }
    ```
*   **存储与校验**：MySQL 后端采用单表版本化 JSON 快照 `config_snapshots`（`crates/galax-config/src/store/mysql/mod.rs`）统一持久化动态配置（含 `OpenapiLocation::Inline`）。配置校验函数 `validate_mcp_entity` 显式校验 `Inline` 内容不得超过 **8MB**。
*   **Web 控制台前端 (`McpFormDrawer.vue`)**：单选框增加 `"inline"` (内联文本) 选项，并提供支持 JSON/YAML 格式的文本编辑框。

### 3.4 官方 `rmcp` 协议版本协商与 Notification 规范合规
*   **协议版本协商**：在 `initialize` 请求中提取客户端 `protocolVersion`。服务端声明支持 `2024-11-05` 及 `2025-03-26` 等规范，若客户端版本兼容则返回客户端版本，否则返回 `rmcp::model::LATEST_PROTOCOL_VERSION`。
*   **Notification 零回包要求**：根据 JSON-RPC 2.0 规范，**没有 `id` 字段的请求（Notification，如 `notifications/initialized`、未知 notification）服务端绝不返回任何 JSON-RPC Response**，直接回应 HTTP 202 Accepted，禁止返回 `METHOD_NOT_FOUND` 错误。

### 3.5 异步拉取与 Blocking 解析隔离覆盖
*   远程 OpenAPI 拉取直接走异步 `reqwest`（`openapi::fetch_remote_openapi().await`），不在工作线程中执行同步网络请求；仅 CPU/阻塞敏感的 OpenAPI 解析逻辑放入 `tokio::task::spawn_blocking`。
*   全面覆盖三种场景：1) 启动加载；2) `McpRefreshService` 5s 轮询热更新；3) `replace_discovered_services` 触发的异步重建。

### 3.6 SSE 运行时不变量与 RAII Guard 资源清理
*   **运行时不变量**：
    - 心跳间隔：`SSE_PING_INTERVAL = 15s`
    - 空闲超时：`SSE_IDLE_TIMEOUT = 1800s` (30 分钟)
    - 会话上限：`MAX_SSE_SESSIONS = 10000`（超限返回 HTTP 503）
    - 通道容量：入站/出站 channel 容量均为 256；per-session forwarder 任务确保事件顺序；`try_send` 满时丢帧并记录 `warn` 日志。
*   **RAII 物理清理**：`SseSessionGuard` 在 Drop 时自动将 `session_id` 从 `SessionRegistry` 移除，并递减 `MCP_ACTIVE_SESSIONS` 指标。
*   **热重载与删除驱逐**：当 MCP 服务被删除或停用时，`SessionRegistry` 主动向关联会话推送 error 事件并关闭 SSE 连接。

### 3.7 JSON-RPC Request ID 精准回填
*   `McpProtocolState` 保存原始 `request_id: Option<rmcp::model::RequestId>`。
*   无论是在控制面短路、数据面转发成功，还是发生 502/503/ Body 截断/参数非法等异常，成功或错误响应均必须回填原始 `id`。

### 3.8 HTTP 报头洗净规范 (Header Hygiene)
*   **上游请求**：改写后的请求体带有固定长度时，显式设置 `Content-Length: <len>` 并**强制移除 `Transfer-Encoding`**。
*   **下游响应**：响应转换为 JSON-RPC 后，**强制移除上游原始 `Content-Length`**，设置为 `Transfer-Encoding: chunked`（Streamable 模式）或正确回填 202/200 报头（SSE 模式）。

### 3.9 Upstream 裸服务名剥离与 LB 匹配
*   `strip_upstream_prefix`（`crates/galax-model/src/mcp.rs`）依次剥离 `lb://` -> `lbs://` -> 裸名三种形态，确保 LB 负载均衡器能够精准寻址后端服务节点。

### 3.10 Prometheus 可观测性指标与打点补全
*   继承现存全套指标，并补齐打点盲区：
    - `MCP_REQUESTS`: 标签 `[service, method, transport]`（增加 SSE 建连与 503 拒绝打点）
    - `MCP_TOOL_CALLS`: 标签 `[service, tool, status]`（补齐 dispatch 阶段失败及 502/503 失败打点）
    - `MCP_TOOL_CALL_DURATION`: 标签 `[service, tool]`
    - `MCP_ACTIVE_SESSIONS`: 标签 `[transport]`

### 3.11 动态配置热重载与独立刷新路径
*   **路由树重构**：`ConfigEvent::McpServiceUpserted` 和 `McpServiceDeleted` 触发 `RouteRegistry` 自动刷新 matchit 树。
*   **工具表独立刷新**：`McpRefreshService` 5s 定时轮询拉取远程 OpenAPI，通过 `ArcSwap::rcu` 无缝原子更新 `McpRegistry` 中的工具表，无需重建路由树。
*   **路径冲突说明**：当前校验层未强制拦截普通路由与 `/mcp-servers` 前缀重叠的配置；MCP 聚合路由与普通路由按 `order` 竞争匹配，部署时应避免普通路由占用 MCP 前缀路径。

### 3.12 双侧 Buffer 上限与截断替换策略
*   **请求侧**：读取 JSON-RPC body 累计达到 10MB 时触发熔断，回应 `-32600` 请求体过大错误。
*   **响应侧**：上游响应达到 16MB 时触发截断，**将整条 `result` 替换为 `isError: true`** 的单文本 Content，明确说明 `"[上游响应超过缓冲上限 (16777216 字节), 已截断]"`。

### 3.13 Streamable HTTP GET/DELETE 与 `Mcp-Session-Id` 会话头规范
*   **GET 行为**：Streamable HTTP 端点收到的 GET 请求返回 HTTP 405 Method Not Allowed（引导使用 SSE 端点进行 GET 建连）。
*   **会话管理**：支持 HTTP 报头 `Mcp-Session-Id` 与 Query 参数 `?session_id=` 双机制解析，优先从 Header 提取。

### 3.14 Accept 报头严格校验
*   Streamable HTTP 接口校验客户端 `Accept` 报头，必须包含 `application/json` 或 `text/event-stream`，否则回应 HTTP 406 Not Acceptable。

### 3.15 JSON-RPC Batch 显式拒绝策略
*   保持安全策略，若检测到请求体为 JSON 数组 `[` 开头，明确回应 `-32600` 错误 `"暂不支持批量 JSON-RPC 请求"`。

### 3.16 `tools/list` Cursor 分页支持
*   解析 `tools/list` 的 `params.cursor` 参数。聚合场景下若工具数超过 100 个，自动分页并回填 `nextCursor` 字段。

### 3.17 Capabilities 完整声明
*   在 `initialize` 响应中，声明 `capabilities: { tools: { listChanged: true } }`，与内部实现保持完全一致。

### 3.18 SSRF 安全防护
*   配置远程 OpenAPI URL 时，`load_openapi_content` 校验 URL 目标 IP 严禁为私有网段（10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 127.0.0.1）或云厂商元数据地址（169.254.169.254）。

### 3.19 `session_id` 敏感度与浏览器 SSE GET 鉴权
*   日志中隐藏 `session_id` 敏感情报。针对 `EventSource` 无法设置 Authorization 报头的浏览器场景，SSE GET 端点额外允许通过 URL Query `?token=xxx` 传递凭证，由 `Jwt` 插件统一解析验证。

### 3.20 顶层非 Object 的 RequestBody 兼容转换
*   若 OpenAPI `requestBody` 顶层 Schema 为非 Object 类型（如 Array 或 Primitive），将其统一包装为名称为 `body` 的入参字段，保证数据透传无损。

### 3.21 上下文分层解耦设计与 `ProxyCtx` / `ColdCtx` 模型
*   当前运行时上下文已拆分为热路径 `ProxyCtx`（`galax-core`）与插件上下文 `PluginCtx`（`galax-plugin`，无 `GatewayCtx`，且 `PluginCtx` 不包含 `protocol_state` 字段），彻底隔离插件层与 MCP 协议细节。
*   MCP 请求状态挂载在 `ProxyCtx` 的按需冷路径结构 `ColdCtx` 中，避免普通 HTTP 请求承担 MCP 状态字段的内存开销：
    ```rust
    // ProxyCtx 仅在需要冷路径能力时按需分配 ColdCtx
    pub struct ColdCtx {
        pub mcp_ctx: Option<McpCtx>,
        pub mcp_dispatch: Option<McpDispatch>,
        // ... 其余冷路径字段
    }
    ```
*   `McpCtx` 与 `McpDispatch` 承载单次请求的 `service_name`、`session_id`、`request_id`、`invoked_tool`、`upstream_service`、重写后的请求/响应缓冲与传输模式等状态，由 `crates/galax-core/src/mcp/` 统一读写。

### 3.22 `McpServiceRuntime` 高性能检索重构与控制台兼容
*   重构 `McpServiceRuntime` 结构体，优化工具查找复杂度从 $O(N)$ 到 $O(1)$：
    ```rust
    pub struct McpServiceRuntime {
        pub id: String,
        pub enabled: bool,
        pub upstream: Option<String>,
        /// 暴露给 MCP tools/list 和控制台的协议模型 (rmcp::model::Tool)
        pub protocol_tools: Vec<Arc<rmcp::model::Tool>>,
        /// 内部 tools/call 转发使用的元数据表 (以净化后的 tool_name 为 key)
        pub meta_map: HashMap<String, Arc<McpRouteMetaInfo>>,
    }
    ```

### 3.23 `request_body_filter` 钩子中的请求体替换机制
*   在 Pingora 的 `request_body_filter` 钩子中，当为 MCP 数据面转发模式时：
    *   在首个 chunk 到达时，提取 `state.rewritten_body.take()` 替换原始下游 JSON-RPC 请求体传给上游。
    *   后续 chunk 赋为 `None`，实现流式上游请求体的精准替换。

---

## 4. 数据面 `tools/call` 双向转换与 OpenAPI 双重映射

### 4.0 OpenAPI 规范的双重产物映射 (Dual Artifact Mapping)

解析 OpenAPI 规范时，针对每个合法 Operation，并行生成两个目标对象：
1. **`rmcp::model::Tool`**：包含净化后的 `name`、`description` 及符合标准的 `input_schema`，用于 MCP `tools/list` 响应及控制台前端展示。
2. **`McpRouteMetaInfo`**：包含参数在 HTTP 中的精准位置（Path / Query / Header / Body），用于网关 `tools/call` 数据面请求组装。

### 4.1 请求转换逻辑 (`tools/call` -> Upstream HTTP)

读取 `CallToolRequestParams.arguments` 并结合工具绑定的 `McpRouteMetaInfo`：

1. **Path 占位符替换**：例如 `/pets/{petId}`，替换为对应参数值 `/pets/123`。
2. **Query 参数追加**：将位置为 `Query` 的参数追加到 URI 查询字符串。
3. **Header 参数注入**：将位置为 `Header` 的参数提取并写入 `upstream_request_headers`。
4. **Body 组装**：若 HTTP Method 为 `POST`/`PUT`/`PATCH`/`DELETE`，将 Body 字段序列化为 JSON Bytes，并设置 `Content-Type: application/json` 和对应 `Content-Length`。在 `request_body_filter` 钩子中提取 `state.rewritten_body.take()` 替换请求体。

### 4.2 响应转换逻辑 (Upstream HTTP -> `tools/call` Result)

1. **状态码映射**：非 `2xx`（包含 3xx/4xx/5xx）统一映射为 `isError: true`。
2. **Body 内容转换 (接入 `rmcp::model`)**：
   - 文本格式（JSON/Text/XML） -> `rmcp::model::Content::text(body_str)`
   - 图片格式（Image/PNG, Image/JPEG） -> `rmcp::model::Content::image(base64_str, mime_type)`（rmcp 化后新增原生图片支持）
   - 其他二进制 -> 转换为 Base64 文本描述。
3. **截断响应**：超出 16MB 时替换为 `isError: true` 错误文本 Content。

---

## 5. 完整目录结构与模块归属映射 (Target Directory Structure)

```
galax/
├── docs/                          # 项目架构与设计文档目录
│   └── mcp_design.md              # 【新增】MCP 模块设计与重构文档
│
├── apps/
│   └── galax-console/             # 控制台模块
│       └── frontend/src/views/mcp/
│           └── components/McpFormDrawer.vue # 适配 Inline 模式 (增加文本编辑框)
│
└── crates/
    ├── galax-model/               # 领域模型与配置契约
    │   └── src/
    │       ├── config.rs          # 扩充 OpenapiLocation::Inline { content: String }
    │       └── mcp.rs             # 纯常量、SseEndpointMode、strip_upstream_prefix
    │
    ├── galax-config/              # 配置与 MySQL 持久化层
    │   └── src/store/mysql/mod.rs # 单表 config_snapshots JSON 快照持久化
    │
    ├── galax-plugin/              # 插件接口层
    │   └── src/context.rs         # PluginCtx（纯插件上下文，无 MCP 字段与 protocol_state）
    │
    ├── galax-mcp/                 # 纯协议与元数据层 (依赖 rmcp)
    │   ├── Cargo.toml             # 引入 rmcp::model
    │   ├── src/
    │   │   ├── lib.rs             # re-export rmcp::model 与内部 API
    │   │   ├── dispatcher.rs      # JSON-RPC 方法分发 (MethodDispatcher, DispatchOutcome)
    │   │   ├── openapi/           # 异步 reqwest 拉取与 OpenAPI -> rmcp::model::Tool 映射/净化
    │   │   ├── protocol.rs        # 端点路径匹配 (match_endpoint, match_endpoint_custom)
    │   │   ├── request_builder.rs # tools/call -> HTTP Request 转换
    │   │   ├── response_builder.rs # HTTP Response -> rmcp::model::CallToolResult 转换
    │   │   ├── service.rs         # McpRegistry (基于 rmcp::model::Tool，支持聚合反查)
    │   │   ├── session.rs         # SessionRegistry (SseEvent, per-session forwarder)
    │   │   ├── tools.rs           # McpRouteMetaInfo, ParamLocation, ParamMapping
    │   │   └── transport/
    │   │       ├── mod.rs
    │   │       └── sse.rs         # build_message_endpoint (Merged/Separated 模式)
    │   └── tests/                 # 单元与集成测试集
    │
    └── galax-core/                # 网关运行时层
        ├── src/
        │   ├── mcp/               # 【MCP 适配层】
        │   │   ├── mod.rs         # McpProtocolAdapter 统一入口
        │   │   ├── control/       # McpControlPlane (控制面短路与 SSE GET 握手)
        │   │   ├── data.rs        # McpDataPlane (tools/call 转换与 Request ID 追踪)
        │   │   └── session.rs     # McpSessionHandler / SseSessionGuard (会话处理与 RAII 清理)
        │   ├── engine/            # 网关状态构建与 MCP 路由注册、异步拉取 + spawn_blocking 解析
        │   ├── metrics.rs         # 实例级 GatewayMetrics 注册全套 MCP Prometheus 指标
        │   └── lib.rs             # ProxyHttp 代理驱动与 ProxyCtx / ColdCtx 分层上下文
```

---

## 6. 四阶段演进路线图 (Phased Execution Plan)

### Phase 1: 基础类型扩展、`rmcp` 接入与 `galax-mcp` 重构
- 扩充 `OpenapiLocation::Inline`，同步更新 `galax-model`、`galax-config` MySQL 字段与 8MB 限制校验；更新控制台 Vue 组件 `McpFormDrawer.vue` 适配内联输入。
- `galax-mcp` 引入 `rmcp` 依赖，重构 `openapi.rs`（生成 `rmcp::model::Tool` 与 `McpRouteMetaInfo` 双产物、增加名称净化与非 object body 适配）。
- 重构 `service.rs` 中的 `McpServiceRuntime` 实现 $O(1)$ 工具检索与双持存储。
- 重构 `response_builder.rs` 使用 `rmcp::model::CallToolResult`（支持原生 `Content::Image`）。
- 迁移现存 43 个内联单测至 `galax-mcp` 模块。

### Phase 2: 控制面与传输层抽离
- 新建 `crates/galax-core/src/mcp/` 适配层目录。
- 实现 `McpControlPlane` 与 `SseSessionGuard`，对齐 SSE 运行时所有不变量。
- 规范前置插件链（`request_filter` 阶段）拦截与跨域 `Cors` 响应。

### Phase 3: 数据面抽取与标准路由对齐
- 实现 `McpDataPlane`（`tools/call` 双向 Transformer、Request ID 追踪与双侧 Body 尺寸守卫）。
- 实现 `request_body_filter` 钩子中对 `rewritten_body.take()` 的精准替换。
- 在 `engine.rs` 中完整注册 MCP 端点，并将所有的远程 OpenAPI 拉取统一包裹在 `spawn_blocking` 中。

### Phase 4: `GatewayCtx` 解耦与 `lib.rs` 瘦身
- 修改 `crates/galax-plugin/src/context.rs`，移除 `mcp` 字段，引入不透明指针 `protocol_state`。
- 清理 `lib.rs` 中 650+ 行 MCP 专属分支代码与 7 个辅助函数，实现干净代理主干。

---

## 7. Verification Plan (验证计划)

### Automated Tests
- **单元测试**：
  - `cargo test -p galax-mcp`：验证 Local / Remote / Inline 三种来源的 OpenAPI 解析、工具名净化、$O(1)$ 检索、聚合入口剥离反查及 `rmcp::model::Tool` 生成。
- **全链路集成测试**：
  - `cargo test -p galax --test config_hot_reload_forward -- --nocapture --test-threads=1`

### Manual Verification
1. **控制面鉴权与 CORS 预检**：
   - 挂载 `Jwt` 和 `Cors` 插件，验证 `OPTIONS` 返回 200 及 `Access-Control-Allow-*`。
   - 发送无凭证 `tools/list` 请求，验证被 `Jwt` 插件正确拦截 (401)。
2. **聚合入口与工具反查**：
   - 向 `/mcp-servers` POST `name: "petstore_getPetById"`，验证自动剥离前缀发往 `petstore-service` 上游。
3. **安全与界限测试**：
   - 发送超过 10MB 的请求体，验证回应 `-32600` 错误。
   - 上游回应超 16MB 响应，验证返回 `isError: true` 截断标记。
4. **客户端兼容性与控制台**：
   - 使用 `mcp-inspector` 及 `Claude Desktop` 联调，验证工具列表正常载入与工具调用成功。
   - 登录 `galax-console` Web 控制台，验证 MCP 服务列表及其已加载 Tool 明细展示正常，并且能够正常添加 `Inline` OpenAPI 服务。
