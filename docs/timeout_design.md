# Galax 连接超时设计文档

连接超时是网关代理行为中最容易误配、却最影响线上稳定性的参数之一:设得过短会误杀正常的长连接(如 WebSocket 心跳间隔大于超时),设得过长又会拖累失效连接的清理、放大资源泄漏风险。Galax 采用「结构化 `TimeoutConfig` + 四级优先级 + 协议感知映射」的设计,按字段粒度覆盖连接建立、读写、空闲清理与 TCP Keepalive,同时兼容 HTTP 与 WebSocket 两类连接。

---

## 1. 设计目标

- **结构化配置模型 (`TimeoutConfig`)**:统一使用对象结构表达 `connect`、`read`、`write`、`idle` 以及 `tcp_keepalive { idle, interval, count }`,所有字段均为可选(单位:秒),按需覆写、未配字段逐级回退。
- **协议感知**:网关内部按 HTTP / WebSocket 自动将 `TimeoutConfig` 映射到正确的 Pingora `PeerOptions` 字段,避免 WS 连接因 `idle_timeout` 不生效而永不超时、或因 `read_timeout` 过短被误断。
- **四级覆盖**:路由级 `routes[].timeout` → 服务级 `services.<name>.timeout` → 全局 `configs/gateway.yaml` `timeout` → 内置默认,满足「全局统一 + 服务基线 + 个别路由特殊调优」的运维诉求。
- **基线可热更新**:全局 `timeout` 作为 `configs/gateway.yaml` 中的启动基线，由启动配置 watcher 触发热更新并原子重建路由 Peer 策略；服务级与路由级超时随动态配置独立热更新。

---

## 2. 四级优先级与 `TimeoutConfig` 模型

核心结构体 `TimeoutConfig` 定义如下字段（均为可选整数，单位为秒，内部转换为 `std::time::Duration`）：

- `connect`：TCP 连接建立超时（映射到 `connection_timeout`）
- `read`：单次 socket 读操作超时（映射到 `read_timeout`）
- `write`：单次 socket 写操作超时（映射到 `write_timeout`）
- `idle`：连接池空闲连接超时（映射到 `idle_timeout`，对 HTTP 生效）
- `tcp_keepalive`：TCP 保活探测对象，包含 `{ idle, interval, count }`

一笔请求的超时配置按字段粒度遵循以下四级优先级合并解析（前者覆盖后者）：

```mermaid
graph TD
    Start[upstream_peer 构造 HttpPeer] --> R{路由级 routes[].timeout<br/>TimeoutConfig}
    R -->|字段已配置| UseRoute[使用路由级字段]
    R -->|字段未配置| S{服务级 services.&lt;name&gt;.timeout<br/>TimeoutConfig}
    S -->|字段已配置| UseService[使用服务级字段]
    S -->|字段未配置| G{全局 configs/gateway.yaml timeout<br/>TimeoutConfig}
    G -->|字段已配置| UseGlobal[使用全局字段]
    G -->|字段未配置| D{路由协议类型<br/>route.target.is_ws}
    D -->|WebSocket| WSDefault[内置默认 300s]
    D -->|HTTP| HTTPDefault[内置默认 30s]
    UseRoute --> Apply[应用到 HttpPeer.options]
    UseService --> Apply
    UseGlobal --> Apply
    WSDefault --> Apply
    HTTPDefault --> Apply
```

| 优先级 | 配置位置 | 字段 | 生效范围 | 是否支持热更新 |
| :--- | :--- | :--- | :--- | :--- |
| 1(最高) | 动态配置 `configs/gateway-dynamic.yaml` | `routes[].timeout` | 仅该路由 | 是 |
| 2 | 动态配置 `configs/gateway-dynamic.yaml` | `services.<name>.timeout` | 指向该服务的路由 | 是 |
| 3 | 启动基线 `configs/gateway.yaml` | `timeout` | 所有未覆写对应字段的路由 | 是（通过启动配置 watcher） |
| 4(兜底) | 代码内置常量 | — | HTTP 路由 30s,WS 路由 300s | — |

> **配置格式**:各级 `timeout` 均为 **`TimeoutConfig` 对象**（不再支持旧版单整数写法 `timeout: 120`），各字段单位为**秒**，网关内部统一转换为 `std::time::Duration`。

---

## 3. Pingora 超时字段映射原理(关键)

这是本设计最核心、也最容易被忽视的部分。Pingora 的 `PeerOptions` 提供了多个超时字段,它们对 HTTP 与 WebSocket 的生效语义**完全不同**:

| 字段 | 语义 | 对 HTTP 生效 | 对 WS 生效 |
| :--- | :--- | :--- | :--- |
| `idle_timeout` | 连接池中空闲连接的清理超时(连接复用场景) | 是 | 否 |
| `read_timeout` | 单次 socket 读操作的超时 | 是 | 是 |
| `write_timeout` | 单次 socket 写操作的超时 | 是 | 是 |
| `connection_timeout` | TCP 连接建立超时 | 是 | 是 |

### 3.1 为什么 WebSocket 不能用 `idle_timeout`

WebSocket 握手成功(上游返回 `101 Switching Protocols`)后,该 TCP 连接被**独占**——它不再放回连接池复用,而是持续承载双向字节流。Pingora 检测到 `was_upgraded()` 后进入 duplex 模式,直接桥接客户端与上游的字节流。

由于连接不进入连接池,`idle_timeout`(连接池空闲清理)对它**完全无效**。如果只设 `idle_timeout`,WS 连接会因没有任何超时机制而**永久存活**,即使对端已异常断开且 TCP 层未及时感知,也会造成连接泄漏。

### 3.2 为什么用 `read_timeout` 控制 WS 空闲

`read_timeout` 作用于**每次 socket 读操作**。在 duplex 模式下,Pingora 持续从 socket 读取数据;若在 `read_timeout` 内未收到任何字节(包括心跳 ping/pong 帧),读操作超时,连接被关闭。

这意味着 `read_timeout` 实际上等价于「WS 连接的最大空闲时长」。只要业务心跳间隔小于该值,连接就能正常保活;若对端静默断开,也能在 `read_timeout` 后被清理。

### 3.3 网关的映射策略

`TimeoutConfig` 各字段按四级优先级**独立解析**，不做字段间隐式回退（例如配置了 `idle` 不会自动填充 `read`）：

| `TimeoutConfig` 字段 | 映射到 PeerOptions | 默认值 | 说明 |
| :--- | :--- | :--- | :--- |
| `connect` | `connection_timeout` | 5s | TCP 建连超时。 |
| `read` | `read_timeout` | HTTP 30s / WS 300s | 单次 socket 读超时，防慢速攻击；WS duplex 下等价最大空闲时长。 |
| `write` | `write_timeout` | HTTP 30s / WS 300s | 单次 socket 写超时。 |
| `idle` | `idle_timeout` | HTTP 30s | 仅 HTTP 生效（连接池空闲清理）；WebSocket 独占连接不设置。 |
| `tcp_keepalive` | `tcp_keepalive` | 未启用 | 仅配置时启用 TCP 保活探测。 |

**`read_timeout` 的精确语义**:作用于**单次 socket 读操作**——即两次数据到达之间的间隔上限,而非整个响应的总时长。对 HTTP 路由,这意味着上游在 30s(默认)内必须至少返回一个字节,否则判定为慢速攻击/死连接并断开。对长轮询、SSE(Server-Sent Events)等"长时间无数据"场景,若数据间隔超过配置值会被误断,需在路由级显式调大 `timeout`(详见 [Q6](#q6长轮询--sse-等长时间无数据的-http-接口如何配置))。

---

## 4. 配置方式

### 4.1 全局基线配置(`configs/gateway.yaml`，支持热更新)

```yaml
# 连接超时基线配置(由 configs/gateway.yaml watcher 热更新)。
# 省略整个 timeout 段或单个字段时,回落到内置默认(HTTP 30s,WS 300s)。
timeout:
  connect: 5
  read: 60
  write: 60
  idle: 60
  tcp_keepalive:
    idle: 60
    interval: 15
    count: 3
```

### 4.2 服务级与路由级配置(动态,`configs/gateway-dynamic.yaml`)

```yaml
services:
  notice-service:
    lb_policy: "round_robin"
    timeout:
      connect: 3
      read: 60
      idle: 90

routes:
  - id: "chat-ws-route"
    uri: "lb:ws://chat-service"   # lb:ws:// 负载均衡;wss:// 与 lb:wss:// 为 TLS 加密
    predicates:
      path:
        - "/chat/**"
    strip_prefix: 1
    timeout:                       # 必须为 TimeoutConfig 对象写法（旧版整数 timeout: 120 已失效）
      read: 120
      write: 120

  - id: "long-poll-route"
    uri: "lb://notice-service"
    predicates:
      path:
        - "/notice/**"
    timeout:
      read: 90                     # 仅覆写 read，其余字段按 服务级 -> 全局 -> 内置默认 回退
      idle: 90
```

### 4.3 解析示例

假设全局 `timeout: { idle: 60, read: 60 }`,路由与服务配置如上:

| 路由 | 路由级 timeout | 服务级 timeout | 全局 timeout | 解析结果 |
| :--- | :--- | :--- | :--- | :--- |
| `chat-ws-route`(WS) | `{ read: 120, write: 120 }` | 未配 | `{ idle: 60, read: 60 }` | **`read_timeout=120s` / `write_timeout=120s`**(路由级优先) |
| `long-poll-route`(HTTP) | `{ read: 90, idle: 90 }` | `{ connect: 3, read: 60, idle: 90 }` | `{ idle: 60, read: 60 }` | **`read=90s` / `idle=90s`(路由级) + `connect=3s`(服务级)** |
| 其他未配路由级 timeout 的 `notice-service` 路由 | 未配 | `{ connect: 3, read: 60, idle: 90 }` | `{ idle: 60, read: 60 }` | **继承服务级 `connect=3s` / `read=60s` / `idle=90s`** |
| 其他未配 timeout 的 HTTP/WS 路由 | 未配 | 未配 | `{ idle: 60, read: 60 }` | **继承全局 `timeout` 字段** |
| 各级均未配时的 HTTP 路由 | 未配 | 未配 | 未配 | **30s**(内置默认) |
| 各级均未配时的 WS 路由 | 未配 | 未配 | 未配 | **300s**(内置默认) |

---

## 5. 默认值依据

| 协议 | 内置默认 | 依据 |
| :--- | :--- | :--- |
| HTTP | 30s | Pingora 生态常见值;覆盖绝大多数短请求场景,同时提供慢速攻击防护。 |
| WebSocket | 300s(5min) | WS 心跳间隔通常为 30-60s,5min 上限足够容忍心跳抖动与网络毛刺;过短会误杀正常长连接。 |

> 这两个默认值可被全局或路由级配置覆盖。若业务有特殊长连接需求(如 SSE、IoT 设备心跳间隔 > 5min),建议在路由级显式调大 `timeout`。

---

## 6. 常见问题

### Q1:为什么我的 WebSocket 连接过一段时间就断了?

依次排查:
1. 检查路由级或全局 `timeout` 是否过短(小于业务心跳间隔);
2. 检查上游服务自身是否有连接超时配置(如 Nginx 的 `proxy_read_timeout`);
3. 检查中间网络设备(如 SLB、防火墙)是否有空闲连接清理策略。

### Q2:路由级、服务级与全局 `timeout` 同时配置,以哪个为准?

按**四级优先级逐字段合并**:**路由级 `routes[].timeout` > 服务级 `services.<name>.timeout` > 全局 `configs/gateway.yaml` `timeout` > 内置默认**。未在更高层级声明的字段会自动向下一级回退。

### Q3:为什么 HTTP 路由同时设了 `idle_timeout` 和 `read_timeout`?

`idle_timeout` 管连接池中空闲连接的清理(复用场景),`read_timeout` 防止单次读操作被慢速攻击卡住(如 Slowloris)。两者职责不同,同时设置才能完整覆盖 HTTP 的安全与资源清理诉求。详见[第 3 节](#3-pingora-超时字段映射原理关键)。

### Q6:长轮询 / SSE 等长时间无数据的 HTTP 接口如何配置?

这类接口的特点是"连接保持但可能长时间无数据返回"。由于 HTTP 路由默认 `read_timeout=30s`(单次读操作超时),若上游数据间隔超过 30s 会被误断。建议在路由级显式调大:

```yaml
routes:
  - id: "sse-route"
    uri: "lb://sse-service"
    predicates:
      path:
        - "/events/**"
    timeout:
      read: 300   # 适配 SSE 心跳间隔(确保 > 上游两次数据间的最大间隔)
      idle: 300
```

注意:调大 `read_timeout` 会削弱慢速攻击防护,建议仅对确有必要的路由单独配置,而非调大全局 `timeout.idle`。

### Q4:能否为 WebSocket 也启用连接池复用?

不能。WebSocket 升级后连接承载双向字节流,语义上无法被多个 HTTP 请求复用。Pingora 在 `was_upgraded()` 后自动将连接转为独占模式,Galax 遵循这一行为。

### Q5:修改全局 `timeout.idle` 后如何生效?

全局超时由 `configs/gateway.yaml` watcher 监听，修改保存后会重建路由 Peer 策略并原子替换运行时快照，无需重启网关进程。若还需要针对单条路由覆盖，请使用动态配置中的路由级 `timeout`。
