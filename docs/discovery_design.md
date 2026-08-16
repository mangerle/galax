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
- **定位**：用于本地调试、固定 IP 资源的直连代理或容器化环境下的固定服务。
- **机制**：在配置中指定静态服务的 IP、端口和权重。网关启动时载入内存，支持配置热更新通知。

### 2.2 动态注册中心发现 `NacosDiscoveryClient`
- **定位**：基于微服务架构（Spring Cloud / Nacos）的生产网关，提供服务实例的自动发现与下线清理。
- **机制**：
  - 基于官方 `nacos-sdk` Rust 版本，支持用户名密码认证。
  - **按需拉取与健壮权重解析**：拉取健康实例时，对 `inst.weight` 进行防御性校验（排除 `NaN`、负值与异常浮点数），非法时安全回退至基准默认权重 100。
  - **动态订阅与孤儿清理**：在 `subscribe` 发生 5s 超时时，自动触发异步 `unsubscribe` 兜底注销，防止在 SDK 内部遗留孤儿 Listener 与连接泄漏。

### 2.3 Netflix Eureka 发现 `EurekaDiscoveryClient`
- **定位**：兼容 Spring Cloud Eureka 体系的服务发现客户端。
- **机制**：
  - 基于 HTTP REST API 定时轮询 Eureka Server 获取实例列表。
  - **细粒度无锁指纹比对**：持锁仅做轻量订阅者回调列表快照后立即释放互斥锁，在锁外执行全量实例指纹计算与变更 Diff，杜绝长时间占锁阻塞并发订阅。

### 2.4 DNS 域名解析发现 `DnsDiscoveryClient`
- **定位**：针对 Kubernetes Headless Service、外部域名或动态 DNS 解析。
- **机制**：
  - 基于异步 `tokio::net::lookup_host` 进行 DNS 解析并将 IP 列表映射为实例。
  - **重试上限防护**：一次性域名解析失败时，重试任务引入 `MAX_ONE_SHOT_RETRIES = 5` 最大重试次数上限，超过上限后优雅退出并记录错误，防止后台无限循环泄漏。

### 2.5 复合多源发现 `CompositeDiscoveryClient`
- **定位**：实现静态资源、Nacos、Eureka、DNS 多源并存与统一聚合。
- **并发与同步设计**：
  1. **并发拉取**：在订阅初始化时，并发地向所有子客户端发送请求并配置超时限制，避免单源故障挂死。
  2. **去重合并与优先级保持**：基于 `instance_id` 去重；热更新同 ID 发现源时采用**原位替换**并保留原始 `sub.order` 索引位置，保证“配置序首源胜出”的合并规则不会因热重载而产生抖动。
  3. **并发安全的极速更新缓存**：内部维护线程安全的子源缓存，任何子源产生变动推送时极速重写并触发负载均衡器（ArcSwap）原子切换。
