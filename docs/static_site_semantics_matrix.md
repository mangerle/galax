# 静态资源语义矩阵与 Nginx 差分对照

本文是静态站点托管的行为契约唯一事实来源（Single Source of Truth），与可执行差分测试
[`apps/galax/tests/static_site_conformance.rs`](../apps/galax/tests/static_site_conformance.rs)
逐条对应。差分测试使用同一份磁盘夹具同时启动真实 `galax` 二进制与真实 `nginx`
（当前参考版本 1.28.3），避免仅凭记忆推断 Nginx 语义。

运行方式：

```bash
# 要求系统存在 nginx 可执行文件（或通过 NGINX_BIN 指定路径）
cargo test -p galax --test static_site_conformance -- --nocapture

# CI 强制门禁：缺失 nginx 时直接失败而不是跳过
REQUIRE_NGINX_CONFORMANCE=1 cargo test -p galax --test static_site_conformance -- --nocapture
```

开发环境未安装 Nginx 且未设置 `REQUIRE_NGINX_CONFORMANCE` 时测试会打印跳过原因并直接
通过；CI 设置 `REQUIRE_NGINX_CONFORMANCE=1` 后必须真实执行，安装 Nginx 后将执行全部
一致性用例、显式差异用例、动态条件请求检查与发布状态端到端场景。

## 1. 路径挂载语义决策表（Root vs Alias）

路由字段 `static_mount` 决定静态资源路径映射语义；路由路径谓词提供“位置前缀”。

测试夹具：站点根目录 `/data/a`，路由路径 `/test/**`。

| 请求 | `static_mount: root`（默认，等价 Nginx `root`） | `static_mount: alias`（等价 Nginx `alias`） |
| :--- | :--- | :--- |
| `/test` | 查找 `/data/a/test`；若为含 index 的目录且缺尾斜杠 → `301 /test/`，否则按文件/404 | 裁剪挂载前缀 `/test` 得 `/` → 查找 `/data/a/` → 默认文档 `index.html` |
| `/test/` | 查找 `/data/a/test/` → 目录 index | 裁剪 `/test` 得 `/` → 目录 index |
| `/test/a.js` | 查找 `/data/a/test/a.js` | 裁剪 `/test` 得 `/a.js` → 查找 `/data/a/a.js` |
| `/test/sub`（`/data/a/sub/index.html` 存在） | 查找 `/data/a/test/sub` | 裁剪 `/test` 得 `/sub` → 目录缺尾斜杠 → `301 /test/sub/`（Location 保留客户端可见前缀，不泄漏内部裁剪路径） |
| `/test/missing.js` | 404 | 404 |

### 前缀裁剪规则

1. **Root 语义**：不做隐式裁剪；可选显式 `strip_prefix` / `strip_index` 仍在解析文件前执行。
2. **Alias 语义**：先自动裁剪“路由匹配到的路径谓词挂载前缀段数”，再执行显式
   `strip_prefix` / `strip_index`。挂载前缀段数 = 路径模式中除末尾通配符段
   （`*` / `**` / `{*name}`）外的非空路径段数：
   - `/test/**`、`/test` → 1 段
   - `/a/b/{id}/**` → 3 段
   - `/**`、`/` → 0 段（与 root 等价）
3. 同一路由配置 `alias` 时，所有 `path` 断言必须具有相同挂载前缀段数，否则模型校验
   直接拒绝，避免同一路由内前缀深度歧义。
4. 目录尾斜杠 `301` 的 `Location` 始终基于**客户端原始请求路径**生成（保留查询串）。
5. `static_mount` 仅允许用于 `static://` 路由。

## 2. 与真实 Nginx 的差分用例矩阵

说明：
- 一致性用例（Parity）：两端状态码、指定响应头（`Content-Type` 按 MIME 本质规范化、
  `Location` 规范化为相对路径、`Vary` 按 token 集合规范化）与响应体必须一致。
- 显式差异用例（Divergence）：分别断言 Galax 与 Nginx 的预期结果，并在下表记录设计取舍；
  差异被测试锁死，防止无意漂移。
- 测试 Nginx 配置开启 `absolute_redirect off;`（输出相对 Location）、`gzip_static on;
  gzip_vary on;`，并以 `location ~ /\. { return 404; }` 显式拒绝隐藏文件，以便与 Galax
  默认安全策略对齐比较。

| 用例 ID | 场景 / 请求 | Nginx 1.28 参考行为 | Galax 行为 | 结论与说明 |
| :--- | :--- | :--- | :--- | :--- |
| `root_bare_dir_redirect` | root `/root` | `301 Location: /root/` | 相同 | 一致：目录缺尾斜杠补齐斜杠 |
| `root_index` | root `/root/` | `200` 默认文档 | 相同 | 一致 |
| `root_file` | root `/root/a.js` | `200` 文件内容 | 相同 | 一致；MIME 本质 `text/javascript`（Nginx 为 `application/javascript`，差分按等价 MIME 规范化） |
| `root_subdir_redirect` | root `/root/sub` | `301 Location: /root/sub/` | 相同 | 一致 |
| `root_subdir_index` | root `/root/sub/` | `200` 子目录 index | 相同 | 一致 |
| `root_missing` | root `/root/missing` | `404` | 相同 | 状态一致；错误体格式不同（Galax JSON / Nginx HTML） |
| `alias_index` | alias `/alias/` | `200` 站点根 index | 相同 | 一致 |
| `alias_asset` | alias `/alias/assets/app.js` | `200` 资源文件 | 相同 | 一致 |
| `alias_subdir_redirect_preserves_prefix` | alias `/alias/sub?tab=1` | `301 Location: /alias/sub/?tab=1` | 相同 | 一致：重定向保留客户端路径前缀与查询串 |
| `alias_subdir_index` | alias `/alias/sub/` | `200` 子目录 index | 相同 | 一致 |
| `alias_missing` | alias `/alias/missing` | `404` | 相同 | 状态一致；错误体格式不同 |
| `hidden_dotfile_denied` | `/alias/.env` | 配置 `location ~ /\.` 后 `404` | `404`（默认即拒绝） | 一致；Galax 无需额外配置，点开头路径段一律拒绝 |
| `method_post_not_allowed` | `POST /alias/index.html` | `405` | `405` | 状态一致；响应头差异见下 |
| `head_file` | `HEAD /alias/index.html` | `200` 无响应体，带 Content-Length | 相同 | 一致 |
| `range_single` | `Range: bytes=2-5` | `206 Content-Range: bytes 2-5/10` 字节 `2345`，不重复声明 `Accept-Ranges` | 相同 | 一致（完整 200 响应才输出 `Accept-Ranges: bytes`） |
| `range_suffix` | `Range: bytes=-3` | `206` 末尾 3 字节 | 相同 | 一致 |
| `range_unsatisfiable` | `Range: bytes=100-` | `416 Content-Range: bytes */10` | 相同 | 一致；错误体格式不同 |
| `range_invalid_interval` | `Range: bytes=5-1` | `416` | `416` | 一致（Galax 按 Nginx 行为将非法区间端点判为不可满足） |
| `gzip_plain_without_accept_encoding` | `/gz/plain.txt` 无 `Accept-Encoding` | `200` 原文件，无 `Content-Encoding` | 相同 | 一致 |
| `gzip_variant_selected` | `/gz/plain.txt` + `Accept-Encoding: gzip` | `200` `.gz` 字节，`Content-Encoding: gzip`，`Vary: Accept-Encoding` | 相同 | 一致；ETag 编码策略差异见下 |
| `gzip_q_zero_falls_back_plain` | `Accept-Encoding: gzip;q=0` | 回退原文件 | 相同 | 一致；显式 `q=0` 优先于通配 |
| `gzip_with_range` | gzip + `Range: bytes=0-3` | `206 Content-Range: bytes 0-3/<gzlen>`，`Content-Encoding: gzip`，范围作用于压缩表示字节 | 相同 | 一致：Range 作用于最终选中的表示 |
| `gzip_with_unsatisfiable_range` | gzip + `Range: bytes=100-` | `416 Content-Range: bytes */<gzlen>`，带 `Content-Encoding: gzip` 与 `Vary` | 相同 | 一致；错误体格式不同 |
| `spa_existing_asset` | `/spa/assets/app.js` | `200` 资源 | 相同 | 一致 |
| `spa_history_fallback` | `/spa/users/42`（无扩展名） | `200` 回退 `index.html` | 相同 | 一致 |
| `alias_bare_prefix_divergence` | `GET /alias`（裸前缀） | 标准 `location /alias/` 不匹配裸前缀；测试配置显式 `location = /alias` → `301 /alias/` | `200` 直接返回站点根 index | **有意差异**：Galax `alias` 路由 `/alias/**` 对裸前缀与带斜杠统一映射到站点根，无额外跳转；需跳转可在路由层显式处理或使用前端约定 |
| `spa_missing_asset_divergence` | `/spa/missing.js`（带浏览器脚本典型 `Accept: */*`） | `try_files` 默认 `200` 返回 `index.html` | `404` | **有意差异（安全加固）**：Galax SPA 回退仅覆盖无扩展名末段或 `Accept` **显式**含 `text/html`/`application/xhtml+xml` 的请求；`*/*`、`text/*`、`text/css,*/*;q=0.1` 等通配/非 HTML Accept 不触发回退，避免缺失 `.js` 被 200 HTML 污染浏览器/代理缓存 |
| `multi_range_divergence` | `Range: bytes=0-1,4-5` | `206 multipart/byteranges` | `200` 完整内容 | **有意范围限制**：第一版仅支持单区间，多区间按 RFC 允许忽略 Range 返回完整表示；需要多区间可后续实现 multipart 状态机 |
| `encoded_traversal_divergence` | `/alias/%2e%2e/outside/secret.txt` | 解码规范化后 `404` | `400`（全局 URI 守卫拦截） | 双方均拒绝越界访问；Galax 在路由前直接 400，错误码不同但安全结论一致 |
| `symlink_escape_divergence` | `/alias/leak.txt` 符号链接指向站点外文件 | 默认跟随符号链接 `200` 返回外部文件（需 `disable_symlinks on` 才缓解） | `404`，响应不含外部内容 | **有意差异（安全加固）**：Galax 对所有候选路径执行 canonicalize + root 前缀校验，默认阻断符号链接逃逸 |
| `method_allow_header_divergence` | `POST /alias/index.html` 响应头 | `405` 无 `Allow` | `405` 携带 `Allow: GET, HEAD` | **改进**：Galax 按 RFC 9110 声明允许的方法 |

### 其他由端到端测试锁定的行为

| 场景 | 测试断言 |
| :--- | :--- |
| 条件请求 `If-None-Match` / `If-Modified-Since` | 两端使用各自返回的 ETag / Last-Modified 闭环验证 `304`，不匹配返回 `200` 与完整响应体 |
| `If-Range` | 匹配当前 ETag → `206` 部分内容；不匹配（`"stale"`）→ 忽略 Range 返回 `200` 完整内容 |
| 预压缩变体 ETag | Nginx ETag 对应 `.gz` 文件元数据；Galax ETag 追加 `-gzip` 后缀以区分同一资源的不同编码表示，两端各自 `If-None-Match` 闭环均工作 |
| HEAD | 与 GET 同状态/Content-Length/Content-Type，响应体为空 |
| 发布失败可见性 | 控制面写入非法站点 root 后：旧代际路由继续返回 `200`，`/health` 报告 `config_state=failed`、`last_failure.category=static_site_root_not_found` 与脱敏摘要（不含实体 root 路径），`active_generation` 与上一成功代际保持；修复配置后自动收敛为 `applied` 并推进代际 |
| 权限拒绝策略（PermissionDenied） | Galax 统一语义化为 `404`（不区分缺失与权限拒绝），避免路径存在性探测；Nginx 默认对权限错误返回 `403`，属有意的安全加固差异，由单元测试 `permission_denied_is_uniform_404_without_path_leak` 锁定 |

## 3. 不参与 Nginx 直接差分的 Galax 扩展

以下能力在 Nginx 中需要额外模块/配置组合，语义矩阵以独立单元与端到端测试覆盖：

- `precompressed: ["br", "gzip"]` 的 Brotli 预压缩（Nginx 需第三方 brotli 模块）与声明顺序协商；
- `spa_fallback` 严格回退策略；
- 自定义 `not_found` 404 页面（等价 Nginx `error_page 404 /404.html`）；
- `cache_control` 前缀规则与自定义 `headers`（Nginx 需 `location` / `add_header` / `expires` 组合）；
- 缺失目录 root 的 Fail-Closed 代际发布与 `/config-status` 可信状态上报（Nginx 启动期配置校验即失败，不涉及热更新代际）。
