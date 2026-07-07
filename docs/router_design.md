# Galax 路由与断言设计文档

路由模块（`galax-router`）是网关的流量分发中枢。它负责解析客户端请求的 URI 路径、HTTP 方法和请求头，将请求精准分发给特定的静态主机或微服务后端。它依托基数树（Radix Tree）实现了微秒级的检索速度，并通过零拷贝延迟断言设计消除了不必要的堆分配开销。

---

## 1. 核心数据模型

### 1.1 路由定义 `RouteDefinition` 与运行时路由 `Route`
- **`RouteDefinition`**：对应 YAML 配置文件中直观可读的路由配置模型。
- **`Route`**：编译后的运行时路由实体。在路由加载阶段，网关会将 `RouteDefinition` 的 `uri` 解析为强类型的上游目标 `UpstreamTarget`，极速缩短路由转发阶段的解析耗时。

### 1.2 上游目标 `UpstreamTarget`
解析后的路由目标明确区分为四类协议和发现模式：
1. `LoadBalance { service_name, is_tls }`: 负载均衡模式（HTTP），例如 `lb://user-service` 或 `lbs://user-service`。
2. `Direct { host, is_tls }`: 静态直连模式（HTTP），例如 `http://127.0.0.1:8080` 或 `https://example.com`。
3. `LoadBalanceWs { service_name, is_tls }`: 负载均衡模式（WebSocket），例如 `lb:ws://chat-service` 或 `lb:wss://chat-service`。
4. `DirectWs { host, is_tls }`: 静态直连模式（WebSocket），例如 `ws://127.0.0.1:8081` 或 `wss://chat.example.com`。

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

### 3.1 基于 Radix Tree 的前缀树匹配
- 路由匹配的第一阶段使用 `matchit` 基数树匹配路径。
- 为了保证网关通配符（如 `/api/**` 或 `/api/*`）与 `matchit` 底层语法的兼容性，`RouteRegistry` 内部提供了 `format_matchit_path` 转换逻辑，自动将通配符转换为 `matchit` 的 `*path` 参数抓取机制。
- 如果某条路由未显式指定 `Path` 断言，匹配引擎会为其注册一个默认的通配路径 `/{route_id}_default_wildcard/*path` 作为兜底匹配。

### 3.2 零拷贝与按需延迟头获取
- **优化点**：如果网关每次匹配都将 Session 中的请求头全量克隆到一个 Map 中，这在高吞吐下会带来极高的堆分配（Heap Allocation）开销。
- **方案**：`match_route` 接收一个 `FnMut(&str) -> Option<&str>` 的 `get_header` 闭包。在二次过滤阶段，只有当匹配到的候选路由配置了 `Header` 断言时，才会触发闭包读取特定的头。若路由仅有 `Path` 和 `Method` 断言，则完全跳过任何请求头处理，保证了极佳的性能。

### 3.3 断言系统（Predicates）
路由断言以结构化字段配置,各维度按各自语义匹配,均可省略(省略表示不约束该维度):
1. **`Path` 断言**：路径模式列表,多条之间为 **OR**(命中任一即匹配,由 matchit 树承载,如 `["/api/v1/**", "/api/v2/**"]`)。
2. **`Method` 断言**：HTTP 方法列表,多条之间为 **OR**(请求方法命中任一即通过,大小写不敏感,如 `["GET", "POST"]`)。
3. **`Header` 断言**：请求头匹配映射,多个键值对之间为 **AND**(全部满足才通过)。每个头的值匹配方式支持精确 / 前缀 / 正则三种匹配,写法对齐,均用 `{ match: <mode>, value: <v> }` 对象形式(`mode` 为 `exact`/`prefix`/`regex`);正则在配置加载(反序列化)时一次性预编译,非法正则在配置加载阶段即暴露。

### 3.4 内置路径改写（Path Rewrite）
在路由匹配成功后，网关在 `request_filter` 阶段会优先根据路由配置对请求路径进行改写，支持两种精准裁剪参数：
- **`strip_prefix`**：裁剪前 N 个路径前缀分段。
  - 例如对于路径 `/api/v1/user/info`：
    - `strip_prefix: 1` 裁剪后路径变为 `/v1/user/info`。
    - `strip_prefix: 2` 裁剪后路径变为 `/user/info`。
- **`strip_index` (1-indexed)**：精确裁剪第 N 个路径前缀分段。
  - 例如对于路径 `/api/v1/user/info`：
    - `strip_index: 2` 裁掉第 2 段（`v1`），裁剪后路径变为 `/api/user/info`。
- **链式结合**：若两者同时配置，会先裁剪 `strip_prefix`，再在剩余的分段上裁剪 `strip_index`。
