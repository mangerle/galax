# Galax API Gateway

<p align="center">
  <strong>基于 Rust 和 Pingora 打造的高性能、异步、企业级微服务 API 网关</strong>
</p>

---

## 1. 项目简介

**Galax** 是一款为微服务架构量身定制的开源 API 网关，底层基于 Cloudflare 开源的 **Pingora** 代理引擎构建。它利用 Rust 语言无与伦比的安全性和并发性能，解决了传统网关在高吞吐量下的内存开销与多线程锁竞争瓶颈，提供了面向未来的高性能云原生网关解决方案。

---

## 2. 核心特性

- ⚡ **极致性能**：依托 Pingora 底层异步架构与 `tokio` 协程运行时，支持超高吞吐量与极低延迟。
- 🔄 **动态服务发现**：集成多源服务发现（`DiscoveryClient`），支持本地静态配置（`Static`）与 Nacos 注册中心（`Nacos`），支持实例变动实时 Push 机制。
- ⚖️ **企业级负载均衡**：内置多达 6 种负载均衡算法，包括经典的轮询（Round Robin）、平滑加权轮询（WRR）、随机（Random）、加权随机（Weighted Random），以及用于动态负载的最少连接数（Least Connections）与规避“羊群效应”的 P2c（Power of Two Choices）二选一均衡算法。
- 🧭 **高性能断言路由匹配**：利用基数树（Radix Tree）匹配引擎，支持基于路径（`Path`）、请求方法（`Method`）、请求头（`Header`）的组合断言，并在匹配阶段通过**按需延迟获取请求头**，实现绝大多数场景下的零堆分配。
- 🧩 **零锁与原子热更新**：全量路由匹配树与插件缓存通过 `ArcSwap` 进行原子托管，运行时读操作零锁竞争，配置加载与动态服务注册热更新平滑无抖动。
- 🔌 **编译期汇聚插件框架**：利用 Rust 的 `inventory` 机制，在编译期自动收集分散的插件创建器，杜绝了硬编码插件表带来的开发痛点；支持请求前置过滤、物理节点重排序、响应改写、审计日志等 4 个代理生命周期切面。
- 🔗 **WebSocket 代理**：基于 Pingora 原生透传能力,支持 `lb:ws://`、`ws://`、`wss://`、`lb:wss://` 四种上游协议;握手前插件链(鉴权、限流、灰度)完整生效,升级后连接自动进入双向字节流桥接,并提供协议感知的三级超时管理(详见[超时设计文档](file:///home/wsl/galax/docs/timeout_design.md))。
- 📊 **运维可观测性**：内置独立管理端口,提供 `/live` `/ready` `/health` 健康检查端点(K8s 探针直连)与 `/metrics` Prometheus 指标暴露;核心引擎在请求生命周期四切面埋点,采集请求计数/耗时分布/上游错误/活跃连接等运行时指标(详见[可观测性设计文档](file:///home/wsl/galax/docs/observability_design.md))。

---

## 3. 设计文档导航

关于网关的详细设计和内部实现，请阅读以下设计文档：

- 🏛️ **[整体架构设计文档](file:///home/wsl/galax/docs/architecture_design.md)**：了解网关的整体模块职责、核心设计决策以及请求生命周期的全景流转过程。
- 📡 **[服务发现设计文档](file:///home/wsl/galax/docs/discovery_design.md)**：深入探讨静态服务发现、Nacos 服务发现以及 Composite 多源合并与去重机制。
- ⚖️ **[负载均衡设计文档](file:///home/wsl/galax/docs/lb_design.md)**：详细解析 `ArcSwap` 无锁化实例容器、OnceCell SingleFlight 懒加载保护以及 6 种经典的与动态的流量均衡算法。
- 🧭 **[路由与断言设计文档](file:///home/wsl/galax/docs/router_design.md)**：介绍基于基数树的前缀路径匹配、零拷贝断言二次过滤以及内置的路径改写（`strip_prefix`/`strip_index`）原理。
- 🔌 **[网关插件设计文档](file:///home/wsl/galax/docs/plugin_design.md)**：阅读基于编译期 `inventory` 汇聚的过滤器工厂、全局与局部插件合并排序以及短路拦截（Short Circuit）流转设计。
- ⏱️ **[连接超时设计文档](file:///home/wsl/galax/docs/timeout_design.md)**：解析三级优先级(路由级 > 全局 > 内置默认)与协议感知映射机制,说明 `idle_timeout`/`read_timeout` 在 HTTP 与 WebSocket 下的不同生效语义。
- 📊 **[可观测性设计文档](file:///home/wsl/galax/docs/observability_design.md)**：了解独立管理端口、健康检查端点、Prometheus 指标暴露与核心引擎四切面埋点机制。

---

## 4. 快速开始

### 4.1 配置文件说明

Galax 采用「静态启动配置 + 动态配置」分层设计：启动必需的、变更频率低的字段放在静态配置文件，业务相关的路由/插件/服务策略放在动态配置文件，支持运行期热更新而无需重启。

#### 4.1.1 静态启动配置 `gateway.yaml`

在项目根目录下配置网关主配置文件 [gateway.yaml](file:///home/wsl/galax/gateway.yaml)：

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

# 动态配置源规格：告诉网关「去哪里拉动态配置」
# 支持 File(本地文件)与 Nacos(配置中心)，后续可平滑扩展 Etcd 等
dynamic_config:
  type: "File"
  path: "./gateway-dynamic.yaml"
```

#### 4.1.2 动态配置 `gateway-dynamic.yaml`

由 `dynamic_config.path` 指向的动态配置文件，直接对应 `DynamicConfig` 的三个字段(路由 / 全局插件 / 服务级策略)。修改保存后网关会在 300ms 内自动热重载，无需重启进程：

```yaml
# 1. 路由定义列表
routes:
  - id: "user-service-route"
    uri: "lb://user-service" # 转发给服务发现的 user-service，并执行负载均衡挑选实例
    predicates:
      path:
        - "/user/**"
    strip_prefix: 1
    plugins:
      - name: "RateLimit"
        args:
          algorithm:
            type: "TokenBucket"
            capacity: 100
            refill_rate: 10
          # key 省略表示「本路由总量限流」;配 key: { type: "Ip" } 则按 IP 分别计数

# 2. 全局插件列表(作用于所有路由，按 order 升序执行)
global_plugins:
  - name: "AddResponseHeader"
    args:
      headers:
        X-Gateway: "Galax"
    order: -100

# 3. 服务级 LB 策略配置(键为服务名，值为该服务的负载均衡策略)
services:
  user-service:
    lb_policy: "round_robin"
```

### 4.2 编译与启动

你可以通过以下命令在本地快速编译并拉起网关实例：

```bash
# 1. 确保 Nacos (若启用了动态发现) 正在本地 8848 端口运行
# 2. 编译并运行网关主进程
cargo run --package galax
```

网关启动后，将加载 [gateway.yaml](file:///home/wsl/galax/gateway.yaml) 并在本机 `8000` 端口开启代理监听；随后根据 `dynamic_config`拉取 [gateway-dynamic.yaml](file:///home/wsl/galax/gateway-dynamic.yaml) 完成路由/插件/LB 策略的初始装载。若开启 `dynamic_route`，后台还会自动从服务发现同步微服务列表并衍生兜底路由，全部通过 `ArcSwap` 原子热更新。

### 4.3 控制台管理端 (Galax Console)

Galax Console 提供了可视化的图形界面来管理网关的域名、路由及插件配置。它由 **前端 (Vue 3 / Vite)** 和 **后端 (Rust / Axum)** 组成。

#### 4.3.1 前端开发与打包

控制台前端代码位于 [galax-console/frontend](file:///home/wsl/galax/galax-console/frontend) 目录中。

```bash
# 进入前端目录
cd galax-console/frontend

# 安装依赖
npm install

# 1. 本地开发模式 (启动 Vite 开发服务器，支持热更新与代理)
npm run dev

# 2. 生产环境打包 (输出静态资源至 dist 目录，以供后端嵌入或托管)
npm run build
```

#### 4.3.2 前后端结合与编译运行

控制台后端提供了两种前端结合与托管方式，可通过 Rust 的 `features` 自由切换：

1. **编译期嵌入模式 (默认启用 `embed` 特性)**
   - **原理**：基于 `rust-embed` 库，在**编译期**直接将前端打包生成的 `dist` 目录（位于 [galax-console/frontend/dist](file:///home/wsl/galax/galax-console/frontend/dist)）下的全部静态资源嵌入到最终的 Rust 编译产物中。此模式下，整个管理端可以打包成单文件二进制部署，无需部署额外的前端静态服务。
   - **步骤**：
     1. 首先必须手动在前端目录下运行 `npm run build` 生成 `dist` 目录。
     2. 运行后端编译：
        ```bash
        # 默认开启 embed 特性，打包并运行控制台服务
        cargo run --package galax-console
        ```
   
2. **本地文件直接托管模式 (禁用 `embed` 特性)**
   - **原理**：控制台后端通过 `tower-http` 的 `ServeDir` 动态读取并托管磁盘上的前端打包目录，而不在编译期将其硬嵌入到二进制文件中。这有利于前端页面的动态微调，而无需每次重新编译整个 Rust 后端。
   - **步骤**：
     1. 同样确保前端已通过 `npm run build` 生成 `dist` 目录。
     2. 运行后端时显式禁用默认特性：
        ```bash
        # 禁用默认特性，后端将动态托管本地磁盘的 dist 目录
        cargo run --package galax-console --no-default-features
        ```

控制台服务启动后，默认在 `9001` 端口监听，您可以通过浏览器访问 `http://localhost:9001` 打开管理后台。

---

## 5. 项目模块构成

```bash
galax/
├── galax/                # 网关主程序入口 (引导与运行时配置)
├── galax-core/           # 网关核心引擎 (实现 Pingora ProxyHttp 代理流)
├── galax-config/         # 配置解析与多源发现构建
├── galax-router/         # Radix Tree 路由匹配与断言系统
├── galax-discovery/      # 服务发现抽象与 Nacos/Static 发现源实现
├── galax-lb/             # 负载均衡算法集与无锁实例更新
├── galax-plugin/         # 编译期自动注册插件体系
├── galax-console/        # 可视化管理控制台 (管理端)
│   ├── frontend/         # 前端页面代码 (Vue 3 / Ant Design Vue / Vite)
│   └── server/           # 控制台后端接口服务 (Rust / Axum)
├── gateway.yaml          # 默认网关配置文件
└── docs/                 # 详细设计文档目录
```
