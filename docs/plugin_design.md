# Galax 插件设计文档

插件模块（`galax-plugin`）为网关提供**编译期内置插件**框架。插件在构建期通过 `inventory` 注册并链接进网关二进制，由数据面在路由匹配后按阶段执行，用于认证、限流、改写、观测、缓存与流量治理等场景。

## 0. 定位与稳定性边界

当前插件体系是**封闭的内置插件集合**，不是第三方动态插件平台：

- `GatewayPlugin`、`PluginCtx` 属于 `galax-plugin` 与网关内核之间的内部契约，会随 Pingora 版本与内核演进调整，不承诺对外稳定。
- 插件钩子直接使用 Pingora 的 `Session`、`ResponseHeader`、`Option<Bytes>` 等类型与流控约定；请求级有状态插件通过 `PluginCtx` 槽位以类型擦除 `Box<dyn Any + Send + Sync>` 存取请求级状态。
- 插件元数据、配置结构体与纯配置校验集中维护在 `galax-plugin-schema`，该 crate 不依赖 Pingora，管理端（`galax-console`）与数据面共享同一份元数据与校验入口。
- 外部扩展能力不会直接复用本 trait，而应通过后续独立的领域协议层实现；在协议层落地前，不应向第三方承诺实现 `GatewayPlugin` 即可接入。

## 1. 核心特征接口与执行生命周期

所有内置插件实现 `GatewayPlugin` trait，覆盖与 Pingora 代理生命周期对齐的 7 个阶段：

| 阶段 | 钩子方法 | 同步/异步 | 语义 |
| :--- | :--- | :--- | :--- |
| 请求过滤 | `request_filter` | 同步优先，可返回 `HookOutput::Pending` | 路由匹配后、选点前执行；可修改请求或返回 `PluginAction::ShortCircuit` |
| 上游选点过滤 | `upstream_peer_filter` | 同步 | 在负载均衡候选集 `PeerCandidates` 上原地筛选、重排或回退 |
| 请求体过滤 | `request_body_filter` | 同步优先，可返回 `HookOutput::Pending` | 按分块流式处理请求体；可扣留、改写、短路或释放 |
| 响应头过滤 | `response_filter` | 同步 | 上游响应头返回后、写回客户端前修改响应头 |
| 响应体过滤 | `response_body_filter` | 同步 | 按分块流式处理响应体；只能继续或截断（`ResponseBodyAction`） |
| 代理异常通知 | `on_proxy_error` | 同步 | 上游建连/响应失败且错误归属上游时回调，用于熔断等统计 |
| 日志回调 | `logging` | 同步 | 请求/连接生命周期结束阶段执行，用于日志与状态收尾 |

关键设计取舍：

- **同步优先**：请求类钩子返回 `HookOutput<T>`，绝大多数纯内存插件返回 `Ready`，避免每请求 `Box::pin` 堆分配；确需挂起（延迟注入、线程池卸载）时才返回 `Pending`。响应阶段沿用 Pingora 0.9 的同步流式契约。
- **洋葱顺序**：`request_filter`、`upstream_peer_filter`、`request_body_filter` 按插件 `order` 升序执行；`response_filter`、`response_body_filter`、`on_proxy_error`、`logging` 按 `order` 降序（逆序）执行。
- **阶段预分桶**：`CompiledPluginPipeline::from_plugins` 在配置/热更新期一次性按 `PluginPhases` 位掩码生成各阶段只读切片，运行期无过滤扫描；`SlottedPlugin` 为每个插件绑定编译期槽位索引。
- **错误策略**：`PluginPhase::default_error_policy` 将请求过滤、上游选点、响应头阶段默认设为 `FailClosed`，响应体、代理异常与日志阶段默认设为 `FailOpen`；安全或数据一致性敏感的插件可在 `error_policy` 中按阶段覆写（如 `ResponseTransform`、`BodySizeLimit` 在响应体阶段 FailClosed）。
- **原始路径能力声明**：需要读取路由内置路径改写前原始路径/query 的插件覆写 `needs_original_path() -> true`（如 `ApiSignature`），流水线编译期汇总为 `CompiledPluginPipeline::needs_original_path`，避免按插件名称硬编码判断与无谓字符串分配。

## 2. 插件状态与请求上下文

`PluginCtx` 在插件钩子间传递请求级状态，与网关内核私有的 `ProxyCtx` 隔离：

- **槽位隔离状态**：`PluginCtx::set_state/get_state/get_state_mut/take_state/has_state` 按 `current_slot` 以类型擦除 `Box<dyn Any + Send + Sync>` 存取状态，避免每请求 `HashMap` 分配并让插件框架不依赖具体内置插件状态类型。全局插件与路由插件挂载同类有状态插件时互不覆盖；`slot_states` 底层 `Vec` 通过线程本地有界池跨请求复用，代价是每次状态写入产生一次状态对象装箱分配。
- **字段封装**：`PluginCtx` 字段仅在 `galax-plugin` 内部可见，内核读写通过公开访问方法完成，避免外部调用方依赖不断扩张的字段布局。
- **请求级共享资源**：`BodyMemoryBudget` 以 RAII 租约管理全局请求体缓冲内存；`SharedRequestBody` 让同一请求上多个全量请求体插件复用单份缓冲与配额；`PluginCtx` 还缓存已解析 JSON DOM 供先序校验插件与后序转换插件复用。
- **构建期上下文**：`PluginBuildContext` 向插件注入服务发现解析器、全局请求体内存预算与响应缓存池等运行依赖，避免插件直接耦合引擎内部对象。

## 3. 插件元数据、注册与配置校验

### 3.1 单一事实源与编译期注册

- `galax-plugin-schema` 为每个内置插件定义配置结构体、`PluginMeta` 展示元数据与纯配置校验函数，并通过 `inventory::submit!` 提交 `PluginSchema`。`all_plugin_metas()`、`find_plugin_schema()`、`validate_plugin_config()` 均由该注册表提供。
- `galax-plugin` 中每个插件通过 `register_plugin!` 宏向 `inventory` 提交 `PluginDescriptor`（仅含创建器），创建器由 `AutoPluginCreator<F>` 复用 `GatewayPluginWithConfig` 配置类型生成；展示元数据直接从 `galax-plugin-schema` 获取，不再保存第二份副本。
- 插件展示名称通过 schema 的 `META.name` 统一引用，`meta.rs` 测试校验运行期创建器名称与 schema 注册元数据一一对应，避免双源漂移。

### 3.2 校验与构建双入口收敛

- 管理端预检调用 `galax_plugin_schema::validate_plugin_config`。
- 数据面工厂 `PluginRegistry::validate` / `AutoPluginCreator::validate` 同样委托 `galax_plugin_schema::validate_plugin_config`，校验实现只维护在 schema 层。
- 插件 `GatewayPluginWithConfig` 只负责 `create_with_config` 实例构造；构造期仍会做必要防御性校验（例如 `Mock` 响应头编译、`ApiSignature` 语义校验），但判据与 schema 层保持一致。
- `parse_plugin_config` 的 JSON 反序列化实现也收敛在 schema crate，插件侧包装仅补充 `PluginError` 上下文。

### 3.3 热更新与实例缓存

网关构建/热更新时按 `(作用域, 序号, 插件名)` 缓存插件实例：

- 配置 `args` 相等时直接复用实例，不重新构造。
- 配置变化时优先尝试 `fork_with_config` 派生代际独立的新实例；插件只允许构造新实例，禁止原地修改配置，避免同一请求跨阶段看到不同配置。
- 需要保留运行态共享的插件（如 `ResponseCache` 共享缓存池、`ConcurrencyLimit` 共享计数表）在 `fork_with_config` 中显式克隆共享句柄；无法安全共享状态时返回 `None` 由工厂重新创建。
- 路由合并全局插件与路由插件后按 `order` 稳定排序，编译成共享的 `CompiledPluginPipeline`；孤儿实例由缓存清理逻辑回收。

## 4. 内置插件清单（29 个）

| 插件名称 | 主要阶段 | 核心能力 |
| :--- | :--- | :--- |
| `Header` | request_filter / response_filter | 请求/响应头 Add / Set / Remove 规则，按目标阶段构建期分桶（整合旧 Add/Set/Remove 系列头插件） |
| `RateLimit` | request_filter | 单机限流，令牌桶 / 滑动窗口，支持总量、IP、Header 维度 |
| `ConcurrencyLimit` | request_filter / logging | 并发限制，支持全局与客户端 IP 维度 |
| `AdaptiveConcurrency` | request_filter / logging | 基于 CPU 水位与延迟梯度的自适应并发保护 |
| `CircuitBreaker` | request_filter / response_filter / on_proxy_error / logging | 失败率与慢调用率熔断，半开探测与探测归属校验 |
| `TrafficRouting` | request_filter / upstream_peer_filter | 全链路流量路由、染色头/Baggage 透传与级联回退 |
| `CanarySplit` | upstream_peer_filter | 按实例 metadata 标签与权重百分比灰度切流 |
| `TrafficMirror` | request_filter / request_body_filter | 异步流量镜像，采样、请求体镜像、敏感头剥离与并发上限 |
| `GrpcGovernance` | request_filter / response_filter / logging | gRPC 超时收敛、状态码提取与 HTTP 状态映射 |
| `Redirect` | request_filter | 静态 3xx 重定向，校验 Location 头合法性 |
| `IPRestriction` | request_filter | IP / IPv4 与 IPv6 CIDR 黑白名单，可选信任代理头 |
| `TimeBasedAccess` | request_filter | 按时段/星期/日期规则访问控制，秒级决策缓存 |
| `Waf` | request_filter / request_body_filter | 上下文解码归约、纯 Rust 词法/结构检测与 CRS 来源高置信度规则子集、细粒度例外白名单、异常评分与 Redis 动态封禁 |
| `Cors` | request_filter / response_filter | CORS 预检短路与响应头统一注入/剥离 |
| `BodySizeLimit` | request_filter / request_body_filter / response_body_filter | 请求与响应体大小限制，支持流式累计 |
| `ResponseCache` | request_filter / response_filter / response_body_filter | RFC 7234 内存响应缓存，Vary/凭据隔离、条件请求 304 |
| `Compression` | response_filter | 基于 Pingora 原生压缩模块的 Gzip/Brotli/Zstd 协商压缩 |
| `RequestDecompression` | request_filter / request_body_filter | 请求体 Gzip/Brotli/Zstd 有界解压，防 Zip Bomb |
| `ApiSignature` | request_filter / request_body_filter | HMAC-SHA256 签名与时间戳/重放校验，可选请求体摘要 |
| `Jwt` | request_filter | JWT 多算法验签、声明校验、claims 注入与凭据剥离 |
| `ApiKey` | request_filter | 多 Header/Query API Key 校验、Client ID 注入与凭据剥离 |
| `BasicAuth` | request_filter | Basic Auth 账密校验、恒定时间比较与用户名注入 |
| `RequestValidator` | request_filter / request_body_filter | 请求体 JSON Schema 校验，支持选择性 Schema 裁剪与 DOM 缓存 |
| `RequestTransform` | request_filter / request_body_filter | JSON 请求体字段 set/remove/rename，零 DOM 流式补丁回退 |
| `ResponseTransform` | response_filter / response_body_filter | JSON 响应体字段转换，失败按策略放行或 500 |
| `Mock` | request_filter | 固定状态码、响应体、响应头与延迟的模拟响应 |
| `FaultInjection` | request_filter | 按概率/条件注入延迟或指定状态码中断 |
| `RequestId` | request_filter / response_filter | 请求 ID 沿用/生成与请求/响应头注入 |
| `DebugHeaders` | request_filter / response_filter | 调试触发时注入路由、插件列表、上游与耗时诊断头 |

## 5. WebSocket 场景下的插件兼容性

Galax 基于 Pingora 原生透传能力支持 WebSocket 代理：网关只负责完成 HTTP 握手阶段的路由、鉴权与负载均衡，不解析也不干预升级后的 WS 字节流。因此插件仅作用于握手及连接收尾阶段：

| 阶段 | WebSocket 下行为 |
| :--- | :--- |
| `request_filter` | 握手前执行一次，鉴权、限流、签名、路由染色等语义与 HTTP 一致 |
| `upstream_peer_filter` | 握手前选点时执行一次 |
| `request_body_filter` | WS 握手请求通常无请求体，按空请求体处理 |
| `response_filter` | 仅对上游 `101 Switching Protocols` 响应头执行一次，无法修改升级后的帧流 |
| `response_body_filter` | 不处理升级后的 WebSocket 字节流 |
| `on_proxy_error` | 握手阶段上游建连/响应失败时可能触发 |
| `logging` | 连接生命周期结束阶段触发，用于日志与指标收尾 |

内置插件兼容性提示：

| 插件 | 兼容性 | 注意事项 |
| :--- | :--- | :--- |
| `Header` | 安全 | 不要在请求/响应规则中移除 `Upgrade`、`Connection`、`Sec-WebSocket-*` 等握手关键头 |
| `RateLimit` | 安全 | 握手前限流；按 IP/Header 维度时同一客户端的多次 WS 连接会累计计数 |
| `TrafficRouting` | 安全 | 握手前完成流量染色与上游实例过滤 |
| `IPRestriction` | 安全 | 握手前执行访问控制 |
| `Cors` | 安全 | 仅短路 OPTIONS 预检；WS 握手为 GET，不受预检逻辑影响 |
| `BodySizeLimit` | 安全 | WS 握手无请求体，自动放行 |
| `ApiSignature` | 误配风险 | WS 握手请求通常不携带签名参数，会触发 401 短路；WS 路由不应挂载 |
| `Redirect` | 误配风险 | 无条件短路，挂载到 WS 路由会拦截所有握手 |
| `CircuitBreaker` | 安全 | 101 响应记为成功；连接异常断开由日志阶段收尾 |
| `RequestId` | 安全 | 为握手请求注入追踪头，便于全链路关联 |

> 设计原则：当前不在代码层对上述误配做硬性拦截；将不合适的插件挂载到 WS 路由属于配置错误，通过文档明确边界。
