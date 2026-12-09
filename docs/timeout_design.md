# Galax 连接超时设计文档

连接超时是网关代理行为中最容易误配、却最影响线上稳定性的参数之一:设得过短会误杀正常的长连接(如 WebSocket 心跳间隔大于超时),设得过长又会拖累失效连接的清理、放大资源泄漏风险。Galax 采用「三级优先级 + 协议感知映射」的设计,让用户用一个语义清晰的配置项,即可同时覆盖 HTTP 与 WebSocket 两类连接的超时管理。

---

## 1. 设计目标

- **单一配置项**:用户只需理解「连接空闲超时」一个概念,无需区分 `idle_timeout` / `read_timeout` 等 Pingora 底层字段。
- **协议感知**:同一配置值,网关内部按 HTTP / WebSocket 自动映射到正确的 Pingora 字段,避免 WS 连接因 `idle_timeout` 不生效而永不超时、或因 `read_timeout` 过短被误断。
- **三级覆盖**:全局默认 → 路由级覆盖 → 内置兜底,满足「全局统一 + 个别路由特殊调优」的常见运维诉求。
- **基线可热更新**:全局超时作为 `gateway.yaml` 中的启动基线，由启动配置 watcher 触发热更新并原子重建路由 Peer 策略；路由级超时仍由动态配置独立覆盖。

---

## 2. 三级优先级机制

一笔请求的连接空闲超时,按以下优先级解析(前者覆盖后者):

```mermaid
graph TD
    Start[upstream_peer 构造 HttpPeer] --> R{路由级 timeout<br/>RouteDefinition.timeout}
    R -->|已配置| UseRoute[使用路由级值]
    R -->|未配置| G{全局 timeout.idle<br/>静态配置}
    G -->|已配置| UseGlobal[使用全局值]
    G -->|未配置| D{路由协议类型<br/>route.target.is_ws}
    D -->|WebSocket| WSDefault[内置默认 300s]
    D -->|HTTP| HTTPDefault[内置默认 30s]
    UseRoute --> Apply[应用到 HttpPeer.options]
    UseGlobal --> Apply
    WSDefault --> Apply
    HTTPDefault --> Apply
```

| 优先级 | 配置位置 | 字段 | 生效范围 | 是否支持热更新 |
| :--- | :--- | :--- | :--- | :--- |
| 1(最高) | 动态配置 `gateway-dynamic.yaml` | `routes[].timeout` | 仅该路由 | 是 |
| 2 | 启动基线 `gateway.yaml` | `timeout.idle` | 所有未配路由级超时的路由 | 是（通过启动配置 watcher） |
| 3(兜底) | 代码内置常量 | — | HTTP 路由 30s,WS 路由 300s | — |

> **单位**:路由级 `timeout` 与全局 `timeout.idle` 均为**秒**(YAML 中写整数)。网关内部统一转换为 `std::time::Duration`。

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

基于上述原理,Galax 对用户配置的单一「空闲超时」值,按协议做如下映射:

| 路由协议 | 映射到 PeerOptions | 说明 |
| :--- | :--- | :--- |
| HTTP | `idle_timeout` + `read_timeout` | `idle_timeout` 管连接池清理,`read_timeout` 防慢速攻击(如 Slowloris)。 |
| WebSocket | `read_timeout` + `write_timeout` | 升级后连接独占,靠 `read_timeout` 做空闲检测,`write_timeout` 防写阻塞。 |

**`read_timeout` 的精确语义**:作用于**单次 socket 读操作**——即两次数据到达之间的间隔上限,而非整个响应的总时长。对 HTTP 路由,这意味着上游在 30s(默认)内必须至少返回一个字节,否则判定为慢速攻击/死连接并断开。对长轮询、SSE(Server-Sent Events)等"长时间无数据"场景,若数据间隔超过配置值会被误断,需在路由级显式调大 `timeout`(详见 [Q6](#q6长轮询--sse-等长时间无数据的-http-接口如何配置))。

> 用户无需关心上述映射,只需配置「空闲超时」一个值。

---

## 4. 配置方式

### 4.1 全局基线配置(`gateway.yaml`，支持热更新)

```yaml
# 连接超时基线配置(由 gateway.yaml watcher 热更新)。
# 省略整个 timeout 段或 idle 字段时,回落到内置默认(HTTP 30s,WS 300s)。
timeout:
  idle: 60  # 全局空闲超时 60 秒,作用于所有未配路由级超时的路由
```

### 4.2 路由级配置(动态,`gateway-dynamic.yaml`)

```yaml
routes:
  - id: "chat-ws-route"
    uri: "lb:ws://chat-service"   # lb:ws:// 负载均衡;wss:// 与 lb:wss:// 为 TLS 加密
    predicates:
      path:
        - "/chat/**"
    strip_prefix: 1
    timeout: 120                   # 路由级超时 120 秒,覆盖全局配置(仅本路由生效)

  - id: "long-poll-route"
    uri: "lb://notice-service"
    predicates:
      path:
        - "/notice/**"
    timeout: 90                    # 普通 HTTP 路由也可单独调大超时
```

### 4.3 解析示例

假设全局 `timeout.idle: 60`,路由配置如上:

| 路由 | 路由级 timeout | 全局 timeout | 解析结果 |
| :--- | :--- | :--- | :--- |
| `chat-ws-route`(WS) | 120 | 60 | **120s**(路由级优先)→ 映射到 `read_timeout`/`write_timeout` |
| `long-poll-route`(HTTP) | 90 | 60 | **90s**(路由级优先)→ 映射到 `idle_timeout`/`read_timeout` |
| 其他未配 timeout 的 HTTP 路由 | 未配 | 60 | **60s**(全局) |
| 其他未配 timeout 的 WS 路由 | 未配 | 60 | **60s**(全局) |
| 全局也未配时的 HTTP 路由 | 未配 | 未配 | **30s**(内置默认) |
| 全局也未配时的 WS 路由 | 未配 | 未配 | **300s**(内置默认) |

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

### Q2:全局 `timeout.idle` 和路由级 `timeout` 同时配置,以哪个为准?

**路由级优先**。这是三级优先级机制的第 1 级,全局配置仅对未配路由级超时的路由生效。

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
    timeout: 300  # 适配 SSE 心跳间隔(确保 > 上游两次数据间的最大间隔)
```

注意:调大 `read_timeout` 会削弱慢速攻击防护,建议仅对确有必要的路由单独配置,而非调大全局 `timeout.idle`。

### Q4:能否为 WebSocket 也启用连接池复用?

不能。WebSocket 升级后连接承载双向字节流,语义上无法被多个 HTTP 请求复用。Pingora 在 `was_upgraded()` 后自动将连接转为独占模式,Galax 遵循这一行为。

### Q5:修改全局 `timeout.idle` 后如何生效?

全局超时由 `gateway.yaml` watcher 监听，修改保存后会重建路由 Peer 策略并原子替换运行时快照，无需重启网关进程。若还需要针对单条路由覆盖，请使用动态配置中的路由级 `timeout`。
