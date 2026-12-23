# Galax L4 TCP 与 TLS SNI 透传代理设计文档

本文档阐述 Galax 网关 L4 传输层代理（TCP 原始透传与 TLS SNI 透传）的整体架构、配置模型、零依赖 ClientHello 窥探机制、负载均衡与重试策略、空闲超时优化及无锁热更新方案。

---

## 1. 设计目标与架构定位

在微服务与云原生场景中，除 HTTP/gRPC/WebSocket 等 L7 流量外，网关还需要承载数据库代理、消息队列、私有 TCP 协议以及需要端到端 TLS 加密（网关不持有后端证书）的 **TLS Passthrough** 流量。

Galax 在 `crates/galax-core/src/l4/` 中构建了与 L7 `ProxyHttp` 解耦的原生 L4 代理引擎，核心设计取向如下：

- **独立于 L7 的无锁快照**：L4 运行视图托管于独立的 `Arc<ArcSwap<L4Snapshot>>`，与 L7 `GatewayGeneration` 彻底解耦。仅当发生 `ChangeMask::L4` 变更时重新编译 L4 快照，避免与 L7 路由/插件产生双份真源或互相牵连。
- **按需零拷贝 SNI 窥探**：纯 TCP 端口零预读直接转发；仅当端口配置了 `tls_passthrough` 路由时，才在连接建立初期预读客户端首包提取 TLS ClientHello 的 SNI，并在上游建连后将原始字节一字不差地回放给后端，全程不终结 TLS。
- **共享服务发现与健康状态机**：L4 路由原生支持 `lb://<service>` / `lbs://<service>`，直接复用 `LoadBalancerRegistry` 与主动/被动健康检查，并在代际回收期通过 O(1) 引用判定保护仍在使用的负载均衡器。

```mermaid
flowchart LR
    Client["客户端 TCP / TLS 连接"] --> Listener["Pingora Service (L4ProxyApp)"]
    Listener --> LoadSnap["ArcSwap::load_full (L4Snapshot)"]
    LoadSnap --> CheckSni{"端口是否需要 SNI 窥探?"}
    CheckSni -->|"否 (纯 TCP)"| MatchTcp["匹配 tcp_default"]
    CheckSni -->|"是 (TLS Passthrough)"| Peek["预读 ClientHello (上限 16KiB / 3s)"]
    Peek --> ParseSni["零依赖 SNI 解析器"]
    ParseSni --> MatchTls["精确 SNI > 最长通配 > TLS 兜底 > TCP 默认"]
    MatchTcp --> Dial["上游拨号 (Direct 或 LB 重试)"]
    MatchTls --> Dial
    Dial --> Replay["回放预读字节 (若存在)"]
    Replay --> Relay["copy_bidirectional 双向透传 + 原子空闲超时 + 优雅排水"]
```

---

## 2. 配置模型

### 2.1 静态启动监听配置（`gateway.yaml`）

L4 监听端口属于操作系统套接字绑定资源，声明在静态启动配置 `GatewayConfig.l4_listeners` 中（`crates/galax-config/src/startup/models/network.rs`）：

```yaml
l4_listeners:
  - host: "0.0.0.0"   # 默认 0.0.0.0
    port: 9443        # 端口为 0 时自动跳过
  - port: 33060
```

启动阶段（`apps/galax/src/lib.rs`）执行两步保障：
1. **Fail-Fast 预绑定检查（`preflight_bind_check`）**：在拉起 Pingora Server 前，对每个有效 `l4_listeners` 端口同步执行 `TcpListener::bind` 探测并立即释放，防止 Pingora 后台线程静默吞掉 `AddrInUse` 错误。
2. **服务注册（`setup_l4_proxies`）**：为每个有效端口注册名为 `GalaxL4Proxy-{port}` 的 Pingora `Service<L4ProxyApp>` 并绑定 TCP 监听。

### 2.2 动态 L4 路由配置（`gateway-dynamic.yaml`）

动态业务路由声明在 `RuntimeConfig.l4_routes` 中（`crates/galax-model/src/l4.rs`），同时也支持由 Kubernetes Gateway API 的 `TLSRoute` 自动编译生成：

```yaml
l4_routes:
  # 1. TLS SNI 透传（支持精确域名与 *.example.com 通配）
  - id: "tenant-a-tls"
    listen_port: 9443
    protocol: "tls_passthrough"
    sni_hosts:
      - "api.tenant-a.example.com"
      - "*.tenant-a.example.com"
    upstream: "lb://tenant-a-tls-svc"
    idle_timeout_secs: 300

  # 2. 纯 TCP 原始透传
  - id: "mysql-proxy"
    listen_port: 33060
    protocol: "tcp"
    upstream: "10.0.1.25:3306"
    idle_timeout_secs: 600
```

| 字段 | 类型 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- |
| `id` | `String` | 必填 | L4 路由唯一标识 |
| `listen_port` | `u16` | 必填 | 绑定的 L4 监听端口（为 `0` 时编译期忽略） |
| `protocol` | `tcp` \| `tls_passthrough` | `tcp` | 透传协议类型 |
| `sni_hosts` | `Vec<String>` | `[]` | 仅 `tls_passthrough` 生效；为空时作为该端口的 TLS 兜底路由 |
| `upstream` | `String` | 必填 | 支持 `lb://<service>`、`lbs://<service>` 或直连 `host:port`（含 IPv6） |
| `idle_timeout_secs` | `Option<u64>` | `300` | 双向静默空闲超时（秒）；显式设为 `0` 也会回退到默认值 `300` |

---

## 3. 端口索引、SNI 解析与路由匹配优先级

### 3.1 端口表结构（`L4Snapshot`）

`crates/galax-core/src/l4/snapshot.rs` 将全部 L4 路由按 `listen_port: u16` 预编译为 `PortTable`：
- `tcp_default: Option<Arc<CompiledL4Route>>`：该端口的纯 TCP 默认路由（同端口取首条）。
- `tls_exact: HashMap<String, Arc<CompiledL4Route>>`：全小写精确 SNI 映射（同 Host 先到先得）。
- `tls_wildcards: Vec<(String, Arc<CompiledL4Route>)>`：包含通配符 `*` 的 SNI 规则列表。
- `tls_fallback: Option<Arc<CompiledL4Route>>`：`sni_hosts` 为空的 TLS 兜底路由。

### 3.2 零依赖 TLS ClientHello SNI 解析器

为避免在纯透传路径引入完整 OpenSSL 状态机开销，`crates/galax-core/src/l4/sni.rs` 实现了零依赖的纯字节解析器 `extract_sni_from_client_hello(buf: &[u8]) -> SniParseResult`：

1. 校验 TLS Record Header（`buf[0] == 0x16` 表示 Handshake，`buf[1] == 0x03` 表示 TLS 1.0~1.3 兼容主版本）及 Handshake Type（`0x01` 表示 ClientHello）。
2. 依次跳过 `client_version`（2B）、`random`（32B）、变长 `session_id`、`cipher_suites` 与 `compression_methods`。
3. 遍历 Extensions 查找 `extension_type == 0x0000`（`server_name`），提取 `name_type == 0x00`（`host_name`）并转换为小写 ASCII 字符串。
4. 全程采用显式边界检查与 `saturating_add`，遇到分包返回 `Incomplete` 继续读取，遇到非 TLS 或畸形报文安全返回 `NotTls` / `NoSni`，绝不 panic。

### 3.3 匹配优先级

`L4Snapshot::match_route(port, sni)` 按以下严格优先级决策：
1. **精确 SNI 命中**（`tls_exact` 小写精确匹配）；
2. **最长通配 SNI 命中**（遍历 `tls_wildcards`，调用 `galax_model::matches_wildcard_suffix`，按 `pattern.len()` 取最长匹配）；
3. **TLS 兜底路由**（`tls_fallback`）；
4. **纯 TCP 默认路由**（`tcp_default`；当无 SNI 且 `tcp_default` 为空时，仍允许回退至 `tls_fallback`）。

---

## 4. 上游拨号、负载均衡重试与双向转发

### 4.1 直连与负载均衡预绑定

- **直连目标（`CompiledL4Upstream::Direct`）**：编译期通过 `parse_direct_target` 预解析为强类型目标（支持 IPv4、IPv6 与域名），拨号期复用全局共享 `DnsResolver`，建连后启用 `TCP_NODELAY`，受全局连接超时（默认 `5s`）保护。
- **服务发现负载均衡（`CompiledL4Upstream::LoadBalanced`）**：
  - 路由内嵌代际级 `Arc<OnceLock<Arc<ServiceLoadBalancer>>>`，编译期从 `LoadBalancerRegistry::get_ready` 预播种，热路径零查表；若运行期服务尚未就绪或 watch 已关闭，则自动回退 `get_or_create_load_balancer`。
  - **建连重试与被动健康上报**：`dial_lb_with_retry` 最多尝试 `MAX_CONNECT_ATTEMPTS = 2` 次。每次选点均通过 `LbNode::acquire_in_flight_owned` 持有 RAII `InFlightGuard` 实时维护活跃连接数；建连失败或超时后立即调用 `lb.record_passive_outcome(&inst_id, false)` 触发被动熔断统计，并在重试时通过 `select_excluding_id` 排除失败节点（`<= 64` 实例时使用栈数组 `[0usize; 64]` 零堆分配；若无其他健康节点则立即终止，严禁重复拨号同一故障实例）。

### 4.2 低开销空闲超时与优雅排水

- **原子脏标记防 `clock_gettime` 风暴**：`tokio::io::copy_bidirectional` 外层使用 `ActivityTrackedStream` 包装下游流。每次读写有字节推进时，仅以 `Ordering::Relaxed` 置位栈上 `AtomicBool`，避免在高频数据包转发中频繁触发系统调用获取时钟。
- **周期巡检空闲超时**：`wait_for_idle_timeout` 以 `(idle_timeout / 4).clamp(20ms, 1s)` 为间隔检查并 `swap(false, Relaxed)` 刷新活跃时间戳，连续静默达到 `idle_timeout` 后主动断开连接。
- **优雅停机排水**：主循环在 `tokio::select! { biased; ... }` 中监听 Pingora `ShutdownWatch`；收到停机信号后等待在途 `copy_bidirectional` 自然结束，最长宽限 `L4_SHUTDOWN_DRAIN_TIMEOUT = 5s`。

---

## 5. 安全边界与资源限制

| 参数常量 | 默认值 / 上限 | 保护目标 |
| :--- | :--- | :--- |
| `MAX_SNI_PEEK_BYTES` | `16 KiB` | 覆盖 RFC 8446 单 TLS Record 上限，防止恶意超大握手包耗尽内存（单次读入 2KiB 栈缓冲） |
| `SNI_PEEK_TIMEOUT` | `3s` | 防止慢速/空连接长期占用文件描述符 |
| `DEFAULT_L4_CONNECT_TIMEOUT_SECS` | `5s` | 防止对端黑洞导致建连挂起；生产路径同步继承全局 `timeout.connect` 热更新 |
| `DEFAULT_L4_IDLE_TIMEOUT_SECS` | `300s` | 回收僵死长连接 |
| `L4_SHUTDOWN_DRAIN_TIMEOUT` | `5s` | 进程优雅退出时的 L4 会话最大排水宽限 |

---

## 6. 热更新与代际安全

1. **配置增量热更新**：控制面检测到 `ChangeMask::L4`（或全量快照重载）时，在锁外编译新的 `L4Snapshot` 并在提交阶段原子执行 `l4_snapshot.store(next_l4)`。新进连接立即可见新路由表，存量长连接继续沿用旧连接直至自然关闭。
2. **全局超时热更新**：调整全局 `timeout.connect` 时，调用 `l4_snapshot.load().with_connect_timeout(new_connect)` 派生新快照并原子替换，无需重编译路由。
3. **负载均衡器回收保活**：控制面在清理无引用 `ServiceLoadBalancer` 时，通过 `L4Snapshot::contains_lb_service(service)` 进行 O(1) 判定，确保仅被 L4 路由引用的服务不会被误回收。

---

## 7. PROXY protocol（v1 / v2）源地址透传

- **入站解包（`gateway.yaml` `l4_listeners`）**：开启 `proxy_protocol: true` 时必须配置非空合法的 `trusted_proxies`（启动校验强制拦截）。`l4/handshake.rs` 在 SNI 窥探之前校验物理对端白名单并使用栈定长缓冲精确边界读取 v1/v2 头（零堆分配），高并发生产环境建议优先使用 v2（固定 2 次 syscall）。
- **出站透传（动态配置 `l4_routes`）**：配置 `upstream_proxy_protocol: v1` 或 `v2` 后，拨号成功时先于 `ClientHello` / 业务首包向上游写入重编码后的 PROXY 头（优先使用入站解析出的真实客户端地址）。
