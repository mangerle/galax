# Galax 服务发现设计文档

服务发现模块（`galax-discovery`）负责管理微服务集群中物理服务实例（`ServiceInstance`）的生命周期。它通过定义统一的发现接口，支持本地静态配置源和动态注册中心源的共存与无缝切换，实现实例的自动发现与热更新。

---

## 1. 核心接口与数据模型

### 1.1 服务实例模型 `ServiceInstance`
每个物理服务节点抽象为纯不可变值对象 `ServiceInstance`，定义如下：
- `instance_id`: 实例唯一标识（缺省兜底格式为 `ip#port#service`），用于多源发现时的实例去重。
- `service_name`: 所属微服务的名称。
- `ip` 与 `port`: 物理节点的 IP 和端口。
- `metadata`: 元数据映射（`HashMap<String, String>`），用于版本控制、灰度发布等扩展属性（无独立 `tags` 字段）。
- `weight`: 实例权重（默认 100），供加权负载均衡算法使用。
- `sni_host`: 可选 TLS SNI 主机名（`Option<String>`），用于 HTTPS 上游握手校验。

> 注：运行时活跃连接数（`active_conns`）不属于服务发现静态实例模型，而是维护在 `galax-lb` 的 `LbNode` 中。

### 1.2 查询契约 `DiscoveryQuery` 与订阅契约 `DiscoveryClient`
服务发现源按职责实现两个契约：运行态/管理面只依赖只读查询接口，数据面依赖订阅与生命周期接口。

```rust
pub type InstanceSnapshot = Arc<[Arc<ServiceInstance>]>;

#[async_trait]
pub trait DiscoveryQuery: Send + Sync {
    // 获取发现客户端名称，如 "Static"、"Nacos"、"Dns"、"Eureka"
    fn client_name(&self) -> &str;

    // 获取客户端唯一标识（对应配置 id，用于运行期增删定位）
    fn client_id(&self) -> &str;

    // 获取实例：快照型源读本地快照，订阅型源保持实时远端查询语义
    async fn get_instances(&self, service_name: &str) -> DiscoveryResult<Vec<ServiceInstance>>;

    // 获取注册中心当前存在的所有微服务名称列表（主要供动态路由发现服务使用）
    async fn get_services(&self) -> DiscoveryResult<Vec<String>>;

    // 获取所有微服务名称及其来源类型
    async fn get_services_with_source(&self) -> DiscoveryResult<Vec<(String, String)>>;
}

#[async_trait]
pub trait DiscoveryClient: DiscoveryQuery {
    // 优雅释放资源（断开长连接、注销远端订阅等），幂等且不可逆
    async fn dispose(&self) -> DiscoveryResult<()> { Ok(()) }

    // 判断当前发现源是否负责指定服务名（如单服务作用域的 DnsDiscoveryClient）
    fn supports_service(&self, _service_name: &str) -> bool { true }

    // 订阅变动：返回预置初始快照的 watch::Receiver，通过 rx.changed().await 接收增量推送
    async fn watch_service(
        &self,
        service_name: &str,
    ) -> DiscoveryResult<watch::Receiver<InstanceSnapshot>>;

    // 取消指定服务的变更订阅（下游接收端全部释放后回收远端监听资源）
    async fn unwatch_service(&self, _service_name: &str) -> DiscoveryResult<()> { Ok(()) }
}
```

服务发现源同时实现两个契约；`CompositeDiscoveryClient` 作为数据面聚合实现 `DiscoveryClient`，运行态视图仅依赖 `Arc<dyn DiscoveryQuery>`，避免获得订阅与停机权限。

### 1.3 错误模型
`DiscoveryError` 分为三类：
- `AllInstancesFailed` / `ServicesFailed`：复合聚合的整体失败；
- `OperationFailed`：单个源的操作失败，携带配置源 `id`、操作名、`DiscoveryErrorKind` 与详情；
- `DiscoveryErrorKind`：`Timeout`、`Unavailable`、`Protocol`、`Unauthorized`、`NotFound`、`Other`，供日志分级与调用方按可恢复性决策。

协议后端只抛自分域错误或经边界转换的 `OperationFailed`；运行时内核在边界统一绑定源 `id`，并保留错误类别。

统一语义约定：
- `supports_service` 为 `false` 的服务名，`watch_service` 返回 `Err`；支持但当前无实例时返回空快照流，二者不可混淆。
- 快照型源（Static、DNS、Eureka）的 `get_instances` 读取本地权威快照；Nacos 保持实时远端查询语义，避免未订阅服务缓存陈旧。
- 聚合查询语义：`get_instances` 至少一个子源成功即返回部分并集；`get_services` 严格失败；`get_services_with_source` 面向运行态展示，采用 best-effort 部分结果。
- 服务名大小写规范化由源策略统一处理（Eureka 小写，其余保持原样），并贯穿 `get_instances`、`get_services`、`watch_service`、`unwatch_service`。
- 首次订阅时源必须确保至少成功拉取一次；失败返回 `Err`，由 Composite 的首拉重试统一接管。
- `watch_service` 通道生命周期：客户端活跃且订阅有效期间，发现层内部负责子源重连并保持通道打开；通道关闭代表订阅终态（客户端停机、订阅撤销或聚合任务异常退出），调用方不得重试已关闭通道，应按需回收并重新建立订阅。

---

## 2. 统一运行时内核

```mermaid
graph TD
    Static[Static] --> Core[SourceCore]
    Dns[DNS] --> Core
    Eureka[Eureka] --> Core
    Core --> Store[SnapshotStore 权威快照]
    Core --> Hub[WatchHub 按服务广播]
    Core --> Lifecycle[Lifecycle 停机与后台任务]
    Core --> Driver[PollingDriver 周期刷新]
    Driver --> Pull[PullBackend]
    Dns -.实现.-> Pull
    Eureka -.实现.-> Pull
    Nacos[Nacos] --> SubCore[SubscribeSource]
    SubCore --> Backend[SubscribeBackend]
    SubCore --> Registry[SubscriptionRegistry]
    SubCore --> Lifecycle
    Composite[CompositeDiscoveryClient] --> Registry
    Composite --> Aggregator[单服务聚合协程]
```

服务发现源被拆为「统一运行时内核 + 协议后端」两层：

### 2.1 快照型内核 `SourceCore`
- **适用源**：Static、DNS、Eureka。
- **职责**：维护 `service -> InstanceSnapshot` 权威缓存；统一实例差异比较（`instance_id`、`ip`、`port`、`weight`、`metadata`、`sni_host` 全字段、顺序无关）；仅向实际变化的活跃订阅者推送；统一服务名作用域与规范化策略；统一 `dispose` 停机与 `Drop` 兜底。
- **数据入口**：
  - Static 由控制面调用 `apply_all` 推送全量配置；
  - DNS/Eureka 实现 `PullBackend::pull()`，由内核完成初始拉取与周期调度。
- **初始失败语义**：客户端构造不会因远端不可达而失败；`watch_service` 在首次订阅时确保至少成功拉取一次，失败返回 `Err`，交由 Composite 的首拉重试接管；`refresh_interval > 0` 时由周期刷新恢复。源内部不再保留各自的一次性重试状态机。

### 2.2 拉取驱动 `PollingDriver`
- DNS/Eureka 共用同一轮询骨架：正常按配置间隔刷新，失败进入指数退避（上限 30 秒），成功即重置；停机由 `Lifecycle` 的取消令牌打断。
- Eureka 的 `apps_hashcode` 短路保留在 `PullBackend` 内：协议层判定无变更时返回 `PullOutcome::Unchanged`，内核跳过快照重建与广播。

### 2.3 协议后端
- **`PullBackend`**：一次全量拉取 + 字段映射。DNS 只解析单服务域名；Eureka 负责 HTTP、多 URL 游标故障漂移、hashcode 与 JSON 解析。
- **`SubscribeBackend`**：`fetch_service` / `list_services` / `subscribe` / `unsubscribe` 四个协议方法；Nacos 实现统一包裹 5 秒超时，实例映射函数 `map_nacos_instance` 与推送回调共用同一过滤口径（enabled + healthy）。
  - Nacos SDK 关闭 `naming_push_empty_protection`：全部实例不健康/被禁用或列表为空属于合法下线条数，必须广播空快照清空负载均衡池；仅 `instances = None` 的异常推送被忽略，避免误清已有快照。
  - Nacos SDK 关闭磁盘缓存（`CacheKind::None`）：网关默认不从本地磁盘缓存启动，关闭后消除每次推送的全量实例 JSON 序列化与写盘开销。服务列表级增删在 Nacos Rust SDK 中无推送订阅接口，由控制面 `dynamic_route_poll_interval_secs`（默认 1 秒）兜底轮询感知；实例级变更在订阅建立后由 gRPC 推送事件驱动。
- **`SubscribeSource<B>`**：订阅型通用内核，统一承担首次订阅取数、并发首建、失败回滚、零接收端自动退订、`dispose` 与生命周期管理。新增订阅型发现源只需实现 `SubscribeBackend`，无需再写订阅注册表与清理状态机。

### 2.4 订阅注册表 `SubscriptionRegistry`
Nacos 与 Composite 共用同一套按服务订阅状态机：
- `OnceCell` 保证并发首次订阅只初始化一次；
- 初始化失败按 `Arc::ptr_eq` 精确回滚空单元格；
- 建立接收端与注册表操作在同一把短锁内完成，避免锁外窗口被零接收端清理误摘；
- 最后一个接收端释放后自动摘除条目，并执行各源的清理动作（Nacos `unsubscribe`、Composite 聚合协程退出与子源退订）。

### 2.5 生命周期 `Lifecycle`
轮询任务、Nacos 自动退订监控统一纳入 `JoinSet`：`shutdown` 先发取消信号并限时等待任务收尾，超时才强制中止；`Drop` 保留同步取消 + 中止兜底，杜绝孤儿任务。完美对齐 `galax-config` 的 `ChangeSubscription` 生命周期模式。

### 2.6 复合多源发现 `CompositeDiscoveryClient`
- **定位**：实现静态资源、Nacos、Eureka、DNS 多源并存与统一聚合。
- **并发与同步设计**：
  1. **并发拉取**：订阅初始化时并发向所有子客户端请求并配置超时限制，避免单源故障挂死。
  2. **去重合并与优先级保持**：基于 `instance_id` 去重；同 ID 源热替换保持原始配置序，保证“配置序首源胜出”的合并规则不抖动。
  3. **单服务聚合协程**：每服务 1 个协程同时承担多源 watch 推送、断线重连与零接收端自动回收，避免 `M×N` 转发协程膨胀；订阅表复用 `SubscriptionRegistry`。
