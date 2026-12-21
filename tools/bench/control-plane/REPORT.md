# Galax 服务侧（服务发现 / 负载均衡 / 动态路由）性能测试报告

> 测试日期：2026-12-17（2026-12-18 追加修复与回归复测，见第九节）
> 被测程序：`target/bench-release/galax`（v1.2.1，LTO + codegen-units=1 + debuginfo）
> 测试工具与本报告所在目录：`tools/bench/service/`

---

## 一、我对本次测试需求的理解

你的核心诉求不是再测一遍「客户端请求 → 网关 → 上游」的全链路吞吐，而是把网关里的**服务运行态子系统**单独拎出来压：

1. **大量直连服务**：不经过服务发现/注册中心，直接通过配置声明大量上游路由或静态服务实例；
2. **Nacos 中大量服务、每服务大量实例**：验证服务列表拉取、懒加载订阅、实例快照维护、动态兜底路由生成在万级实例规模下的内存与 CPU 代价；
3. **实例频繁上下线**：在已有大量订阅的情况下持续制造注册/注销推送，观察网关和 Nacos 的 CPU、内存、请求 QPS 与延迟受到多大影响；
4. 同时把容易漏掉的维度补齐：请求面在变更期间的抖动、服务级上下线（新增/删除服务，不只是实例）、负载均衡策略在大实例数下的选路成本、冷启动 SingleFlight、指标基数膨胀、长稳泄漏、Nacos 故障重启恢复以及正确性边界。

---

## 二、你列的三块之外，我补齐的遗漏项

| 维度 | 为什么要测 | 本次覆盖 |
|---|---|---|
| 变更期间的请求面 QPS / p50 / p99 / 错误率 | 服务变更最终会影响线上流量，只看后台 CPU 不够 | 覆盖：150 ops/s 上下线 + wrk 并发 |
| 服务级增删（而不是实例增删） | 动态兜底路由重建、LB 回收、订阅退订、GC | 覆盖：新增 10 个服务再删除 |
| 动态路由检测延迟 | `run_dynamic_route_loop` 是 30s 轮询，新增服务可能长时间 404 | 覆盖：实测新增/删除检测延迟 |
| 懒加载冷启动与 SingleFlight | 大量服务同时首请求是否打爆 Nacos、冷启动延迟多少 | 覆盖：100 并发首请求 |
| 单服务大实例数 × 不同 LB 策略 | `least_connections` 等算法复杂度随实例数增长 | 覆盖：1000 实例下 6 种策略 |
| 大实例快照重编成本 | 一条实例变更推送会触发全量快照重编 | 覆盖：1000 实例服务 10 ops/s 上下线 |
| 长稳内存趋势与线程/FD 资源 | 频繁上下线是否泄漏、线程池和连接池是否膨胀 | 覆盖：60s 持续 churn + 资源采样 |
| 可观测性指标基数 | 每个动态路由首次命中会绑定请求指标，500/1000 服务下 `/metrics` 是否爆炸 | 覆盖：/metrics 大小、series 数、抓取耗时 |
| Nacos 故障与恢复 | 注册中心挂了数据面还能否服务、恢复后推送链路是否自动恢复 | 覆盖：停 Nacos、请求压测、重启并验证推送 |
| 正确性边界 | 最后一个实例下线后快照是否清空、推送去重是否生效 | 覆盖：并发现一个缺陷（见 §4.1） |
| 主动健康检查 / 被动摘除大规模开销 | 开启健康检查后探针连接数与 CPU | 部分覆盖被动摘除（空快照场景触发）；主动健康检查未单独压测 |
| 多 Nacos 源 / 集群模式 / 鉴权 / TLS 上游 | 生产形态差异 | 未覆盖，列为后续建议 |

---

## 三、测试部署与方法

由于 `docker pull` 拉取 Nacos 镜像在当前网络超时，改用本机已有的 OpenJDK 8 直接运行 **Nacos 2.4.3 官方 standalone 发行包**（嵌入式存储，`CUSTOM_NACOS_MEMORY=-Xms1g -Xmx1g -Xmn512m`），行为与容器部署等价，同时便于用 `/proc` 精确采样 Nacos 进程资源。

- 机器：16 逻辑核，28 GiB 内存，Linux 7.0。
- 网关：`bench-release` 构建，`pingora.threads=8`、`background_threads=2`、`upstream_keepalive_pool_size=512`、`grace_period_seconds=3`；关闭 TLS、访问日志；日志级别 `info,nacos_sdk=error,tracing=warn`（正确性/故障场景单独打开 SDK warn/info）。
- 上游：新增的 `tools/bench/service/upstream`（`galax-bench-upstream`）在 `0.0.0.0` 上同时监听 18080-18084，利用 Linux 回环地址 `127.0.0.2~127.0.0.251` 可复用同一端口，提供最多 1250 个真实可达、零拷贝回显的实例端点。
- Nacos 实例统一使用 `ephemeral=false` 持久化实例（便于通过 HTTP OpenAPI 精确控制上下线），所有实例指向可达回环地址，Nacos 健康检查保持 healthy。
- 压测客户机与被测网关在同一台 16 核机器上：`wrk` 4 线程 / 200 连接；churn 驱动为 Python 多线程 HTTP 客户端；Nacos JVM 自身会占用 1-2 核。因此绝对 QPS 适合横向对比，不等同于生产隔离部署容量。
- 所有场景结果保存在 `tools/bench/service/results/<时间戳>/`，每个场景目录内含 `summary.json`、网关日志、动态配置与 perf 产物。

---

## 四、测试结果

### 4.1 大量直连上游路由

`routes: [{uri: "http://127.0.0.1:18080", predicates.path: ["/r#####/**"], strip_prefix: 1}]`，结果来自 `results/20261217-235142/`：

| 路由数 | 启动到 `/ready` | 常驻 RSS | 命中 QPS | 命中 p50 / p99 | 未命中 QPS | 未命中 p50 / p99 |
|---:|---:|---:|---:|---:|---:|---:|
| 1,000 | 0.056s | 55.66 MB | - | - | - | - |
| 10,000 | 0.105s | 103.47 MB | 188,113 | 0.99ms / 2.85ms | 477,607 | 0.29ms / 1.01ms |
| 50,000 | 0.771s | 264.12 MB | - | - | - | - |

- 内存增量约 4–5 KB/路由（含双份路由定义、匹配树与 mimalloc 元数据），10k 路由命中 QPS 与历史基线一致。
- 8 个网关工作线程在压测中平均占用约 702%（接近 8 核打满），命中请求的错误数为 0，压测期间 FD 约 430。

### 4.2 大量静态直连服务（Static 发现源：1000 服务 × 10 实例 = 10,000 实例）

结果来自 `results/20261217-233842/`：

- 启动到 `/ready`：0.107s；动态兜底路由 1000 条就绪；空载 RSS 71.68 MB。
- 渐进预热（每个服务只发 1 次请求触发懒加载）：

| 已订阅服务数 | 网关 RSS | 预热耗时（16 并发） | 首请求延迟 avg / p50 / max | 网关线程 | `/metrics` 字节 |
|---:|---:|---:|---|---:|---:|
| 0 | 71.68 MB | - | - | 20 | 3.9 KB |
| 100 | 81.42 MB | 0.128s | 10.63 / 8.52 / 44.57 ms | 21 | 157 KB |
| 500 | 110.76 MB | 0.477s | 17.10 / 12.72 / 102.85 ms | 21 | 768 KB |
| 1000 | 125.64 MB | 0.598s | 17.69 / 13.65 / 79.99 ms | 21 | 1.53 MB |

- 100 → 1000 个服务订阅，RSS 增加约 44 MB，约 **49 KB/服务**（每服务 10 实例，并包含首次命中后绑定的路由级指标）。
- `wrk /svc-0500/64`：**190,268 QPS**，p50 0.99ms，p99 3.23ms，无 Socket/非 2xx 错误；网关 CPU 738%（8 线程）。
- 全部 1000 条动态路由被命中一次后，`/metrics` 从 3.9 KB 增长到 **1.53 MB / 17,037 条 series**，抓取耗时 21–31ms（约 **17 条 series、1.53 KB/路由**）。

### 4.3 单服务 1000 实例下的 LB 策略开销

结果来自 `results/20261217-234053/`（Static 源 1 服务 1000 实例，热切换策略通过改动态配置文件触发）：

| LB 策略 | 热切换耗时 | QPS | p50 | p99 | 相对 round_robin |
|---|---:|---:|---:|---:|---:|
| round_robin | 初始 | 162,635 | 1.11ms | 810ms（首轮冷连接池抖动） | - |
| weighted_round_robin | 410ms | 165,915 | 1.13ms | 2.99ms | +2.0% |
| random | 412ms | 161,665 | 1.16ms | 3.06ms | -0.6% |
| least_connections | 410ms | 140,240 | 1.36ms | 3.38ms | **-13.8%** |
| p2c | 412ms | 160,619 | 1.17ms | 3.16ms | -1.2% |
| consistent_hash | 412ms | 184,675 | 1.02ms | 2.67ms | +13.6% |

- 单策略切换耗时约 **410ms**（300ms 文件防抖 + ~110ms 编译/原子切换），热切换本身工作正常。
- `least_connections` 每次选点需要扫描 1000 个节点的 `active_conns`，在 1000 实例下吞吐下降约 14%；实例数继续扩大时成本线性增长，高实例数服务更建议用 `p2c`（O(1) 且本次与 RR 持平）。
- 连续切换 6 次策略后网关 RSS 从 43.6 MB 涨到 114.4 MB，FD 在 1000 实例轮询压测后达到 **3,817**：大量上游实例 + 512 连接池使空闲 keep-alive 连接被保留（直到 idle timeout 后才回落，后续场景实测回落到 34 个 FD）。这说明「大实例数 + 大连接池」会显著放大 FD 与内存占用。

### 4.4 Nacos 大量服务与大量实例（500 服务 × 20 实例 + 1 个 1000 实例大服务 = 11,000 实例）

结果来自 `results/20261217-234227/nacos_500x20/`。

#### 4.4.1 灌入与 Nacos 侧资源

- 11,000 个持久化实例灌入耗时 **13.95s**（7,880 实例/秒，失败 0）。
- Nacos 进程资源：

| 阶段 | RSS | 线程 | FD | CPU |
|---|---:|---:|---:|---:|
| 灌入完成后 | 1,183 MB | 338 | 9,525 | - |
| 网关联动订阅后（501 服务） | 1,238–1,246 MB | ~600 | ~10,700 | 空闲约 128–207%（1.3–2.1 核） |
| 300 ops/s 上下线期间 | 1,256 MB | ~620 | ~11,500 | 约 248% |

Nacos standalone 承载 1.1 万持久化实例时，仅持久化实例健康检查的空闲 CPU 就达到约 1.5–2 核、线程约 600、FD 约 1.07 万；说明「大量实例」的压力并不只在网关，Nacos 服务端本身也是显著资源消耗方。

#### 4.4.2 网关启动与渐进订阅

- 网关启动到 `/ready` 0.053s；501 条 Nacos 动态兜底路由生效耗时 0.514s（动态路由循环通过 `get_services` 分页拉取 + 一次全量构建）。
- 初始 RSS 52.82 MB；每个服务懒加载订阅时从 Nacos 拉取 20 实例并建立 watch：

| 已订阅服务 | 网关 RSS | 较上一档增量 | 线程 | 本批预热耗时 | 首请求延迟 avg / p50 / p99 |
|---:|---:|---:|---:|---:|---:|
| 100 | 82.85 MB | +30.03 MB（含首建连接/SDK 初始化） | 51 | 0.250s | 38.41 / 25.24 / 118.22 ms |
| 250 | 102.72 MB | +19.87 MB（~132 KB/服务） | 53 | 0.559s | 57.28 / 55.57 / 131.44 ms |
| 500 | 121.73 MB | +19.01 MB（~76 KB/服务） | 53 | 1.019s | 62.78 / 63.01 / 108.10 ms |
| 500 + big-svc(1000 实例) | 133.74 MB | +8.01 MB（~8 KB/实例） | 53 | 15ms | 15.13ms / - / 62.95ms |

- 500 个 Nacos 服务订阅约占用 **70 MB**（约 140 KB/服务，含 20 实例 LB、订阅聚合异步任务、SDK 缓存与路由指标）。
- `galax_lb_instance_watch_connected` 与 `galax_discovery_watch_connected` 各 501 条，订阅无丢失。
- 预热首批首请求（100 并发场景见 4.6）平均 ~40–63ms，主要耗在首次 Nacos 拉取实例 + 订阅建立；之后进入热路径不受影响。

#### 4.4.3 稳定态请求 QPS

| 场景 | QPS | p50 | p99 | 网关 CPU（8 线程） | 网关 RSS |
|---|---:|---:|---:|---:|---:|
| 500 服务订阅 + svc-0001（20 实例） | 160,121 | 1.14ms | 3.91ms | 674%（峰值 736%） | 141.6 MB |
| 500 服务订阅 + big-svc（1000 实例） | 146,017 | 1.26ms | 5.04ms | 718% | 146.1 MB |

- 单服务实例从 20 涨到 1000 时 QPS 下降约 8.8%，p99 从 3.91ms 升到 5.04ms，同时 FD 从 ~500 涨到 ~3,800；这既包含选点时更大的节点切片、连接分散到 1000 个后端导致的连接池开销，也叠加了同机 Nacos 健康检查占用 CPU 的影响。

#### 4.4.4 频繁上下线（注册/注销额外实例）对网关与 Nacos 的影响

每个服务保留 20 个健康基线实例；churn 驱动轮流向各服务注册/注销第 21 个实例，确保推送快照始终非空。

| 场景 | 实际速率 / 成功操作 | 操作延迟 avg / p99 | 网关 CPU avg / max | 网关 RSS | Nacos CPU |
|---|---:|---|---:|---:|---:|
| 150 ops/s 仅 churn | 151.6/s，1,536 次，0 失败 | 13.06 / 59.06 ms | 16.6% / 24.2% | 150.0 MB | 228% |
| 300 ops/s 仅 churn | 300.5/s，3,053 次，0 失败 | 9.40 / 42.75 ms | 23.4% / 30.5% | 150.1 MB | 248% |
| 150 ops/s + wrk | 151.0/s，1,812 次，0 失败 | 8.31ms / - | wrk 窗口 649% / 692% | 156.8 MB | 161% |

- 网关侧处理推送的额外 CPU 很小：300 ops/s 下仅平均多耗 ~21% 单核（约 **0.71ms CPU/次更新**，按 20 实例服务计）；主要 CPU 成本在 Nacos 服务端（单核 248%）。
- **叠加线上流量时的影响**（150 ops/s）：
  - QPS：160,121 → **134,867（-15.8%）**
  - p50：1.14ms → 1.32ms（+15.8%）
  - p99：3.91ms → 4.26ms（+9.0%）
  - 0 Socket 错误、0 非 2xx 错误。
- 单大服务（1000 实例）10 ops/s 上下线：网关 CPU 1.94%（空闲）→ 4.93%，折算约 **2.96ms CPU/次更新**，约为 20 实例服务的 3–4 倍。因为每次推送携带全量 1000 实例，SDK 反序列化、映射、指纹比较与 LB 快照重编都随实例数线性增长。该成本模型下，1000 实例服务无法承受高频率实例变更。

#### 4.4.5 服务级增删（动态兜底路由重建）

结果来自同一场景的 `wave` 字段：

| 操作 | 检测/生效耗时 | 过程中网关 CPU | 过程中网关 RSS | 结果 |
|---|---:|---:|---:|---|
| 新增 10 服务（各 2 实例） | **13.075s** | avg 6.07% / max 11.84% | 160–171 MB | 511 条路由，10 服务均 200 |
| 删除 10 服务 | **29.884s** | avg 3.55% / max 13.64% | 167–175 MB | 回到 501 条，LB 已回收 |

- 新增/删除服务依赖 `run_dynamic_route_loop` 的 **30 秒兜底轮询**（Nacos 服务列表变化没有事件唤醒），所以检测延迟在 0–30s 之间随机；本轮实测新增 13.1s、删除 29.9s。新服务在路由生成前请求会 404。
- 501→511 条动态路由重建本身 CPU 开销不高，但两次重建后 RSS 从 ~150 MB 抬升到 177 MB（累计约 27 MB），且删除后未立即回落；60s 长稳场景（4.2 节）证明稳态 churn 下 RSS 基本平稳，这部分更像是路由重建峰值分配后 mimalloc 保留 arena 的结果，但仍建议对频繁服务增删做进一步长稳观察。

#### 4.4.6 Nacos 故障与恢复

同一 500 服务订阅态下执行：

- 停止 Nacos 耗时 1.916s；停机期间 5s `wrk /svc-0001/64`：
  - **QPS 185,096**，p50 0.95ms，p99 2.66ms，仅 3 个 timeout（约 92.5 万请求中），数据面继续使用缓存快照正常服务。
  - 网关 CPU 710%，RSS ~166.6MB；`watch_connected` 仍为 501/501，`watch_reconnects_total` 为 0（Nacos SDK 在内部重连，未关闭上层 watch 通道）。
  - 网关日志出现 Nacos SDK 重连失败/健康检查失败 ERROR 若干（示例日志中提取 8 条 warning/error）；Nacos SDK 在 `nacos_sdk=error` 级别下仍会持续输出重试错误。
- 重启 Nacos 耗时 **6.736s**（数据目录保留）；重启后注册一个额外实例，SDK 本地磁盘缓存文件更新，证明推送链路恢复耗时 **12.031s**；恢复后请求 200，指标仍保持 501/501，无订阅断链。
- 启停期间网关最终优雅停机耗时 3.03s（grace period 3s）。

### 4.5 长稳 60 秒与 CPU 火焰图

结果来自 `results/20261217-234918/soak_200x20/`（200 服务 × 20 实例，150 ops/s 持续 60s，最后 15s 使用 `perf -e cpu-clock -F 499` 采样）：

- 驱动成功操作 9,984 次，0 失败，实际 150.5 ops/s；网关 CPU avg 9.24% / max 15.13%，RSS 90.9→101.4MB，三次均值 96.63→98.02MB（**+1.39MB，60s 内基本平稳，无持续泄漏趋势**）；FD 稳定在 58（churn 结束后回到 34）；线程数在预热/持续推送后维持在 104–125。
- Nacos 进程 CPU avg 111%，RSS 1,272–1,287MB（缓慢波动）。
- CPU 热点（用户态 self time，`perf_top_self.txt` 与 `flamegraph.svg`）：
  - `_mi_page_malloc_zero` 5.81%、`from_utf8` 4.56%、`__memmove_avx_unaligned_erms` 3.73%；
  - Nacos SDK 的 `ServiceInfo` / `ServiceInstance` 反序列化（serde_json）与序列化（序列化用于本地磁盘缓存）、`ServiceInfoEmitter::emit`、`nacos_sdk::...::NacosGrpcService` 请求处理占据大量帧；
  - Galax 自身热点：`send_snapshot_if_changed`（指纹比较、快照等价性判断）、`map_nacos_instance`、字符串格式化/分配、`Vec<ServiceInstance>::clone`。
- 500 服务场景 300 ops/s 的 perf 自耗时 Top：`memmove` 7.76%、`from_utf8` 6.80%、`DashMap<...LoadBalancerRegistry...>::hash_u64` 6.20%、`_mi_page_malloc_zero` 4.77%、`serde_json::skip_to_escape` 4.08%、`Vec<ServiceInstance>::clone` 2.84%、`serde_json` 序列化 2.82%、`format_inner` 2.44%、`send_snapshot_if_changed` 2.38%、`map_nacos_instance` 1.93%，以及 Nacos SDK 磁盘缓存异步文件写入 ~2.0%。

结论：高频推送场景 CPU 主要花在 **Nacos SDK 推送报文解析 + JSON 磁盘缓存序列化写入 + UTF-8 校验/分配**，其次是快照映射与指纹比较；Galax 自己的映射/比较逻辑占比小于 SDK 与内存分配，但仍有优化空间。

### 4.6 正确性与边界

结果来自 `results/20261217-233914/nacos_correctness/`：

1. **冷启动 SingleFlight 正常**：100 个并发请求同时命中未加载的服务，全部 200；首请求延迟 avg 111.58ms / p50 110.38ms / p99 154.42ms；网关日志中「首笔请求命中」与「建立实例变更 watch 监听」各只出现 **1 次**，未出现并发轰炸 Nacos。
2. **最后一个实例下线时旧快照没有被清空（发现缺陷）**：
   - 过程：服务 `empty-svc` 只有 1 个实例 127.0.0.1:18099，预热成功后关闭该上游并从 Nacos 注销实例；Nacos 实例列表变为空。
   - 现象：网关在 2s / 5s / 8s 检查点仍持续向 `127.0.0.1:18099` 发起连接（日志出现 `ConnectRefused`，随后被动健康摘除 15s 并触发 Fail-Open），返回错误状态（本次观测 503）；Nacos SDK 日志记录 `empty or error push: ServiceInfo { ..., hosts: Some([]) }` 并将其丢弃。
   - 根因：`nacos-sdk 0.8.4` 默认 `naming_push_empty_protection = true`，`ServiceInfo::validate()` 要求至少存在一个 `healthy=true && weight>0` 的主机，否则 `ServiceInfoEmitter::process_service_info` 直接 `warn` 并 return false，不通知 Galax 的 `NacosListener`。全量刷新任务 `ServiceInfoUpdateTask` 也走同一个 emitter，因此不会靠周期刷新自愈。这与预期行为「服务无实例时应返回 503 无可用实例」不同，当前实际是长时间保留陈旧实例并不断重试连接，直到被动摘除/超时或出现新实例。
   - 影响：最后一个实例下线、实例全部被禁用到 `enabled=false` 或全部不健康时，网关会保留陈旧快照，持续请求已下线地址，并可能触发被动摘除/Fail-Open 抖动；实例 ID 变更时也可能出现旧地址残留直到下一次有效推送。
3. **服务级上下线检测延迟**：新增服务 `late-svc` 后 20.77s 才生成 `/late-svc/**` 兜底路由；删除服务后 29.92s 才回收路由与 LB。均在 30s 轮询窗口内，但意味着 Nacos 服务级变化无法秒级生效。

---

## 五、关键结论与风险清单

1. **Nacos 大规模实例对网关本身的内存压力可控，对 Nacos 服务端压力更大**：500 服务 × 20 实例 + 1k 大服务场景下，网关心跳/订阅常驻约 +80MB（~140KB/服务、~8KB/实例），而 Nacos standalone 常驻约 1.24GB、约 600 线程、1.07 万 FD、空闲 1.3–2.1 核 CPU（持久化实例健康检查）。生产上应把 Nacos 独立部署并评估持久化/临时实例比例。
2. **频繁上下线对数据面有一定扰动但可控**：150 ops/s 时网关额外 CPU 约 15%（单核百分比），QPS 下降 15.8%，p99 +9%，无错误；300 ops/s 时网关仍只多耗 ~21% 单核，Nacos 先成为瓶颈（248%）。但在 1000 实例大服务上，每次推送全量快照重编约 3ms CPU，高变更频率不可行。
3. **Nacos 空快照保护导致陈旧实例（缺陷，需修复）**：最后实例下线/全不健康时不会清空网关 LB 快照，引起旧地址重试和被动摘除/Fail-Open 抖动。
4. **服务增删依赖 30s 轮询**：服务级扩缩容在动态路由侧最坏延迟 30s；服务频繁增删还会触发全量动态路由重建与约 10MB 级 RSS 峰值留存。
5. **大实例数 + 高并发会放大 FD 与 LB 成本**：1000 实例服务首轮切换策略后 QPS 在 `least_connections` 下下降 14%，p2c/一致性哈希更合适；200 并发下 FD 峰值约 3,808 并保持到空闲超时。
6. **指标基数风险**：动态路由每首次命中生成约 17 条 series / 1.53KB 文本；1000 个动态服务全部被访问后 `/metrics` 1.53MB、抓取 21–31ms。若未来路由数达到万级并全部有流量，Prometheus 抓取与网关内部指标内存都会成为明显负担。
7. **线程池/阻塞任务随 churn 膨胀**：空闲时网关约 20–22 线程，预热/持续 churn 后观测到 100–125 线程并保持在 `spawn_blocking` 相关任务上（样本来自 Nacos 推送触发的快照重编/磁盘缓存写），需要在生产高变更率下关注线程占用。
8. **调度/环境因素**：同机运行 Nacos JVM（空闲 1.3–2.1 核）+ wrk + churn 客户端，会放大 QPS 波动；Nacos 停机期间 QPS 反而从 160k 升到 185k，直接印证了同机 Nacos 后台负载对网关的影响。
9. **Nacos 故障恢复可用但恢复非瞬时**：停 Nacos 后数据面请求由本地缓存继续服务（5s 仅 3 个 timeout），重启约 6.7s，推送链路恢复约 12s；期间 SDK 有重试错误日志。

---

## 六、建议

1. **修复 Nacos 空快照陈旧问题**：在 `build_nacos_client_props` 中评估关闭 `ClientProps::naming_push_empty_protection(false)`，同时在 `NacosListener::event` 区分「显式空列表/全部被过滤」与「错误推送 `instances=None`」：前者应发送空快照清空 LB，后者应忽略，避免把异常 push 误判为空。修复后补一个“最后实例下线→503”集成测试。
2. **降低 Nacos 高频推送成本**：当前热点大量集中在 Nacos SDK 的 protobuf/JSON 反序列化、`ServiceInstance` 序列化到本地磁盘缓存和 `tokio::fs` 写入。若可配置 SDK 关闭/批量磁盘缓存，或对高频变更的服务使用更轻量的 Nacos 客户端实现，将显著降低 churn CPU 与线程占用。
3. **大实例服务优化**：`CompiledBackendSet::compile` 与 `send_snapshot_if_changed` 全量重编/指纹比较可按变更规模做增量或降低触发；至少对 `least_connections` 大实例数给出配置告警，推荐 `p2c`。
4. **缩短服务级发现延迟**：当前依赖 30s 轮询，可考虑订阅 Nacos 服务列表变更、缩短轮询间隔或按需触发；同时评估路由重建后内存峰值。
5. **收敛指标基数**：对自动生成的动态兜底路由，可复用按「服务名」而非每条动态路由 ID 的指标标签，或关闭动态路由上的直方图按路由维度绑定；否则 1000+ 动态服务会把 `/metrics` 与内存推高。
6. **资源参数**：大实例数场景下评估 `upstream_keepalive_pool_size` 与每实例连接数，避免 FD 峰值数千；对 Nacos SDK 推送处理设置并发/批量上限，防止频繁 churn 推高线程数与 CPU。
7. **后续补充测试**：主动健康检查（TCP/HTTP 探测 1000 实例 CPU/FD）、DNS/Eureka 源、多 Nacos 源/命名空间聚合、Nacos 集群 + 鉴权、真实跨机网络与 TLS 上游、服务级高频增删与长稳内存（>10 分钟）、访问日志开启后的叠加影响。

---

## 七、产物与复现

- 复现入口：`tools/bench/service/run_bench.py`（详见同目录 `README.md`）。
- 结果目录：
  - `results/20261217-235142/`：直连路由 1k/10k/50k
  - `results/20261217-233842/`：Static 1000×10 服务
  - `results/20261217-234053/`：1000 实例 6 种 LB 策略
  - `results/20261217-233914/`：Nacos SingleFlight / 空快照 / 服务增删延迟
  - `results/20261217-234227/nacos_500x20/`：Nacos 500×20 + 1k 大服务 churn、perf、服务增删波次、故障恢复；含 `flamegraph.svg`、`perf.data`
  - `results/20261217-234918/soak_200x20/`：60s 长稳序列、perf 火焰图 `flamegraph.svg`
- 测试辅助工具：`tools/bench/service/upstream/`（多端口回显上游，独立 workspace）。
- 说明：本报告未修改 `galax` 生产代码；仅新增压测工具、配置生成脚本与结果产物。

---

## 八、测试局限

- 同机混部：网关、Nacos、上游、wrk、churn 驱动共享 16 核，绝对 QPS/CPU 受同机干扰；相对趋势和瓶颈定位仍有参考价值。
- Nacos 为 standalone 嵌入式存储，未测试集群模式、鉴权、MySQL 持久化。
- 实例端点使用回环多 IP 模拟，网络延迟近似为零；生产跨机 RTT、丢包、TLS 握手会额外放大延迟与连接成本。
- 压测中部分首轮结果存在冷启动抖动（如 round_robin 首轮 p99 810ms、churn 50 ops/s 首采样残留），报告中已标注或采用稳态数据。

---

## 九、修复与回归复测（2026-12-18）

### 9.1 已实施修复

| 编号 | 问题 | 修复内容 | 文件 |
|---|---|---|---|
| F1 | Nacos 空快照被 SDK 丢弃，最后实例下线后网关保留陈旧 LB 实例 | 关闭 `naming_push_empty_protection`；`NacosListener` 区分 `instances=Some([])`/全被过滤（广播空快照清空 LB）与 `instances=None`（异常推送忽略）；新增 3 个回归测试 | `crates/galax-discovery/src/sources/nacos/mod.rs`、`mapping.rs` |
| F2 | 每次 Nacos 推送写本地磁盘缓存，多次 JSON 序列化与文件 IO | 发现与配置 Nacos 客户端统一使用 `CacheKind::None`，仅保留内存缓存（网关未开启磁盘缓存启动恢复） | `crates/galax-discovery/src/sources/nacos/mod.rs`、`crates/galax-config/src/store/nacos/mod.rs` |
| F3 | 推送热路径先深拷贝事件实例表、快照去重克隆全部 `instance_id` | 新增借用映射 `map_nacos_instance_ref` 避免整表克隆；`to_snapshot` 先借用检查唯一性，全唯一时零字符串克隆直接包装 `Arc` | `crates/galax-discovery/src/sources/nacos/mapping.rs`、`core/store.rs` |
| F4 | 服务级增删固定 30 秒才被发现 | 新增启动配置 `dynamic_route_poll_interval_secs`（默认 1 秒，范围 1..=3600，可配置）并校验；动态路由循环无变化时跳过服务并集重建，降低秒级轮询开销；补配置校验与动态路由集成测试 | `crates/galax-config/src/startup/models/mod.rs`、`validation/gateway.rs`、`crates/galax-core/src/control/dynamic_route.rs`、`control_plane.rs`、`apps/galax/src/lib.rs` |
| F5 | File 配置热重载对大配置重复计算内容指纹 | 指纹只计算一次并复用至去重、解析失败记录与广播 | `crates/galax-config/src/store/file/watcher.rs` |
| F6 | 配置中心 Nacos 推送路径未做同类优化 | 同步关闭配置 Nacos SDK 磁盘缓存；补齐配置中心压测脚本（File 与 Nacos 配置源） | `crates/galax-config/src/store/nacos/mod.rs`、`tools/bench/service/scenarios_config.py` |

说明：事件级数据面变更在服务订阅建立后本来就是 Nacos gRPC 推送驱动（毫秒级）；但 **Nacos Rust SDK 0.8 不提供服务列表级推送订阅 API**，服务级增删只能靠轮询 `get_services` 感知，因此将默认兜底轮询从 30 秒缩短到 1 秒并开放配置，而不是虚构一个不存在的事件源。

质量门禁：`cargo fmt --all -- --check`、`cargo check --all-targets`、`cargo clippy --all-targets -- -D warnings`、`cargo test --workspace` 均通过。

### 9.2 回归 1：空快照与服务级增删（`results/20261218-003652/`）

- 100 并发首请求：全部 200，p50 113.18ms、p99 165.29ms，首笔初始化日志各 1 次。
- 唯一实例下线后（2s/5s/8s 检查点）：请求立即返回 **503**，耗时 1.5–3.6ms，网关日志不再出现陈旧实例的 `ConnectRefused`，Nacos SDK 也不再产生 `empty or error push` 警告，确认 F1 生效。
- 服务级增删检测：新增服务 **0.613s** 生效、删除服务 **0.815s** 回收（修复前为 20.77s / 29.92s）。

### 9.3 回归 2：Nacos 500 服务 × 20 实例 + 1000 实例大服务（`results/20261218-004913/`）

- 修复前 churn 对比（同为 20 实例服务）：

| 指标 | 修复前 150 ops/s | 修复后 150 ops/s | 修复前 300 ops/s | 修复后 300 ops/s |
|---|---:|---:|---:|---:|
| 网关 CPU avg | 16.64% | **1.20%** | 23.36% | **4.70%** |
| 网关线程 max | 103–118 | **39** | 107 | **40** |
| 网关 RSS | 150 MB | 136 MB | 150 MB | 136 MB |
| 操作延迟 avg | 13.06ms | 5.55ms | 9.40ms | 15.15ms |
| 失败数 | 0 | 0 | 0 | 0 |

- 60 秒长稳（`results/20261218-004146/soak_200x20/`，200 服务 × 20 实例，150 ops/s）：
  - 网关 CPU 平均 **9.24% → 2.73%**（约 -70%），线程均值 **118.2 → 36.8**，RSS 趋势 +1.39MB → **+0.43MB**（稳态平稳），Nacos CPU 111% → 96.7%。
  - 单大服务 1000 实例 10 ops/s 上下线：网关 CPU 峰值增量由约 2.96ms CPU/次降到 **约 0.43ms CPU/次**（约 7 倍改善）。
  - 上下线叠加 wrk 压力（150 ops/s）：QPS 与安静态处于同一波动区间（重复两轮为 129k–139k，安静态 130k–139k），p99 4.1–4.5ms，0 错误；相比修复前 160k→135k 的明显下降已消除。
- 服务级增删：修复后第 2 次完整运行 `/wave` 在删除服务后 route 回收 1.288s；新增阶段因 Nacos HTTP 注册出现一次 15s 超时重试导致总注册耗时 31.4s，但路由检测本身约 1.0s（前一次修复后运行 0.419s 新增、0.659s 回收），确认 1 秒兜底轮询生效。
- 故障恢复（Nacos 停/启）：停机期间数据面 QPS 167,414、p50 1.04ms、p99 2.84ms，观测服务请求体保持 `old`；重启 7.7s，重启后旧实例切换到新实例并观测到响应体 `new`，推送链路恢复耗时 **24.0s**（受 SDK gRPC 重连退避影响；小规模独立验证为 8.0s）。期间秒级动态路由轮询产生 5 条失败告警，属保留旧集合的容错路径。
- `/metrics` 风险仍在：501 条动态路由全部命中后为 783KB / 8,704 series，抓取约 8–32ms；这是路由级指标标签设计问题，本轮未改动语义。

### 9.4 火焰图与热点分析

本轮重新采集的火焰图（`perf -e cpu-clock -F 499 -g --call-graph dwarf`）：

- Nacos churn：`results/20261218-004913/nacos_500x20/flamegraph.svg`
- 长稳 churn：`results/20261218-004146/soak_200x20/flamegraph.svg`
- File 配置热更新：`results/20261218-004320/config_file_1000r/flamegraph.svg`
- Nacos 配置热更新：`results/20261218-004320/config_nacos_1000r/flamegraph.svg`

分析结论：

1. **Nacos 推送路径**：修复后火焰图前 10 名用户态函数中已无 `serde_json` 序列化（`serialize_str`/f64 格式化）、`tokio::fs` 磁盘缓存写入、`format_inner` 等帧；剩余热点为 `_mi_page_malloc_zero`（约 7.5%–14.7%）、`memmove`、`from_utf8`、`serde_json` 反序列化 `ServiceInstance`（约 3%）、`memcmp`（快照等价比较/字符串比较）、以及少量 `map_nacos_instance`/watch 任务分发。说明 F2/F3 命中瓶颈；剩余主成本是 **Nacos SDK 解析服务端全量实例推送报文** 与分配器压力，属于 SDK 协议/报文层成本，应用层难以再单点消除。
2. **配置热更新路径**：File 与 Nacos 两类火焰图的用户态热点都集中在 `libyaml_rs::scanner` / `yaml_serde::loader`（合计 15%–20%+）、`matchit` 路由树重建、`memmove` 与 mimalloc；未见配置磁盘缓存序列化/写入帧。配置中心主要成本是 **整份 YAML 解析 + 全量路由/插件重建**，而不是传输与缓存。
3. 内核态帧（futex、调度）在低负载 churn 样本中占比高，说明修复后网关有大量时间处于空闲/等待，原本被同步磁盘与序列化占住的 CPU 已释放。

### 9.5 配置中心同构测试结果（`results/20261218-004320/`）

测试配置为 115,168 字节（1000 条路由 + 全局 Header 插件），通过响应头 `X-Config-Seq` 验证每次配置是否生效：

| 配置源 | 初始生效 | 安静态 QPS / p50 / p99 | 热更新耗时 avg / p50 / p99 / max | 更新期间 QPS / p50 / p99 | 错误 |
|---|---:|---|---:|---|---|
| File（12 次更新） | 2.09ms | 161,398 / 1.14ms / 3.20ms | 327.25 / 321.19 / 342.81 / 342.81 ms | 164,162 / 1.12ms / 3.07ms | 0 |
| Nacos（25 次更新） | 1.47ms | 187,471 / 1.00ms / 3.04ms | 128.44 / 135.15 / 163.26 / 163.26 ms | 178,309 / 1.05ms / 2.80ms | 0 |

- File 热更新延迟几乎全部来自 `notify-debouncer-mini` 的 300ms 防抖；扣除防抖后解析+应用约 20–30ms；更新期间对吞吐基本无影响（零错误）。
- Nacos 配置推送端到端约 130ms（含服务端推送、SDK 接收、YAML 解析、路由/插件重建），更新期间 QPS 波动约 -5%，无错误。
- Nacos 配置中心停机期间继续使用已加载配置（响应头保持 `seq=56`），重启 7.7s 后首次发布恢复生效耗时约 7.0s。
- 内存：File 更新窗口 RSS 77.7→92.1MB（峰值 102.9MB）；Nacos 89.6→103.0MB（峰值 111.0MB），主要来自配置/路由重建后的分配器保留。

### 9.6 本轮之后仍待决定或补测的项目

- 指标基数收敛（动态路由每路由约 17 条 series）涉及监控语义，需产品/运维确认按服务聚合还是按路由聚合后再改。
- Nacos SDK 内部全量实例 JSON 解析与推送全量快照模型无法在 Galax 应用层绕过；若需要更低 churn CPU，需要评估更换 SDK、定制协议解码或规避大服务高频全量推送。
- 主动健康检查大规模实例（1000 实例 TCP/HTTP 探针）、DNS/Eureka 多源聚合、Nacos 集群/鉴权/TLS、MySQL/etcd 配置源、真实跨机网络与长于 10 分钟的路由重建内存稳定性仍需补测。

---

## 十、后续补测（2026-12-18 继续）

### 10.1 主动健康检查（1000 实例）

结果：`results/20261218-011206/`。配置 Static 源 1 个服务 1000 个可达实例 + 10 个不可达实例，`interval_secs=2`、`timeout_ms=1000`、`consecutive_failure=3`、`parallel=true`。

| 检查类型 | 失败识别 | 稳定后请求 | 空闲 CPU / RSS / FD | wrk QPS / p50 / p99 | wrk 期间 FD 峰值 |
|---|---|---|---|---|---:|
| TCP | `galax_hc_failures_total=10`，不可达实例全部摘除，预热 50/50 为 200 | 200 | 1.73% / 49.7MB / 51 | 162,350 / 1.15ms / 3.94ms | 3,312 |
| HTTP | `galax_hc_failures_total=10`，预热 50/50 为 200 | 200 | 3.19% / 63.2MB / 60 | 152,325 / 1.20ms / 28.71ms | 3,354 |

结论：`parallel=true` 内置 64 并发上限，1000 实例主动探活的空闲 CPU 增量约为 TCP 1.7% / HTTP 3.2%（单核百分比），内存增加约 15–30 MB；HTTP 探活会抬高请求 p99 尾部，大规模实例建议优先 TCP 或拉长探测间隔。

### 10.2 Eureka 与 DNS 发现源

Eureka（`results/20261218-011306/`，200 服务 × 10 实例 = 2000 实例，1s 刷新，mock 报文 268KB）：

- 10s 内实际拉取 9 次（约 1.1Hz）；空闲 CPU 1.79%、RSS 79.1MB、线程 20、FD 36；
- 200 服务首请求平均 17.28ms；wrk QPS 185,781，p50 1.01ms，p99 3.38ms，0 错误；
- 服务级变更：新增 10 个服务 0.728s 生效，删除 10 个服务 1.041s 回收（新增服务 200，已删除服务 404），符合 1s 刷新周期；
- `/metrics` 320KB / 3,437 series（约 17.2 条/路由）。

DNS（`results/20261218-011349/`，`localhost:18080`，1s 周期解析）：

- 请求 200；空闲 6s CPU 0.36%、RSS 45.1MB、线程 20、FD 31，周期解析开销可忽略。

### 10.3 配置中心补充源（MySQL / etcd）

115,168 字节大配置（1000 条路由 + Header 插件），通过响应头 `X-Config-Seq` 确认生效：

| 配置源 | 初始生效 | 空闲/轮询 CPU | 安静态 QPS / p50 / p99 | 热更新 avg / p50 / p99 / max | 更新期间 QPS / p50 / p99 | 错误 |
|---|---:|---:|---|---:|---|---|
| MySQL（poll 200ms，12 次更新） | 26.95ms | 0.89% | 188,761 / 0.99ms / 12.90ms | 58.21 / 47.87 / 91.56 / 91.56 ms | 184,927 / 1.02ms / 2.54ms | 0 |
| etcd（Watch，25 次更新） | 3.34ms | - | 188,234 / 1.00ms / 2.91ms | 24.40 / 24.31 / 25.45 / 25.45 ms | 181,984 / 1.02ms / 2.77ms | 0 |

- MySQL 结果：`results/20261218-011543/`；空闲轮询 RSS 53.8MB、线程 18、FD 30；更新窗口 RSS 73.8→98.6MB（峰值 106MB）。热更新延迟受 200ms 轮询周期约束，SQL 执行通过 `docker exec` 完成（平均 94ms，未计入网关生效耗时）。测试容器已在结束时销毁。
- etcd 结果：`results/20261218-011630/`；更新窗口 RSS 85.8→96.8MB；etcdctl 进程启动耗时平均 214ms（未计入网关生效耗时）。etcd 进程与数据目录已清理。
- 至此四类配置源（File / Nacos / MySQL / etcd）与四类发现源（Static / Nacos / Eureka / DNS）均完成了实测。

### 10.4 10 分钟高负载长稳（300 ops/s）

结果：`results/20261218-011710/soak_200x20/`。200 服务 × 20 实例，持续 600s，300 ops/s 上下线：

- 驱动完成 190,001 次操作，0 失败，实际 299.99 ops/s；单次操作延迟 avg 14.97ms / p99 77.42ms；
- 网关 CPU avg 3.77% / max 12.5%，线程 avg 41.3 / max 47，FD 空闲 34（churn 期间峰值 62）；
- 网关 RSS：启动后 80.3MB → 90.0MB（前 30s 预热/分配器稳态），此后 10 分钟内首三分位均值 89.91MB → 末三分位 91.44MB，仅 +1.53MB，无持续泄漏趋势；
- Nacos 进程 RSS 由 1242MB 线性升至 1428MB（+186MB），CPU avg 100.5% / max 430%；说明长时间高频写入/推送下，Nacos 服务端（嵌入式存储/推送状态）才是主要内存增长方，生产需按实例变更频率给 Nacos 留余量并优先使用临时实例/集群部署；
- 火焰图：`results/20261218-011710/soak_200x20/flamegraph.svg`。用户态 Top：mimalloc `_mi_page_malloc_zero` 8.33%、`memmove` 7.41%（含 `map_nacos_instance_ref` 与 SDK `ServiceInstance::clone`）、`serde_json` `parse_str` 4.63%；与短时 churn 结论一致，热点集中在 SDK 推送解析、快照映射与分配器。

### 10.5 指标基数问题的建议

现状与实测证据：

- 每条路由首次命中会在 `RouteMetricCache` 懒绑定 `galax_requests_total{route,method,status}` 与 `galax_request_duration_seconds{route,method}`（11 桶 + sum/count），实测约 **17 条 series / 1.53KB 文本 / 路由**；
- 1000 条动态路由全命中：1.53MB / 17,037 series，抓取 21–31ms；500 条动态路由：784KB / 8,704 series，抓取 8–32ms；
- 更严重的是**陈旧 series 不回收**：服务增删波次中命中 10 个临时服务后删除，`/metrics` 仍从 8,554 增至 8,704 series（约 15 条/路由残留），因为这些标签子指标注册在 `GatewayMetrics.registry` 后不会随路由条目销毁；服务名滚动更新会持续累积。

建议方案（按推荐优先级）：

1. **动态兜底路由默认聚合到一个固定 `route` 标签值（如 `dynamic`）**：
   - 显式配置路由保留精确 `route` 标签；`build_dynamic_routes` 生成的路由共享同一个 `RouteMetricCache`（或 `RouteMetricCache` 内部固化 `metric_route_label`），所有 `/service/**` 兜底流量汇总为固定标签；
   - 500/1000 个动态服务的指标 series 从万级降到常数级（约 17 条），`/metrics` 体积与抓取耗时回到 KB/毫秒级；仍保留动态路由总 QPS、延迟、错误与短路观测；
   - 服务维度排障使用访问日志 / trace 标签或控制台按服务聚合，不进入 Prometheus 高基数标签。
2. **如确需动态服务维度指标，做成显式可选 + 有界基数**：
   - 在 `observability` 下增加配置（例如 `dynamic_route_metrics: aggregate | per_route | off`，默认 `aggregate`）；
   - 选择 `per_route` 时必须配套基数上限/白名单（如只允许 `services` 显式声明的服务或 Top-N 业务服务），超限统一映射 `other`，禁止无界按服务名建标签；
   - 可改为独立低基数指标（仅保留 `galax_dynamic_requests_total` 计数，不挂直方图 11 桶）供按服务观测，避免 17× 放大。
3. **补齐路由/服务移除时的指标清理（无论是否聚合）**：
   - 当前 `prometheus 0.13` 的 `IntCounterVec` / `HistogramVec` 支持 `remove_label_values`，可在动态路由被 GC / 显式路由删除时按记录的 `(method,status)` 标签删除对应子指标；
   - 若采用方案 1 的共享缓存，动态路由不再产生独立 series，清理仅针对显式的少量路由即可，改动更小更安全；
   - 需增加单测/基准断言：增加并命中 1000 条动态路由后 `/metrics` series 数保持有界；删除服务后 series 不残留。
4. **辅助优化**：
   - 动态路由可关闭逐路由 Histogram 或共享固定桶；显式路由保持完整直方图；
   - 对 `/metrics` 编码继续保留 `spawn_blocking`，并结合 Prometheus 抓取侧 `metric_relabel_configs` 仅作为最后兜底（无法减少网关内部构造/内存开销，不能替代网关侧聚合）；
   - 在 `observability_design.md` 中补充「动态路由默认聚合、显式路由可控基数」的标签基数原则。

本轮未直接修改指标语义，建议确认上述默认策略后再实施代码与回归基准。
