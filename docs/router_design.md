# Galax 路由与断言设计文档

路由模块（`galax-router`）是网关的流量分发中枢。它负责解析客户端请求的 URI 路径、HTTP 方法和请求头，将请求精准分发给特定的静态主机或微服务后端。它依托 Host 分桶、前缀分片与基数树（Radix Tree）实现了高效检索，并通过零拷贝延迟断言设计消除了不必要的堆分配开销。

---

## 1. 核心数据模型

### 1.1 路由定义 `RouteDefinition` 与运行时路由 `Route`
- **`RouteDefinition`**：对应 YAML 配置文件中直观可读的路由配置模型。
- **`Route`**：编译后的运行时路由实体。在路由加载阶段，网关会将 `RouteDefinition` 的 `uri` 解析为强类型的上游目标 `UpstreamTarget`，并预编译 Method 位掩码与 Host 规范化模式，缩短路由转发阶段的解析耗时。

### 1.2 上游目标 `UpstreamTarget`
解析后的路由目标明确区分为三类变体：
1. `LoadBalance { service_name, is_tls, protocol: UpstreamProtocol }`: 负载均衡模式，通过 `protocol` 区分 HTTP / HTTP2 / WebSocket（例如 `lb://user-service`、`lbs://user-service`、`lb:h2://service`、`lb:ws://chat-service`、`lb:wss://chat-service`）。
2. `Direct { host, is_tls, protocol: UpstreamProtocol }`: 静态直连模式，通过 `protocol` 区分 HTTP / HTTP2 / WebSocket（例如 `http://127.0.0.1:8080`、`https://example.com`、`h2://service`、`ws://127.0.0.1:8081`、`wss://chat.example.com`）。
3. `Mcp`: MCP 协议代理模式，交由 MCP 协议层处理请求。

---

## 2. 匹配引擎架构

路由匹配的执行过程如下所示：

```mermaid
graph TD
    Request[请求到达] --> HostBucket{存在 Host 专属桶?}
    HostBucket -->|是| HostLookup[1. 解析 Host: 精确桶/通配后缀桶 + 全局桶]
    HostBucket -->|否| Global[1. 仅检索全局桶]
    HostLookup --> Leaf[2. 桶内叶子分片: Matchit 树检索 + 冲突回退链]
    Global --> Leaf
    Leaf --> Predicates[3. 候选路由按 order 升序校验断言, 跨叶子/桶取全局最小 order]
    Predicates -->|未命中| Dynamic{存在动态发现路由?}
    Dynamic -->|是| DynamicMatch[4. 按首段匹配动态服务兜底路由]
    Dynamic -->|否| McpFallback{MCP 兜底路由?}
    DynamicMatch --> Success[返回 RouteEntry 与路径参数]
    McpFallback -->|是| Success
    McpFallback -->|否| Return404[返回 404 Not Found]
    Predicates -->|命中| Success
```

---

## 3. 关键机制设计

### 3.1 Host 分桶、前缀分片与候选链匹配
- **Host 分桶**：路由注册时按 `Host` 谓词归入三类桶：
  - 精确 Host 桶（`exact_buckets`）：按规范化后的小写 Host 精确查找；
  - 通配后缀桶（`wildcard_buckets`）：`*.example.com` 按 `example.com` 后缀查找，仅匹配单 label（与 RFC 6125 一致）；
  - 全局桶（`global_bucket`）：未配置 Host 或配置 `*` 的路由。
  命中 Host 专属桶的路由可跳过重复 Host 校验；跨桶按 `order` 取全局最优。
- **强制 Path 约束**：配置校验层（`validate_route_entity`）强制要求每条路由必须显式声明非空的 `path` 谓词，路由注册层在缺失时返回 `RouteRegistryError::MissingPath`，杜绝空 path 或通配溢出导致路由树崩溃或无法命中；裸通配符未位于末尾独立分段（如 `/a/**/b`、`/a/{id}*`）在配置校验与注册期（`InvalidPathPattern`）均显式拒绝；`method` 断言为空列表或包含空白方法名时在配置校验与注册期均显式拒绝。
- **叶子分片与候选链（RouteChain）**：每个 Host 桶由若干 `LeafBucket` 组成，叶子内部持有独立的 `matchit` 基数树与冲突回退链。相同格式化路径的路由构成 `RouteChain`，按 `order` 升序排列（数值越小越优先评估）。
- **冲突回退链**：`matchit` 不接受冲突的路径模式（如 `/user/{id}` 与 `/user/{name}`），后插入的冲突模式进入回退链；回退评估通过 `matches_fallback_path_opt` 做路径约束校验并按 `order` 竞争。回退匹配与 `matchit` 共享同一套 catch-all 识别逻辑，支持任意命名 catch-all（如 `{*rest}`），并有属性测试锁定两者语义一致。
- **自适应桶布局**：单桶唯一路径模式数不超过 `COMPACT_BUCKET_PATH_THRESHOLD`（256）时采用免分片布局，将路径按静态前缀层级折叠为最多 3 个叶子；超过阈值后自动升级为按前两段静态分段哈希分片的布局，并通过各叶子预计算的 `min_order` 剪枝。增量删除使路径数回落到阈值以内时会自动回退为紧凑布局。
- **增量重建**：`apply_route_changes_with` 基于变更集合计算 `(HostBucket, 分片键)` 维度的增量，仅重建命中的叶子分片并复用未受影响的 `Arc` 桶/分片；`entries` 与桶外层映射表仍为 O(N) 浅拷贝。全量与增量构建共用路径模式格式化去重、空 method 校验以及重复路由 id“先出现者生效并告警”的语义。

### 3.2 零拷贝与多值 Header/Query 延迟获取
- **按需延迟获取**：数据面使用 `match_route_fast_entry`，接收回调式零分配遍历闭包 `F: FnMut(&str, &mut dyn FnMut(&str) -> bool)`。只有当候选路由配置了 Header/Host 断言时，才会按需逐值回调遍历对应 Header，避免构造中间切片或临时集合；Host 查找常规单 Host 请求使用栈上 255 字节缓冲区，仅在超长或多 Host 头时退化为堆向量。
- **多值 Header 匹配**：一个 HTTP Header 存在多个同名字段时（如多个 `Accept`、`Cookie`），网关会遍历全部取值进行断言，任一值匹配规则即算通过，彻底消除多值头漏判隐患。
- **Query 懒解析**：请求查询串由 `ParsedQuery` 在首次遇到 Query 断言时才解析，整次匹配复用同一份解码结果；Key/Value 均做 URL 解码（`+` 转空格、`%XX` 解码），同名多值参数按 OR 语义匹配。无 Query 断言时不产生解析开销。

### 3.3 断言系统（Predicates）
路由断言以结构化字段配置，各维度按各自语义匹配：
1. **`Path` 断言（必填）**：路径模式列表，多条之间为 **OR**（命中任一即匹配，由 matchit 树承载，如 `["/api/v1/**", "/api/v2/**"]`）；格式化后重复的模式会被去重。
2. **`Method` 断言（可选）**：HTTP 方法列表，多条之间为 **OR**（请求方法命中任一即通过，大小写不敏感，如 `["GET", "POST"]`）；标准方法预编译为位掩码，非常规扩展方法保留在扩展列表中比对；空列表或空白方法名视为配置错误。
3. **`Header` 断言（可选）**：请求头匹配映射，多个键值对之间为 **AND**（全部满足才通过）。每个头的值匹配方式支持精确 / 前缀 / 正则三种匹配（`exact`/`prefix`/`regex`），正则在配置反序列化时预编译。
4. **`Query` 断言（可选）**：URL 查询参数匹配映射，多个键值对之间为 **AND**，对 URL 解码后的 Key/Value 支持精确 / 前缀 / 正则匹配，同名多值参数之间为 **OR**。
5. **`Host` 断言（可选）**：域名与主机名匹配，统一规范化去方括号、去尾点、剥离端口并规范化 IPv6 文本；支持全局通配 `*`、精确匹配与单 label 通配后缀 `*.example.com`。

### 3.4 路径规范化防护（RFC 3986）
在请求进入路由匹配之前，网关在 `handle_request_filter` 执行路径规范化（`normalize_path`）：
- 严格遵循 RFC 3986 §5.2.4 标准移除点段（`/../`、`/./`）与连续多斜杠（`//`），防止通过路径穿越绕过路由匹配与鉴权插件。
- 对含 Percent-Encoding 的路径执行有限轮次安全解码，默认拒绝编码斜杠、编码反斜杠以及解码后出现的 `.`/`..` 路径段；该防护不依赖可选 `WafLite` 插件。
- 超过安全解码轮数仍持续变化的异常嵌套编码按 fail-closed 处理，直接短路响应 `400 Bad Request`。
- 若规范化后 URI 解析或重组失败，网关将直接短路响应 `400 Bad Request`，绝不放行非法请求。

### 3.5 内置路径改写（Path Rewrite）
在路由匹配成功后，网关在 `request_filter` 阶段会优先根据路由配置对请求路径进行改写，支持两种精准裁剪参数：
- **`strip_prefix`**：裁剪前 N 个路径前缀分段。
  - 例如对于路径 `/api/v1/user/info`：
    - `strip_prefix: 1` 裁剪后路径变为 `/v1/user/info`。
    - `strip_prefix: 2` 裁剪后路径变为 `/user/info`。
- **`strip_index` (1-indexed)**：精确裁剪第 N 个路径前缀分段。
  - 例如对于路径 `/api/v1/user/info`：
    - `strip_index: 2` 裁掉第 2 段（`v1`），裁剪后路径变为 `/api/user/info`。
- **链式结合**：若两者同时配置，会先裁剪 `strip_prefix`，再在剩余的分段上裁剪 `strip_index`。
- **原始路径快照**：若发生路径改写，网关会在 `PluginCtx.original_path` 中自动快照改写前的原始路径，供 `ApiSignature` 等依赖原始请求路径进行验签的插件安全读取。
