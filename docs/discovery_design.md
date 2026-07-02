# Galax 服务发现设计文档

服务发现模块（`galax-discovery`）负责管理微服务集群中物理服务实例（`ServiceInstance`）的生命周期。它通过定义统一的发现接口，支持本地静态配置源和动态注册中心源的共存与无缝切换，实现实例的自动发现与热更新。

---

## 1. 核心接口与数据模型

### 1.1 服务实例模型 `ServiceInstance`
每个物理服务节点抽象为 `ServiceInstance`，定义如下：
- `instance_id`: 实例唯一标识（如 `ip:port#service_name`），用于多源发现时的实例去重。
- `service_name`: 所属微服务的名称。
- `ip` 与 `port`: 物理节点的 IP 和端口。
- `tags`: 标签列表，常用于版本控制或灰度发布（如 `version=v1`、`gray`）。
- `weight`: 实例权重（默认 100），供加权负载均衡算法使用。
- `active_conns`: 活跃连接数（使用线程安全的原子计数 `Arc<AtomicUsize>`），用于最少连接数（Least Connections）负载均衡决策。

### 1.2 客户端特征接口 `DiscoveryClient`
所有的服务发现源必须实现 `DiscoveryClient` trait：

```rust
#[async_trait]
pub trait DiscoveryClient: Send + Sync {
    // 获取发现客户端名称，如 "Static"、"Nacos"
    fn client_name(&self) -> &str;
    
    // 物理拉取：获取指定服务当前的健康可用实例列表
    async fn get_instances(&self, service_name: &str) -> Result<Vec<ServiceInstance>>;
    
    // 获取注册中心当前存在的所有微服务名称列表（主要供动态路由发现服务使用）
    async fn get_services(&self) -> Result<Vec<String>>;
    
    // 订阅变动：传入回调函数，当服务节点变动时，注册中心应主动推送最新列表并触发回调
    async fn subscribe(
        &self,
        service_name: &str,
        callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
    ) -> Result<()>;
}
```

---

## 2. 服务发现源实现

```mermaid
graph TD
    Composite[CompositeDiscoveryClient] -->|复合管理| Static[StaticDiscoveryClient]
    Composite -->|复合管理| Nacos[NacosDiscoveryClient]
    
    Static -->|从本地配置读取| ConfigFile[(gateway.yaml / Static Config)]
    Nacos -->|通过 nacos-sdk-rust| NacosServer[Nacos 注册中心]
    
    NacosServer -->|变动推送事件| NacosListener[NacosListener]
    NacosListener -->|触发回调| Composite
    Composite -->|聚合多源去重并排序| Callback[触发外部 LB 实例更新]
```

### 2.1 静态配置发现 `StaticDiscoveryClient`
- **定位**：用于本地调试、固定 IP 资源的直连代理或容器化环境下的固定 DNS 服务。
- **机制**：在 `gateway.yaml` 配置中指定静态服务的 IP、端口和权重。网关启动时一次性载入内存，不支持运行期变更推送。

### 2.2 动态注册中心发现 `NacosDiscoveryClient`
- **定位**：基于微服务架构（Spring Cloud 等）的生产网关，提供服务实例的自动发现与下线清理。
- **机制**：
  - 基于官方的 `nacos-sdk` Rust 版本。
  - 支持带用户名密码的 HTTP 认证插件（`enable_auth_plugin_http`）。
  - **按需拉取**：调用 `select_instances` 拉取 healthy_only 且已启用的实例列表。将 Nacos 的 `weight` 映射为网关的百分制权重，从实例的 `metadata` 自动提取 `version` 和 `tag` 作为过滤标签。
  - **动态订阅（Push 机制）**：实现 Nacos 的 `NamingEventListener` 特征。当 Nacos 服务端发生实例变动时，会向网关推送 `NamingChangeEvent` 变动事件，NacosListener 捕获事件后将最新的健康实例转换为网关模型，执行回调推送更新。

### 2.3 复合多源发现 `CompositeDiscoveryClient`
- **定位**：实现静态资源与动态微服务发现并存。例如，开发环境中的特定服务直连本地开发机，其他服务走 Nacos 注册中心。
- **并发与同步设计**：
  1. **并发拉取**：在订阅初始化时，并发地向所有子客户端发送 `get_instances` 请求，且每个请求配置 1 秒超时限制（`tokio::time::timeout`），确保任何一个子源响应慢或故障时不挂死主线程。
  2. **去重合并**：对获取到的多源实例进行去重，去重规则基于 `instance_id`。
  3. **并发安全的极速更新缓存**：内部维护一个线程安全的 `Arc<Mutex<Vec<Vec<ServiceInstance>>>>` 缓存（对应每个子客户端）。当任何一个子源产生变动推送时，在同步锁（StdMutex）保护下极速重写对应索引的列表，并快速在当前执行线程触发回调，0 协程调度延迟，保证无锁化负载均衡器（ArcSwap）的平滑切换。
