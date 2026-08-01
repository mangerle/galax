# Galax API Gateway

<p align="center">
  <strong>基于 Rust 和 Pingora 打造的高性能、异步、企业级微服务 API 网关与 MCP 网关</strong>
</p>

---

## 1. 项目简介

**Galax** 是一款为微服务与 AI Context（MCP）架构量身定制的开源 API 网关，底层基于 Cloudflare 开源的 **Pingora** 代理引擎构建。它利用 Rust 语言无与伦比的安全性和并发性能，解决了传统网关在高吞吐量下的内存开销与多线程锁竞争瓶颈，提供了面向未来的高性能云原生网关解决方案。

---

## 2. 核心特性

- ⚡ **极致性能**：依托 Pingora 底层异步架构与 `tokio` 协程运行时，支持超高吞吐量与极低延迟。
- 🧭 **基数树 + 候选链断言路由匹配**：利用基数树（Radix Tree）构建路径索引，结合 `RouteChain` 候选链与 `order` 优先级评估（数值越小越优先匹配）。支持路径（`Path`）、请求方法（`Method`）、请求头（`Header`）、URL 参数（`Query`）及域名（`Host`）的多维组合断言，并在匹配阶段通过**按需延迟获取**实现绝大多数场景下的零堆分配。
- 🔄 **动态服务发现**：集成多源服务发现（`DiscoveryClient`），支持本地静态配置（`Static`）与 Nacos 注册中心（`Nacos`），支持实例变动实时 Push 机制与 Composite 组合去重。
- ⚖️ **企业级负载均衡**：内置多达 6 种负载均衡算法，包括轮询（Round Robin）、平滑加权轮询（WRR）、随机（Random）、加权随机（Weighted Random），最少连接数（Least Connections）与规避“羊群效应”的 P2C（Power of Two Choices）二选一均衡算法。
- 🧩 **零锁与原子热更新**：全量路由匹配树、配置快照与插件缓存通过 `ArcSwap` 进行原子托管，运行时读操作零锁竞争，配置加载与动态服务注册热更新平滑无抖动。
- 🔌 **编译期自动收集插件框架**：利用 Rust 的 `inventory` 机制，在编译期自动收集分散的插件创建器，杜绝了硬编码插件表带来的开发痛点；支持请求前置过滤、物理节点重排序、响应改写、审计日志等 4 个代理生命周期切面。
- 🤖 **原生 MCP 网关与 OpenAPI 自动生成**：内置 Model Context Protocol（MCP）原生网关支持，自动解析 Swagger 2.0 / OpenAPI 3.0 规范并动态转换为 MCP Tools 工具集；支持远程 OpenAPI 规范定时自动刷新与开关控制（`refresh_interval: 0` 即可关闭轮询）。
- 🔗 **WebSocket 代理**：基于 Pingora 原生透传能力，支持 `lb:ws://`、`ws://`、`wss://`、`lb:wss://` 四种上游协议；握手前插件链（鉴权、限流、灰度）完整生效，升级后连接自动进入双向字节流桥接，并提供协议感知的三级超时管理。
- 📊 **运维可观测性**：内置独立管理端口，提供 `/live` `/ready` `/health` 健康检查端点与 `/metrics` Prometheus 指标暴露；核心引擎在请求生命周期四切面埋点，采集请求计数、耗时分布、上游错误及活跃连接等运行时指标。
- 💻 **可视化控制台 (Galax Console)**：内置开箱即用的 Vue 3 + Ant Design Vue 控制台，支持路由、插件、服务发现与证书的可视化配置；基于 JWT 认证与角色权限（admin/user 分离）；支持二进制编译期嵌入（`embed`）与本地磁盘托管两种模式，可选 TLS 监听。
- 🔐 **传输安全**：下游 HTTPS（含 SNI 动态证书）、上游 `lbs://`/`wss://`/`h2://` TLS 语义、控制台可选 HTTPS，以及远程 OpenAPI 拉取的 SSRF 防护。

---

## 3. 设计文档导航

关于网关的详细设计和内部实现，请阅读以下设计文档：

- 🏛️ **整体架构设计文档**：了解网关的整体模块职责、核心设计决策以及请求生命周期的全景流转过程。
- 📡 **服务发现设计文档**：深入探讨静态服务发现、Nacos 服务发现以及 Composite 多源合并与去重机制。
- ⚖️ **负载均衡设计文档**：详细解析 `ArcSwap` 无锁化实例容器、OnceCell SingleFlight 懒加载保护以及 6 种流量均衡算法。
- 🧭 **路由与断言设计文档**：介绍基于基数树的前缀路径匹配、`order` 优先级评估链、URL Query/Header 零拷贝断言二次过滤以及内置的路径改写（`strip_prefix`/`strip_index`）原理。
- 🔌 **网关插件设计文档**：阅读基于编译期 `inventory` 汇聚的过滤器工厂、全局与局部插件合并排序以及短路拦截（Short Circuit）流转设计。
- ⏱️ **连接超时设计文档**：解析三级优先级（路由级 > 全局 > 内置默认）与协议感知映射机制，说明 `idle_timeout`/`read_timeout` 在 HTTP 与 WebSocket 下的不同生效语义。
- 📊 **可观测性设计文档**：了解独立管理端口、健康检查端点、Prometheus 指标暴露与核心引擎四切面埋点机制。

---

## 4. 快速开始

### 4.1 配置文件说明

Galax 采用「静态启动配置 + 动态配置」分层设计：启动必需的、变更频率低的字段放在静态配置文件，业务相关的路由/插件/服务策略放在动态配置文件，支持运行期热更新而无需重启。

#### 4.1.1 静态启动配置 `gateway.yaml`

在项目根目录下配置网关主配置文件 [gateway.yaml](file:///home/wangle/coding/galax/gateway.yaml)：

```yaml
# 网关监听端口
port: 8000

# 是否开启「服务发现衍生的兜底路由」自动同步
dynamic_route: true

# Pingora 自身的运行底层配置(透传)
pingora:
  threads: 4
  daemon: false
  error_log: "error.log"

# 服务发现多源配置：从注册中心拉取某服务名下的物理实例列表
discovery:
  - type: "Nacos"
    server_addr: "127.0.0.1:8848"
    namespace: "public"          # 命名空间 ID，可选
    group: "DEFAULT_GROUP"       # 监听组，可选，默认 DEFAULT_GROUP
    username: "nacos"
    password: "nacos"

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
          match_type: "EQUAL"
          match_value: "gray" # 匹配 URL 查询参数 ?env=gray
      header:
        X-Version:
          match_type: "PRE"
          match_value: "v2" # 匹配 Header X-Version: v2.*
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
  - name: "AddResponseHeader"
    args:
      headers:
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

控制台前端代码位于 [galax-console/frontend](file:///home/wangle/coding/galax/galax-console/frontend) 目录中。

```bash
# 进入前端目录
cd galax-console/frontend

# 安装依赖
npm install

# 1. 本地开发模式 (启动 Vite 开发服务器，支持热更新与代理)
npm run dev

# 2. 生产环境打包 (输出静态资源至 dist 目录)
npm run build
```

### 4.3.2 控制台服务启动

控制台作为网关的内嵌服务随网关一起运行(在 `gateway.yaml` 中配置 `console.enabled: true`
并设置 `console.jwt_secret` 后,网关启动即监听 `9001` 端口):

```bash
cargo run --package galax
```

通过浏览器访问 `http://localhost:9001` 即可打开控制台图形界面。首次访问会引导设置管理员
账号(基于 JWT 认证);生产部署建议在 `gateway.yaml` 的 `console` 段配置 `tls_cert` /
`tls_key` 启用 HTTPS,或经反向代理终结 TLS。

---

## 5. 项目模块结构

```bash
galax/
├── galax/                # 网关主程序入口 (引导与运行时配置)
├── galax-core/           # 网关核心引擎 (实现 Pingora ProxyHttp 代理流、MCP 网关与过滤器管理)
├── galax-config/         # 配置解析与存储 (支持 File / MySQL / Nacos 三种持久化)
├── galax-router/         # 路由引擎 (Radix Tree 索引、RouteChain 候选链与 order 优先级求值)
├── galax-discovery/      # 服务发现模块 (Static / Nacos 多源集成)
├── galax-lb/             # 6 种负载均衡算法与无锁 ArcSwap 实例容器
├── galax-plugin/         # 编译期自动注册插件体系与过滤器工厂
├── galax-mcp/            # OpenAPI 规范解析与 MCP Tools 自动生成
├── galax-console/        # 可视化管理控制台 (Vue 3 + AntD 前端 & Axum 后端)
│   ├── frontend/         # 前端源码 (Vue 3 / Ant Design Vue / Vite)
│   └── galax-console-server/ # 控制台后端接口服务
├── gateway.yaml          # 默认启动配置文件
└── docs/                 # 详细设计文档目录
```
