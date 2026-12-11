# Galax 网关整体架构设计文档

Galax 是一款基于 Rust 和 Pingora 打造的高性能、异步、企业级 API 网关。它继承了 Pingora 优秀的网络底层与反向代理能力，并通过高度模块化、无锁化设计、懒加载机制以及编译期插件收集等核心设计，提供了面向微服务场景的高可用网关解决方案。

---

## 1. 整体架构图

下图展示了客户端请求进入 Galax 网关后，在各个模块以及 Pingora 核心引擎生命周期切面之间的流转过程：

```mermaid
graph TD
    Client[客户端请求] -->|HTTP / WebSocket| Gateway[Galax 网关运行时引擎]
    
    subgraph Pingora 代理执行流 (ProxyHttp 生命周期)
        GatewayCtx[1. 初始化 GatewayCtx] --> ReqFilter[2. request_filter 阶段]
        ReqFilter -->|3. 路由匹配与路径改写| MatchRoute[RouteRegistry]
        MatchRoute -->|4. 串联执行前置插件| PrePlugins[前置插件链]
        PrePlugins -->|5. 确定转发目标| PeerPick[upstream_peer 阶段]
        
        PeerPick -->|6. 获取负载均衡器| LBReg[LoadBalancerRegistry]
        LBReg -->|7. 懒加载/SingleFlight 缓存| SLB[ServiceLoadBalancer]
        SLB -->|8. 挑选实例并执行过滤插件| ChooseInstance[负载均衡策略/插件过滤]
        
        ChooseInstance -->|9. 构建 HttpPeer 转发| Upstream[发送请求至上游后端]
        Upstream -->|10. 响应返回| RespFilter[response_filter 阶段]
        RespFilter -->|11. 串联执行后置插件| PostPlugins[后置插件链]
        PostPlugins -->|12. 写回客户端| Client
        
        Client -->|13. 结束打点| Logging[logging 阶段]
        Logging -->|14. 扣减活跃连接 & 触发日志插件| LogPlugins[日志插件链]
    end

    subgraph 后台异步同步机制
        DynamicRoute[DynamicRouteDiscoveryService] -->|发现事件唤醒或 30s 兜底轮询| DiscoveryClient[CompositeDiscoveryClient]
        DiscoveryClient -->|获取服务与实例变动| NacosRegistry[Nacos / DNS / Eureka / Static 注册中心]
        DynamicRoute -->|有变动时重构| NewState[重构 RouteRegistry + 插件缓存]
        NewState -->|ArcSwap 原子替换| Gateway
    end
```

---

## 2. 项目模块职责

项目采用 Cargo Workspace 进行多 Cargo 包协作开发，确保了高内聚与低耦合：

| 模块名称 | 职责定位 | 核心技术 / 依赖 |
| :--- | :--- | :--- |
| **`galax`** | 进程入口。负责加载启动配置、初始化日志、组装 Pingora Server 与各后台服务，不承载控制面业务循环。 | `pingora::server` |
| **`galax-control`** | 控制面运行时。负责配置仓库事件、服务发现同步、健康检查、MCP 刷新与启动配置热更新。 | `ConfigStore`, `DiscoveryClient`, `JoinSet`, `CancellationToken` |
| **`galax-runtime-api`** | 数据面运行时读写契约。定义生命周期状态、只读运行模型和控制面写入接口，供控制面、控制台与可观测性模块依赖。 | `async_trait`, `RuntimeReadModel`, `ControlPlaneRuntime` |
| **`galax-core`** | 数据面运行时实现与快照状态机。实现 Pingora `ProxyHttp`，编译并发布路由、插件、负载均衡、TLS 与 MCP 运行快照；不持有配置仓库句柄。 | `pingora::proxy`, `ArcSwap` |
| **`galax-model`** | 领域模型与配置契约。集中定义路由、服务、插件、服务发现、MCP、超时和校验规则，不依赖运行时与网络实现。 | `serde`, `regex`, `thiserror` |
| **`galax-common`** | 基础设施工具。仅保留 URL 编解码/规范化与原子计数等无业务语义的跨领域工具。 | `std` |
| **`galax-config`** | 配置语义层与配置仓库实现，统一文件、MySQL、Nacos 的读写、校验、快照与通知契约。 | `serde`, `sqlx`, `nacos-sdk` |
| **`galax-router`** | 路由匹配引擎。提供 Host 分桶、Radix Tree、谓词匹配、路径改写与增量重建。 | `matchit`, `regex` |
| **`galax-discovery`** | 服务发现抽象与多源实现，通过 `watch` 通道聚合 Static、DNS、Nacos、Eureka 实例快照。 | `watch`, `reqwest`, `nacos-sdk` |
| **`galax-lb`** | 服务级后端快照、选点与主被动健康状态，提供轮询、随机、加权、最少连接、P2C、一致性哈希等策略。 | `ArcSwap`, `pingora-load-balancing` |
| **`galax-plugin-api`** | 稳定插件 SPI。定义插件 trait、阶段结果、错误策略、上下文、构建依赖、元数据与 Body 缓冲预算。 | `inventory`, `pingora` |
| **`galax-plugin`** | 内置插件工厂与实现，包括安全、流量治理、转换、缓存、压缩、镜像等插件。 | `reqwest`, `jsonwebtoken`, `jsonschema` |
| **`galax-mcp`** | MCP 协议层，包含 JSON-RPC、OpenAPI 工具生成、请求/响应转换、会话与传输模型。 | `rmcp`, `serde_json` |
| **`galax-console-server`** | 嵌入式管理 API 与前端静态资源托管。HTTP handler 只处理认证、DTO 与状态码，配置业务由应用服务层统一执行。 | `axum`, `jsonwebtoken` |


---

## 3. 核心设计决策

### 3.1 零锁（Lock-Free）与原子一致性热更新
为了在多线程高并发下保持极高吞吐，网关拒绝使用传统的 `RwLock` 或 `Mutex` 来保护核心路由树和插件链。
- **机制**：核心引擎持有 `ArcSwap<GatewayState>`。其中 `GatewayState` 打包了 `RouteRegistry`（Radix Tree 路由匹配树）和 `plugin_cache`（经过优先级排序合并后的插件缓存）。
- **优势**：读操作（请求匹配）仅通过 `state.load()` 获取只读的原子快照，无需排他锁，并发性能不受限制；写操作（配置重载或动态路由发现）在后台线程重构新状态后，通过 `state.store(Arc::new(new_state))` 一步原子替换，无流量抖动和请求阻塞。
- **插件配置代际隔离**：插件缓存不再对旧实例执行原位重配置。配置变化时通过 `fork_with_config` 派生新实例，旧请求继续持有旧 `Arc`；无法安全共享运行态时创建全新实例。限流、并发限制等可安全共享的计数器通过显式共享容器保留。
- **LB 策略代际隔离**：每个 `CompiledRoute` 固化其编译时的 LB 策略。策略热更新只影响新快照，旧请求继续选择旧策略对应的预编译视图；LB 节点、健康状态和连接计数仍跨代际共享。
- **多实例收敛**：运行快照携带 `applied_config_sequence`，并通过 `/health` 与 `galax_applied_config_sequence` 指标暴露。多个单进程实例共享配置仓库时，可比较各自已应用的事件序号；更小序号的事件不会覆盖已应用的新快照。
- **锁外编译**：路由、插件、TLS 与 MCP 快照在控制面状态锁外完成编译，最终提交时再次核对基础快照指针、事件序号和待重试维度；并发控制面更新存在时丢弃旧编译结果并重试，避免编译耗时阻塞数据面状态提交。
- **I/O 后置**：远程 OpenAPI 预取和发现客户端构建均不持有运行快照提交锁；发现客户端失败通过脏维度重试收敛，不影响已提交快照继续服务。
- **当前边界**：配置事件序号用于实例内防回退和多实例收敛观测；跨进程持久 revision、审计和回滚仍由配置仓库后续版本提供，不把进程内序号伪装成分布式事务版本。

### 3.2 懒加载与 SingleFlight 保护
服务发现与负载均衡绑定过程采用按需加载，无需在网关启动时全量同步实例。
- **机制**：通过 `OnceCell` 与异步锁在全局 `LoadBalancerRegistry` 中为每个服务维护一个初始化细胞。
- **优势**：仅在对应服务的第一笔请求进入网关时，才会触发该服务的实例同步与事件订阅订阅。通过 `OnceCell` 确保并发请求下的单一初始化（SingleFlight），避免对注册中心产生高并发轰炸。

### 3.3 零拷贝与按需延迟头获取
在千兆/万兆高吞吐下，解析 HTTP 头部并深拷贝成 Map 结构会产生大量无谓的内存分配（Memory Allocation）。
- **机制**：路由检索的核心匹配函数 `match_route` 接收一个 `get_header` 闭包。
- **优势**：在匹配阶段，只有目标路由确实配置了 `Header` 类型的断言时，才会按需触发闭包提取特定的 HTTP 请求头。对于大多数仅需路径（Path）和方法（Method）匹配的请求，做到零堆分配、零拷贝。

### 3.4 工业级错误防御与连接优化
针对实际生产中常见的连接残留和 Host 冲突等隐患，Galax 在底层设计了相应的防御策略：
1. **强制 SNI 与 Host 对齐**：在 `upstream_peer` 阶段强制重写请求头的 `Host` 值，使其与下游握手的 SNI / 目标域名绝对对齐。规避了代理 HTTPS 上游时，因 Host 与 TLS SNI 不匹配导致对方服务器（如上游 Nginx）拒绝握手并返回 400 Bad Request 的隐患。
2. **主动空闲连接检测**：在构建 `HttpPeer` 时主动配置 `idle_timeout` 为 30 秒。促使 Pingora 连接池加速清理失效或死掉的存活 TCP 连接，防止网络抖动时发生大面积连接挂死。
3. **中文友好短路响应**：设计了统一的网关错误过滤器 `fail_to_proxy` 和短路机制 `respond_short_circuit`。无论是在前置插件拦截，还是在连接上游失败（502）/注册中心无实例（503）时，均能秒级短路并向客户端吐出标准且带中文说明的 JSON 响应，绝不产生挂起等待。

---

## 4. 关键设计流程

### 4.1 动态路由自发现流程
网关支持开启 `dynamic_route: true`，此时后台将常驻 `DynamicRouteDiscoveryService`。
1. 定时（5秒）向 `DiscoveryClient` 查询最新的服务列表。
2. 将最新列表与内存中上一次的列表进行基准对比，若无变化则跳过，零资源消耗。
3. 若发现服务增减，基于基础路由（`base_routes`）为每个新增的微服务动态扩充一条路由定义：
   - 路由 ID: `dynamic-{service}-route`
   - 目标: `lb://{service}`
   - 路径断言: `/{service}/**`
   - 裁剪前缀: `strip_prefix: 1`
4. 重新构建高性能的 `RouteRegistry` 前缀树与混合稳定排序后的插件执行链。
5. 整体打包通过 `ArcSwap` 原子替换更新至 `Gateway` 运行时中。
