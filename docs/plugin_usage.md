# Galax 插件使用文档

本文档面向网关配置者,逐一说明 Galax 当前内置插件的作用、执行阶段、配置参数与使用示例。关于插件的架构原理(内部特征接口、元数据与校验单一事实源、注册与流水线编译),请参阅 [插件设计文档](./plugin_design.md)。

> 定位说明:当前插件均为编译期链接的内置插件,`GatewayPlugin` 属于内部契约,不是第三方动态扩展 SPI。配置字段语义以 `galax-plugin-schema` 中的配置结构体与纯校验实现为准。

---

## 1. 通用配置约定

所有插件在配置文件中以一个「插件配置项」的形式出现,其公共结构对应 `PluginDefinition`:

| 字段 | 类型 | 是否必填 | 说明 |
| :--- | :--- | :--- | :--- |
| `name` | String | 是 | 插件唯一标识,需与下文各插件给出的名称**完全一致**(大小写敏感)。 |
| `args` | Map / Object | 视插件而定 | 插件的具体参数,结构由各插件的 `Config` 决定。无参数插件可省略。 |
| `order` | i32 | 否 | 执行优先级,**数值越小越先执行**,默认 `0`。 |

### 1.1 全局插件与路由插件

插件可挂在两个位置:

- **全局插件**(`global_plugins`):作用于所有路由。建议配置 `order: -100`,保证其先于路由插件执行。
- **路由插件**(`routes[].plugins`):仅作用于该路由,默认 `order: 0`。

二者在网关启动或热重载时会**合并预排序**为一条插件链,运行时按 `order` 升序稳定排序后依次执行。

### 1.2 重要规则

- **同名插件不去重**:同一插件若同时在全局与路由级配置,**会被执行两次**(同 `order` 时全局先执行)。如需避免重复,只在一处配置。
- **`order` 在启动时算好**:排序发生在网关启动/热重载阶段,运行时零开销。
- **短路拦截不可逆**:在 `request_filter` 阶段返回短路的插件会直接向客户端写回响应,后续插件(含上游请求)不再执行。

---

## 2. 插件一览表

| 插件名称 | 执行阶段 | 一句话作用 |
| :--- | :--- | :--- |
| `Header` | request_filter / response_filter | 统一请求头与响应头增删改(整合原 Add/Set/Remove 头操作) |
| `RateLimit` | request_filter | 单机与 Redis 分布式限流(令牌桶 / 滑动窗口 / WarmUp / 匀速排队 / 批量预支) |
| `ConcurrencyLimit` | request_filter / logging | 并发限制(全局 / 客户端 IP 维度) |
| `AdaptiveConcurrency` | request_filter / logging | 自适应并发限流(基于 CPU 水位与延迟梯度动态调窗) |
| `CircuitBreaker` | request_filter / response_filter / on_proxy_error / logging | 熔断降级(失败率 / 慢调用率) |
| `TrafficRouting` | request_filter / upstream_peer_filter | 全链路流量路由与泳道染色 |
| `CanarySplit` | upstream_peer_filter | 金丝雀按比例切流(按实例 metadata 标签与权重) |
| `TrafficMirror` | request_filter / request_body_filter | 流量镜像(异步影子流量复制至指定目标) |
| `GrpcGovernance` | request_filter / response_filter / logging | gRPC 超时收敛、状态码提取与错误映射 |
| `Redirect` | request_filter | 静态重定向(3xx) |
| `IPRestriction` | request_filter | IP 黑白名单(支持 IPv4/IPv6 与 CIDR) |
| `TimeBasedAccess` | request_filter | 时段访问控制(时间点/时间段/每周/特定日期) |
| `Waf` | request_filter / request_body_filter | Web 应用防火墙(纯 Rust 词法/结构检测/CRS 来源高置信度规则子集/例外白名单/异常评分/Redis 动态封禁) |
| `Cors` | request_filter / response_filter | 跨域资源共享(CORS) |
| `BodySizeLimit` | request_filter / request_body_filter / response_body_filter | 请求体与响应体大小限制(支持 chunked 流式累计) |
| `ResponseCache` | request_filter / response_filter / response_body_filter | HTTP 响应缓存(RFC 7234 兼容，降低后端压力) |
| `Compression` | response_filter | 响应体压缩(Gzip / Brotli / Zstd 协商) |
| `RequestDecompression` | request_filter / request_body_filter | 请求体有界解压(支持 Gzip / Brotli / Zstd 防御 Zip Bomb) |
| `ApiSignature` | request_filter / request_body_filter | API 签名验签(HMAC-SHA256 与可选请求体摘要) |
| `Jwt` | request_filter | JWT 鉴权(签名/声明校验 + claims 注入) |
| `ApiKey` | request_filter | API Key 鉴权(支持多 Header/Query 提取与 Client ID 注入) |
| `BasicAuth` | request_filter | Basic Auth 账密鉴权(支持 WWW-Authenticate 401 提示与用户名注入) |
| `OidcAuth` | request_filter | OIDC/OAuth2 授权码单点登录(PKCE + JWKS + 加密 Cookie / Redis 有状态会话) |
| `ExtAuthz` | request_filter | 外部 HTTP 鉴权回调(支持 Fail-Closed/Fail-Open、白名单头注入与 TTL 缓存) |
| `RuleExpr` | request_filter / response_filter | 基于 `galax-expr` 预编译安全表达式的动态拦截与请求/响应头改写 |
| `RequestValidator` | request_filter / request_body_filter | 请求体 JSON Schema 规范校验 |
| `RequestTransform` | request_filter / request_body_filter | 请求体 JSON 结构化转换(增删改字段) |
| `ResponseTransform` | response_filter / response_body_filter | 响应体 JSON 结构化转换(增删改字段) |
| `Mock` | request_filter | 模拟挡板响应(按预设状态码、响应头与数据短路返回) |
| `FaultInjection` | request_filter | 故障注入演练(按概率或条件注入固定/随机延迟与 HTTP 错误码) |
| `RequestId` | request_filter / response_filter | 请求 ID 生成与透传 |
| `DebugHeaders` | request_filter / response_filter | 诊断响应头注入(网关耗时、路由 ID、上游地址) |

> 七个执行阶段的含义见 [附录 A](#附录-a执行阶段说明)。

## 3. Header 插件(请求头与响应头统一修饰)

`Header` 在 `request_filter` 与 `response_filter` 阶段按规则增删改头。规则通过 `target` 字段区分请求或响应,插件在构建期按目标阶段分桶,运行期只执行对应规则,不拦截请求。

**执行阶段**: request_filter / response_filter(由规则中的 target 动态声明)

**配置参数**

| 参数 | 类型 | 是否必填 | 说明 |
| :--- | :--- | :--- | :--- |
| `rules` | Array<Object> | 是 | 头修饰规则列表。 |

单条规则字段:

| 字段 | 类型 | 是否必填 | 说明 |
| :--- | :--- | :--- | :--- |
| `action` | String | 是 | `add`(追加)、`set`(覆盖)或 `remove`(删除)。 |
| `target` | String | 是 | `request`(请求)或 `response`(响应)。 |
| `name` | String | 是 | 合法 HTTP Header 名称。 |
| `value` | String | 条件必填 | `add` / `set` 必填且须为合法 Header 值;`remove` 可省略。 |

**配置示例**

```yaml
- name: "Header"
  args:
    rules:
      - action: "set"
        target: "request"
        name: "X-Forwarded-By"
        value: "Galax-Gateway"
      - action: "remove"
        target: "request"
        name: "X-Internal-Token"
      - action: "add"
        target: "response"
        name: "X-Gateway"
        value: "Galax"
```

---

## 4. 旧头插件名称迁移说明

早期的 `AddRequestHeader` / `SetRequestHeader` / `RemoveRequestHeader` 与 `AddResponseHeader` / `SetResponseHeader` / `RemoveResponseHeader` 已合并为统一的 `Header` 插件,配置中不应再使用旧插件名,否则会被识别为未知插件。

---

## 5. 流量治理插件

### 5.1 RateLimit(单机与 Redis 分布式限流)

**作用**:在 `request_filter` 阶段对请求进行限流,支持**单机内存**与 **Redis 分布式集群**两种计数存储,以及快速失败(`reject`)、冷启动预热(`warm_up`)与有界匀速排队(`queueing`)三种流控效果。超限则短路返回 `429` 并附带 `Retry-After` 响应头。

**执行阶段**:request_filter

**配置参数**

| 参数 | 类型 | 是否必填 | 说明 |
| :--- | :--- | :--- | :--- |
| `algorithm` | AlgorithmSpec | 是 | 限流算法,见下表。 |
| `key` | KeySpec | 否 | 限流 key 维度,默认 `None`(所有请求共用一个桶)。见下文。 |
| `storage` | RateLimitStorage | 否 | 计数存储后端,默认 `{ type: "local" }`。切为 `redis` 需在 `gateway.yaml` 启用 `redis`。 |
| `behavior` | RateLimitBehavior | 否 | 流控效果,默认 `{ type: "reject" }`。`warm_up` 与 `queueing` 仅适用于 `TokenBucket` 且不支持 Redis `batch` 模式。 |
| `rejected_status` | u16 | 否 | 被限流时返回的状态码,默认 `429`。 |
| `rejected_message` | String | 否 | 被限流时返回的响应体(JSON 字符串),默认为内置提示。 |

**`algorithm` 算法规格**(通过 `type` 字段区分):

| type | 参数 | 说明 |
| :--- | :--- | :--- |
| `TokenBucket` | `capacity`: u32(必填,>0)<br>`refill_rate`: u32(必填,>0) | 令牌桶。`capacity` 为桶容量(允许的瞬时突发请求数),`refill_rate` 为每秒补充的令牌数(长期平均 QPS)。单机基于无锁 GCRA 实现。 |
| `SlidingWindow` | `window_ms`: u64(必填,>0)<br>`max_requests`: u32(必填,>0) | 滑动窗口。单机采用 16 子桶精确环形窗口;Redis 分布式模式采用 O(1) 内存双窗口加权计数器近似实现,两者在突发边界与 `Retry-After` 估算上存在轻微差异。 |

**`storage` 存储后端**(通过 `type` 字段区分):

| type | 参数 | 说明 |
| :--- | :--- | :--- |
| `local` | 无 | 默认。纯单机内存有界缓存(上限 100,000 个 key,空闲 300s 自动回收),零网络开销。 |
| `redis` | `namespace`: String(默认 `"default"`)<br>`timeout_ms`: u64(默认 `30`,范围 `1..=5000`)<br>`failure_policy`: `fallback_local`(默认) \| `fail_open` \| `fail_closed`<br>`mode`: `{ type: "exact" }`(默认) \| `{ type: "batch", batch_size: 2..=10000 }` | Redis 分布式集群协同限流。最终键格式为 `<key_prefix>rl:<namespace>:<dim>:<key>`(其中 `Header` 维度 `<dim>` 为实际小写请求头名,如 `x-user-id`,同 `namespace` 下不同请求头不会碰撞)。`batch` 模式每次向 Redis 批量预支配额并在本地原子扣减,可将高 QPS 场景 Redis 调用量降低 1~2 个数量级。 |

**`behavior` 流控效果**(通过 `type` 字段区分):

| type | 参数 | 说明 |
| :--- | :--- | :--- |
| `reject` | 无 | 默认。超限立即拒绝并返回 `Retry-After`。 |
| `warm_up` | `warm_up_secs`: u64(1..=3600)<br>`cold_factor`: u32(2..=100,默认 `3`) | 冷启动预热(仅 `TokenBucket`)。初始按 `refill_rate / cold_factor` 起步,在 `warm_up_secs` 内线性爬升至满额速率,空闲后平滑冷却。 |
| `queueing` | `max_wait_ms`: u64(1..=30000)<br>`max_waiting`: u32(1..=65536) | 有界匀速排队(仅 `TokenBucket`)。通过 GCRA 预留未来发包时间槽并异步等待;超出 `max_wait_ms` 或本地并发等待数达到 `max_waiting` 时立即快速失败。Redis 模式下会先原子抢占本地等待槽位再请求 Redis,防止洪峰白白锁死未来全局配额。 |

**`key` 维度**(通过 `type` 字段区分,留空表示不区分请求方):

| type | 参数 | 说明 |
| :--- | :--- | :--- |
| `Ip` | `trust_x_forwarded_for`: bool(默认 false)，`trusted_proxies`: Array<String> | 按客户端 IP 分别计数。默认仅取 TCP 直连地址；显式开启信任时必须配置非空 `trusted_proxies`，仅直连对端命中可信代理列表时按 `X-Forwarded-For` 从右向左跳过受信代理取首个非受信 IP -> `X-Real-IP` -> TCP 直连地址回落。 |
| `Header` | `name`: String(必填) | 按指定请求头的值分别计数,如 `X-User-Id`。超长(>256B)值折叠为 SHA-256 前缀哈希。 |
| `Expr` | `expr`: String(必填) | 按 CEL 风格值表达式动态提取限流 Key(如 `concat(request.header["X-Tenant"], ":", request.path)`)。超长(>256B)值同样折叠为 SHA-256 前缀哈希。 |

> **两个正交维度**:
> - **作用范围**(本路由 / 整个网关)由插件**挂载位置**决定 —— 挂路由插件即本路由总量限流,挂全局插件即全网关总量限流。
> - **限流粒度**(按什么区分请求方)由 `key` 决定。
> - 二者独立可组合,例如「路由插件 + `key: Ip`」= 本路由内每 IP 单独限额。
> - 多条分布式规则务必配置独立的 `storage.namespace`,避免误共享同一 Redis 桶。

**配置示例**

```yaml
# 示例 1:单机令牌桶 + 按 IP 限流(路由级)
- name: "RateLimit"
  args:
    algorithm:
      type: "TokenBucket"
      capacity: 100        # 允许 100 个请求的瞬时突发
      refill_rate: 10      # 每秒补充 10 个令牌(长期平均 10 QPS)
    key:
      type: "Ip"

# 示例 2:Redis 分布式令牌桶 + 有界匀速排队 + 表达式复合 Key
- name: "RateLimit"
  args:
    algorithm:
      type: "TokenBucket"
      capacity: 20
      refill_rate: 10
    key:
      type: "Expr"
      expr: 'concat(request.header["X-Tenant"], ":", request.path)'
    storage:
      type: "redis"
      namespace: "orders-api"
      timeout_ms: 30
      failure_policy: "fallback_local"
      mode:
        type: "exact"
    behavior:
      type: "queueing"
      max_wait_ms: 500
      max_waiting: 200

# 示例 3:Redis 批量预支模式(高 QPS 推荐)
- name: "RateLimit"
  args:
    algorithm:
      type: "TokenBucket"
      capacity: 1000
      refill_rate: 500
    key:
      type: "Header"
      name: "X-Api-Key"
    storage:
      type: "redis"
      namespace: "public-api"
      timeout_ms: 30
      failure_policy: "fallback_local"
      mode:
        type: "batch"
        batch_size: 20
```

**注意事项**
- `capacity` / `refill_rate` / `window_ms` / `max_requests` 均必须大于 0,否则插件构造失败。
- 未在 `gateway.yaml` 启用全局 `redis` 时:`failure_policy: fail_closed` 会在构建期直接报错;`fallback_local` 与 `fail_open` 仅在构建期输出一次 `warn!` 日志并静默降级,不会在热路径刷屏。
- 单机缓存与 `FallbackLocal` 降级缓存均为有界 LRU/W-TinyLFU(上限 10 万个 key、空闲 5 分钟淘汰)。
- Redis 限流 Lua 脚本在常规连续拒绝(`Denied`)分支不执行 `HSET`/`PEXPIRE` 写入,防止限流攻击期间产生无谓写放大。

---

### 5.2 CircuitBreaker(熔断降级)

**作用**:在滑动窗口内统计上游的失败率(5xx)与慢调用率,超阈值时熔断并短路返回降级响应;冷却期过后进入半开探测,探测成功则恢复。

**执行阶段**:request_filter(熔断开启时短路拦截) / response_filter(统计响应结果与耗时,驱动状态机) / on_proxy_error(连接层失败统计) / logging(探测请求异常收尾)

**状态机**:Closed(正常)-> Open(熔断)-> HalfOpen(半开探测)-> Closed。

**配置参数**

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `failure_rate_threshold` | f64 | 否 | `0.5` | 失败率阈值(0~1),达到即触发熔断。 |
| `slow_call_rate_threshold` | f64 | 否 | `0.5` | 慢调用率阈值(0~1),达到即触发熔断。 |
| `slow_call_duration_ms` | u64 | 否 | `1000` | 慢调用判定阈值(毫秒),耗时 >= 该值视为慢调用。 |
| `sliding_window_size` | usize | 否 | `20` | 滑动窗口大小(最近 N 次调用记录)。 |
| `minimum_number_of_calls` | usize | 否 | `10` | 窗口内至少累计 N 次调用才开始计算阈值,避免冷启动误判。 |
| `wait_duration_in_open_state` | u64 | 否 | `15` | 熔断开启后的冷却时长(秒),过后进入 HalfOpen。 |
| `probe_timeout_ms` | u64 | 否 | `5000` | HalfOpen 探测请求的超时时间(毫秒)。 |
| `half_open_success_threshold` | usize | 否 | `3` | HalfOpen 连续探测成功恢复 Closed 所需的次数。 |
| `fallback_status` | u16 | 否 | `503` | 熔断时短路返回的状态码(必须落在 300..=599)。 |
| `fallback_body` | String | 否 | 内置 JSON | 熔断时短路返回的响应体。 |

> **判定规则**:仅当窗口内累计调用数 >= `minimum_number_of_calls` 时,若 `失败率 >= failure_rate_threshold` **或** `慢调用率 >= slow_call_rate_threshold`,则状态切为 Open。HalfOpen 状态下需连续 `half_open_success_threshold` 次探测成功才恢复 Closed(任一次失败/慢调用则重回 Open)。

**配置示例**

```yaml
- name: "CircuitBreaker"
  args:
    failure_rate_threshold: 0.5        # 失败率 >= 50% 触发熔断
    slow_call_rate_threshold: 0.6      # 慢调用率 >= 60% 触发熔断
    slow_call_duration_ms: 800         # 超过 800ms 视为慢调用
    sliding_window_size: 20            # 统计最近 20 次调用
    minimum_number_of_calls: 10        # 至少 10 次调用才开始判定
    wait_duration_in_open_state: 15    # 熔断 15 秒后进入半开探测
    fallback_status: 503
    fallback_body: '{"error": "Service Unavailable", "message": "服务熔断降级中,请稍后再试"}'
```

**注意事项**
- 慢调用耗时读取 `PluginCtx::upstream_start`(请求体发送完成、即将发往上游时由网关埋点),在响应阶段计算耗时,不依赖请求头带外传递。
- 熔断为单机状态,每个网关实例独立维护状态机。

---

### 5.3 TrafficRouting(全链路流量路由与染色)

**作用**:统一灰度发布、全链路流量染色与泳道隔离。请求阶段根据规则匹配并确定流量标签,向下游透传承载标签的请求头与 W3C Baggage;选点阶段按上游实例 metadata 标签筛选候选节点,并支持级联回退与全量兜底。

**执行阶段**:request_filter / upstream_peer_filter

**配置参数**

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `meta_key` | String | 否 | `"lane"` | 上游物理实例 metadata 中对应的流量标签 Key。 |
| `rules` | Array<Object> | 否 | `[]` | 路由与染色规则,按 `order` 升序匹配;包含 `name`、`target_tag`、`order`、`headers`/`query`/`cookies` 匹配条件与可选 `percentage`。 |
| `default_tag` | String | 否 | 无 | 未匹配任何规则时的默认流量标签。 |
| `fallback_chains` | Map<String, Array<String>> | 否 | `{}` | 针对特定标签的级联回退顺序映射。 |
| `default_fallback_chain` | Array<String> | 否 | `[]` | 未单独配置时的全局默认级联回退链。 |
| `inject_headers` | bool | 否 | `true` | 是否自动注入透传染色头与 W3C Baggage。 |
| `routing_headers` | Array<String> | 否 | `["x-traffic-lane", "x-traffic-color", "x-gray-version", "baggage"]` | 提取与透传使用的请求头列表(别名 `lane_headers`)。 |
| `auto_fallback` | bool | 否 | `true` | 级联回退链均无可用节点时是否自动回落全量健康实例;设为 `false` 时返回 503。 |

**配置示例**

```yaml
- name: "TrafficRouting"
  args:
    meta_key: "lane"
    rules:
      - name: "灰度泳道"
        target_tag: "gray"
        order: 1
        headers:
          X-Traffic-Lane:
            match: exact
            value: "gray"
    default_tag: "baseline"
    fallback_chains:
      gray: ["staging", "baseline"]
    auto_fallback: true
```

**注意事项**
- `meta_key` 不能为空,`routing_headers` 不能包含空名称或非法 HTTP 头名。
- 实例的标签来自服务实例 metadata;若目标标签无可用节点且 `auto_fallback=false`,选点阶段将返回 503。

---

### 5.4 Redirect(静态重定向)

**作用**:在 `request_filter` 阶段直接短路返回 3xx 重定向响应,携带 `Location` 头,请求不再转发至上游。

**执行阶段**:request_filter

**配置参数**

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `location` | String | 是 | — | 重定向目标地址,写入 `Location` 响应头。 |
| `status` | u16 | 否 | `302` | 重定向状态码,必须为 3xx(如 301/302/307/308)。 |

**配置示例**

```yaml
- name: "Redirect"
  args:
    status: 301
    location: "https://example.com/new-path"
```

**注意事项**
- 状态码不在 300~399 范围内时,插件构造阶段即报错,网关无法启动该配置。

---

## 6. 安全插件

### 6.1 IPRestriction(IP 黑白名单)

**作用**:在 `request_filter` 阶段基于客户端 IP 进行访问控制,支持 IPv4/IPv6 单 IP 与 CIDR 网段匹配,不满足则短路返回 `403`。

**执行阶段**:request_filter

**配置参数**

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `allow_list` | Array<String> | 否 | 无 | 白名单列表。配置后,仅命中白名单的 IP 可通过;不能配置为空列表。 |
| `deny_list` | Array<String> | 否 | 无 | 黑名单列表。命中黑名单的 IP 直接拒绝。 |
| `trust_x_forwarded_for` | bool | 否 | `false` | 是否信任 `X-Forwarded-For` / `X-Real-IP` 代理头。仅当网关明确部署在可信反向代理之后才应开启，且必须同时配置 `trusted_proxies`。 |
| `trusted_proxies` | Array<String> | 否 | `[]` | 可信反向代理 IP/CIDR 列表；`trust_x_forwarded_for: true` 时必填且非空，仅当直连对端命中列表时才采信代理头并从右向左跳过受信代理取首个非受信客户端 IP。 |

> 列表元素支持 IPv4/IPv6 单 IP(如 `192.168.1.1`、`2001:db8::1`)或对应地址族 CIDR 网段(IPv4 掩码上限 /32,IPv6 掩码上限 /128)。

**判定顺序**:先查黑名单(命中即 403)-> 再查白名单(若配置了白名单,未命中则 403)。即**黑名单优先级高于白名单**。

**配置示例**

```yaml
- name: "IPRestriction"
  args:
    trust_x_forwarded_for: false
    deny_list:
      - "10.0.0.1"
      - "172.16.0.0/12"     # 禁止整个 172.16.0.0/12 网段
    allow_list:
      - "192.168.0.0/16"    # 仅允许 192.168.0.0/16 网段
      - "2001:db8::/32"     # 支持 IPv6 CIDR
```

**注意事项**
- 客户端 IP 由共享的 `client_ip` 解析实现处理:默认使用 TCP 直连地址(不可伪造);仅当 `trust_x_forwarded_for: true` 时必须配置 `trusted_proxies`，仅直连对端命中可信代理列表时按 `X-Forwarded-For` 从右向左跳过受信代理取首个非受信 IP -> `X-Real-IP` -> 直连地址的顺序回落。
- 若网关位于反向代理之后且未开启 `trust_x_forwarded_for`,看到的是代理地址;在反代后可开启该开关并显式配置 `trusted_proxies`，直连对端不在列表时一律忽略代理头回落直连地址。

---

### 6.2 Cors(跨域资源共享)

**作用**:处理跨域请求 —— 对 OPTIONS 预检请求短路返回 204 及 CORS 头;对实际跨域请求在响应头中注入合规的 CORS 头部。

**执行阶段**:request_filter(拦截预检) / response_filter(注入 CORS 头)

**配置参数**

| 参数 | 类型 | 是否必填 | 说明 |
| :--- | :--- | :--- | :--- |
| `allow_origins` | Vec<String> | 是 | 允许的来源列表,支持 `"*"` 通配符。 |
| `allow_methods` | Vec<String> | 是 | 允许的 HTTP 方法,如 `["GET", "POST", "OPTIONS"]`。 |
| `allow_headers` | Vec<String> | 是 | 允许的请求头,如 `["Content-Type", "Authorization"]`。 |
| `allow_credentials` | bool | 否 | 是否允许携带凭证(Cookie 等),默认 `false`。 |
| `max_age` | u32 | 否 | 预检结果缓存时长(秒),写入 `Access-Control-Max-Age`。 |

**工作机制**
- **预检判定**:仅当请求方法为 `OPTIONS` **且**携带 `Access-Control-Request-Method` 头时,才视为预检请求。
- 预检请求的 `Origin` 在允许列表中 → 短路返回 204 + CORS 头;不在允许列表中 → 短路返回 400。
- 非预检请求正常转发,在 `response_filter` 中按 `Origin` 动态注入 CORS 头(覆盖上游可能残留的同名头)。网关是 CORS 响应头的唯一权威:无论 Origin 是否命中,都会先剥离上游自带的全部 CORS 头再写入本插件的配置,避免上游返回的 `Access-Control-Allow-Credentials: true` 等未配置头透传。
- **规范合规**:当 `allow_credentials: true` 时,`Access-Control-Allow-Origin` 不会返回通配符 `*`,而是返回具体的请求 Origin。
- 注意: **构建期校验**:`allow_origins` 含通配符 `*` 时不允许同时开启 `allow_credentials`。该组合等于任何站点都能带凭据读取网关响应(cookie/JWT 类跨域 API 直接暴露),请显式枚举来源域名。

**配置示例**

```yaml
- name: "Cors"
  args:
    allow_origins:
      - "https://example.com"
      - "https://app.example.com"
    allow_methods:
      - "GET"
      - "POST"
      - "PUT"
      - "DELETE"
      - "OPTIONS"
    allow_headers:
      - "Content-Type"
      - "Authorization"
      - "X-Request-ID"
    allow_credentials: true
    max_age: 3600
```

---

### 6.3 BodySizeLimit(Body 大小限制)

**作用**:流式累计请求体与响应体字节数,超出限额即截断,防大 body 滥用与 OOM。
请求体有 `Content-Length` 时在 `request_filter` 预判早拦(413);chunked 或伪造头时在
`request_body_filter` 流式累计,超限终止转发。响应体在 `response_body_filter` 流式累计,
超限截断(响应头已发,仅能终止连接)。

**执行阶段**:request_filter / request_body_filter / response_body_filter

**配置参数**

| 参数 | 类型 | 是否必填 | 说明 |
| :--- | :--- | :--- | :--- |
| `max_request_size` | u64 | 否 | 允许的最大请求体字节数。留空表示不限。 |
| `max_response_size` | u64 | 否 | 允许的最大响应体字节数。留空表示不限。 |

**配置示例**

```yaml
- name: "BodySizeLimit"
  args:
    max_request_size: 1048576      # 请求体 1 MiB
    max_response_size: 10485760    # 响应体 10 MiB
```

**注意事项**
- 请求体:有 `Content-Length` 时预判返回 413;无 `Content-Length`(chunked)时流式累计,超限终止连接。
- 响应体:超限时响应头已发出,无法改状态码,仅能截断后续块并终止连接。
- `max_request_size` / `max_response_size` 均可选,留空表示不限该方向。

---

### 6.4 ApiSignature(API 签名验签)

**作用**:在 `request_filter` 阶段对请求进行 **国密 HMAC-SM3（默认）** / `HMAC-SHA256` / **国密 SM2** 签名校验,防重放与防篡改;声明对应请求体摘要头(`X-Body-Sm3` 或 `X-Body-Sha256`)时在 `request_body_filter` 阶段校验实际请求体摘要,校验失败短路返回 401/400。

> **升级迁移提示（破坏性变更）**：`ApiSignature` 的默认签名算法已由 `hmac_sha256` 切换为国密 `hmac_sm3`（对应请求体摘要头 `X-Body-Sm3`）。
> 存量未显式配置 `algorithm` 且客户端仍按 `HMAC-SHA256` + `X-Body-Sha256` 签名的接入方，升级前必须在配置中**显式添加 `algorithm: "hmac_sha256"`**，否则签名校验将返回 401。

**执行阶段**:request_filter / request_body_filter

**客户端需携带的请求头**

| 请求头 | 说明 |
| :--- | :--- |
| `X-App-Key` | 应用标识,用于在 `app_secrets`（对称）或 `public_keys`（SM2）中查找对应密钥。 |
| `X-Signature` | 客户端计算出的签名：对称算法为 64 位 hex；`sm2` 支持 64 字节裸 `r||s` 或 ASN.1 DER（hex / Base64，限长防 DoS）。 |
| `X-Timestamp` | 请求时间戳(Unix 秒)。 |
| `X-Body-Sm3` / `X-Body-Sha256` | 请求体摘要(hex 小写)：国密模式（`hmac_sm3` / `sm2`）**仅认** `X-Body-Sm3`；`hmac_sha256` 模式**仅认** `X-Body-Sha256`。提供时纳入签名材料并防请求体篡改。 |

**签名材料拼装规则**

客户端须按以下顺序拼接字符串,使用所选算法计算签名:

```
AppKey + "\n" + Timestamp + "\n" + Method + "\n" + Host + "\n" + Path + "\n" + QueryString
```

- `Method`:HTTP 方法(如 `GET`、`POST`),大写原样。
- `Host`:请求头 `Host` 值(缺失为空串)。
- `Path`:请求路径(不含 query)。
- `QueryString`:查询字符串,无则空串。
- 若携带请求体摘要头,在 QueryString 后追加 `"\n" + <摘要头值>`。
- 对称签名比较时 hex 大小写不敏感；SM2 验签后统一按规范化 64 字节 `r||s` 计算防重放键，杜绝 DER 与裸签名编码变形重放。

> 注意: 协议 v2 破坏性变更:签名材料从 `AppKey + Timestamp + Path + QueryString`
> 扩展为含 Method/Host(及可选 Body 摘要),旧客户端需同步升级,否则签名校验将 401。

**配置参数**

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `algorithm` | String | 否 | `"hmac_sm3"` | 签名算法：`hmac_sm3`（默认）、`hmac_sha256`、`sm2`。 |
| `app_secrets` | Map<String, String> | 对称必填 | `{}` | `hmac_sm3` / `hmac_sha256` 模式的 AppKey → AppSecret 映射表。 |
| `public_keys` | Map<String, String> | `sm2` 必填 | `{}` | `sm2` 模式的 AppKey → SM2 公钥 PEM 映射表。 |
| `clock_skew_seconds` | u64 | 否 | `300` | 允许的时间偏差窗口(秒),超出视为重放攻击。 |
| `require_body_sha256` | bool | 否 | `true` | 开启后,任何声明或实际携带请求体的请求必须携带对应摘要头(`X-Body-Sm3` 或 `X-Body-Sha256`),否则 401 拒绝;仅存量无请求体接入方需显式配置 `false` 退出。 |
| `max_body_buffer_bytes` | u64 | 否 | `10485760`(10MiB) | 声明摘要头时请求体的缓冲上限(必须大于 0)。摘要校验通过前请求体整体驻留内存,按部署内存预算调小可收紧占用面。 |

**配置示例**

```yaml
# 默认国密 HMAC-SM3（省略 algorithm 时等价于 hmac_sm3）
- name: "ApiSignature"
  args:
    algorithm: "hmac_sm3"
    clock_skew_seconds: 300
    require_body_sha256: true
    max_body_buffer_bytes: 16777216
    app_secrets:
      "app-001": "my-secret-key-001"

# 存量 HMAC-SHA256 接入方须显式声明 algorithm
- name: "ApiSignature"
  args:
    algorithm: "hmac_sha256"
    app_secrets:
      "legacy-app": "legacy-secret"

# 国密 SM2 非对称验签
- name: "ApiSignature"
  args:
    algorithm: "sm2"
    public_keys:
      "gov-app": |
        -----BEGIN PUBLIC KEY-----
        ...
        -----END PUBLIC KEY-----
```

**注意事项**
- 配置预检要求 `sm2` 下 `public_keys` 非空且含完整 PEM 头尾；对称模式下 `app_secrets` 非空且无空白；`clock_skew_seconds` 与 `max_body_buffer_bytes` 必须大于 0。
- 缺少任一必填头返回 401;`X-Timestamp` 格式无效返回 400;时间戳超窗返回 401;AppKey 未识别返回 401;签名不匹配返回 401。
- 防重放:同一签名的摘要键在时钟偏差窗口内只放行一次,窗口内重放返回 401。客户端重试须重新生成时间戳与签名。

---

### 6.5 Jwt(JWT 鉴权)

**作用**:在 `request_filter` 阶段校验 JWT 签名与标准声明(`exp`/`nbf` 必校验,`iss`/`aud` 配置即校验),验证通过后可把指定 claims 注入下游请求头,供上游服务识别调用者身份;校验失败短路返回 401。

**执行阶段**:request_filter

**支持的签名算法**

| 算法族 | 算法 | 密钥配置 |
| :--- | :--- | :--- |
| HMAC(对称) | `HS256` / `HS384` / `HS512` | `secret` |
| RSA(非对称) | `RS256` / `RS384` / `RS512` | `public_key`(PEM) |
| ECDSA(非对称) | `ES256` / `ES384` | `public_key`(PEM) |
| RSASSA-PSS | `PS256` / `PS384` / `PS512` | `public_key`(PEM) |
| Ed25519 | `EdDSA` | `public_key`(PEM) |
| 国密 HMAC-SM3(对称) | `HSM3` / `HMAC-SM3` / `HMAC_SM3` | `secret`(至少 16 字节) |
| 国密 SM2-with-SM3(非对称) | `SM2` / `SM2SM3` / `SM2-SM3` / `SM2WITHSM3` | `public_key`(PEM) |

**Token 提取**
- 默认从请求头 `Authorization: Bearer <token>` 提取,`header_name` / `token_prefix` 可配。
- 配置 `query_name` 后,当请求头缺失时从 query 参数兜底取值(默认不启用)。

**配置参数**

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `algorithm` | String | 是 | - | 签名算法,见上表。 |
| `secret` | String | HMAC 必填 | - | HMAC 算法的共享密钥。 |
| `public_key` | String | 非对称必填 | - | RSA/ECDSA/EdDSA 的公钥 PEM 文本。 |
| `header_name` | String | 否 | `Authorization` | 携带 token 的请求头名。 |
| `token_prefix` | String | 否 | `Bearer ` | token 前缀(含末尾空格)。 |
| `query_name` | String | 否 | - | query 参数名,配置则启用 query 兜底取值。 |
| `issuer` | String | 否 | - | 校验签发者(iss),配置则校验。 |
| `audience` | String | 否 | - | 校验受众(aud),配置则校验。 |
| `leeway_seconds` | u64 | 否 | `60` | exp/nbf 校验的时钟偏差容忍秒数。 |
| `require_exp` | Boolean | 否 | `true` | 是否强制 token 携带 `exp` 声明;设为 `false` 时允许无过期时间 token(不建议用于对外暴露接口)。 |
| `inject_claims` | Map<String, String> | 否 | - | claim 到下游请求头的映射,如 `{ "sub": "X-Consumer" }`。注入前会清除客户端伪造的同名头。 |
| `hide_credentials` | Boolean | 否 | `true` | 验证通过后是否从请求中剥离凭证(Header 移除凭证头,Query 剔除 token 参数),防止凭证转发进上游访问日志或被上游误用。与 ApiKey/BasicAuth 同口径。 |

**配置示例**

```yaml
# HS256 对称密钥 + 注入 sub 到下游
- name: "Jwt"
  args:
    algorithm: "HS256"
    secret: "your-shared-secret"
    inject_claims:
      sub: "X-Consumer"

# RS256 非对称密钥 + iss/aud 校验
- name: "Jwt"
  args:
    algorithm: "RS256"
    public_key: |
      -----BEGIN PUBLIC KEY-----
      ...
      -----END PUBLIC KEY-----
    issuer: "https://idp.example.com"
    audience: "galax"
    leeway_seconds: 60
    inject_claims:
      sub: "X-Consumer"
      groups: "X-Consumer-Groups"
```

**注意事项**
- HMAC 算法用 `secret`(长度至少 16 字节),RSA/ECDSA/EdDSA 算法用 `public_key`(PEM),二者据算法族二选一。
- `exp`/`nbf` 强制校验(若 token 携带);`iss`/`aud` 仅在配置时校验。
- `inject_claims` 注入前会先清除请求中客户端可能伪造的同名头,防下游被欺骗;claim 为数组时(如 `groups`)取字符串元素逗号拼接。
- 缺少 token 返回 401;签名无效/过期/iss/aud 不匹配均返回 401,响应体为中文错误提示。

---

### 6.6 ApiKey(API Key 鉴权)

**作用**:在 `request_filter` 阶段提取请求中携带的 API Key 凭证，通过无锁高散列 `HashMap` 进行 $O(1)$ 常数时间校验，验证通过后可将对应的 Client ID 注入下游请求头；校验失败短路返回 401。

**执行阶段**:request_filter

**配置参数**

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `keys` | Array<Object> | 是 | - | 允许的 API Key 列表，每项包含 `key` 和 `client_id`。 |
| `header_names` | Array<String> | 否 | `["X-API-Key", "api-key"]` | 从请求头提取 API Key 的 Header 键列表。 |
| `query_names` | Array<String> | 否 | `["api_key", "apikey"]` | 从 URL Query 提取 API Key 的参数名列表（支持 Percent-Decoding URL 解码）。 |
| `inject_client_header` | String | 否 | - | 验证通过后向下游注入 Client ID 的 Header 键名（如 `"X-Consumer-Id"`）。注入前清除同名伪造头。 |
| `hide_credentials` | Boolean | 否 | `true` | 转发给上游前是否从 Header 与 Query 中剥离 API Key 凭证（防止凭证泄露给后端）。 |

**配置示例**

```yaml
- name: "ApiKey"
  args:
    keys:
      - key: "sk-live-9876543210"
        client_id: "partner-app-01"
      - key: "sk-test-1234567890"
        client_id: "dev-app-02"
    header_names: ["X-API-Key"]
    inject_client_header: "X-Consumer-Id"
    hide_credentials: true
```

---

### 6.7 BasicAuth(Basic Auth 账密鉴权)

**作用**:在 `request_filter` 阶段解析标准 `Authorization: Basic <base64>` 请求头并校验账密，验证通过后可将用户名注入下游请求头；校验失败短路返回 401 并附带 `WWW-Authenticate: Basic realm="..."` 响应头，触发浏览器原生的弹窗登录提示框。

**执行阶段**:request_filter

**配置参数**

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `users` | Array<Object> | 是 | - | 允许的用户列表，每项包含 `username`、`password` 及可选 `client_id`。 |
| `realm` | String | 否 | `"Galax Realm"` | 鉴权失败时 `WWW-Authenticate` 响应头中的 Realm 名称。 |
| `inject_user_header` | String | 否 | - | 验证通过后向下游注入用户名的 Header 键名（如 `"X-Consumer-Username"`）。注入前清除同名伪造头。 |
| `hide_credentials` | Boolean | 否 | `true` | 转发给上游前是否剥离 `Authorization` 请求头。 |

**配置示例**

```yaml
- name: "BasicAuth"
  args:
    users:
      - username: "admin"
        password: "securepassword123"
        client_id: "admin-user"
    realm: "Internal Admin Area"
    inject_user_header: "X-Consumer-Username"
    hide_credentials: true
```

---

### 6.8 OidcAuth(OIDC / OAuth2 单点登录)

**作用**:在 `request_filter` 阶段实现完整的 OAuth2 / OIDC 授权码登录流(Discovery + PKCE `S256` + `state` + `nonce` + JWKS 验签),支持无状态 **AES-256-GCM 加密 Cookie** 与可选 **Redis 有状态会话**两种托管模式。该插件属于安全敏感插件(`category: "auth"`),受控制台 RBAC 保护。

**执行阶段**:request_filter

**关键配置参数**

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `issuer` | String | 是 | - | OIDC 提供方基地址(用于发现 `/.well-known/openid-configuration` 并校验 `id_token.iss`)。 |
| `client_id` / `client_secret` | String / SecretString | 是 | - | OAuth2 客户端凭据。 |
| `redirect_uri` | String | 是 | - | 在 IdP 登记的完整回调 URL。 |
| `callback_path` | String | 否 | `"/__galax/oidc/callback"` | 网关拦截授权回调的本地路径。 |
| `logout_path` | Option<String> | 否 | `Some("/__galax/oidc/logout")` | 网关登出路径;设为 `null` 关闭。 |
| `post_logout_redirect_uri` | Option<String> | 否 | `None` | 登出后跳转目标 URL;若配置了 `end_session_endpoint`,将自动附带 `client_id`、可选 `id_token_hint` 与 `post_logout_redirect_uri`。 |
| `scopes` | Array<String> | 否 | `["openid", "profile", "email"]` | 必须包含 `openid`。 |
| `session_secret` | SecretString | 是 | - | AEAD 会话与事务 Cookie 加密主密钥(至少 16 字节,建议 32+ 随机字符)。 |
| `session_store` | Object | 否 | `{ type: "cookie" }` | `cookie`(无状态加密 Cookie,上限 3900B)或 `{ type: "redis", namespace: "default", timeout_ms: 100 }`(Cookie 仅存不透明 `session_id`,完整 Token 存 Redis,需启用全局 `redis`)。 |
| `unauth_action` | String | 否 | `"auto"` | `auto`(浏览器 HTML 302 跳转登录 / API 与 XHR 返回 401)、`redirect` 或 `deny`。 |
| `token_auth_method` | String | 否 | `"client_secret_basic"` | `client_secret_basic` 或 `client_secret_post`。 |
| `pkce_enabled` | Boolean | 否 | `true` | 是否启用 PKCE `S256`。 |
| `allow_plain_http` | Boolean | 否 | `false` | 仅开发/内网联调开启;默认仅允许 HTTPS 或回环 HTTP。 |
| `inject_claims` | Map<String, String> | 否 | `{}` | 将 `id_token` claim 注入上游请求头(写入前先剥离客户端伪造的同名头;含非 ASCII 自动百分号编码)。 |
| `inject_access_token_header` / `inject_id_token_header` | Option<String> | 否 | `None` | 可选将 `access_token` / `id_token` 注入上游请求头。 |
| `sm2_public_key` | Option<String> | 否 | `None` | 可选 SM2 公钥 PEM；当政企统一认证平台签发 `alg=SM2` 的 `id_token` 时使用该公钥验签。 |
| `exclude_paths` | Array<String> | 否 | `[]` | 免登录放行路径(支持精确路径或前缀通配如 `"/public/*"`)。 |

**配置示例**

```yaml
- name: "OidcAuth"
  args:
    issuer: "https://idp.example.com"
    client_id: "galax-app"
    client_secret: "replace-with-client-secret"
    redirect_uri: "https://app.example.com/__galax/oidc/callback"
    session_secret: "replace-with-at-least-32-random-bytes"
    session_store:
      type: "redis"
      namespace: "corp"
      timeout_ms: 100
    inject_claims:
      sub: "X-User-Id"
      email: "X-User-Email"
    exclude_paths:
      - "/health"
      - "/public/*"
```

**安全边界**
- 回调回跳 `return_to` 严格限制为单斜杠相对路径,防 Open Redirect。
- 登出接口拦截 `Sec-Fetch-Site: cross-site`、`Sec-Fetch-Dest` 子资源(`image`/`iframe`/`script` 等)以及跨站 `Origin`/`Referer`(返回 `403`);建议前端优先使用 `POST` 发起登出。
- JWKS 在未知 `kid` 下带 `10s` 冷却防 DoS,刷新期预解码缓存 `DecodingKey`。
- `session_store` 设为 `redis` 但未启用全局 `redis` 时在构建期直接报错(Fail-Fast)。

---

## 7. 可观测插件

### 7.1 RequestId(请求 ID 生成与透传)

**作用**:在 `request_filter` 阶段为每个请求生成/沿用唯一 ID,注入请求头透传给上游,便于链路追踪与日志关联。

**执行阶段**:request_filter

**工作机制**
- 若请求头中已存在配置的 ID 头 → **沿用**该值,保障链路完整性。
- 若不存在 → 按配置算法生成全局唯一新 ID 并注入请求头。

**配置参数**

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `header_name` | String | 否 | `X-Request-ID` | 承载请求 ID 的请求头名称。 |
| `algorithm` | enum | 否 | `uuid` | ID 生成算法,可选 `uuid`(含横杠)/ `short_uuid`(无横杠)。 |

**配置示例**

```yaml
# 默认配置:uuid 算法 + X-Request-ID 头
- name: "RequestId"

# 自定义算法与头名
- name: "RequestId"
  args:
    header_name: "X-Trace-Id"
    algorithm: "short_uuid"
```

**注意事项**
- 建议将此插件配置为**全局插件**(`order: -100`),使所有路由的请求都带上 ID,便于全链路日志关联。

### 7.2 真实客户端 IP 能力说明

当前没有独立的 `ClientIp` 注册插件。真实客户端 IP 解析由 `galax-plugin` 内部的共享辅助实现 `client_ip` 提供,供 `IPRestriction`、`RateLimit`(IP 维度)等插件按各自配置的 `trust_x_forwarded_for` 语义调用:默认取 TCP 直连地址,显式信任代理头时按 `X-Forwarded-For` 从右向左首个合法 IP、`X-Real-IP`、直连地址的顺序回落。

---

## 8. 安全防护与访问控制插件

### 8.1 Waf(Web 应用防火墙)

**作用**: 对路径、Query、请求头、Cookie 与请求体执行上下文感知的多轮解码归约（URL/表单/JSON 转义、HTML 实体、Unicode NFKC 归一化、SQL 注释剥离与空白压缩），结合纯 Rust SQLi/XSS 词法引擎、字节正则与请求结构检查，默认启用参考 OWASP CRS v4.31.0 语义裁剪的高置信度规则子集，覆盖 SQL 注入、XSS、路径穿越/敏感文件、命令注入、协议违规、扫描器识别、PHP/Java 与通用注入；支持自定义规则、字段级例外白名单、异常评分、`Detect` 观察模式以及基于 Redis 的高频攻击 IP 自动动态封禁。所有变换仅用于检测，不修改转发给上游的原始请求。

> 内置规则为纯 Rust 自研适配实现，规则编号与部分检测语义参考 OWASP CRS v4.31.0（Apache-2.0）；不解析 `SecRule`，不加载 CRS `.conf`/数据文件，也不宣称与完整 CRS 等价。

**执行阶段**: request_filter / request_body_filter(仅在 `inspect_body: true` 时参与请求体阶段)

**顶层配置参数**:

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `rules` | Array<String> | 否 | 全部内置规则 | 启用内置规则分组，取值为 `SqlInjection`、`Xss`、`PathTraversal`、`CommandInjection`、`ProtocolViolation`、`ScannerDetection`、`PhpInjection`、`GenericInjection`、`JavaInjection`。 |
| `mode` | String | 否 | `Block` | 检测模式：`Block`(拦截) 或 `Detect`(仅告警放行，禁止同时配置 `auto_ban`)。 |
| `reject_status` | u16 | 否 | `403` | 拦截时 HTTP 状态码(200..=599)。 |
| `inspect_body` | Boolean | 否 | `true` | 是否检查请求体；不会因客户端声明 `multipart`、`octet-stream` 等 `Content-Type` 跳过扫描。 |
| `body_limit` | usize | 否 | `65536` | 请求体扫描上限(字节，必须大于 0)，超出由共享缓冲返回 413。 |
| `custom_rules` | Array<Object> | 否 | `[]` | 自定义规则，最多 256 条；每条含 `id`、`pattern`(bytes 正则，Unicode 关闭)、`targets`、`score`(1..=1000)、`severity`(low/medium/high/critical)、`message`、`tags`；`id` 不得与内置分组或具体规则 ID 冲突。 |
| `exclusions` | Array<Object> | 否 | `[]` | 误报例外白名单，最多 256 条；`rule_ids` 可填具体内置规则 ID（如 `942140`、`913100`）、分组 ID（如 `SqlInjection`，豁免整组）或自定义规则 ID；`target` 指定来源，`name` 可选指定 Query 参数/Header/Cookie/表单与 JSON 字段名；`Path` 不支持 `name`。 |
| `anomaly_threshold` | u32 | 否 | `10` | 异常评分阈值，跨请求头与请求体阶段累计风险分；内置规则单项 10 分，同一规则 ID 在同一请求内只计分一次。 |
| `auto_ban` | Object | 否 | 未启用 | 高频攻击 IP 自动封禁配置；启用时必须注入网关 Redis 连接池，且 `mode` 必须为 `Block`。 |

**`auto_ban` 参数**:

| 参数 | 类型 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- |
| `namespace` | String | `"default"` | Redis 封禁键命名空间，长度 1..=64。 |
| `timeout_ms` | u64 | `30` | Redis 单次操作超时(1..=5000 毫秒)。 |
| `window_secs` | u64 | `60` | 攻击风险分统计窗口(1..=86400 秒)。 |
| `trigger_score` | u32 | `30` | 窗口内累计风险分达到该值触发封禁。 |
| `ban_secs` | u64 | `300` | 单次封禁时长(1..=2592000 秒)。 |
| `cache_ttl_secs` | u64 | `5` | 本地封禁状态有界 TTL 缓存时长(1..=300 秒)，降低每请求 Redis 查询。 |
| `trust_x_forwarded_for` | bool | `false` | 是否信任代理头提取真实客户端 IP。 |
| `trusted_proxies` | Array<String> | `[]` | 可信反向代理 IP/CIDR 列表；开启代理头信任时必填非空。 |
| `whitelist` | Array<String> | `[]` | 永不封禁的客户端 IP/CIDR 白名单。 |
| `failure_policy` | String | `fail_open` | Redis 故障策略：`fail_open`(放行) 或 `fail_closed`(拒绝)。 |

**默认内置规则分组与编号**:

| 分组 | 具体规则 ID 与检测内容 |
| :--- | :--- |
| `SqlInjection` | `942100` 词法检测、`942140` 数据库系统表/库名、`942151` 高危数据库函数、`942160` 时间盲注函数、`942500` MySQL 可执行注释 |
| `Xss` | `941100` 标签/属性/协议词法检测、`941180` 敏感浏览器对象/DOM 操作、`941390` 可疑 JavaScript 函数调用 |
| `PathTraversal` | `930110` 路径穿越、`930120` 操作系统敏感文件、`930130` 受限文件访问（仅 Path） |
| `CommandInjection` | `932130` Shell 表达式、`932250` Unix/Windows 命令、`932120` PowerShell/Windows 特征、`932160` Shellshock |
| `ProtocolViolation` | `921110` 请求行/请求走私注入、`921120` 响应头注入、`921140` Header 换行、`921190` Path 换行、`920270` NUL 字节、`920170` GET/HEAD 携带非空请求体、`920171` GET/HEAD 携带 Transfer-Encoding、`920620` 多个 Content-Type |
| `ScannerDetection` | `913100` 常见安全扫描器 User-Agent（仅 `User-Agent` 请求头） |
| `PhpInjection` | `933100` PHP 开放标签、`933140` `php://` 流、`933160` 高危 PHP 函数、`933200` 危险包装器协议 |
| `GenericInjection` | `934100` Node.js 敏感对象/函数、`934110` 云元数据 SSRF 地址、`934130` 原型污染、`934180` 服务端模板注入 |
| `JavaInjection` | `944150` JNDI/Log4Shell、`944100` Java Runtime/ProcessBuilder |

**配置示例**:

```yaml
- name: "Waf"
  args:
    rules: ["SqlInjection", "Xss", "PathTraversal", "CommandInjection", "ProtocolViolation", "ScannerDetection", "PhpInjection", "GenericInjection", "JavaInjection"]
    mode: "Block"
    reject_status: 403
    inspect_body: true
    body_limit: 131072
    anomaly_threshold: 15
    custom_rules:
      - id: "internal-token-leak"
        pattern: "INTERNAL-[A-Z0-9]{16}"
        targets: ["Query", "Header", "Body"]
        score: 8
        severity: "high"
        message: "疑似内部令牌泄漏"
        tags: ["secret"]
    exclusions:
      - rule_ids: ["SqlInjection"]
        target: "Query"
        name: "search"
      - rule_ids: ["942140"]
        target: "Query"
        name: "schema_report"
      - rule_ids: ["Xss"]
        target: "Cookie"
        name: "preview"
    auto_ban:
      namespace: "edge"
      timeout_ms: 30
      window_secs: 60
      trigger_score: 30
      ban_secs: 300
      cache_ttl_secs: 5
      trust_x_forwarded_for: true
      trusted_proxies: ["10.0.0.0/8"]
      whitelist: ["127.0.0.1"]
      failure_policy: "fail_open"
```

**注意事项**
- 规则在配置构建/热更新代际编译，配置变更通过现有控制面插件代际机制生效，在途请求继续使用旧代际规则快照。
- 请求体扫描依赖共享缓冲与全局 `BodyMemoryBudget`，超大请求应按 `body_limit` 与路由级 `BodySizeLimit` 协同限制；大请求体检测卸载到阻塞线程池。
- 命中日志仅记录规则 ID、分值、来源与脱敏截断后的字段名，不输出原始载荷；动态封禁在热路径使用本地缓存并异步上报风险分，Redis 故障默认降级放行。
- SQL/XSS 核心检测采用纯 Rust 词法状态机，其余内置规则使用线性时间 `regex::bytes` 正则与请求结构检查；自定义规则同样使用线性时间 `regex::bytes` 正则。
- Pingora 已在请求解析层规范化/拒绝冲突的 Content-Length 等非法报文，WAF 不重复实现已被前置层处理的校验；结构化规则主要覆盖 GET/HEAD 请求体、Transfer-Encoding 与重复 Content-Type 等可解析头组合。

---

### 8.2 TimeBasedAccess(时段访问控制)

**作用**: 按业务需求基于预设时间窗口限制路由访问，支持时间点之后/之前、时间段、周期性星期排班与特定日期维护窗口。

**执行阶段**: request_filter

**配置参数**:

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `policy` | String | 否 | `"allow"` | 控制策略:`allow`(白名单开放,命中规则放行)或 `deny`(黑名单/维护期,命中规则拒绝)。 |
| `rules` | Array<Object> | 否 | `[]` | 时间规则列表(多条规则为 OR 关系)。`allow` 策略下规则为空会在配置预检阶段拒绝(Fail-Closed)。 |
| `timezone` | String | 否 | `"Asia/Shanghai"` | 评估时区(如 `UTC`、`America/New_York`)。 |
| `reject_status` | u16 | 否 | `403` | 拒绝时的 HTTP 状态码(400..=599)。 |
| `reject_message` | String | 否 | 内置提示 | 拒绝时的响应消息。 |

单条规则通过 `type` 字段区分类型: `after` / `before`(使用 `time`)、`date_range` / `weekly` / `specific_date`(使用 `start_time`、`end_time`,其中 `weekly` 可配 `days_of_week`,1 为周一、7 为周日;`specific_date` 配 `date`)。时间格式支持 `HH:MM`、`HH:MM:SS`,日期时间支持 `YYYY-MM-DD HH:MM:SS` 或 `YYYY-MM-DD`。

**配置示例**:

```yaml
- name: "TimeBasedAccess"
  args:
    policy: "allow"
    timezone: "Asia/Shanghai"
    rules:
      - type: "weekly"
        days_of_week: [1, 2, 3, 4, 5]
        start_time: "09:00:00"
        end_time: "18:00:00"
```

---

### 8.3 ConcurrencyLimit(并发连接数限制)

**作用**: 控制同一时刻处理中的并发连接数，超出阈值立即拒绝，支持全局并发与按客户端 IP 并发控制。

**执行阶段**: request_filter / logging(请求结束时释放计数)

**配置参数**:

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `max_concurrency` | usize | 是 | - | 允许的最大并发进行中请求数(必须大于 0)。 |
| `key_type` | String | 否 | `global` | 并发限制维度:`global`(全局)或 `ip`(按客户端 IP)。 |
| `trust_x_forwarded_for` | bool | 否 | `false` | `key_type: ip` 时是否信任 `X-Forwarded-For` / `X-Real-IP` 代理头；开启时必须配置 `trusted_proxies`。 |
| `trusted_proxies` | Array<String> | 否 | `[]` | 可信反向代理 IP/CIDR 列表；开启 `trust_x_forwarded_for` 时必填且非空。 |
| `reject_status` | u16 | 否 | `503` | 超出并发限制时的响应状态码(400..=599)。 |
| `reject_message` | String | 否 | 内置英文提示 | 超出并发限制时的响应消息。 |

**配置示例**:

```yaml
- name: "ConcurrencyLimit"
  args:
    max_concurrency: 100
    key_type: "ip"
    trust_x_forwarded_for: false
    reject_status: 503
```

**注意事项**
- IP 维度的计数表有容量上限与空闲淘汰保护;IP 表满且处于拒绝冷却期时按保护策略拒绝新 IP 请求。
- 热更新时共享计数表状态由插件的 `fork_with_config` 保留,避免在途请求释放计数时丢失。

---

## 9. 传输优化与缓存插件

### 9.1 ResponseCache(HTTP 响应缓存)

**作用**: 在网关层对幂等 GET 响应进行内存缓存，命中后直接短路返回，严格遵循 RFC 7234 / RFC 7232 规范。支持无 `args` 默认开箱即用。

**核心安全与隔离机制**:
1. **Vary 头 Fail-Closed 防护**: 若上游响应返回 `Vary` 响应头（如 `Vary: X-User`），但网关未在 `vary_headers` 中声明该 Header，网关判定该响应含有未隔离维度并执行 Fail-Closed 拒绝缓存，根治跨用户数据泄露；若上游返回 `Vary: *` 同样拒绝缓存。
2. **凭据安全穿透**: 请求携带 `Authorization`/`Cookie` 或被鉴权插件处理时，上游响应必须显式包含 `Cache-Control: public / s-maxage / must-revalidate` 方可复用，否则绝不作为共享缓存存储。
3. **条件请求 304**: 自动支持 `If-None-Match`（ETag）与 `If-Modified-Since` 条件请求协商。

**配置参数**:
| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `default_ttl_secs` | u64 | 否 | `300` | 上游未返回 Cache-Control 时的默认缓存秒数 |
| `max_memory_bytes` | usize | 否 | `536870912` | 缓存占用的最大内存字节数（默认 512MB） |
| `max_body_size` | usize | 否 | `1048576` | 单个条目允许缓存的最大响应体（默认 1MB） |
| `vary_query` | Boolean | 否 | `true` | Query 参数不同时是否隔离缓存 |
| `vary_headers` | Array<String> | 否 | `[]` | 参与生成缓存 Key 的请求头列表（如 `["X-User", "Accept-Language"]`），不同 Header 值强制物理隔离缓存 |

**YAML 配置示例**:
```yaml
plugins:
  - name: "ResponseCache"
    args:
      default_ttl_secs: 120
      vary_headers:
        - "X-User"
        - "Accept-Language"
```

### 9.2 Compression(响应体压缩)

**作用**: 根据客户端 `Accept-Encoding` 协商压缩算法与质量权重，采用「小响应自研固定 Huffman Gzip 快速路径 + 大/流式响应池化 zlib-ng Gzip + Brotli/Zstd Pingora 原生模块」三层实现压缩；支持 Gzip / Brotli / Zstd，不支持 Deflate。

**执行阶段**: response_filter / response_body_filter

**配置参数**:

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `algorithms` | Array<String> | 否 | `["Brotli", "Zstd", "Gzip"]` | 启用的压缩算法及优先级(高到低),取值须为 `Gzip`、`Brotli`、`Zstd`(大小写敏感),列表不能为空。 |
| `min_length` | usize | 否 | `1024` | 触发压缩的最小响应体字节数(小于此值不压缩)。 |
| `content_types` | Array<String> | 否 | 文本/JSON/XML/JS/WASM/SVG 前缀列表 | 允许压缩的 Content-Type 前缀列表。 |
| `level` | u32 | 否 | `4` | 压缩级别(具体范围取决于算法)。 |

**配置示例**:

```yaml
- name: "Compression"
  args:
    algorithms: ["Brotli", "Zstd", "Gzip"]
    min_length: 1024
    level: 4
    content_types:
      - "text/"
      - "application/json"
```

**注意事项**
- 插件声明 `response_filter` 与 `response_body_filter` 两个阶段；不处理 HEAD、204/304、206 或已带 `Content-Encoding` 的响应。
- Gzip 由插件在 `response_filter` 改写编码头后，于 `response_body_filter` 执行小响应快速编码或池化流式压缩（压缩失败按 Fail-Closed 终止响应）；Brotli / Zstd 委托 Pingora 原生响应压缩模块。

---

### 9.3 RequestDecompression(请求体解压)

**作用**: 当客户端发送 `Content-Encoding: gzip` / `br` / `zstd` 的请求体时，在网关层有界解压后转交上游,并防 Zip Bomb 与解压膨胀攻击;不支持 Deflate。

**执行阶段**: request_filter / request_body_filter

**配置参数**:

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `algorithms` | Array<String> | 否 | `["Gzip", "Brotli", "Zstd"]` | 允许解压的算法列表(取值大小写敏感),不能为空。 |
| `max_decompressed_size` | usize | 否 | `10485760`(10MiB) | 解压后最大请求体字节数(必须大于 0)。 |
| `max_decompression_ratio` | usize | 否 | `100` | 最大解压膨胀倍数(解压后/压缩前,必须大于 0)。 |

**配置示例**:

```yaml
- name: "RequestDecompression"
  args:
    algorithms: ["Gzip", "Brotli", "Zstd"]
    max_decompressed_size: 10485760
    max_decompression_ratio: 100
```

**注意事项**
- 声明了不在允许列表或不受支持的 `Content-Encoding` 时按 415 拒绝;解压结果会纳入全局请求体内存预算。
- 解压后的请求体会延迟移除发往上游的 `Content-Encoding` 与 `Content-Length` 头,避免破坏下游 Pingora 流控契约。

---

## 10. 流量调度与分流插件

### 10.1 CanarySplit(金丝雀分流)

**作用**: 在 `upstream_peer_filter` 阶段按配置百分比将流量切分到具备指定 metadata 标签的金丝雀物理节点;目标节点全部不可用时可按配置自动回落老节点。

**执行阶段**: upstream_peer_filter

**配置参数**:

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `meta_key` | String | 否 | `"version"` | 上游物理节点 metadata 中的匹配 Key。 |
| `meta_value` | String | 是 | - | 金丝雀目标节点的 metadata 属性值(如 `"2.0.0"` 或 `"canary"`)。 |
| `weight` | f64 | 是 | - | 切入目标节点的概率百分比(0.0 ~ 100.0)。 |
| `auto_fallback` | bool | 否 | `true` | 目标节点全灭时是否自动回退到其他可用节点。 |

**配置示例**:

```yaml
- name: "CanarySplit"
  args:
    meta_key: "version"
    meta_value: "2.0.0"
    weight: 10
    auto_fallback: true
```

---

### 10.2 TrafficMirror(流量镜像)

**作用**: 异步将生产流量复制一份发送给镜像目标后端(影子流量),不阻塞主链路响应;支持采样率、请求体镜像、敏感头剥离与在途并发上限保护。

**执行阶段**: request_filter / request_body_filter(仅 `mirror_body: true` 时参与请求体阶段)

**配置参数**:

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `target` | String | 是 | - | 镜像目标地址,支持 `http://` / `https://` 静态地址以及 `lb://` / `lbs://` 服务发现服务名。 |
| `sample_rate` | f64 | 否 | `1.0` | 镜像采样率(0.0 ~ 1.0)。 |
| `mirror_body` | Boolean | 否 | `false` | 是否镜像请求体。 |
| `body_limit` | usize | 否 | `1048576`(1MiB) | 镜像请求体最大缓冲大小(必须大于 0)。 |
| `timeout_secs` | u64 | 否 | `5` | 影子请求超时时间(秒)。 |
| `max_concurrent_mirrors` | usize | 否 | `1024` | 最大在途并发镜像任务数,超过时丢弃新镜像防止 OOM。 |
| `strip_headers` | Array<String> | 否 | `[]` | 用户额外指定镜像时剥离的请求头列表;认证/凭据敏感头另有内置保护。 |

**配置示例**:

```yaml
- name: "TrafficMirror"
  args:
    target: "http://shadow-backend:8080"
    sample_rate: 0.1
    mirror_body: true
    body_limit: 1048576
    timeout_secs: 5
    strip_headers: ["X-Internal-Token"]
```

**注意事项**
- 插件在请求阶段与请求体阶段默认采用 Fail-Open 错误策略;镜像失败只记录日志与指标,不阻断主链路。
- 请求体镜像复用共享 Body 缓冲预算,超限按插件错误策略处理并停止镜像。

---

### 10.3 流量染色合并说明

原 `TrafficColoration` 独立插件已整合进 `TrafficRouting`,不再单独注册。全链路流量染色、透传与泳道筛选请统一使用 5.3 节的 `TrafficRouting` 配置。

---

## 11. 结构转换与校验插件

### 11.1 RequestValidator(请求校验)

**作用**: 在网关入口利用 JSON Schema 校验客户端请求体，校验不通过直接短路返回 400 详细错误信息。

### 11.2 RequestTransform & ResponseTransform(报文转换)

**作用**: 动态改写 JSON 请求体或响应体，支持对字段进行 `set`、`remove`、`rename`，以及国密字段级 `sm4_encrypt` / `sm4_decrypt` 和 Header 级 `sm4_headers`（SM4-GCM / SM4-CBC，基于 RustCrypto 官方 `aes-gcm` 与 `cbc`）加解密。

- 密钥支持 32 位 hex 或解码后 16 字节 Base64，构造期预编译并脱敏 `Debug`、析构 `zeroize` 清零。
- **Fail-Closed 语义**：Header 级 SM4 加解密在请求侧失败直接返回 `400`；响应侧与 Body 转换一样遵循 `fail_strategy`（`block500` 阻断返回 `500`，`passthrough` 告警放行）。

```yaml
- name: "ResponseTransform"
  args:
    status_codes: [200]
    fail_strategy: "block500"
    operations:
      - action: "sm4_encrypt"
        path: "$.user.id_card"
        mode: "gcm"
        key: "0123456789abcdeffedcba9876543210"
    sm4_headers:
      - name: "X-Sensitive-Token"
        action: "encrypt"
        mode: "gcm"
        key: "0123456789abcdeffedcba9876543210"
```

---

## 12. 模拟与演练插件

### 12.1 Mock(模拟挡板)

**作用**: 对指定路由直接短路返回静态 JSON/文本数据及指定响应头，无需后端服务即可完成接口联调。

### 12.2 FaultInjection(故障注入)

**作用**: 针对混沌工程演练，按指定概率为请求注入延迟（Fixed / Random Delay）或直接返回 HTTP 错误码（Abort）。

### 12.3 DebugHeaders(诊断响应头)

**作用**: 在携带指定调试头（如 `X-Debug`）时，向响应头注入路由 ID、生效插件、上游后端地址及网关耗时。

### 12.4 ExtAuthz(外部 HTTP 鉴权)

**执行阶段**: `request_filter`

**作用**: 将当前请求的元数据与指定请求头同步回调至外部鉴权服务（`endpoint`）；外部返回 `2xx` 时按白名单将指定响应头注入上游请求并放行，否则短路拒绝并按白名单透传客户端响应头。支持短时内存缓存与超时降级。

**核心配置参数**:
- `endpoint`: 必填，外部鉴权服务 `http://` 或 `https://` URL。
- `timeout_ms`: 单次回调超时毫秒数（默认 `200`，范围 `1..=30000`）。
- `failure_mode_allow`: 外部服务超时/不可达/5xx 时是否放行（默认 `false`，即 Fail-Closed）。
- `status_on_error`: 失败拒绝时返回的 HTTP 状态码（默认 `403`，范围 `400..=599`）。
- `include_request_headers`: 透传给外部鉴权服务的请求头白名单（默认空表示透传全部非逐跳头）。
- `allowed_upstream_headers`: 放行时允许注入上游请求的响应头白名单（默认空，防头覆盖）。
- `allowed_client_headers_on_deny`: 拒绝时允许透传给客户端的响应头白名单（如 `WWW-Authenticate`）。
- `cache_ttl_secs` / `cache_key_headers` / `cache_include_method_path` / `cache_max_entries`: 鉴权结果缓存控制（默认关闭，`cache_ttl_secs: 0`）。
- `max_response_body_bytes`: 读取外部鉴权拒绝响应体的字节上限（默认 `16384`，上限 `1 MiB`）。

```yaml
- name: "ExtAuthz"
  order: -50
  args:
    endpoint: "http://auth-service.internal:8080/verify"
    timeout_ms: 200
    failure_mode_allow: false
    allowed_upstream_headers: ["X-User-Id", "X-Tenant-Id"]
    cache_ttl_secs: 30
    cache_key_headers: ["authorization"]
```

### 12.5 RuleExpr(安全规则表达式引擎)

**执行阶段**: `request_filter` / `response_filter`

**作用**: 基于 `galax-expr` 统一安全规则表达式（预编译 AST、正则、CIDR 与时区，支持 `request.*`、`response.*`、`starts_with`/`contains`/`regex_match`/`cidr_match`/`time_in_range`/`jwt_claim`/`hmac_sha256`/`base64_decode`/`concat` 等函数），按顺序评估规则并执行短路拦截（`deny`）或请求/响应头改写（`set_header` / `set_response_header`）。

**核心配置参数**:
- `rules`: 必填，非空规则列表；每条规则包含 `when`（布尔表达式）与 `action`（`type: deny | set_header | set_response_header`）。
- `deny` 支持 `status`（默认 `403`，范围 `400..=599`）与 `message`；`set_header` / `set_response_header` 支持 `name` 与 `value`。
- 编译期强制阶段约束：`deny` 与 `set_header` 禁止引用 `response.*`。

```yaml
- name: "RuleExpr"
  order: -20
  args:
    rules:
      - when: 'request.path == "/admin/export" && !cidr_match(request.client_ip, "10.0.0.0/8")'
        action:
          type: "deny"
          status: 403
          message: "仅允许内网访问导出接口"
      - when: 'response.status == 200'
        action:
          type: "set_response_header"
          name: "X-Rule-Checked"
          value: "true"
```

---

## 附录 A:执行阶段说明

Galax 插件链与 Pingora 执行生命周期对齐,共 7 个阶段:

| 阶段 | 对应方法 | 同步/异步 | 时机与典型用途 |
| :--- | :--- | :--- | :--- |
| 请求过滤 | `request_filter` | 同步优先(`HookOutput`) | 请求转发至上游之前:认证、改写请求头、限流、熔断拦截、重定向 |
| 上游选点过滤 | `upstream_peer_filter` | 同步 | 负载均衡选点前:灰度筛选、实例二次筛选/重排 |
| 请求体过滤 | `request_body_filter` | 同步优先(`HookOutput`) | 流式读取请求体分块时:JSON 校验/转换、WAF 扫描、请求体解压 |
| 响应头过滤 | `response_filter` | 同步 | 上游响应头返回后、写回客户端之前:改写响应头、CORS 注入、缓存判定、压缩协商 |
| 响应体过滤 | `response_body_filter` | 同步 | 流式读取响应体分块时:JSON 转换、响应体大小限制/截断 |
| 代理异常通知 | `on_proxy_error` | 同步 | 上游建连或响应失败且错误归属上游时:熔断统计等 |
| 日志回调 | `logging` | 同步 | 请求/连接生命周期结束:访问日志、指标打点与状态收尾 |

- 请求类阶段按插件 `order` 升序执行;响应、错误与日志阶段按 `order` 降序执行(洋葱模型退栈)。
- `request_filter` 返回 `ShortCircuit` 会立即向客户端写回响应并终止后续流程;`request_body_filter` 短路或执行失败同样终止请求转发。
- `on_proxy_error` 仅在上游侧代理失败时回调;`logging` 在请求生命周期结束时执行。

---

## 附录 B:常见插件组合建议

| 场景 | 推荐组合(按 order 升序) |
| :--- | :--- |
| 全链路追踪 | 全局 `RequestId`(-100) → 路由业务插件 |
| 安全网关 | 全局 `IPRestriction` → `BodySizeLimit` → `ApiSignature` → 路由业务插件 |
| 对外 API | 全局 `Cors` → `RequestId` → 路由 `RateLimit` → 路由 `ApiSignature` |
| 高可用下游 | 路由 `CircuitBreaker` → 路由 `RateLimit` |
| 灰度发布 | 路由 `TrafficRouting` 或 `CanarySplit`(依赖实例 metadata 标签配置) |

> 组合时注意 `order` 排序:鉴权类应先于限流类(避免无效请求消耗限流配额),`RequestId` 应最早执行以保证后续日志可关联。
