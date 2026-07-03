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
    async fn request_filter(&self, session: &mut Session) -> Result<PluginAction> {
        Ok(PluginAction::Continue)
    }

    // 2. 物理实例过滤 (upstream_peer_filter 阶段)
    // 允许插件对即将进行负载均衡的健康物理节点列表进行动态二次筛选或重新排序 (如灰度标记过滤)
    async fn upstream_peer_filter(
        &self,
        session: &mut Session,
        instances: &mut Vec<ServiceInstance>,
    ) -> Result<()> {
        Ok(())
    }

    // 3. 响应过滤 (response_filter 阶段)
    // 允许插件在上游响应返回后、写入客户端之前，改写响应头 (如添加安全头、CORS 头等)
    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
    ) -> Result<()> {
        Ok(())
    }

    // 4. 日志审计打点 (logging 阶段)
    // 在整个请求生命周期结束（包括发生错误或正常完成）时异步调用，用于统计指标和日志记录
    async fn logging(&self, session: &mut Session) {}
}
```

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
- 网关利用泛型在 `AutoPluginCreator` 中自动完成反序列化，极大降低了开发门槛。

---

## 3. 插件链的合并与排序逻辑

网关支持全局插件（作用于所有路由）和局部路由插件。
- **混合预合并**：在网关构建或热重载时，`build_plugin_cache` 函数会遍历每条路由，拷贝全局插件列表，并将该路由独有的插件追加到列表尾部。
- **基于 `order` 的稳定排序**：每个插件在配置中都带有一个 `order: i32` 参数（默认 0，全局插件常配置为 `-100`）。网关将合并后的列表使用 `sort_by_key` 按照 `order` 从小到大进行稳定排序。
- **优点**：排序是在网关启动/热重载时一次性算好的，运行时只需从 `plugin_cache: HashMap<String, Vec<Arc<dyn GatewayPlugin>>>` 中根据路由 ID 极速抓取已经排序好的插件链，没有任何运行时重组开销。

---

## 4. 经典内置插件分析

目前网关自带了以下工业级插件：

| 插件名称 | 阶段 (Phase) | 核心原理 |
| :--- | :--- | :--- |
| **`AddRequestHeader`**<br>**`SetRequestHeader`**<br>**`RemoveRequestHeader`** | `request_filter` | 针对请求的头部信息进行增加、覆盖修改或剔除。常用于透传网关内部追踪 ID。 |
| **`AddResponseHeader`**<br>**`SetResponseHeader`**<br>**`RemoveResponseHeader`** | `response_filter` | 针对上游返回的响应头进行追加或删除。常用于设置 `X-Gateway` 标记。 |
| **`RateLimit`** | `request_filter` | 单机限流插件。内置令牌桶与滑动窗口两种算法;`key` 维度支持客户端 IP / 指定请求头(留空则为总量限流),作用范围由挂载位置(全局/路由插件)决定,二者正交可组合;超限时短路返回 429 并附带 `Retry-After` 响应头提示重试时机。 |
| **`GrayRelease`** | `upstream_peer_filter` | 灰度发布/灰度路由。根据请求头中携带的灰度特征（如 `X-Beta = true`），自动从可用物理节点列表中过滤出匹配 `tags`（如 `beta`）的实例；若不满足则路由到普通节点。 |
| **`IPRestriction`** | `request_filter` | 安全访问控制插件。支持 IP 精确匹配和 IPv4 的网段（CIDR）过滤（支持 `allow_list` 和 `deny_list`），若不满足访问控制则短路拦截返回 403。 |
| **`Cors`** | `request_filter`<br>`response_filter` | 跨域资源共享插件。在 `request_filter` 中拦截并响应 `OPTIONS` 预检请求（204），在 `response_filter` 中向非预检跨域请求动态注入合规的 CORS 头部。 |
| **`RequestSizeLimit`** | `request_filter` | 流量安全防御插件。限制请求体的大小，读取 `Content-Length` 头，一旦超出预设的最大字节限制，直接短路返回 413 Payload Too Large。 |
| **`ApiSignature`** | `request_filter` | API 签名验签插件。提取 `X-App-Key`、`X-Signature` 和 `X-Timestamp` 请求头，在时钟偏差窗口内根据 AppSecret 通过 HMAC-SHA256 校验请求合法性，防重放和篡改，未通过时返回 401。 |
| **`Redirect`** | `request_filter` | 静态重定向插件。根据配置直接拦截请求返回 301/302 状态码以及重定向 Location 响应头，阻断其向后传递。 |
| **`CircuitBreaker`** | `request_filter`<br>`response_filter` | 熔断降级插件。在 `response_filter` 中计算请求耗时并捕获 5xx 异常，在滑动窗口内计算失败率与慢调用率。若超标则状态置为 Open，并在 `request_filter` 快速拦截并短路返回配置的降级响应（如 503 及友好提示包体）。熔断期过自动转为 HalfOpen 并探测上游。 |
| **`RequestId`** | `request_filter` | 可观测性链路追踪基础插件。在 `request_filter` 阶段检查请求头中是否已存在 ID（默认 `X-Request-ID`），若有则沿用以保障链路完整性，若无则按配置算法（`uuid` 含横杠 / `short_uuid` 无横杠）自动生成唯一 ID，注入请求头并透传给上游服务。 |
