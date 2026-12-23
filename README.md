<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./site/logo/galax-lockup-dark.svg" />
    <img src="./site/logo/galax-lockup.svg" alt="Galax API Gateway" width="380" />
  </picture>
  <p><strong>基于 Rust 与 Cloudflare Pingora 构建的高性能、异步微服务 API 网关与原生 MCP 网关</strong></p>

  <p>
    <a href="https://mangerle.github.io/galax/"><strong>项目主页</strong></a> ·
    <a href="https://github.com/mangerle/galax/releases"><strong>版本下载</strong></a> ·
    <a href="./docs/architecture_design.md"><strong>架构设计</strong></a> ·
    <a href="./docs/plugin_usage.md"><strong>插件手册</strong></a>
  </p>

  <p>
    <a href="https://github.com/mangerle/galax/blob/main/LICENSE"><img alt="License" src="https://img.shields.io/badge/license-Apache--2.0-blue" /></a>
    <img alt="Rust Edition" src="https://img.shields.io/badge/rust-2024%20edition-orange" />
    <img alt="Pingora" src="https://img.shields.io/badge/engine-Pingora%200.9-informational" />
    <img alt="Platform" src="https://img.shields.io/badge/platform-Linux%20amd64%20%7C%20arm64-success" />
    <a href="https://github.com/mangerle/galax/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/mangerle/galax/actions/workflows/ci.yml/badge.svg" /></a>
  </p>
</div>

---

**Galax** 是一款面向高并发微服务与 AI Agent（Model Context Protocol）场景的开源 API 网关，底层基于 Cloudflare 开源的 **Pingora 0.9** 异步代理引擎与 `tokio` 运行时构建。系统以无锁热更新为核心设计原则，将路由匹配、插件流水线、多源服务发现、负载均衡、端到端 TLS、原生 OpenAPI 转 MCP 与独立可视化管理端清晰分层部署。

## 设计取向

- **热路径零锁与原子切换**：全量路由树、编译后插件链与负载均衡视图托管于 `ArcSwap<GatewayGeneration>`，请求期只读零锁竞争；配置变更在后台编译校验通过后原子替换，失败保留旧代际（Fail-Closed）。
- **静态启动与动态业务分层**：监听端口（HTTP/HTTPS/L4）、TLS 基线、追踪导出与配置源规格置于 `gateway.yaml`；L7/L4 路由、插件、域名、证书、服务策略、发现源、静态站点、gRPC 转码与 MCP 服务托管于动态配置仓库（支持 File / MySQL 单表版本快照 / Nacos / etcd v3 / Kubernetes Gateway API），修改后毫秒级热生效，无需重启网关。
- **配置中心与管理端解耦**：动态配置中心只承载网关运行时配置；管理端以独立二进制 `galax-console` 部署，用户、审计日志、共享登录限流与节点注册使用独立的管理端数据库；数据面节点通过心跳注册到管理端，顶部节点选择器可在最近在线节点、指定节点与集群聚合视图之间切换。
- **数据面与管理端独立部署**：网关二进制 `galax` 不携带任何管理端依赖；独立管理端二进制 `galax-console` 内置 Vue 3 + Ant Design Vue 前端（默认经 `rust-embed` 编译期嵌入，同时支持运行期磁盘托管特性 `runtime-assets`），不依赖 Pingora 数据面。
- **默认安全与工程可观测**：控制台实施 JWT 撤销语义、RBAC 角色隔离、Argon2id 密码哈希与双维度登录限流；数据面与管理面端口物理隔离，内置健康探针、实例级 Prometheus 指标、轻量 OTLP 分布式追踪导出与实时流量透视（Tap 瀑布图）。

## 核心能力

### 路由与协议代理
- **基数树 + 候选链断言 + 安全表达式**：基于 `matchit` Radix Tree 索引路径前缀，按 `order` 优先级（数值越小越优先）评估 `Path`、`Method`、多值 `Header`、`Query`、`Host`（含 IPv6 规范化）以及基于 `galax-expr` 的预编译安全规则表达式。
- **路径安全与改写**：遵循 RFC 3986 §5.2.4 规范化消除 `../` 路径穿越；内置 `strip_prefix` 与 `strip_index` 路径裁剪。
- **全协议上游与原生 L4 透传**：L7 覆盖 HTTP/1.1、HTTP/2（`h2` / `h2c`）、gRPC、WebSocket（`ws` / `wss` / `lb:ws` / `lb:wss`）与下游 SNI 动态 TLS 终止；L4 提供独立无锁 `ArcSwap<L4Snapshot>` 引擎，支持纯 TCP 透传与零依赖 ClientHello SNI 窥探的 TLS Passthrough（支持精确/通配 SNI、LB 重试、原子空闲超时与优雅排水）。
- **HTTP-to-gRPC 原生转码**：基于 `prost-reflect` 纯 Rust 动态反射加载 `FileDescriptorSet`（`file` / `inline_base64` 及控制台 gRPC Server Reflection 探测），零分配解析 `google.api.http` 扩展并作为一等路由注入主路由树，共享全局插件链与内存预算，同时支持 Unary JSON 与 Server Streaming SSE 响应。
- **四级细粒度超时**：路由级 `routes[].timeout` > 服务级 `services.<name>.timeout` > 全局热更新基线 > 内置默认，支持独立 `connect` / `read` / `write` / `idle` 与上游 `tcp_keepalive`。

### 云原生与自动化运维
- **Kubernetes Gateway API 控制器**：原生支持 `dynamic_config.type: Kubernetes`，独立 7 路 Watch 监听 `GatewayClass`、`Gateway`、`HTTPRoute`、`GRPCRoute`、`TLSRoute`、`ReferenceGrant` 与 TLS `Secret`；内置 `Lease` 多副本选主、条件级 Diff Status 回写、Bound ServiceAccount Token 热轮换与自动注册 `EndpointSlice` 服务发现。
- **ACME 自动证书签发与续签**：控制面集中执行 RFC 8555（如 Let's Encrypt）签发与到期窗口评估，支持 HTTP-01（数据面零开销 `ArcSwap` 响应 + 15 分钟 TTL 清扫）与 DNS-01 Webhook 挑战，支持坏 Nonce 自动重试、并发互斥与数据面 OpenSSL 增量热加载。
- **OTLP 追踪与实时流量透视（Tap）**：原生 W3C `traceparent` / `tracestate` 零堆分配透传与有界异步 OTLP/HTTP JSON 批量导出；提供无订阅者零开销的实时流量透视 SSE 流，在控制台直观展示单请求路由匹配、逐插件执行、上游建连与 TTFB 的微秒级瀑布图。

### 静态资源托管
- **独立 `static_sites` 资源与显式挂载语义**：站点以独立配置段声明（`root` / `index` / `spa_fallback` / `precompressed` / `cache_control` / `headers` / `not_found`），路由通过 `static://<site-id>` 引用并显式选择 `static_mount: root | alias`（分别对齐 Nginx `root` / `alias` 语义，`alias` 自动裁剪挂载前缀并在目录重定向中保留客户端路径）。
- **Nginx 语义对齐**：仅允许 GET/HEAD、目录 index 与缺尾斜杠 `301`、ETag/Last-Modified 与 `304` 协商缓存、单区间 Range `206`/`416`、`.br`/`.gz` 预压缩协商、前缀 `Cache-Control` 规则、自定义 404 与 SPA history 回退；行为契约由真实 Nginx 差分一致性测试锁定。
- **安全、流式与生效可观测**：隐藏路径拒绝、全局 URI 穿越拦截、root canonical 沙箱防符号链接逃逸；文件按 64KiB 分块流式写回。站点配置热更新编译失败保留旧代际，节点通过 `ConfigApplyStatus` / `/health` 与控制台全局状态横幅暴露当前生效代际、最近成功修订与 `root` 不存在等实体级失败原因。

### 服务发现与负载均衡
- **多源流式发现**：统一 `tokio::sync::watch` 快照推送模型，原生支持 `Static`、`Nacos`、`Eureka`、`Dns`、`Kubernetes`（`EndpointSlice`）与 `Composite` 多源聚合。
- **7 种内置均衡算法**：轮询（`round_robin`）、平滑加权轮询（`weighted_round_robin`）、随机（`random`）、加权随机（`weighted_random`）、最少连接（`least_connections`）、二选一均衡（`power_of_two_choices`）与一致性哈希（`consistent_hash`）。
- **无锁健康状态机**：基于 `CompiledBackendSet` 预编译选择器与 `AtomicU64` 位打包主动健康检查，兼顾低延迟与故障隔离。

### 32 个内置插件体系
全部内置插件经 Rust `inventory` 在编译期自动汇聚，支持 7 阶段洋葱模型执行与短路拦截：

| 分类 | 内置插件 |
| :--- | :--- |
| **身份认证与验签** | `Jwt`、`ApiKey`、`BasicAuth`、`OidcAuth`、`ApiSignature`、`ExtAuthz` |
| **安全防护与访问控制** | `Waf`、`IPRestriction`、`BodySizeLimit`、`TimeBasedAccess`、`Cors`、`RequestValidator`、`RequestId`、`DebugHeaders`、`RuleExpr` |
| **流量治理与路由** | `RateLimit`、`ConcurrencyLimit`、`AdaptiveConcurrency`、`CircuitBreaker`、`CanarySplit`、`TrafficRouting`（全链路灰度/染色/泳道）、`TrafficMirror`、`FaultInjection`、`GrpcGovernance` |
| **协议与报文转换** | `Header`、`Redirect`、`Mock`、`ResponseCache`、`Compression`、`RequestDecompression`、`RequestTransform`、`ResponseTransform` |

### 原生 MCP 网关
- 自动解析 Swagger 2.0 与 OpenAPI 3.0 规范并转换为标准 MCP Tools，支持 `local`（限管理员）、`remote`（支持定时刷新与 DNS Rebinding 防护）与 `inline` 三种来源。
- 支持 `include` / `exclude` 接口白黑名单裁剪与自定义挂载路径，冷路径上下文按需激活，不增加普通 HTTP 代理内存开销。

### 独立可视化控制台（Galax Console）
- 覆盖监控面板（串行轮询 + 退避 + 实时曲线）、实时流量透视（Tap 瀑布图）、服务发现源、服务列表与实例健康、路由与路由级插件、gRPC 转码与 Reflection 管理、静态站点、MCP 集成与工具明细、域名、TLS 证书与 ACME 签发续签、全局插件、系统信息与用户管理。
- 管理端以独立二进制 `galax-console` 运行，不依赖 Pingora 数据面；内置 Vue 3 + Ant Design Vue 前端（默认经 `rust-embed` 编译期嵌入），后端采用统一应用服务层与严格 REST 契约（创建返回 `201 Created` / 冲突 `409`，更新 `PUT` / 不存在 `404`），内置跨资源引用完整性校验（证书/域名防误删）、ISO-8601 UTC 证书有效期解析与静态资源 `ETag`/`304` 协商缓存。

## 快速开始

### 方式一：下载双架构预编译包（推荐）

每次发布均提供原生编译的 **Linux `amd64`** 与 **Linux `arm64`** 产物，归档内包含数据面网关 `galax` 与独立管理端 `galax-console`（管理端已嵌入前端静态资源）以及 `SHA256SUMS.txt` 校验清单（不含配置文件，请参考仓库 `configs/` 目录准备）：

```bash
# 按目标架构选择 amd64 或 arm64
ARCH=amd64
TAG=v1.5.0

curl -fSLO "https://github.com/mangerle/galax/releases/download/${TAG}/galax-${TAG}-linux-${ARCH}.tar.gz"
curl -fSLO "https://github.com/mangerle/galax/releases/download/${TAG}/SHA256SUMS.txt"

sha256sum -c --ignore-missing SHA256SUMS.txt
tar -xzf "galax-${TAG}-linux-${ARCH}.tar.gz"
cd "galax-${TAG}-linux-${ARCH}"

./galax -c ./configs/gateway.yaml
./galax-console -c ./configs/console.yaml
```

### 方式二：从源码编译运行

环境要求：Rust 稳定版（2024 Edition）、Node.js 22+（如需重新构建控制台前端）、Linux 系统依赖 `pkg-config` / `libssl-dev` / `cmake` / `perl`。

```bash
# 1. 构建并测试控制台前端（产物输出至 apps/galax-console/frontend/dist）
cd apps/galax-console/frontend
npm ci
npm test
npm run build
cd ../../..

# 2. 编译并启动数据面网关（未传 -c 时默认读取 configs/gateway.yaml）
cargo run --package galax -- -c ./configs/gateway.yaml

# 3. 编译并启动独立管理端二进制（不依赖 Pingora 数据面；未传 -c 时默认读取 configs/console.yaml）
cargo run --package galax-console -- -c ./configs/console.yaml
```

> **配置路径策略**：`galax` 与 `galax-console` 未传 `-c` / `--conf` 时，默认分别读取当前工作目录下的
> `configs/gateway.yaml` 与 `configs/console.yaml`；配置文件内部的相对路径（如 `configs/certs/`、
> `dynamic_config.path`）同样以进程当前工作目录为基准解析。仓库开发时请在根目录启动并使用
> `./configs/...` 路径；生产部署建议显式传入 `-c` 绝对路径。

启动后默认监听端口：
- **数据面 HTTP / HTTPS**：`8000` / `8443`
- **管理控制台（Web UI + REST API）**：默认监听 `0.0.0.0:9001`（首次访问引导初始化管理员账号；首次启用前先执行 `sql/console.sql` 初始化独立管理端数据库）
- **运维可观测端口**：默认监听 `0.0.0.0:9000`（`/live`、`/ready`、`/health`、`/metrics`）

## 配置示例

### 静态启动配置 `configs/gateway.yaml`

```yaml
http:
  enabled: true
  port: 8000

dynamic_route: true
dynamic_route_poll_interval_secs: 1

pingora:
  threads: 4
  daemon: false
  grace_period_seconds: 30

timeout:
  idle: 60

observability:
  enabled: true
  port: 9000

# 节点向独立管理端注册心跳（可选；管理端配置见 configs/console.yaml）
console: {}
# console:
#   url: "http://127.0.0.1:9001"
#   token: "<SHARED_NODE_TOKEN>"

# 动态配置源：支持 File / Mysql / Nacos / Etcd
dynamic_config:
  type: "File"
  path: "./configs/gateway-dynamic.yaml"
```

> **File 配置源部署契约**：File 后端写入时使用同目录唯一临时文件 + `fsync` + 原子替换，并通过
> `.{filename}.lock` 排他文件锁串行化多个本机进程的写入。文件锁属于 advisory lock，
> 人工编辑或其他绕过本存储的工具必须避免与在线写入并发；多主机共享网络文件系统时需确认
> 底层文件锁语义可靠，生产多副本管理端建议改用 MySQL / Nacos / etcd 配置源。
>
> **动态配置源缺失配置契约**：MySQL 无快照行、etcd 无 key 时按空配置启动；File 配置文件不存在时
> 启动失败（运行期删除保留旧快照）；Nacos 的 `data_id` 必须预先在 Nacos 中发布，缺失时返回
> `NotFound`，写入始终基于读取到的 MD5 执行 CAS 发布，冲突需刷新后重试。

### 独立管理端配置 `configs/console.yaml`

```yaml
dynamic_config:
  type: "File"
  path: "./configs/gateway-dynamic.yaml"

log:
  level: "info"
  format: full
  console:
    enabled: true
  file:
    enabled: false

console:
  port: 9001
  # 生产环境请通过 `openssl rand -base64 32` 生成独立随机密钥
  jwt_secret: "<BASE64_32BYTE_SECRET>"
  # 管理端独立数据库（与 dynamic_config 配置中心库完全分离，建议独立 schema/账号）
  database:
    url: "mysql://galax_console:<PASSWORD>@127.0.0.1:3306/galax_console"
  # 节点内部接口与心跳共享令牌（须与网关 console.token 一致）
  token: "<SHARED_NODE_TOKEN>"
```

### 动态业务配置 `configs/gateway-dynamic.yaml`

```yaml
routes:
  - id: "user-service-v2"
    order: -10
    uri: "lb://user-service"
    strip_prefix: 1
    timeout:
      connect: 3
      read: 30
    predicates:
      path: ["/user/**"]
      method: ["GET", "POST"]
      query:
        env:
          match: "exact"
          value: "gray"
      header:
        X-Version:
          match: "prefix"
          value: "v2"
    plugins:
      - name: "RateLimit"
        args:
          algo_type: "TokenBucket"
          capacity: 100
          refill_rate: 10
          key_type: "Ip"

global_plugins:
  - name: "Header"
    order: -100
    args:
      response_add:
        X-Gateway: "Galax"

services:
  user-service:
    lb_policy: "round_robin"

mcp_services:
  - id: "petstore"
    enabled: true
    openapi:
      source:
        type: "remote"
        url: "https://petstore.swagger.io/v2/swagger.json"
        refresh_interval: 0
```

## 设计文档导航

| 文档 | 核心内容 |
| :--- | :--- |
| [整体架构设计](docs/architecture_design.md) | 15 个 Workspace Crate 职责边界、运行快照与请求生命周期 |
| [路由与断言设计](docs/router_design.md) | 基数树前缀索引、候选链评估、多值 Header 断言与路径规范化 |
| [L4 透传代理设计](docs/l4_proxy_design.md) | 原生 TCP 与 TLS SNI 透传、零依赖 ClientHello 窥探、LB 重试与独立热更新 |
| [HTTP-to-gRPC 转码设计](docs/grpc_transcode_design.md) | `google.api.http` 零分配解析、主路由树挂载、内存预算、Unary/SSE 与 Reflection |
| [静态资源托管设计](docs/static_site_design.md) | `static_sites` 配置模型、`RouteExecutor::Static`、HTTP 语义、安全沙箱与控制台管理 |
| [静态资源语义矩阵](docs/static_site_semantics_matrix.md) | Root/Alias 映射决策表、真实 Nginx 差分一致性与显式差异登记 |
| [负载均衡设计](docs/lb_design.md) | `CompiledBackendSet`、`AtomicU64` 主动健康检查与 7 种均衡算法 |
| [服务发现设计](docs/discovery_design.md) | `Static` / `Nacos` / `Eureka` / `Dns` / `Kubernetes` 与 `watch` 快照流机制 |
| [Kubernetes Gateway API 设计](docs/kubernetes_gateway_api_design.md) | 7 路独立 Watch、路由与 TLS 编译、Lease 多副本选主、条件级 Diff Status 回写与 EndpointSlice |
| [插件架构设计](docs/plugin_design.md) | `inventory` 编译期汇聚、7 阶段洋葱模型与 WebSocket 兼容矩阵 |
| [内置插件使用手册](docs/plugin_usage.md) | 全部 32 个内置插件（含 `OidcAuth`、`Waf`、`ExtAuthz`、`RuleExpr`）的参数契约与 YAML 配置示例 |
| [MCP 网关设计](docs/mcp_design.md) | Swagger/OpenAPI 自动转 MCP Tools、远程刷新与安全边界 |
| [Redis 分布式后端设计](docs/redis_design.md) | 共享 Redis 单机与集群后端、连接管理、生命周期与 `redis-rs 1.8.5` 行为边界 |
| [配置中心与持久化](docs/config_store_design.md) | File / MySQL 单表版本快照 / Nacos / etcd / Kubernetes 后端与 `CachedConfigStore` |
| [控制台认证与管理端](docs/console_auth_design.md) | JWT 撤销、RBAC 权限表、严格 REST 语义与统一应用服务层 |
| [连接超时设计](docs/timeout_design.md) | 四级 `TimeoutConfig` 覆盖链与 HTTP/WebSocket 协议感知映射 |
| [可观测性设计](docs/observability_design.md) | 实例级 Prometheus Registry、管理端指标采集与健康探针 |
| [OTLP 分布式追踪设计](docs/otlp_tracing_design.md) | W3C `traceparent`/`tracestate` 零堆分配透传、Span 属性与有界异步 OTLP/HTTP 导出 |
| [实时流量透视（Tap）设计](docs/traffic_tap_design.md) | 无订阅者零开销采样、微秒级瀑布图、敏感头脱敏与 SSE 流式透传 |
| [TLS 与证书管理](docs/tls_design.md) | 下游动态 SNI 证书热加载、上游 TLS 与控制台证书管理契约 |
| [ACME 自动证书设计](docs/acme_design.md) | RFC 8555 控制面集中签发、HTTP-01 / DNS-01 Webhook 挑战与增量热加载 |
| [日志子系统说明](docs/logging.md) | 结构化日志、访问日志脱敏、轮转策略与 `log.level` 热更新 |
| [性能基准报告](docs/benchmark.md) | 网关转发与核心路径压测说明与指标记录 |

## 仓库结构

```text
galax/
├── apps/                      # 可部署应用（2 个独立二进制 crate）
│   ├── galax/                 # 主程序入口、日志初始化、可观测性端口（含 /internal/tap）与 Pingora L7/L4 组装
│   └── galax-console/         # 可视化管理控制台（独立管理端二进制与管理核心库，含 ACME/Reflection/Tap，不依赖 Pingora）
│       └── frontend/          # Vue 3 + TypeScript + Ant Design Vue 前端源码与单测
├── crates/                    # 可复用库 crate（13 个库 crate）
│   ├── galax-core/            # 数据面代理引擎（L7/L4/gRPC转码/Tap/OTLP）、代际快照编译与控制面后台任务
│   ├── galax-router/          # 基数树路由引擎、多维断言与路径改写
│   ├── galax-expr/            # 统一安全规则表达式引擎（词法/语法/AST 预编译与三阶段求值）
│   ├── galax-grpc-transcode/  # 纯 Rust HTTP/JSON 到 gRPC 转码库与 google.api.http 解析
│   ├── galax-k8s/             # 轻量 K8s API 客户端（In-Cluster/Token 轮换/CA Bundle/Watch/分页）
│   ├── galax-discovery/       # 多源服务发现抽象与 Static / Nacos / Eureka / DNS / Kubernetes 实现
│   ├── galax-lb/              # 7 种负载均衡选择器、主动健康检查与无锁实例视图
│   ├── galax-plugin-schema/   # 32 个内置插件配置结构、元数据与纯校验契约层（不依赖 Pingora）
│   ├── galax-plugin/          # 内置插件内部契约、编译期注册表与 32 个内置插件运行时
│   ├── galax-mcp/             # OpenAPI 解析器、MCP 协议分发、治理限流与会话调度
│   ├── galax-config/          # 启动配置校验、File / MySQL / Nacos / etcd / Kubernetes 存储与权威缓存
│   ├── galax-model/           # 共享领域模型、序列化契约与实体校验器
│   └── galax-common/          # 无 Pingora 共享基础层：日志、脱敏、Tap 协议、SSRF 校验与节点运行态 DTO
├── configs/                   # 开发示例配置与本地开发证书
│   ├── gateway.yaml
│   ├── gateway-dynamic.yaml
│   ├── console.yaml
│   └── certs/                 # 本地开发自签名 TLS 证书（仅测试用）
├── sql/                       # 数据库初始化与迁移脚本
├── site/                      # GitHub Pages 项目静态主页（含 logo/ 品牌资源）
├── docs/                      # 23 份全中文架构与专题设计文档
├── tools/                     # 测试与压测工具
│   ├── bench/                 # 转发与 MCP 压测脚本及性能报告
│   └── e2e/                   # 端到端测试工具与辅助脚本
├── cliff.toml                 # git-cliff 变更日志自动生成配置
└── .github/workflows/         # CI 质量门禁、amd64/arm64 双架构发布与 Pages 部署
```

## 开发与质量门禁

```bash
# Rust 格式、静态分析与全工作区测试
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace

# 控制台前端核心单测与生产构建
cd apps/galax-console/frontend && npm test && npm run build
```

## 开源协议

本项目基于 [Apache-2.0](LICENSE) 协议开源。
