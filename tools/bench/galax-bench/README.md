# galax-bench：Galax 纯 Rust 一键可复现基准测试套件

`galax-bench` 是完全基于 Rust 编写的单二进制基准测试工具，内置异步 HTTP/1.1 Keep-Alive 压测引擎、微秒级延迟直方图、场景配置生成器、子进程 RAII 生命周期管理与 Linux RSS/PSS 内存采样器。

**零 Python、零 `wrk`、零外部运行时依赖**，只要本机安装了 Rust/Cargo 即可一键复现全部压测场景。

## 覆盖的核心场景

1. `forward`：纯 HTTP/1.1 反向代理转发（Keep-Alive 复用，2 个 `echo-server` 后端）
2. `jwt`：JWT（HS256）签名校验与凭证隐藏转发
3. `ratelimit_allow`：令牌桶限流（1000 个不同 `X-Api-Key` 轮询放行路径）
4. `ratelimit_reject`：令牌桶限流（429 本地短路极限吞吐）
5. `routes_scale`：大规模路由表（默认 10 万条路由）启动耗时、空载/峰值 RSS & PSS 与随机路由匹配延迟
6. `hot_reload`：持续压测期间周期性原子替换 `dynamic.yaml`，验证零丢包、热更新生效次数与每秒 P99 延迟抖动曲线

## 快速使用

### 1. 快速冒烟验证（秒级完成）

```bash
cargo run --release --manifest-path tools/bench/galax-bench/Cargo.toml -- \
  --galax-bin target/debug/galax \
  --threads 2 --connections 32 --warmup 1 --duration 2 --repeat 1 \
  --route-count 500 --reload-interval-ms 800
```

### 2. 正式 Release 基准测试（闭环极限吞吐，自动构建 Release 二进制）

```bash
cargo run --release --manifest-path tools/bench/galax-bench/Cargo.toml -- \
  --build --pin-cpu --threads 4 --connections 200 --warmup 5 --duration 15 --repeat 3
```

### 3. 开环恒定速率延迟测试（消除 Coordinated Omission）

通过 `--rate <QPS>` 指定恒定发包速率，每个请求的延迟从逻辑计划发送时刻起算，可真实暴露长尾队列抖动：

```bash
cargo run --release --manifest-path tools/bench/galax-bench/Cargo.toml -- \
  --scenarios forward,jwt,hot_reload --rate 50000 --connections 200 --duration 15 --repeat 3
```

## 输出产物

每次运行结束后，会在 `tools/bench/galax-bench/results/` 下生成：

- `results/BENCHMARK.md`：最新中文 Markdown 压测报告（可直接嵌入仓库 README 或官网）
- `results/latest.json`：最新完整机器可读 JSON 指标与宿主机硬件指纹
- `results/<timestamp>/BENCHMARK.md` 与 `summary.json`：按时间归档的历史基线
