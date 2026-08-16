# Galax 插件使用文档

本文档面向网关配置者,逐一说明 Galax 内置插件的作用、执行阶段、配置参数与使用示例。关于插件的架构原理(特征接口、注册工厂、合并排序逻辑),请参阅 [插件设计文档](./plugin_design.md)。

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
| `AddRequestHeader` | request_filter | 追加请求头(同名则并存) |
| `SetRequestHeader` | request_filter | 设置请求头(同名则覆盖) |
| `RemoveRequestHeader` | request_filter | 删除请求头 |
| `AddResponseHeader` | response_filter | 追加响应头(同名则并存) |
| `SetResponseHeader` | response_filter | 设置响应头(同名则覆盖) |
| `RemoveResponseHeader` | response_filter | 删除响应头 |
| `RateLimit` | request_filter | 单机限流(令牌桶 / 滑动窗口) |
| `ConcurrencyLimit` | request_filter / logging | 并发连接数限制(单机 / IP 维度) |
| `CircuitBreaker` | request_filter / response_filter | 熔断降级(失败率 / 慢调用率) |
| `GrayRelease` | upstream_peer_filter | 灰度发布(按标签过滤实例) |
| `CanarySplit` | upstream_peer_filter | 金丝雀分流(按权重/标签分流至灰度服务) |
| `TrafficMirror` | request_filter / request_body_filter | 流量镜像(异步影子流量复制至指定上游) |
| `TrafficColoration` | request_filter | 流量染色(按规则匹配并注入全链路追踪标签) |
| `Redirect` | request_filter | 静态重定向(3xx) |
| `IPRestriction` | request_filter | IP 黑白名单(支持 CIDR) |
| `TimeBasedAccess` | request_filter | 时段访问控制(日期范围/每周/特定日期) |
| `WafLite` | request_filter / request_body_filter | 轻量 Web 应用防火墙(SQLi/XSS/路径穿越拦截) |
| `Cors` | request_filter / response_filter | 跨域资源共享(CORS) |
| `BodySizeLimit` | request_filter / request_body_filter / response_body_filter | 请求体与响应体大小限制(支持 chunked 流式累计) |
| `ResponseCache` | request_filter / response_filter / response_body_filter | HTTP 响应缓存(RFC 7234 兼容，降低后端压力) |
| `Compression` | response_filter / response_body_filter | 响应体流式压缩(Gzip / Brotli / Zstd / Deflate) |
| `RequestDecompression` | request_filter / request_body_filter | 请求体流式解压缩(自动还原 Gzip/Zstd 报文) |
| `ApiSignature` | request_filter | API 签名验签(HMAC-SHA256) |
| `Jwt` | request_filter | JWT 鉴权(签名/声明校验 + claims 注入) |
| `ApiKey` | request_filter | API Key 鉴权(支持多 Header/Query 提取与 Client ID 注入) |
| `BasicAuth` | request_filter | Basic Auth 账密鉴权(支持 WWW-Authenticate 401 提示与用户名注入) |
| `RequestValidator` | request_filter / request_body_filter | 请求参数与请求体 JSON Schema 规范校验 |
| `RequestTransform` | request_filter / request_body_filter | 请求体/URI 结构化转换(JSON 增删改字段) |
| `ResponseTransform` | response_filter / response_body_filter | 响应体结构化转换(JSON 增删改字段) |
| `Mock` | request_filter | 模拟挡板响应(按预设状态码、响应头与数据短路返回) |
| `FaultInjection` | request_filter | 故障注入演练(按概率或条件注入固定/随机延迟与 HTTP 错误码) |
| `RequestId` | request_filter | 请求 ID 生成与透传 |
| `ClientIp` | request_filter | 真实客户端 IP 提取与重写 |
| `DebugHeaders` | request_filter / response_filter | 诊断响应头注入(网关耗时、路由 ID、上游地址) |

> 四个执行阶段的含义见 [附录 A](#附录-a执行阶段说明)。

---

## 3. 请求头处理插件

`AddRequestHeader` / `SetRequestHeader` / `RemoveRequestHeader` 三个插件结构一致,均在 `request_filter` 阶段操作请求头,均不拦截请求。

| 插件名称 | 作用 | 参数字段 |
| :--- | :--- | :--- |
| `AddRequestHeader` | 追加请求头,若同名头已存在则**追加并存**(`append`) | `headers`: 键值对 Map |
| `SetRequestHeader` | 设置请求头,若同名头已存在则**覆盖**(`insert`) | `headers`: 键值对 Map |
| `RemoveRequestHeader` | 删除指定请求头 | `keys`: 头名称字符串数组 |

### 配置参数

**AddRequestHeader / SetRequestHeader**

| 参数 | 类型 | 是否必填 | 说明 |
| :--- | :--- | :--- | :--- |
| `headers` | Map<String, String> | 是 | 要添加/设置的请求头键值对。键须为合法 Header 名,值须为合法 Header 值。 |

**RemoveRequestHeader**

| 参数 | 类型 | 是否必填 | 说明 |
| :--- | :--- | :--- | :--- |
| `keys` | Vec<String> | 是 | 要删除的请求头名称列表。 |

### 配置示例

```yaml
# 追加请求头(透传网关内部追踪信息,不覆盖已有值)
- name: "AddRequestHeader"
  args:
    headers:
      X-Gateway-Name: "Galax"

# 覆盖设置请求头
- name: "SetRequestHeader"
  args:
    headers:
      X-Forwarded-By: "Galax-Gateway"

# 删除请求头(剥离客户端敏感信息)
- name: "RemoveRequestHeader"
  args:
    keys:
      - "X-Internal-Token"
      - "Cookie"
```

---

## 4. 响应头处理插件

`AddResponseHeader` / `SetResponseHeader` / `RemoveResponseHeader` 与请求头三件套结构对称,在 `response_filter` 阶段操作**上游返回的响应头**。

| 插件名称 | 作用 | 参数字段 |
| :--- | :--- | :--- |
| `AddResponseHeader` | 追加响应头(同名并存) | `headers`: 键值对 Map |
| `SetResponseHeader` | 设置响应头(同名覆盖) | `headers`: 键值对 Map |
| `RemoveResponseHeader` | 删除响应头 | `keys`: 头名称字符串数组 |

### 配置参数

**AddResponseHeader / SetResponseHeader**

| 参数 | 类型 | 是否必填 | 说明 |
| :--- | :--- | :--- | :--- |
| `headers` | Map<String, String> | 是 | 要添加/设置的响应头键值对。 |

**RemoveResponseHeader**

| 参数 | 类型 | 是否必填 | 说明 |
| :--- | :--- | :--- | :--- |
| `keys` | Vec<String> | 是 | 要删除的响应头名称列表。 |

### 配置示例

```yaml
# 全局为所有响应打上网关标记
- name: "AddResponseHeader"
  args:
    headers:
      X-Gateway: "Galax"
      X-Processed-By: "Galax-Gateway"
  order: -100

# 删除上游泄露的响应头
- name: "RemoveResponseHeader"
  args:
    keys:
      - "Server"
      - "X-Powered-By"
```

---

## 5. 流量治理插件

### 5.1 RateLimit(单机限流)

**作用**:在 `request_filter` 阶段对请求进行单机限流,超限则短路返回 `429` 并附带 `Retry-After` 响应头。

**执行阶段**:request_filter

**配置参数**

| 参数 | 类型 | 是否必填 | 说明 |
| :--- | :--- | :--- | :--- |
| `algorithm` | AlgorithmSpec | 是 | 限流算法,见下表。 |
| `key` | KeySpec | 否 | 限流 key 维度,默认 `None`(所有请求共用一个桶)。见下文。 |
| `rejected_status` | u16 | 否 | 被限流时返回的状态码,默认 `429`。 |
| `rejected_message` | String | 否 | 被限流时返回的响应体(JSON 字符串),默认为内置提示。 |

**`algorithm` 算法规格**(通过 `type` 字段区分):

| type | 参数 | 说明 |
| :--- | :--- | :--- |
| `TokenBucket` | `capacity`: u32(必填,>0)<br>`refill_rate`: u32(必填,>0) | 令牌桶。`capacity` 为桶容量(允许的瞬时突发请求数),`refill_rate` 为每秒补充的令牌数(长期平均 QPS)。 |
| `SlidingWindow` | `window_ms`: u64(必填,>0)<br>`max_requests`: u32(必填,>0) | 滑动窗口。`window_ms` 为窗口时长(毫秒),`max_requests` 为窗口内允许的最大请求数。 |

**`key` 维度**(通过 `type` 字段区分,留空表示不区分请求方):

| type | 参数 | 说明 |
| :--- | :--- | :--- |
| `Ip` | 无 | 按客户端 IP 分别计数。提取顺序:`X-Forwarded-For` 首个 IP → `X-Real-IP` → TCP 直连 IP。 |
| `Header` | `name`: String(必填) | 按指定请求头的值分别计数,如 `X-User-Id`。 |

> **两个正交维度**:
> - **作用范围**(本路由 / 整个网关)由插件**挂载位置**决定 —— 挂路由插件即本路由总量限流,挂全局插件即全网关总量限流。
> - **限流粒度**(按什么区分请求方)由 `key` 决定。
> - 二者独立可组合,例如「路由插件 + `key: Ip`」= 本路由内每 IP 单独限额。

**配置示例**

```yaml
# 示例 1:令牌桶 + 按 IP 限流(路由级)
- name: "RateLimit"
  args:
    algorithm:
      type: "TokenBucket"
      capacity: 100        # 允许 100 个请求的瞬时突发
      refill_rate: 10      # 每秒补充 10 个令牌(长期平均 10 QPS)
    key:
      type: "Ip"

# 示例 2:滑动窗口 + 本路由总量限流(key 省略)
- name: "RateLimit"
  args:
    algorithm:
      type: "SlidingWindow"
      window_ms: 1000
      max_requests: 100

# 示例 3:按指定请求头分别计数
- name: "RateLimit"
  args:
    algorithm:
      type: "TokenBucket"
      capacity: 50
      refill_rate: 5
    key:
      type: "Header"
      name: "X-User-Id"
```

**注意事项**
- `capacity` / `refill_rate` / `window_ms` / `max_requests` 均必须大于 0,否则插件构造失败。
- 单机限流为纯内存实现,多实例网关各自独立计数;若需全局限流请引入外部存储(当前未实现)。
- 当 key 数量超过 10 万时触发空闲清理,超过 5 分钟未活动的 key 将被回收,防止内存膨胀。

---

### 5.2 CircuitBreaker(熔断降级)

**作用**:在滑动窗口内统计上游的失败率(5xx)与慢调用率,超阈值时熔断并短路返回降级响应;冷却期过后进入半开探测,探测成功则恢复。

**执行阶段**:request_filter(熔断开启时短路拦截) / response_filter(读取 `ctx.request_start` 计算耗时,统计失败与慢调用,驱动状态机)

**状态机**:Closed(正常)→ Open(熔断)→ HalfOpen(半开探测)→ Closed。

**配置参数**

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `failure_rate_threshold` | f64 | 否 | `0.5` | 失败率阈值(0~1),达到即触发熔断。 |
| `slow_call_rate_threshold` | f64 | 否 | `0.5` | 慢调用率阈值(0~1),达到即触发熔断。 |
| `slow_call_duration_ms` | u64 | 否 | `1000` | 慢调用判定阈值(毫秒),耗时 ≥ 该值视为慢调用。 |
| `sliding_window_size` | usize | 否 | `20` | 滑动窗口大小(最近 N 次调用记录)。 |
| `minimum_number_of_calls` | usize | 否 | `10` | 窗口内至少累计 N 次调用才开始计算阈值,避免冷启动误判。 |
| `wait_duration_in_open_state` | u64 | 否 | `15` | 熔断开启后的冷却时长(**秒**),过后进入 HalfOpen。 |
| `fallback_status` | u16 | 否 | `503` | 熔断时短路返回的状态码。 |
| `fallback_body` | String | 否 | 内置 JSON | 熔断时短路返回的响应体。 |

> **判定规则**:仅当窗口内累计调用数 ≥ `minimum_number_of_calls` 时,若 `失败率 ≥ failure_rate_threshold` **或** `慢调用率 ≥ slow_call_rate_threshold`,则状态切为 Open。HalfOpen 状态下需连续 **3 次**探测成功才恢复 Closed(任一次失败/慢调用则重回 Open)。

**配置示例**

```yaml
- name: "CircuitBreaker"
  args:
    failure_rate_threshold: 0.5        # 失败率 ≥ 50% 触发熔断
    slow_call_rate_threshold: 0.6      # 慢调用率 ≥ 60% 触发熔断
    slow_call_duration_ms: 800         # 超过 800ms 视为慢调用
    sliding_window_size: 20            # 统计最近 20 次调用
    minimum_number_of_calls: 10        # 至少 10 次调用才开始判定
    wait_duration_in_open_state: 15    # 熔断 15 秒后进入半开探测
    fallback_status: 503
    fallback_body: '{"error": "Service Unavailable", "message": "服务熔断降级中,请稍后再试"}'
```

**注意事项**
- 慢调用耗时直接读取 `GatewayCtx.request_start`(由网关在 `early_request_filter` 阶段埋点),在 `response_filter` 计算 `elapsed` 得出,无需请求头带外传递。
- 熔断为单机状态,每个网关实例独立维护状态机。

---

### 5.3 GrayRelease(灰度发布)

**作用**:在 `upstream_peer_filter` 阶段,根据请求头中的灰度标签值,从可用实例列表中只保留 `tags` 包含该值的实例,实现灰度路由。

**执行阶段**:upstream_peer_filter

**配置参数**

| 参数 | 类型 | 是否必填 | 说明 |
| :--- | :--- | :--- | :--- |
| `header_name` | String | 是 | 用于识别灰度标签的请求头名称,如 `X-Beta`。 |

**工作机制**
- 若请求**携带** `header_name` 指定的头,则取出其值作为灰度标签,**仅保留** `tags` 列表中包含该标签的实例。
- 若请求**未携带**该头,则**不做过滤**,所有实例均可用(即走正常流量)。

**配置示例**

```yaml
- name: "GrayRelease"
  args:
    header_name: "X-Beta"
```

**注意事项**
- 实例的 `tags` 来源于服务注册中心(`ServiceInstance.tags`)。
- 若灰度标签匹配后实例列表为空,负载均衡阶段将无可用节点,需配合注册中心保证灰度实例存在。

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

**作用**:在 `request_filter` 阶段基于客户端 IP 进行访问控制,支持精确 IP 与 IPv4 CIDR 网段匹配,不满足则短路返回 `403`。

**执行阶段**:request_filter

**配置参数**

| 参数 | 类型 | 是否必填 | 说明 |
| :--- | :--- | :--- | :--- |
| `allow_list` | Vec<String> | 否 | 白名单列表。配置后,仅命中白名单的 IP 可通过。 |
| `deny_list` | Vec<String> | 否 | 黑名单列表。命中黑名单的 IP 直接拒绝。 |

> 两者均可省略;列表元素支持精确 IP(如 `192.168.1.1`)或 IPv4 CIDR(如 `192.168.1.0/24`)。

**判定顺序**:先查黑名单(命中即 403)→ 再查白名单(若配置了白名单,未命中则 403)。即**黑名单优先级高于白名单**。

**配置示例**

```yaml
- name: "IPRestriction"
  args:
    deny_list:
      - "10.0.0.1"
      - "172.16.0.0/12"     # 禁止整个 172.16.0.0/12 网段
    allow_list:
      - "192.168.0.0/16"    # 仅允许 192.168.0.0/16 网段
```

**注意事项**
- 客户端 IP 取自 **TCP 直连地址**(`session.client_addr()`),**不读取** `X-Forwarded-For`。若网关位于反向代理之后,此处拿到的是代理地址,需在代理层透传或在网关侧另行处理。
- CIDR 仅支持 IPv4,不支持 IPv6 网段。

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
- ⚠️ **构建期校验**:`allow_origins` 含通配符 `*` 时不允许同时开启 `allow_credentials`。该组合等于任何站点都能带凭据读取网关响应(cookie/JWT 类跨域 API 直接暴露),请显式枚举来源域名。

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

**作用**:在 `request_filter` 阶段对请求进行 HMAC-SHA256 签名校验,防重放与防篡改,校验失败短路返回 401/400。

**执行阶段**:request_filter

**客户端需携带的请求头**

| 请求头 | 说明 |
| :--- | :--- |
| `X-App-Key` | 应用标识,用于在 `app_secrets` 中查找对应密钥。 |
| `X-Signature` | 客户端计算出的签名(十六进制小写)。 |
| `X-Timestamp` | 请求时间戳(Unix 秒)。 |
| `X-Body-Sha256`(可选) | 请求体 SHA-256 摘要(hex 小写)。提供时纳入签名材料,网关在请求体读取完成后校验实际摘要,防请求体篡改。 |

**签名材料拼装规则**

客户端须按以下顺序拼接字符串,使用 `HMAC-SHA256` 以 AppSecret 为密钥计算,输出**十六进制小写**:

```
AppKey + "\n" + Timestamp + "\n" + Method + "\n" + Host + "\n" + Path + "\n" + QueryString
```

- `Method`:HTTP 方法(如 `GET`、`POST`),大写原样。
- `Host`:请求头 `Host` 值(缺失为空串)。
- `Path`:请求路径(不含 query)。
- `QueryString`:查询字符串,无则空串。
- 若携带 `X-Body-Sha256`,在 QueryString 后追加 `"\n" + <X-Body-Sha256 值>`。
- 签名比较时大小写不敏感。

> ⚠️ 协议 v2 破坏性变更:签名材料从 `AppKey + Timestamp + Path + QueryString`
> 扩展为含 Method/Host(及可选 Body 摘要),旧客户端需同步升级,否则签名校验将 401。

**配置参数**

| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `app_secrets` | Map<String, String> | 是 | — | AppKey → AppSecret 映射表。 |
| `clock_skew_seconds` | u64 | 否 | `300` | 允许的时间偏差窗口(秒),超出视为重放攻击。 |
| `require_body_sha256` | bool | 否 | `false` | 开启后,POST/PUT/PATCH/DELETE 请求必须携带 `X-Body-Sha256`,否则 401 拒绝。 |
| `max_body_buffer_bytes` | u64 | 否 | `67108864`(64MiB) | 声明 `X-Body-Sha256` 时请求体的缓冲上限。摘要校验通过前请求体整体驻留内存,按部署内存预算调小可收紧占用面。 |

**配置示例**

```yaml
- name: "ApiSignature"
  args:
    clock_skew_seconds: 300
    require_body_sha256: true   # 对写接口建议开启,强制请求体纳入签名覆盖
    max_body_buffer_bytes: 16777216  # 按内存预算收紧到 16MiB
    app_secrets:
      "app-001": "my-secret-key-001"
      "app-002": "my-secret-key-002"
```

**注意事项**
- 缺少任一必填头返回 401;`X-Timestamp` 格式无效返回 400;时间戳超窗返回 401;AppKey 未识别返回 401;签名不匹配返回 401。
- ⚠️ 默认情况下 `X-Body-Sha256` 为**可选**签名材料:客户端不声明时,请求体不在签名覆盖范围内,可被篡改后重放且签名仍通过。**对写接口务必开启 `require_body_sha256`**,使请求体纳入完整性保护。
- 防重放:同一 `(AppKey, Timestamp, X-Signature)` 在时钟偏差窗口内只放行一次,窗口内重放返回 401。客户端重试须重新生成时间戳与签名。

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
- HMAC 算法用 `secret`,RSA/ECDSA/EdDSA 算法用 `public_key`(PEM),二者据算法族二选一。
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
| `hide_credentials` | Boolean | 否 | `true` | 转发给上游前是否剥离 Header 中的 API Key 凭证（防止凭证泄露给后端）。 |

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

### 7.2 ClientIp(真实客户端 IP 提取与注入)

**作用**: 在 `request_filter` 阶段从指定请求头或底层 TCP 连接中提取真实客户端 IP，并将其注入为标准 Header（如 `X-Real-IP`）。

**配置参数**:
| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `header_name` | String | 否 | `"X-Real-IP"` | 注入真实客户端 IP 的目标 Header 名 |
| `from_header` | String | 否 | `"X-Forwarded-For"` | 从上游代理的哪个请求头中解析客户端 IP |
| `overwrite` | Boolean | 否 | `true` | 是否覆盖客户端伪造的原有 Header |

---

## 8. 安全防护与访问控制插件

### 8.1 WafLite(轻量 Web 应用防火墙)

**作用**: 深度扫描 URI、Query、Header 及请求体，拦截 SQL 注入、XSS 跨站脚本、路径穿越、命令注入与畸形协议违规。支持多轮 URL 递归解码以防御多重嵌套编码绕过。

**配置参数**:
| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `rules` | Array<String> | 否 | 全部规则 | 启用的规则集：`sqli`, `xss`, `path_traversal`, `command_injection`, `protocol_violation` |
| `mode` | String | 否 | `"Block"` | 检测模式：`"Block"`（拦截）或 `"Detect"`（仅告警放行） |
| `reject_status` | u16 | 否 | `403` | 拦截时的 HTTP 响应状态码 |
| `inspect_body` | Boolean | 否 | `false` | 是否开启请求体扫描（需缓冲 Body） |
| `body_limit` | usize | 否 | `65536` | 请求体扫描上限（字节），超出部分不缓冲 |

**配置示例**:
```yaml
- name: "WafLite"
  args:
    rules: ["sqli", "xss", "path_traversal", "command_injection"]
    mode: "Block"
    reject_status: 403
    inspect_body: true
    body_limit: 131072
```

### 8.2 TimeBasedAccess(时段访问控制)

**作用**: 按业务需求基于预设时间窗口限制路由访问，支持活动起止时间、周期性星期排班、特定维护日期等。

**配置参数**:
| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `policy` | String | 否 | `"allow"` | 控制策略：`"allow"`（白名单开放）或 `"deny"`（维护期封禁） |
| `rules` | Array<Object> | 是 | - | 时间规则列表（支持 `after`, `before`, `date_range`, `weekly`, `specific_date`） |
| `timezone` | String | 否 | `"Asia/Shanghai"` | 评估时区 |
| `reject_status` | u16 | 否 | `403` | 拒绝时的 HTTP 状态码 |
| `reject_message` | String | 否 | `"Access denied"` | 拒绝时的 JSON 提示文案 |

**配置示例**:
```yaml
- name: "TimeBasedAccess"
  args:
    policy: "allow"
    timezone: "Asia/Shanghai"
    rules:
      - rule_type: "weekly"
        days_of_week: [1, 2, 3, 4, 5]
        start_time: "09:00:00"
        end_time: "18:00:00"
```

### 8.3 ConcurrencyLimit(并发连接数限制)

**作用**: 控制同一时刻处理中的并发连接数，超出阈值立即返回 `503` 或 `429`，支持全局并发与单 IP 并发控制。

**配置参数**:
| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `max_concurrency` | u32 | 是 | - | 允许的最大并发进行中请求数 |
| `key` | Object | 否 | - | 并发桶维度：`{ "type": "Ip" }`（按客户端 IP 单独限并发）或留空（整路由并发） |
| `rejected_status` | u16 | 否 | `503` | 超出并发时的响应状态码 |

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

### 9.2 Compression(响应体流式压缩)

**作用**: 根据客户端 `Accept-Encoding` 协商，对可压缩 Content-Type 的上游响应进行动态流式压缩（Gzip / Brotli / Zstd / Deflate）。

**配置参数**:
| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `algorithms` | Array<String> | 否 | `["gzip", "br", "zstd", "deflate"]` | 启用的压缩算法偏好列表 |
| `min_length` | usize | 否 | `1024` | 触发压缩的最小响应体字节数（小于此值不压缩） |
| `compressible_types`| Array<String> | 否 | 文本/JSON/XML | 允许压缩的 MIME 类型列表 |

### 9.3 RequestDecompression(请求体解压缩)

**作用**: 当客户端发送 `Content-Encoding: gzip/deflate/zstd` 的请求体时，在网关层透明解压后再转交上游。

---

## 10. 流量调度与分流插件

### 10.1 CanarySplit(金丝雀分流)

**作用**: 基于权重比例或指定请求特征（Header/Cookie/Query），将流量按比例分流至金丝雀灰度上游服务。

**配置参数**:
| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `target_upstream` | String | 是 | - | 灰度目标上游服务名称（如 `"svc-canary"`） |
| `weight` | u32 | 否 | `0` | 灰度分流权重（0-100） |
| `rules` | Array<Object> | 否 | `[]` | 条件分流规则（匹配特定 Header / Cookie 时 100% 走灰度） |

### 10.2 TrafficMirror(流量镜像)

**作用**: 异步将生产流量无损复制一份并发送给镜像目标后端（影子流量），完全不影响主链路响应。

**配置参数**:
| 参数 | 类型 | 是否必填 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `target_uri` | String | 是 | - | 镜像上游地址（如 `"http://shadow-svc:8080"`） |
| `sample_rate` | f64 | 否 | `1.0` | 镜像采样率（`0.0` 到 `1.0`） |
| `strip_headers` | Array<String> | 否 | `[]` | 镜像时需剥离的敏感头列表 |

### 10.3 TrafficColoration(流量染色)

**作用**: 依据客户端请求特征为全链路注入染色标签（如 `X-Traffic-Color: gray-env`），驱动全链路灰度环境隔离。

---

## 11. 结构转换与校验插件

### 11.1 RequestValidator(请求校验)

**作用**: 在网关入口利用 JSON Schema 校验客户端请求体，校验不通过直接短路返回 400 详细错误信息。

### 11.2 RequestTransform & ResponseTransform(报文转换)

**作用**: 动态改写 JSON 请求体或响应体，支持对字段进行 `set`、`remove`、`rename` 等声明式原子操作。

---

## 12. 模拟与演练插件

### 12.1 Mock(模拟挡板)

**作用**: 对指定路由直接短路返回静态 JSON/文本数据及指定响应头，无需后端服务即可完成接口联调。

### 12.2 FaultInjection(故障注入)

**作用**: 针对混沌工程演练，按指定概率为请求注入延迟（Fixed / Random Delay）或直接返回 HTTP 错误码（Abort）。

### 12.3 DebugHeaders(诊断响应头)

**作用**: 在携带指定调试头（如 `X-Debug`）时，向响应头注入路由 ID、生效插件、上游后端地址及网关耗时。

---

## 附录 A:执行阶段说明

Galax 插件链与 Pingora 的执行阶段对齐,共 4 个切面:

| 阶段 | 对应方法 | 时机 | 典型用途 |
| :--- | :--- | :--- | :--- |
| request_filter | `request_filter` | 请求转发至上游**之前** | 认证、改写请求头、限流、熔断拦截、重定向 |
| upstream_peer_filter | `upstream_peer_filter` | 负载均衡选节点时 | 灰度过滤、实例二次筛选/重排 |
| response_filter | `response_filter` | 上游响应返回后、写回客户端**之前** | 改写响应头、CORS 头注入、熔断统计 |
| logging | `logging` | 请求彻底结束后 | 访问日志、监控打点 |

- `request_filter` 返回 `ShortCircuit` 会**立即**向客户端写回响应并终止后续流程。
- `response_filter` 与 `logging` 仅在请求未被短路时才会到达上游响应阶段后执行。

---

## 附录 B:常见插件组合建议

| 场景 | 推荐组合(按 order 升序) |
| :--- | :--- |
| 全链路追踪 | 全局 `RequestId`(-100) → 路由业务插件 |
| 安全网关 | 全局 `IPRestriction` → `BodySizeLimit` → `ApiSignature` → 路由业务插件 |
| 对外 API | 全局 `Cors` → `RequestId` → 路由 `RateLimit` → 路由 `ApiSignature` |
| 高可用下游 | 路由 `CircuitBreaker` → 路由 `RateLimit` |
| 灰度发布 | 路由 `GrayRelease`(依赖实例 tags 配置) |

> 组合时注意 `order` 排序:鉴权类应先于限流类(避免无效请求消耗限流配额),`RequestId` 应最早执行以保证后续日志可关联。
