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

---

## 3. 设计文档导航

关于网关的详细设计和内部实现，请阅读以下设计文档：

- 🏛️ **[整体架构设计文档](file:///home/wsl/galax/docs/architecture_design.md)**：了解网关的整体模块职责、核心设计决策以及请求生命周期的全景流转过程。
- 📡 **[服务发现设计文档](file:///home/wsl/galax/docs/discovery_design.md)**：深入探讨静态服务发现、Nacos 服务发现以及 Composite 多源合并与去重机制。
- ⚖️ **[负载均衡设计文档](file:///home/wsl/galax/docs/lb_design.md)**：详细解析 `ArcSwap` 无锁化实例容器、OnceCell SingleFlight 懒加载保护以及 6 种经典的与动态的流量均衡算法。
- 🧭 **[路由与断言设计文档](file:///home/wsl/galax/docs/router_design.md)**：介绍基于基数树的前缀路径匹配、零拷贝断言二次过滤以及内置的路径改写（`strip_prefix`/`strip_index`）原理。
- 🔌 **[网关插件设计文档](file:///home/wsl/galax/docs/plugin_design.md)**：阅读基于编译期 `inventory` 汇聚的过滤器工厂、全局与局部插件合并排序以及短路拦截（Short Circuit）流转设计。

---

## 4. 快速开始

### 4.1 配置文件说明 `gateway.yaml`

在项目根目录下配置网关主配置文件 [gateway.yaml](file:///home/wsl/galax/gateway.yaml)：

```yaml
# 监听端口
port: 8000
# 开启服务列表动态路由自发现
dynamic_route: true

# 1. 全局插件链 (按 order 升序执行)
global_plugins:
  - name: "AddResponseHeader"
    args:
      headers:
        X-Gateway: "Galax"
    order: -100

# 2. 静态路由定义列表
routes:
  - id: "user-service-route"
    uri: "lb://user-service" # 转发给服务发现的 user-service，并执行负载均衡挑选实例
    predicates:
      - type: "Path"
        args: "/user/**"
    strip_prefix: 1
    plugins:
      - name: "TokenAuth"
        args:
          token: "my-secret-token"

# 3. 服务发现多源配置
discovery:
  - type: "Nacos"
    server_addr: "127.0.0.1:8848"
    namespace_id: "public"
    group_name: "DEFAULT_GROUP"
    username: "nacos"
    password: "nacos"

# 4. 微服务的专有负载均衡算法
services:
  user-service:
    lb_policy: "weighted_round_robin"
```

### 4.2 编译与启动

你可以通过以下命令在本地快速编译并拉起网关实例：

```bash
# 1. 确保 Nacos (若启用了动态发现) 正在本地 8848 端口运行
# 2. 编译并运行网关主进程
cargo run --package galax
```

网关启动后，将加载 [gateway.yaml](file:///home/wsl/galax/gateway.yaml) 并在本机 `8000` 端口开启代理监听。后台自动开启了动态路由自发现服务，定时从 Nacos 同步微服务列表并热更新路由规则。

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
├── gateway.yaml          # 默认网关配置文件
└── docs/                 # 详细设计文档目录
```
