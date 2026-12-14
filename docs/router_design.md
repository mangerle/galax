# Galax 路由与断言设计文档

路由模块（`galax-router`）是网关的流量分发中枢。它负责解析客户端请求的 URI 路径、HTTP 方法和请求头，将请求精准分发给特定的静态主机或微服务后端。它依托基数树（Radix Tree）实现了微秒级的检索速度，并通过零拷贝延迟断言设计消除了不必要的堆分配开销。

---

## 1. 核心数据模型

### 1.1 路由定义 `RouteDefinition` 与运行时路由 `Route`
- **`RouteDefinition`**：对应 YAML 配置文件中直观可读的路由配置模型。
- **`Route`**：编译后的运行时路由实体。在路由加载阶段，网关会将 `RouteDefinition` 的 `uri` 解析为强类型的上游目标 `UpstreamTarget`，极速缩短路由转发阶段的解析耗时。

### 1.2 上游目标 `UpstreamTarget`
解析后的路由目标明确区分为三类变体：
1. `LoadBalance { service_name, is_tls, protocol: UpstreamProtocol }`: 负载均衡模式，通过 `protocol` 区分 HTTP / WebSocket（例如 `lb://user-service`、`lbs://user-service`、`lb:ws://chat-service`、`lb:wss://chat-service`）。
2. `Direct { host, is_tls, protocol: UpstreamProtocol }`: 静态直连模式，通过 `protocol` 区分 HTTP / WebSocket（例如 `http://127.0.0.1:8080`、`https://example.com`、`ws://127.0.0.1:8081`、`wss://chat.example.com`）。
3. `Mcp`: MCP 协议代理模式，交由 MCP 协议层处理请求。

---

## 2. 匹配引擎架构

路由匹配的执行过程如下所示：

```mermaid
graph TD
    Request[请求到达] -->|Path| Matchit[1. matchit 基数树匹配]
    
    Matchit -->|匹配失败| Fallback{是否开启了动态路由?}
    Fallback -->|是| DynamicMatch[动态自动路由匹配]
    Fallback -->|否| Return404[返回 404 Not Found]
    
    Matchit -->|匹配成功, 提取路径参数| SecondaryFilter[2. 延迟断言二次过滤]
    
    SecondaryFilter -->|Method 断言匹配| CheckMethod{Method 是否匹配?}
    CheckMethod -->|否| Return404
    
    CheckMethod -->|是| CheckHeader{配置了 Header 断言?}
    CheckHeader -->|是| FetchHeader[调用 get_header 闭包按需获取请求头]
    FetchHeader --> CheckHeaderValue{Header 值是否匹配?}
    CheckHeaderValue -->|否| Return404
    CheckHeaderValue -->|是| Success[3. 匹配成功, 返回 Route + Params]
    CheckHeader -->|否| Success
```

---

## 3. 关键机制设计

### 3.1 基于 Radix Tree 与候选链（RouteChain）的前缀树匹配
- 路由匹配的第一阶段使用 `matchit` 基数树匹配路径。
- **强制 Path 约束**：配置校验层（`validate_route_entity`）强制要求每条路由必须显式声明非空的 `path` 谓词，杜绝空 path 或通配溢出导致路由树崩溃或无法命中。
- **候选链与 Order 优先级**：相同路径前缀的路由构成 `RouteChain` 候选链，按照 `order` 升序排列（数值越小越优先评估），支持精确路由与通配兜底路由的确定性共存。
- **零分配回退匹配**：当 matchit 主前缀树未命中时，通过零堆分配的回退迭代器 `matches_fallback_path` 逐段比对兜底链，杜绝多余的临时 String 内存分配。

### 3.2 零拷贝与多值 Header 延迟获取
- **按需延迟获取**：`match_route_multi` 与数据面快路径 `match_route_fast_entry` 均接收回调式零分配遍历闭包 `F: FnMut(&str, &mut dyn FnMut(&str) -> bool)`。在二次过滤阶段，只有当匹配到的候选路由配置了 `Header` 断言时，才会按需逐值回调遍历该 Header，避免构造中间切片或临时集合。
- **多值 Header 匹配**：一个 HTTP Header 存在多个同名字段时（如多个 `Accept`、`Cookie`），网关会遍历全部取值进行断言，任一值匹配规则即算通过，彻底消除多值头漏判隐患。

### 3.3 断言系统（Predicates）
路由断言以结构化字段配置，各维度按各自语义匹配：
1. **`Path` 断言（必填）**：路径模式列表，多条之间为 **OR**（命中任一即匹配，由 matchit 树承载，如 `["/api/v1/**", "/api/v2/**"]`）。
2. **`Method` 断言（可选）**：HTTP 方法列表，多条之间为 **OR**（请求方法命中任一即通过，大小写不敏感，如 `["GET", "POST"]`）。
3. **`Header` 断言（可选）**：请求头匹配映射，多个键值对之间为 **AND**（全部满足才通过）。每个头的值匹配方式支持精确 / 前缀 / 正则三种匹配（`exact`/`prefix`/`regex`），正则在配置反序列化时预编译。
4. **`Query` 断言（可选）**：URL 查询参数匹配映射，支持针对 URL 解码后的 Key/Value 做精确与前缀匹配。
5. **`Host` 断言（可选）**：域名与主机名匹配，自动规范化 IPv6 方括号并剥离端口号。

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
