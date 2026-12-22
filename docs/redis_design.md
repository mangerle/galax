# Galax Redis 分布式后端设计文档

本文档阐述 Galax 网关共享 Redis 分布式后端（[crates/galax-model/src/redis/mod.rs](../crates/galax-model/src/redis/mod.rs)、[crates/galax-core/src/redis/mod.rs](../crates/galax-core/src/redis/mod.rs) 与 [crates/galax-plugin/src/redis.rs](../crates/galax-plugin/src/redis.rs)）的架构选型、配置模型、生命周期管理以及 `redis-rs 1.8.5` 的真实行为边界。

---

## 1. 架构目标与驱动选型

Redis 后端为多副本网关集群提供统一的分布式协同原语，目前支撑 **分布式 `RateLimit`（限流）**、**`OidcAuth` 有状态会话** 与 **`Waf` 高频攻击 IP 动态封禁**，后续可直接复用于 AI 网关 Token 限流：

- **关闭即零开销**：`redis.enabled: false`（默认）时不建立任何网络连接、不启动后台维护任务，不影响本地限流与无状态加密 Cookie 会话。
- **驱动解耦**：插件层仅依赖极薄的异步 trait `RedisService`（`get` / `set_ex` / `del` / `eval_rate_limit` / `eval_i64_script`），不直接依赖具体驱动 crate；底层统一采用 **`redis` (`redis-rs`) 1.8.5**（启用 `acl`、`script`、`tokio-comp`、`connection-manager`、`cluster-async`、`tls-rustls`、`tokio-rustls-comp`），直接复用工作区 `socket2 0.6` 与 `rustls 0.23`。
- **单机与集群按模式独立封装**：
  - 单机模式（`standalone`）：构建 `pool.size` 个 `ConnectionManager` 做无锁轮询分片，内置断线自动重连、指数退避与有界流水线背压。
  - 集群模式（`cluster`）：复用共享 `ClusterConnection`，自动处理槽位路由与 `MOVED` / `ASK` 重定向。
- **延迟初始化与全路径超时**：`from_config` 阶段仅构建纯配置对象，避免无 Tokio Runtime 上下文触发 panic；所有热路径命令统一包裹 `tokio::time::timeout` / `timeout_at`，防止半开 TCP 无限挂起。
- **默认跳过 `CLIENT SETINFO`**：单机建连默认调用 `set_skip_set_lib_name()`，避免老版本 Redis（< 7.2）或兼容代理报未知子命令并省去一次握手 RTT。

```mermaid
flowchart LR
    Config["gateway.yaml redis 段"] --> Build["RedisBackend::from_config (纯配置校验)"]
    Build --> Loop["ControlPlaneService: run_lifecycle_loop"]
    Loop --> Driver["RedisDriver: Standalone(Vec<ConnectionManager>) | Cluster(ClusterConnection)"]
    Loop --> Probe["首连/周期探活 (PING / CLUSTER SLOTS) 维护 is_connected()"]
    Loop --> Warm["有界 mpsc 消费集群全主节点 SCRIPT LOAD 预热 (10s 防抖)"]
    Plugins["RateLimit / OidcAuth / Waf"] --> Trait["RedisService trait"]
    Trait --> Driver
```

---

## 2. 启动配置模型（`gateway.yaml`）

配置结构体为 `RedisConfig`（`#[serde(deny_unknown_fields)]`），所有字段均已真实接线至 `redis-rs 1.8.5`。

### 2.1 单机模式示例

```yaml
redis:
  enabled: true
  key_prefix: "galax:"
  username: null
  password: null
  topology:
    mode: standalone
    host: "127.0.0.1"
    port: 6379
    database: 0
  tls:
    enabled: false
    # ca_cert: /etc/ssl/redis-ca.pem
    # client_cert: /etc/ssl/client.crt
    # client_key: /etc/ssl/client.key
  pool:
    size: 4
    max_command_buffer_len: 1024
    connect_timeout_ms: 5000
    command_timeout_ms: 200
    max_command_attempts: 3
    fail_fast: false
  reconnect:
    max_attempts: 0
    min_delay_ms: 100
    max_delay_ms: 10000
    base: 2
  tcp:
    nodelay: true
    keepalive_secs: 30
    # linger_ms: 1000
```

### 2.2 集群模式示例

仅 `topology` 段切换为 `mode: cluster`，其余 `tls` / `pool` / `reconnect` / `tcp` 字段共用：

```yaml
redis:
  enabled: true
  key_prefix: "galax:"
  topology:
    mode: cluster
    nodes:
      - "127.0.0.1:7001"
      - "127.0.0.1:7002"
      - "127.0.0.1:7003"
    health_probe_interval_secs: 30
    max_redirections: 5
```

---

## 3. 字段说明与校验范围

### 3.1 顶层与拓扑（`topology`）

| 字段 | 类型 | 默认值 | 校验规则与说明 |
| :--- | :--- | :--- | :--- |
| `enabled` | `bool` | `false` | Redis 分布式后端总开关 |
| `key_prefix` | `String` | `"galax:"` | 全局键空间前缀（长度 `<= 64` 字节），多环境共享 Redis 时用于隔离 |
| `username` | `Option<String>` | `None` | 可选 Redis 6+ ACL 用户名 |
| `password` | `Option<SecretString>` | `None` | 可选认证密码，`Debug` 输出自动脱敏 |
| `topology.mode` | `standalone` \| `cluster` | `standalone` | 互斥部署拓扑 |
| `topology.host` / `port` / `database` | `String` / `u16` / `u8` | `"127.0.0.1"` / `6379` / `0` | 仅单机模式；`host` 非空，`port > 0` |
| `topology.nodes` | `Vec<String>` | 必填 | 仅集群模式；至少一个 `host:port`（兼容 IPv6 `[::1]:6379`） |
| `topology.health_probe_interval_secs` | `u64` | `30` | 仅集群模式；范围 `0..=3600`。定期执行 `CLUSTER SLOTS` 探活并更新 `is_connected()`；`0` 回落默认 `15s`。**注意**：实际槽位路由表刷新由 `redis-rs` 在遇 `MOVED`/`ASK` 或断线时自动触发 |
| `topology.max_redirections` | `u32` | `5` | 仅集群模式；范围 `1..=32`。控制 `MOVED`/`ASK` 重定向与重试次数基线（实际传递 `max(max_redirections, pool.max_command_attempts)`） |

### 3.2 连接池、超时与背压（`pool`）

| 字段 | 类型 | 默认值 | 校验规则与说明 |
| :--- | :--- | :--- | :--- |
| `size` | `usize` | `4` | 范围 `1..=128`。单机模式下并发轮询的 `ConnectionManager` 分片数（集群模式复用共享 `ClusterConnection`） |
| `max_command_buffer_len` | `usize` | `1024` | 范围 `16..=65536`。内部流水线、并发与写背压上限（严禁无界队列） |
| `connect_timeout_ms` | `u64` | `5000` | 范围 `1..=60000`。TCP/TLS 建连超时 |
| `command_timeout_ms` | `u64` | `200` | 范围 `1..=60000`。常规命令默认超时（集群同时用作 `overall_response_timeout`） |
| `max_command_attempts` | `u32` | `3` | 范围 `1..=10`。集群建连/命令因闪断触发的最大尝试次数 |
| `fail_fast` | `bool` | `false` | `true` 时首次探活失败将 `RedisMaintenance` 作为 `Critical` 任务退出并触发控制面 `runtime.fail()`；`false` 时降级启动并在后台自动重连 |

### 3.3 指数退避重连（`reconnect`）、TLS（`tls`）与 TCP（`tcp`）

| 字段 | 类型 | 默认值 | 校验规则与说明 |
| :--- | :--- | :--- | :--- |
| `reconnect.max_attempts` | `u32` | `0` | 仅单机模式；`0` 表示沿用 `redis-rs` 默认重试次数 |
| `reconnect.min_delay_ms` / `max_delay_ms` | `u32` | `100` / `10000` | `min_delay_ms > 0` 且 `max_delay_ms >= min_delay_ms` |
| `reconnect.base` | `u32` | `2` | 指数退避底数，必须 `>= 2` |
| `tls.enabled` | `bool` | `false` | 开启 `rediss://` / TLS 加密传输 |
| `tls.ca_cert` | `Option<String>` | `None` | 可选自定义 CA 根证书 PEM 路径；未设时使用系统根证书库 |
| `tls.client_cert` / `client_key` | `Option<String>` / `Option<SecretString>` | `None` | 启用 mTLS 时必须成对配置，启动校验检查文件存在与私钥权限 |
| `tcp.nodelay` | `bool` | `true` | 是否启用 `TCP_NODELAY` |
| `tcp.keepalive_secs` | `Option<u64>` | `Some(30)` | TCP Keepalive 空闲秒数（设为 `null` 关闭；非空时须 `> 0`） |
| `tcp.linger_ms` | `Option<u64>` | `None` | 可选 `SO_LINGER` 毫秒数 |

---

## 4. 集群兼容性与 `SCRIPT LOAD` 预热机制

1. **单 Key 约束（无 `CROSSSLOT`）**：内置 4 个限流 Lua 脚本（`token_bucket.lua`、`sliding_window.lua`、`warm_up.lua`、`queue.lua`）均仅操作单一 `KEYS[1]`，天然兼容 Redis Cluster 哈希槽分布。
2. **`NOSCRIPT` 回退与防抖广播预热**：
   - 热路径优先执行 `EVALSHA`，收到 `ServerErrorKind::NoScript` 后在同一 `deadline` 内自动回退 `EVAL`。
   - 集群模式下向容量为 `16` 的有界队列投递预热请求（按脚本 SHA-1 执行 `10s` 冷却防抖，满队丢弃），由生命周期循环通过 `MultipleNodeRoutingInfo::AllMasters` 向全部主节点广播 `SCRIPT LOAD`。
3. **`is_connected()` 实时性**：首连探活、周期探活（集群 `CLUSTER SLOTS`、单机 `PING`）与业务命令结果共同维护原子标志位；遇到断开/IO/超时错误立即置 `false`。

---

## 5. 本地集成测试

启动本地 Redis（单机 `127.0.0.1:6379` 与可选 3 节点集群 `127.0.0.1:7001/7002/7003`）后，可执行 [redis_live.rs](../crates/galax-core/tests/redis_live.rs)：

```bash
cargo test -p galax-core --test redis_live -- --ignored --nocapture
```

> 限流插件的分布式模式（`Exact` / `Batch`、`WarmUp` / `Queueing`）与 `OidcAuth` Redis 会话用法请参阅 [plugin_usage.md](./plugin_usage.md)。
