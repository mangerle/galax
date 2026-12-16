# Galax 网关全维度压测报告

> 压测日期:2026-07-25 | galax 版本:0.4.0(bench-release 构建,含 D2/D3/D4 性能修复)
> 构建提交:`c809180`(含日志降级、state 快照复用、限流器 parking_lot 三项优化)

本报告汇总四轮压测:① 无插件基线 + 插件开销曲线;② 重型插件 + CPU 火焰图 + 运行时内存;③ 路由匹配规模(1k–1M);④ 1M 路由启动火焰图 + 内存拆解。原始数据见 `tools/bench/results/` 各时间戳子目录。

---

## 测试环境

| 项 | 值 |
|---|---|
| 机器 | 16 核 13th Gen Intel i5-13500H,28 GiB,Ubuntu |
| galax | `bench-release` 构建(LTO + codegen-units=1 + mimalloc),8 工作线程 |
| 上游 | echo-server 双实例(18080/18081),round_robin,keep-alive |
| 压测工具 | wrk 4 线程 / 500 并发 / 10s / 256B body(另注除外) |
| 日志级别 | QPS 测试用 warn,路由测试用 error(避免 404 warn 淹没 I/O),启动分析用 info |

---

## 一、无插件基线

| 路径 | QPS | p50 | p99 |
|---|---|---|---|
| 直连上游 | 637,400 | 0.43ms | 1.52ms |
| 经网关(0 插件) | 201,353 | 2.30ms | 6.66ms |

网关保留率 **31.6%**(201k / 637k),与历史基线(~202k)一致,确认 D2/D3/D4 修复无回退。代理开销主要在 Pingora 的 HTTP 解析 + 上游建连 + 字节流转发。

---

## 二、插件开销

### 2.1 廉价插件数量曲线(Header 插件堆叠)

用 N 个 Header 插件(每个 `append_header` 一次响应头)隔离**每插件调度开销**。路由级插件,无全局插件。

| 插件数 | QPS | p50 | p99 | 相对 0 插件 |
|---|---|---|---|---|
| 0 | 204,890 | 2.28ms | 5.96ms | - |
| 1 | 200,165 | 2.33ms | 6.07ms | −2.3% |
| 2 | 191,450 | 2.44ms | 6.36ms | −6.6% |
| 3 | 189,102 | 2.47ms | 6.39ms | −7.7% |
| 5 | 155,370 | 3.02ms | 7.60ms | **−24.2%** |
| 8 | 151,702 | 3.10ms | 7.80ms | −26.0% |

**拐点在 3→5 插件**。0→3 近似线性平缓(每插件 ~2.5%),到 5 突跳 −24%,p50 从 2.47ms 升到 3.02ms。根因见 [§4.1](#41-8-插件拐点分配压力主导)。

### 2.2 重型插件对比

| 配置 | QPS | p50 | p99 | vs 基线 | 单插件开销 |
|---|---|---|---|---|---|
| 0 插件(基线) | 202,151 | 2.30ms | 6.45ms | - | - |
| 1× Header(廉价) | 195,238 | 2.39ms | 6.31ms | −3.4% | −3.4% |
| 1× RateLimit(共享桶锁竞争) | 189,398 | 2.48ms | 6.36ms | −6.3% | −6.3% |
| 1× Jwt(HMAC-SHA256 验签) | 183,451 | 2.56ms | 6.77ms | **−9.3%** | −9.3% |
| 1× RateLimit + 1× Jwt | 179,899 | 2.63ms | 6.56ms | −11.0% | 叠加亚线性 |

**单插件开销排序**:Jwt(密码学) > RateLimit(锁竞争) > Header(头追加)。RateLimit 共享桶(无 key)是锁竞争最坏情形,D4 的 parking_lot::Mutex 已生效。RL+Jwt 叠加 −11% < 乘性预期 −15%(固定代理开销被分摊)。

### 2.3 插件配额建议

| 场景 | 建议上限 | 依据 |
|---|---|---|
| 全廉价插件(Header/RequestId) | ≤4 | 单个 ~3%,4 个 ~12% 可接受 |
| 含 1 个 RateLimit | 再加 ≤2 廉价 | RL 占 6%,余量给其他 |
| 含 1 个 Jwt | 再加 ≤2 廉价 | Jwt 占 9%,接近 10% 警戒 |
| Jwt + RateLimit 同时 | 尽量不再堆 | 已 11%,再叠加超 15% |

> 多个同类型改写合并为**单插件多 rule**远比多插件实例便宜(Header 插件支持,1 个挂 N 条 rule < N 个 Header 插件)。

---

## 三、配置热更新验证

25s 持续 wrk 负载(4 线程 500 并发)期间执行两次热更新,全程监控错误:

| 时刻 | 操作 | /user1 X-Plugin 头 | /hotreload 状态 | X-Hotreload 头 | wrk 错误 |
|---|---|---|---|---|---|
| t=0 | 初始(1 插件,无 hotreload 路由) | 1 ✓ | 404 ✓ | - | - |
| t=8s | 热更新#1:插件增至 3 + 新增 /hotreload 路由 | 3 ✓ | 200 ✓ | 1 ✓ | 0 |
| t=13s | 热更新#2:清空插件 + 移除 /hotreload 路由 | 0 ✓ | 404 ✓ | - | 0 |

**持续负载 wrk**:164,976 QPS,62.7 MB/s,**无 Socket errors、无 Non-2xx**。
**重载延迟**:文件原子写入到 `网关增量热更新` 完成 ≈ **317ms**(300ms 防抖 + 毫秒级重建)。

热更新功能完全正常:增删路由/插件在持续负载下平滑生效,无连接中断、无错误响应。

---

## 四、CPU 火焰图分析

两份 SVG:`flamegraph-8header.svg`、`flamegraph-ratelimit.svg`。

### 4.1 8 插件拐点:分配压力主导

| 占比 | 函数 | 归类 |
|---|---|---|
| 3.67% | `libc __memmove_avx_unaligned_erms` | 内存拷贝(头字符串) |
| 3.61% | `galax _mi_page_malloc_zero` | mimalloc 分配 |
| 3.47% | `kernel _raw_spin_unlock_irqrestore` | 内核 |
| 3.32% | `galax mi_free` | mimalloc 释放 |
| 2.22% | `galax _mi_page_free_collect` | mimalloc 回收 |
| 1.46% | `bytes::shared_drop` | Bytes 释放 |
| 1.37% | `galax mi_theap_malloc_aligned` | mimalloc 线程堆 |
| 1.23% | `bytes::promotable_even_clone` | Bytes clone |
| 1.07% | `pingora_http::append_header_value` | 头追加本体 |

**mimalloc 相关合计 ~10.5%**,加 memmove 3.67% 与 bytes clone/drop 2.7%,**分配/拷贝类约 17%**。根因:每个 Header 插件 `response_filter` 执行 `append_header(rule.name.clone(), val.clone())`,每插件每请求 clone HeaderName + HeaderValue;叠加 async trait 调用的状态机分配。插件数到 5+ 时 per-plugin 分配让 mimalloc 成 CPU 主导,触发非线性下降。

**结论:5 插件拐点不是调度逻辑瓶颈,是分配压力。** 优化方向:合并同类型插件为单实例多 rule;或让 `append_header` 接受借用(改 pingora API,代价大)。

### 4.2 RateLimit 锁竞争

| 占比 | 函数 | 归类 |
|---|---|---|
| 3.76% | `libc __memmove` | 内存拷贝 |
| **3.55%** | **`RateLimitPlugin::request_filter::{closure#0}`** | **限流器本体(锁+桶)** |
| 3.21% | `mi_free` / `_mi_page_malloc_zero` | mimalloc(各 3.2%) |
| 2.59% | `_mi_page_free_collect` | mimalloc |
| 1.66% | `proxy_1to1 closure` | 代理主循环 |

RateLimit 自身代码 **3.55% self-time**,是清晰可见的独立热点--含 parking_lot Mutex 加锁 + 令牌桶懒补充/扣减。D4(parking_lot)直接作用此路径。mimalloc ~10% 属代理基础底噪。

**两份火焰图均呈"无单一独大热点、成本分散"形态**,说明系统已较好优化,没有单点可消除的实现级瓶颈。

---

## 五、运行时内存占用

RateLimit 共享桶,60s 压测(500 并发)+ 20s 回落,每 2s 采样 RSS:

| 阶段 | RSS | RssAnon | 说明 |
|---|---|---|---|
| 空载基线 | 93.9 MB | 76.0 MB | 进程常驻 |
| 压测峰值(500 并发) | 95.9 MB | 77.9 MB | 仅 +2.0 MB |
| 回落后(停负载 20s) | 94.9 MB | 77.0 MB | mimalloc 保留 arena,未归还 OS(预期) |
| **每连接增量** | **~2 B** | - | 几乎零增长 |

**内存表现优秀**:峰值仅比空载高 2 MB,60s 压测期间 RSS 在 94–96 MB 平稳波动,**无上升趋势,无泄漏**。每连接 ~2 B 说明 per-request/per-connection 状态(GatewayCtx、Bytes、令牌桶)零积累。停负载后 mimalloc 保留 arena 不归还 OS,对长驻进程合理。

---

## 六、路由匹配规模性能

matchit 基数树查找理论 O(路径长度),与路由数无关。测三种结构:
- **分布式(2 层)**:`/{i//1000}/{i}/**`,根扇出随 N/1000 增长
- **扁平(最坏)**:`/route-{i}/**`,全部同级
- **嵌套3层**:`/{a}/{b}/{c}/**`,扇出恒 ~100(仅 1M 测)

命中 = 代理到上游(测匹配+代理);未命中 = 404 短路(测纯匹配 miss)。

| 路由数 | 结构 | 启动 | RSS | 命中 QPS | 命中 p50/p99 | 未命中 QPS | 未命中 p50/p99 |
|---|---|---|---|---|---|---|---|
| 1k | 分布式 | 2.0s | 33 MB | 199,975 | 2.34/6.28ms | 607,311 | 0.66/1.69ms |
| 10k | 分布式 | 2.1s | 68 MB | 199,138 | 2.34/6.33ms | 602,818 | 0.66/1.68ms |
| 100k | 分布式 | 2.0s | 368 MB | 197,493 | 2.34/6.89ms | 601,131 | 0.64/1.66ms |
| 100k | 扁平 | 2.1s | 364 MB | 187,958 | 2.48/6.80ms | 492,903 | 0.80/2.02ms |
| **1M** | 分布式 | **12.1s** | **3178 MB** | **192,473** | 2.41/6.74ms | 490,962 | 0.77/2.05ms |
| **1M** | 嵌套3层 | 12.1s | 3146 MB | 189,296 | 2.46/7.15ms | 501,455 | 0.79/2.05ms |

### 6.1 关键结论

1. **匹配是 O(路径长度),与路由数无关**:命中 QPS 从 1k 到 1M 仅降 4%(199k→192k),p50 全程稳在 2.34–2.46ms。1M 路由匹配一条与 1 条路由几乎同延迟。命中 QPS ~195k 是代理上游的固定开销,匹配本身占比可忽略。
2. **内存线性增长,~3.2 KB/路由**:1k=33MB、10k=68MB、100k=368MB、1M=3.2GB。1M 路由占 3.2 GB RSS。
3. **启动:1M 路由 12.1s**:1k–100k 均 ~2s;1M 跳到 12.1s(99MB YAML 解析 + 100 万次树插入)。
4. **路由结构敏感**:扁平(同级)比分层慢--100k 命中 −5%、未命中 **−18%**。matchit 同级子节点线性扫描,扁平让根挂 10 万兄弟。**应分层组织路由前缀**。
5. **未命中随树变大变慢(缓存效应)**:分布式未命中 100k=601k → 1M=491k(−18%)。1M 树 3.2GB 远超 CPU 缓存,miss 路径 cache miss 增多。但命中不受影响(找到后代理开销主导)。
6. **1M 根扇出 1000 vs 100 几乎无差**:分布式(扇出 1000)192k vs 嵌套3层(扇出 100)189k,差异在噪声内。

### 6.2 实践建议

- 避免同一前缀下大量兄弟路由(`/api/{万个不同id}`),改用分层(`/api/{bucket}/{id}`)。
- 内存预算:每万路由 ~32 MB;1M 路由需 ~3.2 GB。
- 配置变更频率不宜过高:1M 路由每次重建 ~12s 级。

---

## 七、1M 路由启动阶段分析

火焰图 SVG:`flamegraph-startup-1m.svg`。

### 7.1 启动阶段时间线

| 阶段 | 耗时 | 说明 |
|---|---|---|
| `load_config`(第 1 次) | ~3.95s | 读 99MB 文件 + serde_yaml 解析 |
| watcher `load_from_path`(第 2 次) | ~3.59s | **又读 99MB + 解析,建 diff 基线** |
| apply_dynamic 准备 | ~0.18s | - |
| `RouteRegistry::new` + `build_plugin_cache` | ~3.66s | 100 万次 matchit 插入 |
| **合计** | **~11.4s** | |

### 7.2 CPU 热点 Top 12

| 占比 | 线程 | 函数 | 归类 |
|---|---|---|---|
| 10.94% | galax-cfg-watch | `[k] _copy_to_iter` | **watcher 读 99MB 文件** |
| 6.80% | galax-cfg-watch | `__memcmp_avx2_movbe` | watcher 内容去重比对 |
| 6.65% | galax-cfg-watch | `from_utf8` | watcher UTF-8 转换 |
| 5.65% | ConfigStoreServ | `unsafe_libyaml::fetch_plain_scalar` | YAML 扫描 |
| 5.22% | ConfigStoreServ | `unsafe_libyaml::CACHE` | YAML 扫描 |
| 5.15% | ConfigStoreServ | `__memmove` | 解析期拷贝 |
| 4.94% | ConfigStoreServ | `RouteRegistry::new` | matchit 树构建 |
| 4.51% | ConfigStoreServ | `serde_yaml::Loader::next_document` | YAML 加载 |
| 4.01% | ConfigStoreServ | `[k] do_user_addr_fault` | 触碰 3.2GB 新内存缺页 |
| 2.43% | ConfigStoreServ | `yaml_parser_fetch_more_tokens` | YAML 分词 |
| 1.36% | ConfigStoreServ | `matchit::Node::update_child_priority` | 树插入优先级更新 |
| 1.07% | ConfigStoreServ | `build_plugin_cache` | 插件缓存(很快) |

**最大发现:YAML 被解析了两遍,占启动 65%(~7.5s)。**
1. `ConfigStoreService::load_config`(~4s):应用初始配置时解析一次。
2. `FileConfigStore::spawn_watcher` 的初始 `load_from_path`(~3.6s):watcher 为建 diff 基线把同一份文件又读又解析一遍。

火焰图 `galax-cfg-watch` 线程的 `_copy_to_iter`(10.94%)+ `from_utf8`(6.65%)+ `memcmp`(6.80%)即第二次读解析的开销,占 ~24% CPU。matchit 建树 ~3.66s(30%),缺页 ~5%。

### 7.3 内存拆解:为什么 3.2 KB/路由

稳态 RSS 增量实测 ~3.2 KB/路由,拆解:

| 项 | 每路由 | 1M 总量 | 占比 |
|---|---|---|---|
| 路由数据双份(RouteDefinition + Route) | ~960 B | ~960 MB | 30% |
| mimalloc 头/取整/arena 浪费 | ~1.9 KB | ~1.9 GB | 59% |
| matchit 树节点 | ~200 B | ~200 MB | 6% |
| 两个 HashMap 条目+桶 | ~150 B | ~150 MB | 5% |
| **合计** | **~3.2 KB** | **~3.2 GB** | 100% |

**双份存储**:`apply_dynamic` 后 `base_config`(保留全量 `RouteDefinition` 供热更新 diff)与 `RouteRegistry`(1M `Arc<Route>` + matchit 树)**同时常驻**。每条路由数据存两份,~960 B/路由。

**mimalloc 开销**(最大因素):每路由 6–8 个小堆分配(id、uri、path Vec/String、service_name、matchit prefix),mimalloc 按 size class 取整 + 每分配 ~16 B 头 + arena/page 浪费,~1.9 KB/路由。

---

## 八、总结与优化机会

### 性能全景

| 维度 | 结论 |
|---|---|
| 无插件基线 | 201k QPS,保留率 31.6% |
| 廉价插件 | ≤3 舒适(<8%),5+ 退化(>24%),拐点在 3–5 |
| 重型插件 | Jwt −9.3% > RateLimit −6.3% > Header −3.4% |
| 热更新 | 增删路由/插件 317ms 生效,持续负载零错误 |
| 路由匹配 | O(路径长度),1k→1M 命中 QPS 仅 −4%,不退化 |
| 运行时内存 | 空载 94 MB,每连接 ~2 B,无泄漏 |
| 1M 路由启动 | 12.1s;内存 3.2 GB(3.2 KB/路由) |

### 已确认的优化机会(按收益排序)

| 优化点 | 收益 | 类型 |
|---|---|---|
| **watcher 复用 load_config 基线**(消除 YAML 重复解析) | 启动省 ~3.6s(30%) | 启动 |
| **base_config 不留全量 RouteDefinition** | 内存省 ~960 MB(30%) | 内存 |
| **字符串 intern / arena 分配**(uri、service_name 等共享) | 内存省 ~500 MB+ | 内存 |
| matchit 批量构建(预排序一次建树) | 启动省 ~1s(待评估) | 启动 |
| `Option<TimeoutConfig>` 改 `Box`(None 占指针) | 内存省 ~80 MB | 内存 |

### 架构级根因

- **匹配性能不是瓶颈**(O(路径长度),1M 不退化)。
- **启动慢**根因:配置加载阶段 YAML **重复解析**(为热更新 diff 基线付的代价)。
- **内存高**根因:运行时为支持热更新**双份保留路由数据** + 大量小分配的 **mimalloc 开销**(同样为动态配置能力付的代价)。

两者都是"热更新 + 动态配置"架构能力的固有成本,可通过复用基线、去重存储、arena 分配缓解,但难以完全消除。
