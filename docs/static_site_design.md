# 静态资源托管设计（Static Site）

## 1. 背景与目标

前端单页应用（Vue / React 构建产物）与静态站点部署长期依赖 Nginx `root` + `try_files`
配置。Galax 在保持统一路由、插件、动态配置与可观测体系的前提下，新增原生静态资源
托管能力，使网关无需前置 Nginx 即可直接服务前端构建产物。

核心目标：

- 配置模型与现有动态配置热更新、管理端 REST 契约、RBAC 权限体系一致。
- HTTP 行为对齐 Nginx 常用语义（方法限制、目录 index、尾斜杠重定向、304 协商缓存、
  Range、预压缩、前缀缓存规则、自定义 404、SPA history 回退）。
- 安全默认开启：路径穿越、隐藏文件、符号链接逃逸与保留响应头覆盖在多层校验中拦截。
- 大文件统一流式写出，禁止整文件读入内存；热更新失败保留旧代际（Fail-Closed）。

## 2. 配置模型

### 2.1 独立 `static_sites` 资源段

站点建模为动态配置顶层独立资源段 `static_sites`，路由通过
`uri: "static://<site-id>"` 引用：

```yaml
static_sites:
  - id: "web"
    root: "/var/www/frontend/dist"
    index: "index.html"            # 默认 index.html
    spa_fallback: true             # SPA history 回退
    precompressed: ["br", "gzip"]  # 按声明顺序选择预压缩变体
    cache_control:
      - prefix: "assets/"
        value: "public, max-age=31536000, immutable"
      - prefix: ""
        value: "no-cache"
    headers:
      X-Content-Type-Options: "nosniff"
    not_found: "errors/404.html"

routes:
  - id: "frontend-web"
    uri: "static://web"
    predicates:
      path: ["/**"]

  # 子路径挂载：alias 语义等价 Nginx location /test/ { alias /var/www/frontend/dist/; }
  - id: "frontend-test"
    uri: "static://web"
    static_mount: "alias"
    predicates:
      path: ["/test/**"]
```

### 2.2 字段语义与校验

| 字段 | 说明 | 校验要点 |
| :--- | :--- | :--- |
| `id` | 站点唯一标识 | 仅字母、数字、下划线、中划线、点；与 `static://` 引用一一对应 |
| `root` | 站点根目录 | 非空、无空字节、不能为 `/`；编译期必须存在且为目录 |
| `index` | 目录默认首页 | 相对路径，不得以 `/` 开头或包含 `..`、空段、反斜杠 |
| `spa_fallback` | SPA history 回退 | 仅无扩展名末段或 `Accept` **显式**包含 `text/html` / `application/xhtml+xml`（q>0）时回退 `index`；`*/*`、`text/*` 通配不触发 |
| `precompressed` | 预压缩编码列表 | 仅 `br` / `gzip`，不允许重复 |
| `cache_control` | 前缀缓存规则 | 按**最终服务文件相对站点 root 的路径**前缀匹配（目录 index / SPA 回退按实际返回的 index 文件计算）；`value` 为合法响应头值；`prefix` 不得以 `/` 开头或包含点段；首个命中生效，空前缀兜底 |
| `headers` | 附加响应头 | 头名/头值合法，禁止覆盖框架保留头（`Content-Length`、`Content-Type`、`ETag`、`Cache-Control`、`Vary` 等） |
| `not_found` | 自定义 404 文件 | 相对路径规则同 `index`；编译期不探测文件系统，运行期首次打开不可用时告警一次并回退标准 JSON 404 |

跨实体校验：`validate_routes` 校验所有 `static://<id>` 引用的站点必须存在于
`static_sites` 中；控制台删除仍被路由引用的站点会返回 `409 Conflict`。

### 2.4 路由挂载语义（Root vs Alias）

路由字段 `static_mount` 显式建模两种 Nginx 经典语义（仅 `static://` 路由可配置，默认 `root`）：

| 语义 | 文件路径映射规则 | 等价 Nginx |
| :--- | :--- | :--- |
| `root` | 完整请求路径（或显式 `strip_prefix`/`strip_index` 改写后的路径）拼接到站点 `root` 下 | `location /prefix/ { root /data/a; }` |
| `alias` | 先自动裁剪路由路径谓词匹配到的挂载前缀，再执行显式 `strip_prefix`/`strip_index`，剩余路径拼接到站点 `root` 下 | `location /prefix/ { alias /data/a/; }` |

以路由路径 `/test/**`、站点 root `/data/a` 为例：

| 请求 | `root` 语义解析目标 | `alias` 语义解析目标 |
| :--- | :--- | :--- |
| `/test` | `/data/a/test`（若为含 index 目录且缺尾斜杠 → `301 /test/`） | 裁剪 `/test` 得 `/` → `/data/a/` 默认文档 |
| `/test/` | `/data/a/test/` 目录 index | `/data/a/` 目录 index |
| `/test/a.js` | `/data/a/test/a.js` | 裁剪 `/test` 得 `/a.js` → `/data/a/a.js` |
| `/test/sub`（`/data/a/sub` 为目录） | 查 `/data/a/test/sub` | 裁剪得 `/sub` → `301 /test/sub/`（保留客户端原始路径与查询串） |

前缀裁剪规则：

1. `alias` 挂载前缀段数 = 路径模式中除末尾通配符段（`*` / `**` / `{*name}`）外的非空段数：
   `/test/**` 与 `/test` 为 1，`/a/b/{id}/**` 为 3，`/**` 与 `/` 为 0（等价 root）。
2. 同一路由配置 `alias` 时，所有 `path` 断言必须具有相同挂载前缀段数，否则模型校验拒绝。
3. 顺序固定为“`alias` 自动裁剪 -> 显式 `strip_prefix` -> 显式 `strip_index`”；`root`
   语义跳过第一步，保留既有显式裁剪能力兼容历史配置。
4. 目录尾斜杠 `301` 的 `Location` 始终由路由改写前的客户端原始路径构造，避免泄漏内部
   裁剪路径（例如 `/test/sub` 重定向到 `/test/sub/` 而非 `/sub/`）。

### 2.3 为何采用独立资源段

- 多个路由或域名可复用同一站点，避免把文件系统参数重复写入每条路由。
- 站点配置独立变更只触发布局相关的 `ChangeMask::STATIC_SITES` 维度，与路由增量化
  编译解耦；路由 `uri` 保持纯字符串契约，不破坏现有 DTO 与管理端表单编解码结构。

## 3. 数据面架构

### 3.1 `RouteExecutor::Static`

路由编译阶段根据 `UpstreamTarget::Static { site_id }` 将执行器固化为
`RouteExecutor::Static`，并在 `CompiledRoute.static_target` 中仅绑定轻量的
`site_id` 与 `alias_segments`，运行期从同代际 `GatewayGeneration::static_sites`
解析 `Arc<StaticSiteRuntime>`，彻底解除路由树对站点运行态的强绑定。

请求在路由匹配与前置 `request_filter` 插件链执行后，由
`RouteExecutor::post_request_filter` 分派到 `handle_static_request`：

```text
request_filter
  ├─ URI 规范化与编码穿越拦截（全局）
  ├─ 路由匹配（记录命中的路由路径模式）
  ├─ 前置插件链（Jwt / BasicAuth / RateLimit / IPRestriction / Cors 预检 ...）
  │    └─ 不篡改 Session URI，保持访问日志与插件读取真实客户端请求路径
  └─ RouteExecutor::Static
       ├─ 路径内部映射（alias 裁剪匹配前缀 -> strip_prefix -> strip_index，零拷贝）
       ├─ 单次阻塞线程池同步解析与受限打开（文件/目录/SPA/内部符号链接/预压缩/404）
       └─ 条件协商 / Range -> 本地响应头插件装饰(Cors/RequestId/DebugHeaders) -> 64KiB 分块流式写回
```

### 3.2 插件边界：纯本地响应头插件支持与响应体插件隔离

`post_request_filter` 返回 `true` 后，Pingora 不再执行 `response_filter` /
`response_body_filter`，因此 `Compression`、`ResponseTransform`、`ResponseCache`、
`CircuitBreaker` 等响应体/缓存/熔断类插件**不会**作用于静态响应；同时，通过
`GatewayPlugin::supports_local_response_filter` 显式放行纯响应头装饰插件
（`Cors`、`RequestId`、`DebugHeaders` 以及不触碰帧/保留头的 `Header` 响应规则），
在静态响应头与本地 JSON 错误响应写出前执行：

- 缓存头由站点 `cache_control` 规则负责，压缩由构建产物预压缩 `.br` / `.gz` 负责。
- 避免 `ResponseCache` 缓存磁盘文件造成内存放大，以及响应改写/覆盖帧头破坏 `Content-Length`
  与流式写回一致性。
- `Cors` 预检请求（`OPTIONS`）及常规静态响应（`200`/`206`/`304`/`404` 等）均可获得完整
  CORS 响应头与 `Vary: Origin`，且与静态预压缩 `Vary: Accept-Encoding` 互不覆盖。

### 3.3 HTTP 语义

- **方法**：仅允许 `GET` / `HEAD`，其余返回 `405` 并携带 `Allow: GET, HEAD`。
- **目录**：请求目录且存在 `index` 时，缺尾斜杠返回 `301` 并补齐 `/`（保留查询串）；
  带尾斜杠返回 `index`；无 `index` 返回 `404`，不提供目录列表。
- **隐藏文件**：任一路径段以 `.` 开头或为 `.` / `..` 一律按 `404` 处理。
- **SPA 回退**：仅在 `spa_fallback=true` 且（路径末段不含 `.` 或 `Accept` **显式**接受
  `text/html` / `application/xhtml+xml`）时回退根目录 `index`。`*/*`、`text/*` 通配
  （浏览器加载 `.js` / `.css` 时常见）不视为接受 HTML，防止缺失的 `.js` 被错误返回
  `200 index.html` 污染缓存。
- **MIME**：`mime_guess` 按基础资源路径推导，文本类补充 `charset=utf-8`。
- **缓存协商**：`ETag` 基于 `mtime + size`（与 Nginx 同策略），预压缩变体追加编码后缀；
  同时输出 `Last-Modified`。`If-None-Match` 弱比较优先于 `If-Modified-Since`，命中返回
  `304`（带校验头、无响应体）。
- **Range**：支持单区间 `bytes=start-end` / `start-` / `-suffix`，返回 `206` 与
  `Content-Range`（`206` 不重复声明 `Accept-Ranges`，完整 `200` 输出 `Accept-Ranges: bytes`，
  与 Nginx 对齐）；越界、端点倒置或零长度返回 `416` 与 `Content-Range: bytes */<len>`；
  `If-Range` 不匹配或合法多区间请求忽略 Range 返回完整 `200`。
- **预压缩**：按 `precompressed` 声明顺序与 `Accept-Encoding`（含 q 值与 `*` 通配、
  显式 `q=0` 优先）选择首个存在且位于 root 内的 `.br` / `.gz` 变体，附加
  `Content-Encoding` 与 `Vary: Accept-Encoding`。
- **缓存与附加头**：`cache_control` 按**实际返回文件相对站点 root 的路径**（目录 index
  与 SPA 回退使用真实 index 路径，如 `index.html`；预压缩变体仍按基础资源路径）首个
  前缀命中生效；`headers` 附加自定义头。
- **自定义 404**：命中 `not_found` 文件时以 `404` 状态码返回该文件内容（不参与条件协商、
  Range 与预压缩协商），仅应用站点附加头 `headers`，不应用 `cache_control` 兜底缓存规则，
  也不附带 `ETag`、`Last-Modified` 及 `Vary: Accept-Encoding`；编译期不做额外文件系统探测，
  运行期首次打开不可用时以原子标记告警一次并回退标准 JSON 404，后续请求保持静默，避免重复 IO
  与每请求告警日志风暴。
- **受限打开与一致性元数据**：响应前以 `O_NOFOLLOW` 打开目标文件（Unix），Linux 且
  procfs 可用时复核 `/proc/self/fd/<fd>` 真实路径仍位于 root 内；遇到内部符号链接（`ELOOP`）
  时经 `canonicalize` + root 前缀校验再执行受限打开，统一普通文件、预压缩变体与自定义 404
  的内部符号链接语义。Content-Length、ETag、Last-Modified 与 Range 计算全部基于**已打开文件
  描述符的 metadata**，消除解析与打开之间的竞态导致头体不一致。
- **流式大文件**：响应体按 `64 KiB` 分块读取，预分配块容量后直接读取填充并由
  `Bytes::from(Vec<u8>)` 移交块所有权，避免每块零初始化与额外 memcpy，再
  `write_response_body` 写回，绝不整文件读入内存；`HEAD` 与零长响应直接写头 `eos`。大文件读取由单一阻塞任务顺序执行，经受控有界通道（容量 4 块、
  上界 256 KiB）与异步写回衔接，显式背压且下游写失败时立即关闭通道并回收任务句柄，
  不再经由 `tokio::fs` 为每块触发一次阻塞线程池调度。

### 3.4 性能路径设计

- **单次阻塞池批处理与小文件直读**：将路径映射解析、目录/SPA 回退、预压缩变体选择、
  自定义 404 打开、`fstat` 提取以及常规 GET 小文件（`<= 64 KiB`）读盘全部合并到
  **单次 `tokio::task::spawn_blocking`** 同步执行，常见小文件请求全程仅跨线程调度 1 次；
  启用预压缩且携带匹配 `Accept-Encoding` 时跳过提前打开基础文件 fd，避免命中变体后浪费基础 fd。
- **请求协商零堆分配**：`NegotiationHints` 直接借用 `&HeaderMap` 在栈上完成
  `Accept-Encoding` / `Accept` 解析与 `Range` / 条件请求判定，不再每请求克隆 6 类头为
  `String`/`Vec<String>`；ETag/Last-Modified 校验头在 `FileValidators` 构造阶段一次性解析为
  `HeaderValue` 供响应直接克隆复用，常用 MIME 类型使用 `HeaderValue::from_static`，
  `Content-Length` 与 `/proc/self/fd` 路径使用栈上编码缓冲。
- **路径内部映射零污染**：`alias` / `strip_prefix` / `strip_index` 在静态执行器内部通过
  `Cow<'_, str>` 零拷贝计算，不再修改 `Session` 请求 URI，也消除了 `ProxyCtx` 上的双份路径拷贝。
- **Cache-Control 前缀规则索引**：站点编译期将声明顺序规则构建为字节前缀树，查询路径经过的
  前缀节点取最小声明序号，在保持“声明顺序首个命中”语义的同时避免规则数量线性扫描。
- **Linux root 目录句柄与 `openat2` 沙箱打开**：站点编译期打开 root 目录句柄，Linux 下优先以
  `openat2(..., RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)` 单次系统调用完成受限打开，替代逐文件
  `/proc/self/fd` `readlink` 复核与全路径解析；内核不支持或绝对符号链接等内核级回退场景继续走
  兼容路径。目录默认文档与 SPA 回退直接复用受限打开结果作为预打开句柄，避免先 `canonicalize +
  metadata` 再二次打开文件。

### 3.5 日志、发布状态与可观测性

静态响应不标记 `PluginCtx::is_short_circuited()`，而是通过 `set_upstream_status(status)`
记录最终状态码，并设置 `ProxyCtx::local_response_written`：

- `handle_logging` 正常计入请求数、状态码与耗时指标，访问日志目标服务解析为站点 ID。
- 静态响应头已写出后若写回响应体或流式读文件失败，`ProxyCtx::local_response_stream_failed`
  触发告警日志、`static_stream_error` 错误指标计数，并在访问日志中以 `stream_error=true`
  显式标记，Pingora 的 `fail_to_proxy` 同步关闭下游连接防止半截流复用串流。

#### 配置发布生效状态（Control Plane -> Data Plane 可观测闭环）

控制面（`galax-console`）只能校验配置结构与跨实体引用（可能不与网关同机，无法校验本地
目录）；文件系统 `root` 校验在数据面代际编译期执行。为避免“控制面保存成功但数据面未生效”
的错觉，系统新增结构化发布状态契约 `ConfigApplyStatus`（定义于 `galax-common`）：

- 数据面节点内部接口：`GET /internal/runtime/config-status`（节点令牌鉴权）返回
  `ConfigApplyStatus`：`state`（`starting/publishing/applied/pending/failed/draining` 显式
  状态机）、`pendingReason`（`revision_pending`/`pending_dimensions`/`discovery_sync_failed`）、
  生命周期、`activeGeneration`、`activeRevision`、`desiredRevision`、生效路由数、生效站点
  摘要（配置 root 与 canonicalize 后 root）、`lastSuccessRevision`/`lastSuccessGeneration`/
  `lastSuccessAtMs`（首次成功发布前为 `None`）、累计失败次数、`pendingDimensions` 与
  `lastFailure`（共享枚举分类代码 `ConfigApplyFailureCategory`、实体类型
  `ConfigApplyEntityKind`、完整中文原因、尝试修订号、发生时间、实体级失败明细）。
- 编译构建边界以 `BuildError` 统一收敛结构化失败信息（`engine/build_error.rs`），由静态站点
  批量编译、路由注册表编译分别产出实体明细；发布状态层不再认识具体编译器错误类型或解析
  错误链，避免静默退化为通用错误。
- 显式状态机转换：`Starting -> Publishing -> Applied / Pending / Failed`；代际提交成功
  记录最近成功修订/代际，随后发现源同步失败落定为 `Pending` 并记录
  `discovery_sync_failed` 原因与 `discovery_sync` 失败明细；晚到/冲突放弃的尝试回退到尝试
  前状态，不会卡死在 `Publishing`。
- 观测端口 `/health` 同步暴露 `config_state`、`active_generation`、
  `last_success_generation/revision`、`pending_dimensions` 与 `last_failure` 摘要，供运维
  监控直接采集；失败分类与实体类型使用共享稳定代码。
- 静态站点编译错误采用强类型 `StaticSiteCompileError` 并按代际收集全部失败站点
  （而非仅首个），失败分类包括 `static_site_root_not_found`、`static_site_root_invalid`、
  `static_site_root_not_directory`、`static_site_root_forbidden`、
  `static_site_config_invalid`；路由编译失败归类 `route_compile`，并发冲突归类
  `concurrency_exhausted`。
- 发布失败时旧代际继续提供服务，状态为 `failed` 并保留 `activeGeneration` /
  `lastSuccessGeneration`；修复配置并成功提交且发现源同步完成收敛后状态回到 `applied`、
  清空 `lastFailure` 并推进成功代际。
- 控制台聚合接口 `GET /api/system/config-status`（已登录用户可用，`node_id` 支持
  `auto`/`cluster`/指定节点）拉取目标节点状态并做**角色化服务端投影**：管理员获得完整
  节点详情（含生效站点 root 与失败实体明细）；普通用户仅获得安全摘要（清空站点 root、
  失败实体明细、节点内部错误文本，失败消息替换为分类脱敏文案）。无鉴权 `/health` 同样
  只输出分类与脱敏摘要。登录/登出/401 时同步清空前端状态 Store，避免上一账户敏感详情残留。

### 3.5 语义矩阵与真实 Nginx 差分测试

静态资源行为契约沉淀在 [static_site_semantics_matrix.md](static_site_semantics_matrix.md)，
并由 `apps/galax/tests/static_site_conformance.rs` 使用真实 `nginx` 与真实 `galax`
双进程夹具执行：

- 一致性用例覆盖 root/alias 映射、目录重定向、默认文档、405/404、HEAD、Range 单区间/
  不可满足/非法区间、gzip 预压缩与 Range 组合、SPA 历史回退、条件请求 `304`/`If-Range`；
- 显式差异用例锁住有意设计取舍（裸前缀 alias 行为、SPA 缺失 `.js` 严格 404、多区间
  Range 返回 200、编码穿越 400 vs 404、符号链接逃逸阻断 404 vs Nginx 200、405 Allow 头）；
- 端到端发布状态场景验证坏配置 Fail-Closed、`/health` 暴露结构化失败原因与最后成功代际、
  修复后自动收敛；
- 开发环境缺失 Nginx 时允许跳过并打印原因，CI 设置 `REQUIRE_NGINX_CONFORMANCE=1` 后
  缺失 Nginx 直接判定失败，避免差分门禁静默失效。

## 4. 安全模型

| 层次 | 措施 |
| :--- | :--- |
| 全局 URI 守卫 | `normalize_and_guard_request_uri` 拦截编码斜杠/点段穿越，返回 `400` |
| 站点路径解析 | percent-decode 后拒绝空字节、反斜杠、`.`、`..` 与点开头隐藏段，统一 `404` |
| 不可访问语义收敛 | `NotFound` / `NotADirectory` / `PermissionDenied`、符号链接逃逸与打开后 fd 越界复核统一归为 `OpenedStaticFile::Unavailable` 并返回 `404`，避免通过 403/404 差异探测宿主机路径存在性（Nginx 权限错误默认 403，属有意差异） |
| 文件系统沙箱 | 统一在单次阻塞任务内完成解析与打开：常规路径优先经 Linux root 目录句柄 `openat2` 相对受限打开；回退路径对候选路径（文件、index、预压缩变体、SPA 回退、自定义 404）经 `canonicalize` 校验 `starts_with(root)` 后执行受限打开，阻断符号链接逃逸 |
| 受限打开防竞态 | Linux 优先使用 root 目录句柄 `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)` 原子约束路径不出站点 root；回退路径最终文件以 `O_NOFOLLOW` 打开（Unix），procfs 真实探针可用时复核已打开 fd 真实路径仍位于 root 内；Unix 无 fd 复核能力时校验规范化父目录位于 root 内并保留最终段 `O_NOFOLLOW`，非 Unix 平台先规范化完整目标并校验 `starts_with(root)` 后打开规范路径，阻断最终段符号链接越出站点 root |
| root 编译期校验 | `std::fs::canonicalize(root)` 必须成功、为目录且非根目录 `/`；失败阻止代际发布 |
| 响应头保护 | 模型与编译期双重校验，禁止 `headers` 覆盖框架控制的响应头 |
| 管理端权限 | 静态站点完整 CRUD 仅 admin 角色可访问（root 指向任意本地目录属敏感能力）；普通用户仅可读取 `/api/static-sites/names` 用于路由目标选择 |

## 5. 热更新与代际快照

- `ChangeMask` 新增 `STATIC_SITES = 1 << 7`，`diff_configs` 比较 `static_sites` 维度，
  `RebuildPlan::from_mask` 将其纳入 `need_route`。
- `ControlConfigSnapshot` 保存站点定义，选择性重建时若站点定义未变化则跨代际复用同一
  `Arc<HashMap<String, Arc<StaticSiteRuntime>>>`，避免无谓重编译。
- 站点定义变化时仅重新编译 `static_sites` 映射并校验 `prev` 中引用的 `site_id` 仍有效，
  无需全量重建或作废未变更的路由树缓存，实现万级路由与静态站点独立热更新。
- 站点 `compile_static_sites` 任一站点 root 校验失败 → 本次重建失败并记录
  `rebuild_fail_count`，`ArcSwap` 代际维持上一个成功版本继续服务（Fail-Closed）。
- 磁盘文件内容变化不进入配置快照，读取时即时生效；切换发布目录通过更新 `root` 并保存
  配置实现原子切换。

## 6. 控制台管理

### 6.1 后端接口

| 方法 | 路径 | 权限 | 说明 |
| :--- | :--- | :--- | :--- |
| GET | `/api/static-sites` | admin | 站点完整配置列表 |
| POST | `/api/static-sites` | admin | 严格新建，重复 ID 返回 `409`，非法配置 `400` |
| PUT | `/api/static-sites/{id}` | admin | 严格更新，不允许改名，不存在 `404` |
| DELETE | `/api/static-sites/{id}` | admin | 严格删除，仍被路由引用返回 `409`，不存在 `404` |
| GET | `/api/static-sites/names` | 已登录 | 站点 ID 列表，供路由编辑表单选择 |
| GET | `/api/system/config-status` | 已登录 | 聚合目标节点配置发布状态（`node_id` 支持节点/集群选择） |

后端应用层 `StaticSiteApplication` 复用 `vec_store` 与 `modify_all_with_mask` 原子
提交契约，跨实体引用保护在修改闭包内原子完成。

### 6.2 前端页面

- 新增「静态站点」管理页（`/static-site`，`requireAdmin`）：列表展示 ID、root、首页、
  SPA 回退、预压缩与缓存规则数量，支持新增/编辑/删除；抽屉表单支持预压缩多选、
  `cache_control` 行编辑与 `headers` 键值行编辑。
- 静态站点可选挂载语义 `Root`（完整路径映射）或 `Alias`（自动裁剪挂载前缀）；选择
  `Alias` 但路径谓词非 `/前缀/**` 形式时表单展示精确路径不覆盖子路径/尾斜杠的提示。
- 布局层每 10 秒轮询 `/api/system/config-status`（页面不可见时暂停、可见时立即刷新，
  Node 选择器变化与路由/站点/插件保存后主动刷新，Store 内单飞去重；控制台节点查询侧
  提供 2 秒短 TTL 缓存与按选择器 Singleflight）：顶部栏节点选择器旁展示紧凑状态指示器（绿/橙/红圆点 + 已生效/同步中/
  发布失败/状态未知），点击弹出每个节点的生效/最后成功修订与代际、失败原因与实体
  明细；仅异常状态（发布失败、同步中、查询失败或无在线节点）才在内容区顶部显示全局
  告警横幅，正常状态不再占用所有页面内容区。

## 7. 局限与后续演进

- 静态响应仅对声明 `supports_local_response_filter` 的纯响应头插件（`Cors`、`RequestId`、
  `DebugHeaders` 及不触碰帧/保留头的 `Header` 响应规则）放行；`Compression` / `ResponseTransform` /
  `ResponseCache` / `CircuitBreaker` 仍跳过，静态站点自身负责缓存头与预压缩。
- Range 仅支持单区间；多区间请求按 RFC 允许忽略并返回完整 `200`（Nginx 返回 multipart
  `206`，差异已在语义矩阵中显式登记）。
- SPA 回退仅覆盖无扩展名或 `Accept` 显式接受 HTML（`text/html` /
  `application/xhtml+xml`）的请求（缺失 `.js` 返回 `404`），`*/*` 与 `text/*` 通配不触发
  回退；比 Nginx 通用 `try_files ... /index.html` 更严格，避免资源缺失被 HTML 响应污染缓存。
- 目录 `root` 在代际编译期 canonicalize，若目录本身为符号链接且切换目标，需要重新保存
  配置触发重编译。
- 打开阶段的缺失、权限拒绝与符号链接逃逸统一按不可访问 `404` 处理；已打开 fd 后流式读取
  阶段若发生非预期 I/O 错误返回 `500` 并记录告警日志。
