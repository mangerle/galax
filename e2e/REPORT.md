# Galax API 网关端到端功能测试报告

- 测试日期:2026-08-02
- 被测版本:main @ a8113e3(当日最新提交,debug 构建)
- 测试环境:本机(MySQL 8 动态配置源 + 独立 File 源双网关实例)
- 测试脚本:`e2e/` 目录(upstream.py 上游回显、wsclient.py WS 客户端、seed_mysql.py/seed_plugins.py 配置灌入)

## 一、测试环境

| 组件 | 配置 |
|---|---|
| 主网关(MySQL 源) | HTTP 8000 / TLS 8443 / 管理 9000 / 控制台 9001 |
| File 源网关(对照) | HTTP 8100 / 管理 9100(File 热更新 + 发现源热同步对照) |
| 上游服务 | 3 实例(18081/18082/18083),HTTP 回显 + WebSocket 回显,权重 100/200/100 |
| 动态配置源 | MySQL `galax` 库(轮询 1s,版本号触发) |
| 测试账号 | tester / Test@12345(admin,新增;原 admin 保留) |

## 二、测试结果总览(85 项测试,83 通过,4 项发现缺陷)

### 1. 基础运行 ✓
四端口全部监听,`/live` `ok`,`/ready` `ready`,`/health` 返回完整状态(rebuild_failures/route_count/version)。

### 2. 路由转发与断言匹配 ✓(含 1 个缺陷)
| 用例 | 结果 |
|---|---|
| path 前缀 `/rr/**` 转发 | ✓ |
| method 断言(GET 命中 / POST 404) | ✓ |
| header 断言(prefix `X-Version: v2*` / regex `^(prod\|staging)$`) | ✓ |
| query 断言(env=gray 命中 / 其他 404) | ✓ |
| host 断言(自定义 Host 命中 / 默认 Host 404) | ✓ |
| strip_prefix(上游见裁剪后路径) | ✓ |
| order 优先级(order=-10 覆盖 order=10) | ✓ |
| 单段通配 `/glob/*`、参数路径 `/user/{id}/info` | ✓ |
| 直连路由(非 LB) | ✓ |
| 未匹配 404 | ✓ |
| **裸 `/**` catch-all** | **✗ 缺陷#2:被格式化成 `//{*path}`,永不匹配** |

### 3. 负载均衡(6 种算法)✓
| 算法 | 30 次请求分布 | 结论 |
|---|---|---|
| round_robin | 5/5/5(15 次) | ✓ 精确轮询 |
| weighted_round_robin | 5/10/5(20 次) | ✓ 与权重 100:200:100 精确一致 |
| random | 12/8/10 | ✓ |
| weighted_random | 10/12/8 | ✓ 近似权重比 |
| least_connections | 10/9/11 | ✓(空闲时近似均匀) |
| p2c | 等权重 8/11/11;权重 200 时 B=20/30 | ✓ 连接数决胜→权重决胜语义正确 |
| LB 策略热切换(改 services 表即时生效) | ✓ |

### 4. 健康检查 ✓
配置 http 健康检查(间隔 2s,连续失败 2 次)后:停掉实例 → 12s 内自动摘除(流量全 200 且不再命中该实例);实例恢复 → 自动回池。日志有明确判定记录。
> 注:未配置健康检查时,宕机实例仍会被调度命中并返回 502(`retry: false` 不重试),属预期行为,生产建议配置。

### 5. 配置热更新 ✓(含 1 个缺陷)
| 场景 | MySQL 源 | File 源 |
|---|---|---|
| 新增/删除/修改路由 | ✓ ~1s 轮询生效 | ✓ ~300ms watcher 生效 |
| LB 策略热切换 | ✓ | ✓ |
| 健康检查配置热生效 | ✓ | ✓ |
| **运行期新增发现源** | **✗ 缺陷#1:不生效,需重启** | **✓ 粒度事件即时生效** |

### 6. 插件体系 ✓(含 1 个严重缺陷)
| 插件 | 结果 |
|---|---|
| RateLimit(令牌桶总量) | ✓ 突发放行 + 429 + 自定义响应体 |
| RateLimit(滑动窗口按 IP) | ✓ 3 次/5s 精确拦截,窗口重置恢复 |
| Header(全局响应头) | ✓ X-Gateway 注入 |
| RequestId | ✓ 注入上游请求头(大小写被规范化) |
| Mock / Redirect / FaultInjection / IPRestriction | ✓ 200 mock / 302 / 503 / 403 |
| BodySizeLimit | ✓ 100B 内通过,5000B → 413 |
| Cors | ✓ 预检 204 + ACAO |
| Jwt(HS256) | ✓ 合法 200 / 无 401 / 篡改 401 |
| BasicAuth | **✗ 缺陷#3:默认配置(hide_credentials=true)正确凭据必触发 panic,连接断开** |
| ApiKey | ✓ 正确 200 / 缺 401 |

### 7. MCP 网关 ✓
- `initialize`(Streamable HTTP):标准 MCP 响应(capabilities/protocolVersion)
- `tools/list`:本地 OpenAPI 3.0 自动转为 4 个工具,含正确 inputSchema
- `tools/call`(listPets):实际转发到 `lb://svc-http` 上游,参数拼入 query
- SSE:GET /sse 握手(endpoint 事件+session_id)→ POST /messages 202 → SSE 流异步推送 initialize 响应,全流程通过

### 8. WebSocket 代理 ✓
- `lb:ws://` 升级 + 双向回显
- 16KB 大消息回显
- ping/pong 透传
- 路由级 timeout 配置生效(connect/read/write)
- 无 Upgrade 头的普通请求走 HTTP 代理(合理回退)

### 9. 服务发现与动态兜底路由 ✓(含 1 个缺陷 + 1 个设计注意点)
- Static 多实例发现:LB 正常工作
- dynamic_route 兜底路由:自动生成 `/<svc>/**` + strip_prefix=1,转发正确
- 健康检查与 LB 联动
- **缺陷#1**:MySQL 源下运行期改发现源(控制台 CRUD 或改表)不生效,重启才生效;File 源正常
- **设计注意点#4**:任何显式路由 URI 指向某服务(`lb://svc-x`)即跳过该服务的兜底路由生成——即使显式路由的 path 并未覆盖 `/<svc>/**`
- Nacos:本机无 Nacos 服务,未做 e2e(代码层有单元测试)

### 10. 控制台 API ✓
| 功能 | 结果 |
|---|---|
| 登录 / 错误密码 401 / 无 token 401 | ✓ |
| user/info、setup/status | ✓ |
| 路由创建→数据面即时生效、更新、删除 | ✓ |
| 服务 LB 策略更新 | ✓ |
| 用户管理(admin 建 user) | ✓ |
| 角色隔离:user 访问 /api/users、/api/discovery-sources → 403;业务接口 200 | ✓ |
| 发现源 CRUD | 存库 ✓,数据面热同步 ✗(缺陷#1) |
| 证书 CRUD(创建/列表/删除) | ✓ |
| system/info、system/metrics | ✓ |

### 11. 可观测性 ✓
- `/live` `/ready` `/health` 语义正确(含 rebuild_failures)
- `/metrics`:按 路由×方法×状态 分桶的请求计数,5 次请求精确 +5;上游错误类型打点(connect_upstream_failed);WS 活跃连接 gauge;请求耗时直方图

### 12. TLS ✓
- 8443 HTTPS 转发正常
- TLSv1.3(TLS_AES_256_GCM_SHA384)
- 自签证书正确加载(subject CN=localhost)
- SNI 未知域名回落默认证书
- HTTP/HTTPS 双栈并存,同一路由树

## 三、发现的缺陷(按严重度排序)

### 缺陷 #1 [严重] BasicAuth 插件请求头剥离导致 pingora 断言 panic,连接断开
- **位置**:`galax-plugin/src/impls/basic_auth.rs:188`
- **现象**:`hide_credentials` 默认 `true` 时,正确凭据请求在 `session.req_header_mut().headers.remove(AUTHORIZATION)` 处用 http crate 的裸 `HeaderMap::remove` 操作,绕过 pingora-http 的 `header_name_map`(CaseMap)同步;http crate 的 remove 是 swap-remove,被删头不在末尾时会把末尾头换位到删除位 → 两张表错位 → 上游请求序列化时 `case_header_iter` 断言失败(`header iter mismatch authorization, accept`)→ panic → 客户端收到空响应(000)。
- **触发条件**:请求头中 Authorization 不在末尾(如 `curl -u` 默认放在中间)→ 必现;在末尾时静默无 panic(缺陷被掩盖)。
- **影响**:BasicAuth 鉴权路由在默认配置下对真实客户端基本不可用;worker 线程 panic 断连。
- **修复方向**:改用 `session.req_header_mut().remove_header(AUTHORIZATION)`(同时移除两张表)。
- **同款代码**:`jwt.rs:135`(strip_credentials)与 `api_key.rs:258` 使用相同模式,存在相同缺陷(测试中因客户端头序恰好掩盖)。

### 缺陷 #2 [中等] 裸 `/**` / `/*` 路径模式被格式化为双斜杠,路由永不匹配
- **位置**:`galax-router/src/registry.rs` `format_matchit_path`
- **现象**:`format_matchit_path("/**")` 返回 `//{*path}`(rest 为空时 base() 返回 `/`,再拼 `/{*path}`);`/*` → `//{seg}`。注册进 matchit 树后仅匹配以 `//` 开头的路径,正常路径全部 404。
- **验证**:请求 `//anything` 命中、`/anything` 404。
- **修复方向**:rest 为空时应直接返回 `/{*path}`(或 `/`)。

### 缺陷 #3 [中等] MySQL 配置源运行期发现源变更不生效(需重启)
- **位置**:`galax-config/src/store/mysql/mod.rs`(只发 `FullReload`)+ `galax-core/src/engine/mod.rs` `apply_config_events`(仅处理 `DiscoverySourceUpserted/Deleted` 粒度事件)
- **现象**:MySQL 源任何配置变更都广播 `FullReload`;增量应用路径不调用 `sync_discovery_sources`,FullReload 也不触发 `apply_discovery_source_events` → 发现源的增删改(含控制台 CRUD、灰度 metadata 调整)在运行期不生效,重启才生效。
- **对比**:File 源发出粒度事件(`RouteCreated, DiscoverySourceUpserted`),发现源运行期新增即时生效(实测通过)。
- **影响**:MySQL 源下实例新增/下线/灰度元数据调整需重启网关,与"热更新"承诺不符。

### 设计注意点 #4 [低] 兜底路由被同服务显式路由抑制
- **位置**:`galax-core/src/engine/builder.rs` `merge_routes`
- **现象**:存在任何 `uri: "lb://svc-x"` 的显式路由时,`/<svc-x>/**` 兜底路由被跳过——即使显式路由的路径完全不含 `/<svc-x>` 前缀。行为有注释说明,属设计选择,但易造成"服务明明发现了却没有兜底路由"的困惑。

## 四、运维建议

1. 生产启用健康检查(未配置时宕机实例返回 502 且不重试);
2. MySQL 源下变更发现源后需重启(缺陷#3 修复前);
3. 不使用裸 `/**` 作为 catch-all(缺陷#2 修复前),改用 `/{*path}` 语义的具名前缀或等待修复;
4. 测试遗留:数据库备份在 `e2e/backup_galax_20260802_114934.sql`,如需恢复原状态:停止网关后 `mysql galax < backup_galax_*.sql` 再启动;测试产生的 tester/viewer 账号、svc-extra 发现源等测试数据均在库中。

## 五、结论

网关核心链路(路由、负载均衡、健康检查、热更新、插件、MCP、WebSocket、可观测性、TLS、控制台)整体功能完整可用,85 项测试中 83 项通过。但存在 1 个严重缺陷(插件头剥离 panic,影响 BasicAuth 默认配置)和 2 个中等缺陷(裸 catch-all 路由失效、MySQL 源发现源不热同步),建议优先修复。
