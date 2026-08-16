# Galax 插件设计文档

插件模块（`galax-plugin`）为网关提供了高度可扩展的过滤器链架构。它允许开发者在请求的生命周期各个关键切面上插入自定义逻辑（如身份认证、请求头改写、灰度发布、监控指标收集等），实现网关功能的横向扩展。

---

## 1. 核心特征接口与执行生命周期

所有的网关插件都必须实现 `GatewayPlugin` trait，该接口提供了 4 个与 Pingora 执行阶段（Phases）完全对齐的生命周期钩子：

```rust
#[async_trait]
pub trait GatewayPlugin: Send + Sync {
    // 插件的唯一标识名称，如 "RateLimit"
    fn name(&self) -> &str;
    
    // 1. 前置过滤 (request_filter 阶段)
    // 允许插件在请求发送至上游前进行安全认证、修改请求属性。
    // 返回 Continue 允许向下传递，返回 ShortCircuit 直接向客户端写回状态和响应体，完成拦截。
    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> Result<PluginAction> {
        let _ = (session, ctx);
        Ok(PluginAction::Continue)
    }

    // 2. 物理实例过滤 (upstream_peer_filter 阶段)
    // 允许插件对即将进行负载均衡的健康物理节点列表进行动态二次筛选或重新排序 (如灰度标记过滤)
    async fn upstream_peer_filter(
        &self,
        session: &mut Session,
        instances: &mut Vec<ServiceInstance>,
        ctx: &mut GatewayCtx,
    ) -> Result<()> {
        let _ = (session, instances, ctx);
        Ok(())
    }

    // 3. 响应过滤 (response_filter 阶段)
    // 允许插件在上游响应返回后、写入客户端之前，改写响应头 (如添加安全头、CORS 头等)
    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut GatewayCtx,
    ) -> Result<()> {
        let _ = (session, upstream_response, ctx);
        Ok(())
    }

    // 4. 日志审计打点 (logging 阶段)
    // 在整个请求生命周期结束（包括发生错误或正常完成）时异步调用，用于统计指标和日志记录
    async fn logging(&self, session: &mut Session, ctx: &mut GatewayCtx) {
        let _ = (session, ctx);
    }
}
```

所有回调均以 `&mut GatewayCtx` 入参,使插件能在阶段间共享请求级状态(如请求起始时刻 `request_start`、上游响应码 `upstream_status`),无需借助请求头等带外通道传递。`GatewayCtx` 定义在 `galax-plugin` crate,由 `galax-core` 作为 `ProxyHttp::CTX` 复用。

---

## 2. 插件注册与工厂设计 (零硬编码加载)

传统的插件框架往往需要在网关启动类中手动编写 `register(MyPlugin)`。随着插件数量的增多，会导致主模块极其臃肿，且强耦合。

```mermaid
graph TD
    PluginCode[编写插件类并实现 GatewayPluginWithConfig] -->|编译期| Submit[inventory::submit! 自动注册 Creator]
    
    subgraph 运行期初始化
        RegistryInit[1. PluginRegistry::new] -->|2. inventory::iter 自动遍历| Creators[收集所有已编译的 PluginCreator]
        Creators -->|3. 载入哈希表| LocalMap[PluginRegistry.creators]
    end
    
    YAML[YAML 配置文件] -->|4. 插件配置项 PluginDefinition| Factory[create_plugin 工厂]
    LocalMap -->|5. 查询 Creator| Factory
    Factory -->|6. 自动反序列化参数并构建| Plugin[具体 GatewayPlugin 实例]
```

### 2.1 基于 `inventory` 的编译期自动汇聚
1. 开发者编写插件，并定义对应的 `PluginCreator`（用于从 `serde_json::Value` 反序列化出配置并构建插件）。
2. 在插件源码底部使用 `inventory::submit!` 将其 Creator 注册为全局静态引用。
3. 网关启动时，`PluginRegistry::new()` 通过 `inventory::iter` 自动遍历所有注册进来的 Creator，并载入局部哈希表，完全解耦。

### 2.2 强类型配置泛型适配 `GatewayPluginWithConfig`
为了免除开发者手动编写反序列化 JSON 的重复代码，模块提供了 `GatewayPluginWithConfig` 和 `AutoPluginCreator<F>`：
- 插件开发者只需声明自己的配置结构体 `type Config`（派生 `Deserialize` 即可）。
- **缺省与空配置安全回退**：`AutoPluginCreator::create` 在 `args` 为 `None` 或 `Some(Value::Null)` 时安全回退为 `{}` 反序列化。所有声明了 `#[serde(default)]` 的插件均可无需显式填写 `args` 直接开箱即用；若配置缺少必填字段，反序列化器会精确抛出包含具体字段名的友好报错信息。

### 2.3 认证凭据全局快照（`has_auth_credentials`）
- **痛点**：鉴权插件（如 `Jwt`、`ApiKey`、`BasicAuth`）在验证通过后剥离敏感请求头（如 `Authorization`、`Cookie`），若排在缓存插件（`ResponseCache`）之前执行，缓存插件无法通过请求头感知该请求携带了身份凭据，进而可能导致带状态的私有响应被存入共享缓存。
- **机制**：
  1. 在网关请求入口最早期（`handle_early_request_filter`），网关自动检查并设置 `GatewayCtx.has_auth_credentials`。
  2. 各鉴权插件在成功提取自定义凭据（如 Query Token、自定义 API Key 头等）时，叠加置位 `ctx.has_auth_credentials = true`。
  3. 后续插件（如 `ResponseCache`）不论与鉴权插件的执行先后顺序如何，均能 100% 精确识别客户端凭据状态，彻底解耦插件顺序依赖。

---

## 3. 插件链的合并与排序逻辑

网关支持全局插件（作用于所有路由）和局部路由插件。
- **混合预合并**：在网关构建或热重载时，`build_plugin_cache` 函数会遍历每条路由，拷贝全局插件列表，并将该路由独有的插件追加到列表尾部。
- **基于 `order` 的稳定排序**：每个插件在配置中都带有一个 `order: i32` 参数（默认 0，全局插件常配置为 `-100`）。网关将合并后的列表使用 `sort_by_key` 按照 `order` 从小到大进行稳定排序。
- **优点**：排序是在网关启动/热重载时一次性算好的，运行时只需从 `plugin_cache: HashMap<String, Vec<Arc<dyn GatewayPlugin>>>` 中根据路由 ID 极速抓取已经排序好的插件链，没有任何运行时重组开销。

---

## 4. 经典内置插件体系（28 个核心插件）

目前网关自带了 28 个工业级插件，涵盖安全、流量、协议、改写等领域：

| 插件名称 | 阶段 (Phase) | 核心原理 |
| :--- | :--- | :--- |
| **`AddRequestHeader`** / **`SetRequestHeader`** / **`RemoveRequestHeader`** | `request_filter` | 请求头增删改。常用于透传追踪 ID 或剔除下游非法头。 |
| **`AddResponseHeader`** / **`SetResponseHeader`** / **`RemoveResponseHeader`** | `response_filter` | 响应头增删改。常用于添加网关标识或安全头。 |
| **`RateLimit`** | `request_filter` | 单机限流。内置令牌桶与滑动窗口算法；支持 IP / Header / 总量限流，超限返回 429 与 `Retry-After`。 |
| **`ConcurrencyLimit`** | `request_filter`<br>`logging` | 单机并发连接/在途请求数限制。基于原子计数，超限返回 429。 |
| **`ResponseCache`** | `request_filter`<br>`response_filter`<br>`response_body_filter` | RFC 7234 HTTP 响应缓存。支持 `vary_headers` 请求头多维物理隔离，上游未配置 Vary 维度 Fail-Closed 拒绝缓存，支持 ETag / Last-Modified 条件请求 304。 |
| **`WafLite`** | `request_filter`<br>`request_body_filter` | 轻量 WAF 安全防御。内置 10 轮递归 URL 解码防嵌套绕过，阻断 SQL 注入、XSS 与路径遍历攻击。 |
| **`TimeBasedAccess`** | `request_filter` | 基于时段的访问控制。支持白名单/黑名单、跨天跨周时段，空白名单 Fail-Closed 拦截。 |
| **`DebugHeaders`** | `request_filter`<br>`response_filter` | 调试头注入诊断。支持安全密钥（`trigger_header` / `trigger_value`）鉴权，记录上游实例与代理耗时。 |
| **`Jwt`** / **`ApiKey`** / **`BasicAuth`** / **`ApiSignature`** | `request_filter` | 身份认证与 API 验签套件。支持凭据剥离与 `has_auth_credentials` 上下文快照。 |
| **`IpRestriction`** | `request_filter` | IP 与 CIDR 网段黑白名单安全访问控制。 |
| **`Cors`** | `request_filter`<br>`response_filter` | 跨域资源共享。自动拦截 OPTIONS 预检请求并注入 CORS 响应头。 |
| **`BodySizeLimit`** | `request_filter`<br>`request_body_filter`<br>`response_body_filter` | 请求与响应体大小限制，防 OOM 拒绝服务攻击。 |
| **`Compression`** | `response_filter`<br>`response_body_filter` | 响应流式压缩。支持 gzip / brotli / zstd 算法。 |
| **`CanarySplit`** / **`TrafficColoration`** / **`TrafficMirror`** | 流量治理 | 灰度分流、流量染色与异步流量镜像录制。 |
| **`CircuitBreaker`** | `request_filter`<br>`response_filter` | 熔断降级。支持慢调用率与错误率滑动窗口熔断，自动 HalfOpen 探测恢复。 |
| **`Redirect`** / **`RewritePath`** / **`Mock`** | 请求控制 | 静态重定向、正则路径重写与静态/动态 Mock 响应拦截。 |
| **`RequestId`** | `request_filter` | 可观测性链路追踪基础插件，自动沿用或生成唯一链路 ID。 |

## 5. WebSocket 场景下的插件兼容性

Galax 基于 Pingora 原生透传能力支持 WebSocket 代理:网关只负责完成 HTTP 握手阶段的路由、鉴权与负载均衡,**不解析也不干预升级后的 WS 字节流**。因此,现有 4 个插件切面对 WebSocket 的作用范围如下。

### 5.1 切面作用范围

| 切面 | WebSocket 下是否生效 | 作用说明 |
| :--- | :--- | :--- |
| `request_filter` | ✅ 握手前生效一次 | 鉴权、限流、签名校验等逻辑在 WS 握手(GET + `Upgrade: websocket`)前执行,语义与 HTTP 完全一致。 |
| `upstream_peer_filter` | ✅ 握手前生效一次 | 灰度、一致性哈希等实例筛选在挑选上游节点时执行,选中的节点即 WS 连接的目标。 |
| `response_filter` | ⚠️ 仅对 101 响应头生效 | 上游返回 `101 Switching Protocols` 后,本切面对该响应头执行一次;**无法干预升级后的 WS 字节流**。 |
| `logging` | ✅ 连接关闭时生效 | WS 连接生命周期结束时触发,`active_conns` 计数在此扣减。 |

### 5.2 内置插件兼容性矩阵

| 插件 | WS 兼容性 | 注意事项 |
| :--- | :--- | :--- |
| `AddRequestHeader` / `SetRequestHeader` | ✅ 安全 | — |
| `AddResponseHeader` / `SetResponseHeader` | ✅ 安全 | 作用于 101 响应头。 |
| `RemoveRequestHeader` | ⚠️ 误配风险 | **禁止删除** `Upgrade`、`Connection`、`Sec-WebSocket-Key`、`Sec-WebSocket-Version` 等握手头,否则握手失败。 |
| `RemoveResponseHeader` | ⚠️ 误配风险 | **禁止删除** 101 响应中的 `Upgrade`、`Connection`、`Sec-WebSocket-Accept`,否则客户端握手校验失败。 |
| `RateLimit` | ✅ 安全 | 握手前限流;按 IP/请求头维度计数时,同一客户端的多次 WS 连接会累计计数。 |
| `GrayRelease` | ✅ 安全 | — |
| `IPRestriction` | ✅ 安全 | — |
| `Cors` | ✅ 安全 | 仅短路 `OPTIONS` 预检;WS 握手是 `GET`,不受预检逻辑影响。 |
| `BodySizeLimit` | ✅ 安全 | WS 握手无请求体,自动放行。 |
| `ApiSignature` | ⚠️ 误配风险 | WS 握手请求通常不带签名参数,会触发 401 短路。**WS 路由不应挂载此插件**。 |
| `Redirect` | ⚠️ 误配风险 | 无条件短路,挂载到 WS 路由会拦截所有握手。**WS 路由不应挂载此插件**。 |
| `CircuitBreaker` | ✅ 安全 | 101 响应记为成功;WS 连接异常断开由 `logging` 阶段处理。 |
| `RequestId` | ✅ 安全 | 注入追踪头到握手请求,便于全链路关联。 |

> **设计原则**:第一版不在代码层对上述误配做硬性拦截(避免过度工程)。标 ⚠️ 的插件属于「用户将不合适的插件挂到 WS 路由」的配置错误,非插件实现缺陷,通过本文档明确边界即可。
