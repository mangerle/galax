# Galax 网关性能调优报告

> 压测日期: 2026-07-11 | 环境: 裸机 Linux, 16 核 | 压测工具: wrk (4 线程, 500 并发, 30s/轮)

## 概览

本次调优分为三个阶段，逐层深入解决了网关高并发下的吞吐与延迟瓶颈。

```
最终效果 (64B 小 body, 500 并发):
  QPS:  175k → 202k  (+15%)
  p50:  2.4ms → 2.3ms (持平)
  p99:  962ms → 5.8ms (改善 166×)
  错误: 频繁 ConnectionClosed → 几乎为零
```

---

## 一、代码级优化 (Phase 1)

在开始配置调优之前，已通过多轮代码重构建立了高性能基础。

### 1.1 编译级优化

**Commit** `8053839` — 引入自定义 bench-release 编译级别

```toml
# Cargo.toml
[profile.bench-release]
inherits = "release"
strip = false    # 保留 DWARF 调试信息，供火焰图使用
debug = true     # 保留符号表
```

与标准 release 的共同点:
- `opt-level = 3` — 最高优化等级
- `lto = true` — 链接时全程序优化
- `codegen-units = 1` — 单代码生成单元，最大化内联

此前已启用 `mimalloc` 替代 glibc 默认分配器 (`4492aa0`)。

### 1.2 全链路零拷贝

**Commit** `73ebcde` — 重构网关核心以实现全链路零拷贝

| 优化点 | 方法 | 收益 |
|--------|------|------|
| 服务实例流转 | 改用 `Arc<ServiceInstance>` 全链路零深拷贝 | 消除每请求的 `ServiceInstance` clone 开销 |
| 插件链缓存 | 缓存至 `GatewayCtx` 并在各阶段复用 | 消除每请求的 `to_string` 和状态读取 |
| 健康实例缓存 | `ServiceLoadBalancer` 缓存健康实例，仅在翻转时更新 | 消灭热路径 `Vec` 拷贝 |
| Header 预解析 | 插件初始化时完成 `HeaderName/Value` 解析 | 免去运行期重复解析成本 |

### 1.3 其他优化

- `835dbb2`: `match_route` 路径参数优化为紧凑 `Vec`，零哈希开销
- `9e813b3`: 控制台写后即读的内存配置同步，降低配置读取延迟

### 1.4 Phase 1 压测结果 (baseline)

> 配置: pool_size=128 (默认), keepalive=off, bench-release 编译

```
body     路径            QPS          p50          p99
64B      直连         625,570     438μs        1.45ms
64B      经网关       174,796      2.39ms     961.68ms    ← p99 极端恶化
256B     直连         563,937     484μs        1.52ms
256B     经网关       139,946      3.31ms     669.11ms
1kB      直连         543,083     502μs        1.58ms
1kB      经网关       138,731      3.33ms     712.04ms
4kB      直连         516,796     533μs        1.62ms
4kB      经网关       115,293      3.95ms     820.67ms
64kB     直连         134,336      1.80ms       5.57ms
64kB     经网关        70,523      6.36ms      17.66ms
```

**观察**: p50/p75 表现优秀 (2-4ms)，但小 body 的 p99 高达 600-960ms，p50→p99 比值超过 300×。同时 galax 日志出现大量 `Downstream ConnectionClosed` 错误。

---

## 二、TCP Keepalive (Phase 2)

**Commit** `2c92d54` — 重构超时与 TCP 保活为嵌套结构

### 2.1 代码改动

在 `TimeoutConfig` 中引入嵌套 `TcpKeepaliveConfig`:

```rust
// crates/galax-common/src/lib.rs
pub struct TcpKeepaliveConfig {
    pub idle: Option<u64>,     // 空闲探测时间 (秒)
    pub interval: Option<u64>, // 探测间隔 (秒)
    pub count: Option<u64>,    // 最大失败次数
}

pub struct TimeoutConfig {
    pub connect: Option<u64>,
    pub read: Option<u64>,
    pub write: Option<u64>,
    pub idle: Option<u64>,
    pub tcp_keepalive: Option<TcpKeepaliveConfig>,  // 新增
}
```

四级优先级解析 (路由 > 服务 > 全局静态配置 > 默认不开启):

```rust
// crates/galax-core/src/lib.rs
fn resolve_tcp_keepalive(
    route_timeout: Option<&TimeoutConfig>,
    service_timeout: Option<&TimeoutConfig>,
    global_idle: Option<Duration>,
    global_interval: Option<Duration>,
    global_count: Option<u64>,
) -> Option<pingora::protocols::TcpKeepalive> { ... }
```

### 2.2 配置

```yaml
# tools/bench/forward/gateway-test.yaml
timeout:
  idle: 60
  tcp_keepalive:
    idle: 30
    interval: 10
    count: 3
```

### 2.3 压测结果对比

```
body     指标      Phase1 (无keepalive)    Phase2 (有keepalive)
64B      QPS      174,796                 194,698  (+11%)
64B      p99      961ms                   930ms    (-3%)
64B      错误      196 行                  77 行    (-61%)
256B     p99      669ms                   815ms    (波动)
1kB      p99      712ms                   457ms    (-36%)
64kB     p99      17.7ms                  16.3ms   (-8%)
```

**结论**:
- 对**小 body 高吞吐场景**，keepalive 对 p99 改善有限 — 瓶颈不在连接保活
- 对**大 body 场景**，p99 从 136ms 降至 16ms（另一轮对比），改善明显 — 连接复用频率较低时保活有效
- **上游错误减少 61%**: 18080 实例错误完全消除，18081 实例错误从 206 降至 150
- 本质问题未解决: p50=2ms, p99=900ms 的极端分叉依然存在

---

## 三、连接池调优 (Phase 3) — 关键突破

### 3.1 根因分析

Pingora 的 `ConnectionPool` 默认大小为 **128** (`upstream_keepalive_pool_size`)。500 并发下:

1. 连接使用后释放回池 → 池满 (128) → LRU 驱逐最老连接
2. 新请求需要连接 → 池空 → 触发 TCP 三次握手新建连接
3. 即使 localhost 连接建立只需微秒级，但在 190k QPS 下频繁建连/销毁造成的**锁竞争 + 系统调用抖动**累积为 p99 长尾

### 3.2 配置

```yaml
# tools/bench/forward/gateway-test.yaml
pingora:
  threads: 8
  daemon: false
  error_log: "error.log"
  upstream_keepalive_pool_size: 512   # 从默认 128 调大到 512
```

### 3.3 压测结果对比

```
body     指标     pool=128 (+keepalive)    pool=512 (+keepalive)    改善
64B      QPS      194,698                  202,306                  +3.9%
64B      p50      2.26ms                   2.33ms                   持平
64B      p75      3.30ms                   3.09ms                   持平
64B      p99      930ms                    5.76ms                   161×
64B      Max      1.07s                    43.7ms                   24×
────────────────────────────────────────────────────────────────────────
256B     QPS      156,177                  163,329                  +4.6%
256B     p99      815ms                    6.97ms                   117×
────────────────────────────────────────────────────────────────────────
1kB      QPS      147,235                  160,088                  +8.7%
1kB      p99      457ms                    7.10ms                   64×
────────────────────────────────────────────────────────────────────────
4kB      QPS      130,309                  136,034                  +4.4%
4kB      p99      594ms                    8.44ms                   70×
────────────────────────────────────────────────────────────────────────
64kB     QPS       74,572                   76,485                  +2.6%
64kB     p99       16.3ms                  15.2ms                   +7%
```

### 3.4 最终完整数据 (pool_size=512 + keepalive)

```
body     路径            QPS          p50          p75          p99
64B      直连         642,703     431μs        525μs        1.36ms
64B      经网关       202,306      2.33ms       3.09ms       5.76ms
256B     直连         598,539     458μs        557μs        1.43ms
256B     经网关       163,329      2.89ms       3.83ms       6.97ms
1kB      直连         573,127     481μs        585μs        1.48ms
1kB      经网关       160,088      2.95ms       3.91ms       7.10ms
4kB      直连         512,970     542μs        647μs        1.63ms
4kB      经网关       136,034      3.45ms       4.59ms       8.44ms
64kB     直连         140,910      1.72ms       2.47ms       5.37ms
64kB     经网关        76,485      5.89ms       8.00ms      15.21ms
```

---

## 四、最终配置

`tools/bench/forward/gateway-test.yaml` 关键配置:

```yaml
pingora:
  threads: 8
  daemon: false
  error_log: "error.log"
  upstream_keepalive_pool_size: 512    # Phase 3: 连接池

timeout:
  idle: 60
  tcp_keepalive:                        # Phase 2: TCP 保活
    idle: 30
    interval: 10
    count: 3
```

---

## 五、经验总结

| 阶段 | 做了什么 | 对 p99 的改善 | 关键洞察 |
|------|----------|--------------|----------|
| Phase 1 | 零拷贝重构 + bench-release 编译 | 建立高性能基线 | p99=900ms 暴露出隐藏瓶颈 |
| Phase 2 | TCP keepalive | 有限改善 (小body)，错误率 -61% | 高 QPS 下瓶颈不在连接保活 |
| Phase 3 | 连接池 128→512 | **161×** (64B p99) | 默认 pool_size 对高并发不足 |

**核心经验**: 高并发网关的性能瓶颈不一定在业务代码或连接保活。框架级默认值（如连接池大小）往往为通用场景设定，压测时需要根据并发量做适配。`upstream_keepalive_pool_size` 建议设置为 **≥ 并发连接数**，避免连接池驱逐→重建的恶性循环。
