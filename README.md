<h1 align="center">Galax API Gateway</h1>

<p align="center">
  <strong>基于 Rust 和 Pingora 打造的高性能、异步、企业级微服务 API 网关与 MCP 网关</strong>
</p>

---

## 1. 项目简介

**Galax** 是一款为微服务与 AI Context（MCP）架构量身定制的开源 API 网关，底层基于 Cloudflare 开源的 **Pingora** 代理引擎构建。它利用 Rust 语言无与伦比的安全性和并发性能，解决了传统网关在高吞吐量下的内存开销与多线程锁竞争瓶颈，提供了面向未来的高性能云原生网关解决方案。

---

## 2. 核心特性

- ⚡ **极致性能**：依托 Pingora 底层异步架构与 `tokio` 协程运行时，支持超高吞吐量与极低延迟。
- 🧭 **基数树 + 候选链断言路由匹配**：利用基数树（Radix Tree）构建路径索引，结合 `RouteChain` 候选链与 `order` 优先级评估（数值越小越优先匹配）。支持路径（`Path`）、请求方法（`Method`）、多值请求头（`Header`，支持多值遍历）、URL 查询参数（`Query`）及域名（`Host`，含 IPv6 规范化）的多维组合断言；遵循 RFC 3986 §5.2.4 规范化消除路径遍历与安全逃逸；热路径匹配通过**按需延迟获取**与零分配迭代器实现零额外堆内存分配。
- 🔄 **动态服务发现**：集成多源服务发现（`DiscoveryClient`），支持本地静态配置（`Static`）、Nacos 注册中心（`Nacos`，含超时孤儿注销与权重 NaN 容错）、Eureka 注册中心（`Eureka`，细粒度无锁指纹比对）与 DNS 解析（`Dns`，带有限重试上限）；支持 Composite 组合多源合并与原位替换优先级保持。
- ⚖️ **企业级负载均衡**：内置多达 6 种负载均衡算法，包括轮询（Round Robin）、平滑加权轮询（WRR）、随机（Random）、加权随机（Weighted Random），最少连接数（Least Connections）与规避“羊群效应”的 P2C（Power of Two Choices）二选一均衡算法；健康检查计数基于 `ArcSwap::rcu` 实现原子 CAS 更新，策略变更采用并发退订消除热更新阻塞。
- 🧩 **零锁与原子热更新**：全量路由匹配树、配置快照与插件缓存通过 `ArcSwap` 进行原子托管，运行时读操作零锁竞争，配置加载与动态服务注册热更新平滑无抖动；支持显式 `RouteOrderChanged` 路由列表序变更通知。
- **全生态 29 个内置插件体系**：利用 Rust 的 `inventory` 机制在编译期自动汇聚插件创建器，支持全默认参数开箱即用；涵盖安全防护（`WafLite` 10 轮递归解码、`IPRestriction`、`BodySizeLimit`）、流量管控（`RateLimit`、`ConcurrencyLimit`、`AdaptiveConcurrency`、`CanarySplit`、`TrafficRouting` 全链路灰度染色与泳道隔离、`TrafficMirror`）、身份认证（`Jwt`、`ApiKey`、`BasicAuth`、`ApiSignature`）、协议与缓存（`ResponseCache` 支持请求头 Vary 隔离与 Fail-Closed 兜底、`Compression`、`Cors`、`TimeBasedAccess`、`GrpcGovernance`、`DebugHeaders`）等 29 个常用插件。
- 🤖 **原生 MCP 网关与 OpenAPI 自动生成**：内置 Model Context Protocol（MCP）原生网关支持，自动解析 Swagger 2.0 / OpenAPI 3.0 规范并动态转换为 MCP Tools 工具集；支持远程 OpenAPI 规范定时自动刷新与开关控制（`refresh_interval: 0` 即可关闭轮询），并内置基于 Pinned IP 解析的 DNS Rebinding 防御机制。
- 🔗 **WebSocket 代理**：基于 Pingora 原生透传能力，支持 `lb:ws://`、`ws://`、`wss://`、`lb:wss://` 四种上游协议；握手前插件链（鉴权、限流、灰度）完整生效，升级后连接自动进入双向字节流桥接，并提供协议感知的三级超时管理。
- 📊 **运维可观测性**：内置独立管理端口，提供 `/live` `/ready` `/health` 健康检查端点与 `/metrics` Prometheus 指标暴露；核心引擎在请求生命周期四切面埋点，采集请求计数、耗时分布、上游错误及活跃连接等运行时指标。
- **可视化控制台 (Galax Console)**：内置开箱即用的 Vue 3 + Ant Design Vue 控制台，覆盖监控面板、服务发现源、服务列表、路由配置、MCP 集成、域名、TLS 证书、全部 29 个内置插件表单与用户管理；采用统一后端应用服务层、严格 REST 创建/更新语义、跨资源引用保护、JWT 认证与 RBAC 角色隔离（`admin`/`user`）；支持默认编译期嵌入（`console-embed`）与运行期磁盘托管（`console-runtime-assets`）两种模式，支持可选 HTTPS 监听与 ETag/304 协商缓存。
- 🔐 **传输安全**：下游 HTTPS（含 SNI 动态证书热加载）、上游 `lbs://`/`wss://`/`h2://` TLS 语义、控制台可选 HTTPS，以及全局 `has_auth_credentials` 认证凭据穿透快照。

---

## 3. 设计文档导航

关于网关的详细设计和内部实现，请阅读以下设计文档：

- 🏛️ [整体架构设计文档](docs/architecture_design.md)：了解网关的整体模块职责、核心设计决策以及请求生命周期的全景流转过程。
- 📡 [服务发现设计文档](docs/discovery_design.md)：深入探讨静态服务发现、Nacos 服务发现、Eureka 与 DNS 发现以及 Composite 多源合并机制。
- ⚖️ [负载均衡设计文档](docs/lb_design.md)：详细解析 `ArcSwap` 无锁化实例容器、OnceCell SingleFlight 懒加载保护、健康检查原子读改写以及 6 种流量均衡算法。
- 🧭 [路由与断言设计文档](docs/router_design.md)：介绍基于基数树的前缀路径匹配、`order` 优先级评估链、多值 Header 谓词匹配、RFC 3986 路径规范化以及内置路径改写（`strip_prefix`/`strip_index`）原理。
- 🔌 [网关插件设计文档](docs/plugin_design.md)：阅读基于编译期 `inventory` 汇聚的过滤器工厂、空参数默认配置回退、全局 `has_auth_credentials` 快照以及短路拦截（Short Circuit）流转设计。
- [内置插件完整使用手册](docs/plugin_usage.md)：详细查阅内置插件的参数定义、工作阶段与 YAML 配置示例。
- [配置中心与持久化设计文档](docs/config_store_design.md)：解析 File / MySQL / Nacos 三大配置后端架构、原子 `modify_all` 入口与 `ConfigEvent` 细粒度事件通知机制。
- [控制台认证与管理端设计文档](docs/console_auth_design.md)：了解控制台 JWT 鉴权、RBAC 权限边界、严格 REST 语义、应用层架构与安全加固设计。
- [MCP 网关设计文档](docs/mcp_design.md)：了解 OpenAPI 规范自动转 MCP Tools、远程刷新与 DNS Rebinding 防护设计。
- [连接超时设计文档](docs/timeout_design.md)：解析三级优先级（路由级 > 全局 > 内置默认）与协议感知映射机制，说明 `idle_timeout`/`read_timeout` 在 HTTP 与 WebSocket 下的不同生效语义。
- [可观测性设计文档](docs/observability_design.md)：了解独立管理端口、健康检查端点、Prometheus 指标暴露与核心引擎四切面埋点机制。
- [日志子系统说明](docs/logging.md)：了解结构化日志、访问日志脱敏、轮转策略与终端输出配置。
- [TLS 与证书管理设计文档](docs/tls_design.md)：了解 SNI 动态证书匹配、热加载以及上游 TLS 传输安全设计。

---

## 4. 快速开始

### 4.1 配置文件说明

Galax 采用「静态启动配置 + 动态配置」分层设计：启动必需的、变更频率低的字段放在静态配置文件，业务相关的路由/插件/服务策略放在动态配置文件，支持运行期热更新而无需重启。

#### 4.1.1 静态启动配置 `gateway.yaml`

在项目根目录下配置网关主配置文件 [gateway.yaml](gateway.yaml)：

```yaml
# 明文 HTTP 监听配置
http:
  enabled: true
  port: 8000

# 是否开启「服务发现衍生的兜底路由」自动同步
dynamic_route: true

# Pingora 自身的运行底层配置(透传)
pingora:
  threads: 4
  daemon: false
  error_log: "error.log"

# 控制台管理端配置
console:
  enabled: true
  port: 9001
  jwt_secret: "<请使用 openssl rand -base64 32 生成随机密钥>"

# 动态配置源规格：支持 File(本地文件)、MySQL(数据库存储)与 Nacos(配置中心)
dynamic_config:
  type: "File"
  path: "./gateway-dynamic.yaml"
```

#### 4.1.2 动态配置 `gateway-dynamic.yaml`

动态配置文件直接对应 `DynamicConfig` 数据模型，修改保存后网关会在 300ms 内自动热重载，无需重启进程：

```yaml
# 1. 路由定义列表
routes:
  - id: "user-service-route-v2"
    order: -10 # 匹配优先级：数值越小越优先匹配
    uri: "lb://user-service" # 转发给服务发现的 user-service
    predicates:
      path:
        - "/user/**"
      method:
        - "GET"
        - "POST"
      query:
        env:
          match: "exact"
          value: "gray" # 匹配 URL 查询参数 ?env=gray
      header:
        X-Version:
          match: "prefix"
          value: "v2" # 匹配 Header X-Version: v2.*
    strip_prefix: 1 # 路径裁剪前缀 1 级 (/user/info -> /info)
    plugins:
      - name: "RateLimit"
        args:
          algo_type: "TokenBucket"
          capacity: 100
          refill_rate: 10
          key_type: "Ip"

# 2. 全局插件列表 (作用于所有路由，按 order 升序执行)
global_plugins:
  - name: "Header"
    args:
      response_add:
        X-Gateway: "Galax"
    order: -100

# 3. 服务级 LB 策略配置
services:
  user-service:
    lb_policy: "round_robin"

# 4. MCP 服务集成配置 (AI Context 自动化接口暴露)
mcp_services:
  - id: "petstore"
    enabled: true
    openapi:
      source:
        type: "remote"
        url: "https://petstore.swagger.io/v2/swagger.json"
        refresh_interval: 0 # 设置为 0 表示禁用后台定时自动轮询，仅初次拉取一次
```

---

## 4.2 编译与启动

你可以通过以下命令在本地快速编译并拉起网关实例：

```bash
# 1. 确保 Nacos (若启用了动态发现) 正在本地运行
# 2. 编译并运行网关主进程
cargo run --package galax
```

网关启动后，将加载 `gateway.yaml` 并在本机 `8000` 端口开启代理监听；随后根据 `dynamic_config` 自动装载动态路由与插件。

---

## 4.3 控制台管理端 (Galax Console)

Galax Console 提供了可视化的图形界面来管理网关的域名、路由及插件配置。它由 **前端 (Vue 3 / Vite)** 和 **后端 (Rust / Axum)** 组成。

### 4.3.1 前端开发与打包

控制台前端代码位于 [galax-console/frontend](galax-console/frontend) 目录中。

```bash
# 进入前端目录
cd galax-console/frontend

# 安装依赖
npm install

# 1. 本地开发模式 (启动 Vite 开发服务器，支持热更新与代理)
npm run dev

# 2. 运行前端核心单元测试 (routeCodec 与 usePluginYamlForm)
npm test

# 3. 生产环境打包 (类型检查并输出静态资源至 dist 目录)
npm run build
```

### 4.3.2 控制台服务启动

控制台作为网关的内嵌服务随网关一起运行（在 `gateway.yaml` 中配置 `console.enabled: true`
并设置 `console.jwt_secret` 后，网关启动即监听 `9001` 端口，支持通过 `-c <path>` 指定自定义启动配置）：

```bash
# 默认启用 console-embed 特性，编译期嵌入 frontend/dist
cargo run --package galax

# 指定自定义启动配置文件（如文件模式本地快速调试）
cargo run --package galax -- -c ./gateway.yaml
```

通过浏览器访问 `http://localhost:9001` 即可打开控制台图形界面。首次访问会引导设置管理员账号（基于 JWT 认证）；生产部署建议在 `gateway.yaml` 的 `console` 段配置 `tls_cert` / `tls_key` 启用 HTTPS，或经反向代理终结 TLS。

---

## 5. 项目模块结构

```bash
galax/
├── galax/                     # 网关主程序入口 (引导、日志、可观测性与服务组装)
├── galax-core/                # 网关引擎与控制面 (Pingora ProxyHttp、快照编译、控制面后台服务)
├── galax-model/               # 领域模型与配置契约 (路由/服务/插件/发现/MCP/超时/校验)
├── galax-config/              # 配置解析与持久化存储 (支持 File / MySQL / Nacos 与权威快照缓存)
├── galax-router/              # 路由匹配引擎 (Radix Tree 索引、RouteChain 候选链与多维断言)
├── galax-discovery/           # 服务发现抽象与实现 (Static / Nacos / Eureka / DNS / Composite)
├── galax-lb/                  # 6 种负载均衡算法、健康检查状态机与无锁 ArcSwap 实例容器
├── galax-plugin/              # 编译期自动收集插件体系、29 个内置过滤器实现与上下文生命周期
├── galax-mcp/                 # OpenAPI 规范解析与 MCP Tools 自动生成引擎
├── galax-console/             # 可视化管理控制台
│   ├── frontend/              # 前端源码 (Vue 3 / Ant Design Vue / Vite / 核心单测)
│   └── galax-console-server/  # 控制台后端 REST API 服务 (Axum / 应用服务层 / JWT & RBAC)
├── gateway.yaml               # 默认启动配置文件
└── docs/                      # 详细设计与使用文档目录
```
