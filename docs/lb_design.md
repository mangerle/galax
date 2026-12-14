# Galax 负载均衡设计文档

负载均衡模块（`galax-lb`）是网关的流量决策核心，它负责在接收到针对微服务的请求时，从该服务健康的物理实例列表中挑选出一个最合适的实例进行转发。该模块采用无锁化设计保证高性能，同时引入了 SingleFlight 懒加载机制，避免在启动时同步大量无用配置。

---

## 1. 核心设计与数据流

负载均衡模块的主要架构如下所示：

```mermaid
graph TD
    Request[一笔请求进入] -->|1. get_or_create_load_balancer| Registry[LoadBalancerRegistry]
    
    subgraph Registry 内部 (懒加载控制)
        Registry -->|2. 检查 OnceCell 缓存| OnceCell{已初始化?}
        OnceCell -->|否| InitAsync[3. 异步拉取实例 & 订阅变动]
        OnceCell -->|是| SLB[4. 返回 ServiceLoadBalancer]
        InitAsync --> SLB
    end

    subgraph ServiceLoadBalancer 内部 (无锁高并发)
        SLB -->|5. 从 ArcSwap 加载热路径快照| AtomicLoad[ArcSwap<CompiledBackendSet>]
        AtomicLoad -->|6. 预编译选择器直接分派| Balancer[RoundRobin / WRR / P2c / LeastConn / ConsistentHash...]
        Balancer -->|7. 决策输出| SelectedInstance[目标服务实例]
    end
    
    SelectedInstance -->|8. 增加活跃连接计数| ActiveAdd[active_conns +1]
```

---

## 2. 核心组件设计

### 2.1 懒加载与 SingleFlight 保护
- **设计痛点**：传统网关在启动时，会全量拉取注册中心上所有微服务的实例列表并建立长连接订阅。若注册中心上服务数有成百上千，这会产生极长的网关启动时间，且许多无流量的微服务白白占用了订阅资源。
- **Galax 方案**：
  1. 负载均衡注册表 `LoadBalancerRegistry` 内部通过 `cells: DashMap<String, LoadBalancerCell>` 承载服务级懒加载细胞，并配合 `ready_cache: ArcSwap<HashMap<String, Arc<ServiceLoadBalancer>>>` 提供数据面纯无锁只读查找。
  2. 当第一笔请求命中某个微服务路由时，才会触发对应 `OnceCell` 的懒加载初始化。
  3. 懒加载初始化包含两个步骤：一是物理拉取该服务在注册中心的第一批实例；二是向服务发现客户端订阅该服务的实例变动事件。
  4. 使用 `OnceCell` 的 `get_or_init` 能保证在极高并发的“首笔请求”冲突下，仅有一个协程执行物理拉取和订阅，其余协程排队等待其完成（SingleFlight），避免并发轰炸注册中心。

### 2.2 无锁化实例更新与并发驱逐
- **无锁读写**：`ServiceLoadBalancer` 内部维护全量节点快照 `all_nodes: ArcSwap<Vec<Arc<LbNode>>>` 与热路径编译快照 `compiled: ArcSwap<CompiledBackendSet>`（并辅以 `policy_views: DashMap<LbPolicy, Arc<CompiledBackendSet>>` 承载非基准策略视图）。转发请求时，工作线程直接调用 `compiled.load()` 获取只读快照，零加锁开销；实例或健康状态变更时重新编译并调用 `store(...)` 完成原子切换。
- **策略代际隔离**：每条运行路由在编译时固化 `LbPolicy`。策略热更新后，新路由使用新策略，旧请求继续使用旧策略对应的编译视图；节点、健康状态、连接计数和发现订阅保持共享，不驱逐 LB 实例，也不让在途请求经历半旧半新的选择语义。

### 2.3 主动健康检查与原子状态机（Active Health Check）
- **机制**：内置后台探针定时对实例进行 TCP / HTTP 探测。
- **位打包原子状态转换**：探测状态记录（`HealthState`）基于单个 `AtomicU64` 位打包的无锁原子状态机实现，通过原子 CAS 安全更新健康标志与连续成功/失败计数并执行 Healthy/Unhealthy 状态翻转，杜绝多探测器并发更新时的计数覆盖与抖动。

---

## 3. 负载均衡算法实现

负载均衡器不通过动态分派 trait 执行选点，而是由 `CompiledBackendSet` 根据 `LbPolicy` 预编译对应选择器并直接分派，共提供 7 种内置策略：

### 3.1 经典均衡算法
1. **轮询（Round Robin）**：无状态地循环轮转索引挑选实例。
2. **随机（Random）**：随机挑选实例，分散流量。
3. **加权轮询（Weighted Round Robin - WRR）**：
   - 算法采用经典平滑加权轮询实现。
   - 能够根据实例配置的不同权重进行均匀分配，避免权重高的节点连续承受大量请求。
4. **加权随机（Weighted Random）**：
   - 根据节点权重比率计算总区间，随机生成落点来挑选对应的实例。
5. **一致性哈希（ConsistentHash）**：
   - 基于请求键（如客户端源 IP）计算一致性哈希，保证同一键的请求尽可能稳定路由至同一后端实例，并在节点扩缩容时最小化映射迁移。

### 3.2 动态负载与工业级均衡算法
1. **最少连接数（Least Connections）**：
   - 机制：网关在每次连接实例前，会让 `active_conns` 计数自增 1，请求结束归还连接时让 `active_conns` 自减 1。
   - 决策：在决策时，遍历所有物理节点，挑选当前 `active_conns` 最小的节点。此算法能有效防止由于某些节点处理响应过慢导致的请求堆积，实现按节点处理能力的动态负载均衡。
2. **P2c（Power of Two Choices）二选一负载均衡**：
   - 机制：在高负载的大型集群中，最少连接数算法（Least Connections）在每次选择时需要遍历全量节点，且容易产生“羊群效应”（多个工作线程同时挑选了当前连接数最少的那个节点，导致该节点瞬间被打爆）。
   - 实现：随机挑选两个不同的候选节点，然后在这两个节点中比较它们当前的活跃连接数（`active_conns`），最终挑选负载低的那一个。该算法既避免了全量遍历（复杂度从 $O(N)$ 降到 $O(1)$），又成功化解了“羊群效应”，是分布式系统的经典设计。
