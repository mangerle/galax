# Galax Kubernetes Gateway API 控制器与服务发现设计文档

本文档阐述 Galax 原生 Kubernetes Gateway API 声明式配置源（`crates/galax-config/src/store/kubernetes/`）、底层 K8s 客户端（[galax-k8s-client](../crates/galax-k8s-client)）以及基于 `EndpointSlice` 的 Kubernetes 服务发现（`crates/galax-discovery/src/sources/kubernetes/`）的架构设计、资源翻译规则、多副本 Lease 选主与 Status 回写机制。

---

## 1. 设计目标与架构定位

在 Kubernetes 环境中，Galax 无需依赖第三方 Ingress Controller 转换层，直接将 Kubernetes API Server 作为动态配置源（`dynamic_config.type: Kubernetes`）与服务发现源（`discovery_sources[].type: Kubernetes`）：

- **纯函数式声明编译**：将 `GatewayClass`、`Gateway`、`HTTPRoute`、`GRPCRoute`、`TLSRoute`、`ReferenceGrant` 与 TLS `Secret` 编译为标准 `RuntimeConfig`（L7 路由、L4 透传路由、插件、域名与证书），复用 Galax 统一的无锁代际快照机制。
- **零外部重依赖的轻量 K8s 客户端**：独立封装 `galax-k8s-client`，复用工作区 `reqwest` + `rustls` 栈，原生支持 In-Cluster 自动发现、Bound ServiceAccount Token 热轮换（60s TTL + 401 瞬时重读重试）与多根证书 CA Bundle 轮换。
- **高可用多副本协作**：通过 Kubernetes `coordination.k8s.io/v1` `Lease` 选举唯一 Leader 异步回写条件级 Diff Status，避免多副本并发 PATCH 引发写入风暴。

```mermaid
flowchart TD
    ApiServer["Kubernetes API Server"] -->|"7 路独立 Watch + 有界防抖 (100ms)"| K8sStore["KubernetesConfigStore"]
    ApiServer -->|"EndpointSlice 轮询/发现"| K8sDisc["KubernetesDiscoveryClient"]
    K8sStore -->|"纯函数编译 (ReferenceGrant / Host 交集)"| RuntimeCfg["RuntimeConfig (L7 / L4 / TLS / Plugins)"]
    RuntimeCfg -->|"ArcSwap 原子切换"| Engine["Galax 数据面引擎"]
    K8sDisc -->|"watch 快照流"| LB["LoadBalancerRegistry"]
    K8sStore -->|"Leader 独占 (Lease 15s / 5s 续约)"| Status["条件级 Diff Status PATCH 回写"]
    Status --> ApiServer
```

---

## 2. 支持的资源矩阵

### 2.1 Gateway API 控制面资源（`WatchedResource`）

| 资源类型 | API 路径 | 必要性 | 用途说明 |
| :--- | :--- | :--- | :--- |
| `Gateway` | `apis/gateway.networking.k8s.io/v1/[namespaces/{ns}/]gateways` | **必选** | 定义监听端口、Hostname 与 TLS 证书引用 |
| `HTTPRoute` | `apis/gateway.networking.k8s.io/v1/[namespaces/{ns}/]httproutes` | **必选** | 编译为 L7 HTTP 路由与插件 |
| `GatewayClass` | `apis/gateway.networking.k8s.io/v1/gatewayclasses` | 可选（404/403 降级空） | 匹配 `controllerName: galax.io/gateway-controller` 并回写 `Accepted` |
| `GRPCRoute` | `apis/gateway.networking.k8s.io/v1/[namespaces/{ns}/]grpcroutes` | 可选（404/403 降级空） | 编译为 `POST /{service}/{method}` L7 路由 |
| `TLSRoute` | `apis/gateway.networking.k8s.io/v1alpha2/[namespaces/{ns}/]tlsroutes` | 可选（404/403 降级空） | 编译为原生 L4 `tls_passthrough` 路由（见 [l4_proxy_design.md](./l4_proxy_design.md)） |
| `ReferenceGrant` | `apis/gateway.networking.k8s.io/v1beta1/[namespaces/{ns}/]referencegrants` | 可选（404/403 降级空） | 跨命名空间引用 `Service` 与 TLS `Secret` 授权校验 |
| `Secret` | `api/v1/[namespaces/{ns}/]secrets?fieldSelector=type%3Dkubernetes.io%2Ftls` | 可选（404/403 降级空） | 提取 `tls.crt` / `tls.key` 编译为网关 TLS 证书 |

> **边界说明**：当前版本聚焦 L7（`HTTPRoute` / `GRPCRoute`）与 TLS SNI 透传（`TLSRoute`），尚未包含 `TCPRoute`。

### 2.2 服务发现资源

| 资源类型 | API 路径 | 用途说明 |
| :--- | :--- | :--- |
| `EndpointSlice` | `apis/discovery.k8s.io/v1/[namespaces/{ns}/]endpointslices` | 解析就绪 Pod IP、TCP 端口与拓扑元数据（Zone/Node/Pod） |

---

## 3. 配置模型

### 3.1 启动配置（`gateway.yaml`）

```yaml
dynamic_config:
  type: "Kubernetes"
  namespace: null                   # 省略或 null 表示监听全集群；也可指定单命名空间
  gateway_class_name: "galax"       # 默认 "galax"
  gateway_name: null                # 可选：精确过滤单个 Gateway 名称
  # 集群内运行可省略以下认证项，自动读取 KUBERNETES_SERVICE_HOST/PORT 与 ServiceAccount 文件
  api_server: null
  bearer_token: null
  ca_cert_path: null
  insecure_skip_tls_verify: false
  auto_register_discovery: true     # 默认 true，自动注入对应命名空间的 K8s EndpointSlice 发现源
  poll:
    interval_ms: 1000
    jitter_ms: 200
```

当 `auto_register_discovery: true` 时，配置源会自动在运行态注入一条 ID 为 `k8s-gateway-auto-{ns|all}`、`refresh_interval_secs: 5` 的 `DiscoveryConfig::Kubernetes` 发现源，无需手工重复配置。

### 3.2 独立 K8s 服务发现配置（`discovery_sources`）

即使动态配置中心使用 File / MySQL / Nacos / etcd，仍可独立挂载 Kubernetes 服务发现源：

```yaml
discovery_sources:
  - type: "Kubernetes"
    id: "k8s-prod"                  # 为空时兜底为 k8s-{ns|all}
    enabled: true
    namespace: "prod"               # 可选，省略表示全集群
    label_selector: "app.kubernetes.io/part-of=mall"
    refresh_interval_secs: 5        # 默认 5 秒
```

---

## 4. 编译翻译规则

编译前端位于 `crates/galax-config/src/store/kubernetes/`（按职责拆分为 `compiler.rs`、`compiler_matching.rs`、`compiler_filters.rs`、`tls_compile.rs`、`reference_grant.rs`）：

### 4.1 Gateway 绑定与 Hostname 交集

- 依据 `gateway_class_name`（及可选 `gateway_name`）筛选纳管的 `Gateway`；Route 通过 `parentRefs`（支持 `namespace` 与 `sectionName`）绑定目标 Listener。
- Route 与 Listener 的 `hostname` 计算双向通配交集（`EffectiveHosts::Wildcard | Restricted | EmptyIntersection`）；若交集为空，拒绝挂载并在 Route Status 中回写 `Accepted=False (NoMatchingListenerHostname)`。

### 4.2 路由匹配与后端选择

| 资源 | 合成路由 ID 规则 | 匹配与目标翻译细节 |
| :--- | :--- | :--- |
| `HTTPRoute` | `k8s-{ns}-{name}-r{rule}-m{match}` | `Exact` 精确路径、`PathPrefix`（默认）转为 `/{prefix}/**`（`/` -> `/**`）；`headers`/`queryParams` 支持 `Exact` 与 `RegularExpression`（非法正则告警并降级精确匹配）；`method` 转大写 |
| `GRPCRoute` | `k8s-grpc-{ns}-{name}-r{rule}-m{match}` | 固定 `method: ["POST"]`，路径编译为 `/{service}/{method}`、`/{service}/**` 或 `/**`；支持 `headers` 匹配 |
| `TLSRoute` | `k8s-tls-{ns}-{name}-r{rule}[-p{port}]` | 编译为 `L4RouteDefinition`（`protocol: tls_passthrough`），从匹配的父 Gateway Listener 提取真实监听端口（去重；无有效端口回写 `Accepted=False (NoMatchingParent)`） |

- **后端权重与跨命名空间授权**：过滤空名或 `weight <= 0` 的 `backendRefs`（默认权重 `1`），强制执行 `ReferenceGrant` 校验；在合法后端中选择权重最大者作为主上游 `lb://{namespace}/{service_name}[:{port}]`。

### 4.3 过滤器与 TLS 编译

- **`RequestHeaderModifier` / `ResponseHeaderModifier`**：合并 `set` / `add` / `remove` 操作，生成 `Header` 插件（`order: 0`）。
- **`RequestMirror`**：强制校验跨命名空间 `ReferenceGrant`，生成 `TrafficMirror` 插件（`order: 10`）；采样率优先解析 `fraction`（`numerator / denominator.unwrap_or(100)`），次取 `percent / 100.0`，默认 `1.0`。
- **`URLRewrite`**：当 `ReplacePrefixMatch` 为 `"/"` 时，自动启用路由级 `strip_prefix` 裁剪匹配的前缀段数。
- **Listener TLS**：仅允许 `group: ""`、`kind: "Secret"`，跨命名空间须通过 `ReferenceGrant`（否则回写 `ResolvedRefs=False (RefNotPermitted)`）；解码 Base64 `tls.crt` / `tls.key` 生成 `CertificateConfig`（`id: k8s-secret-{ns}-{name}`）与 `DomainConfig`（未设 hostname 时为 `"*"`）。

---

## 5. Watch、分页防截断与凭据轮换

1. **7 路独立 Watch 协程**：`KubernetesWatchSource` 在 `JoinSet` 中为 7 类资源各自维持独立长连接 Watch（`?watch=true&resourceVersion=...&timeoutSeconds=60&allowWatchBookmarks=true`，客户端超时 `timeout_secs + 15s`，单行事件上限 `MAX_WATCH_LINE_BYTES = 4 MiB`）。
2. **有界防抖与退避**：变更通知写入容量为 `16` 的有界通道（满时丢弃重复唤醒），经 `RECONCILE_DEBOUNCE = 100ms` 合并后执行全量 List 对账与快照指纹去重；`Idle` / Bookmark 仅推进 `resourceVersion`；遇到 HTTP 410 或 `Expired` 自动清空 `rv` 重拉；异常采用指数退避（`1s ~ 30s`，可选 CRD 404 降至至少 `30s`）。
3. **分页上限保护**：List 请求通过 `continue` 令牌分页，上限 `MAX_K8S_LIST_PAGES = 200` 页；必选资源超限时直接报错拒绝，杜绝分页静默截断覆盖旧配置。
4. **In-Cluster Token 与 CA 轮换**：
   - 自动读取 `KUBERNETES_SERVICE_HOST` / `KUBERNETES_SERVICE_PORT`（默认 `443`）；
   - Bound ServiceAccount Token（`/var/run/secrets/kubernetes.io/serviceaccount/token`）内存缓存 TTL `60s`，收到 `401 Unauthorized` 时自动失效重读磁盘并重试 1 次；
   - CA 证书（`/var/run/secrets/kubernetes.io/serviceaccount/ca.crt`）通过 `reqwest::Certificate::from_pem_bundle` 加载，完整兼容集群多根证书轮换窗口。

---

## 6. 多副本 Lease 选主与条件级 Diff Status 回写

- **控制器名称**：`galax.io/gateway-controller`。
- **Lease 选主（`K8sLeaseElector`）**：
  - 租约路径：`apis/coordination.k8s.io/v1/namespaces/{lease_ns}/leases/galax-gateway-status-{gateway_class_name}`（`lease_ns` 默认 `"default"`）；
  - `holderIdentity` 优先级：`POD_NAME` -> `HOSTNAME` -> `galax-{pid}`；
  - 租约有效期 `15s`，独立协程每 `5s` 续约或抢主（基于 `resourceVersion` 乐观锁）。
- **条件级 Diff 回写（`reconcile_gateway_api_status`）**：
  - 仅 Leader 执行，且脱离 `load_config` 热路径异步触发；
  - 覆盖 `GatewayClass`、`Gateway`（含每个 Listener 的 `attachedRoutes`、`supportedKinds`、`Accepted`、`ResolvedRefs`）以及 `HTTPRoute` / `GRPCRoute` / `TLSRoute`（保留 `status.parents` 中其他控制器的条目）；
  - 采用 `application/merge-patch+json`，先 GET 现状进行语义比对，仅在 `status` 实际翻转时刷新 `lastTransitionTime`，完全一致时跳过 `PATCH`，杜绝 API Server 写入风暴。

---

## 7. EndpointSlice 服务发现映射规则

`crates/galax-discovery/src/sources/kubernetes/` 将 `EndpointSlice` 映射为标准服务实例：
- 过滤 `addressType == "FQDN"` 与非 TCP 端口；仅纳管满足 `is_routable()`（`terminating != true`、`serving != false`、`ready != false`）的端点。
- 按标签 `kubernetes.io/service-name` 分组，自动注册多别名服务键：
  - `<namespace>/<service>`（主 TCP 端口）
  - `<namespace>/<service>:<port>` 与 `<namespace>/<service>:<port_name>`
  - 单命名空间模式或 `default` 命名空间且无冲突时，额外注册短名 `<service>`
- 为每个实例注入拓扑元数据：`k8s.namespace`、`k8s.service`、`k8s.endpoint_slice`、`k8s.zone`、`k8s.node`、`k8s.pod`（默认权重 `100`），可直接被全链路路由与区域感知策略消费。
