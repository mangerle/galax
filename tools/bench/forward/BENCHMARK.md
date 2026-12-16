# Galax 网关压测指南

本目录提供 galax 网关的完整压测工具链,覆盖三个维度:

| 维度 | 工具 | 回答的问题 |
|---|---|---|
| **QPS 吞吐** | wrk | 网关引入多少吞吐损耗与延迟开销? |
| **CPU 火焰图** | perf + flamegraph | CPU 时间花在哪些函数?瓶颈在哪? |
| **内存占用** | /proc 采样 | 内存量级?per-connection 成本?是否泄漏? |

> 本文档仅描述压测方法与工具使用,**不含性能基线数据**。基线需在目标部署环境(裸机 Linux)上实测后建立,WSL2 上的数据不可靠(见[WSL2 注意事项](#wsl2-环境注意事项))。

## 快速开始

```bash
# 一键全流程(QPS + CPU 火焰图 + 内存),约 6-8 分钟
bash tools/bench/forward/auto-bench.sh

# 或只跑某一维度
bash tools/bench/forward/auto-bench.sh --mode qps   # 仅 QPS 对比
bash tools/bench/forward/auto-bench.sh --mode cpu   # 仅 CPU 火焰图
bash tools/bench/forward/auto-bench.sh --mode mem   # 仅内存占用
```

产物保存至 `tools/bench/results/<时间戳>/`,详见[自动化脚本](#自动化脚本-auto-benchsh)。

## 目录结构

```
tools/bench/
├── echo-server/              高性能 echo 上游(超轻量,零拷贝响应)
├── forward/                  转发压测脚本、配置与报告
│   ├── BENCHMARK.md          本文档
│   ├── auto-bench.sh         自动化压测脚本(QPS + CPU 火焰图 + 内存)
│   ├── gateway-test.yaml     压测专用静态配置(关 TLS/关动态路由/8 线程/关 info 日志)
│   ├── gateway-test-dynamic.yaml 压测专用动态配置(单路由 + AddResponseHeader 插件)
│   ├── flamegraph.pl         火焰图生成脚本(Brendan Gregg)
│   └── stackcollapse-perf.pl perf 栈折叠脚本
├── mcp/                      MCP 压测脚本与配置
├── package.json              Node.js 压测客户端依赖清单
└── results/<时间戳>/         每次压测的产物(自动生成)
```

## 被测二进制

压测需要两个二进制:**galax 网关**与 **echo-server 上游**。支持两种获取方式,脚本均能识别。

### 方式 A:源码编译(开发/调优场景)

```bash
# galax 网关(LTO + codegen-units=1,约 1-2 分钟)
cargo build --release --package galax
# 产物路径:target/release/galax

# echo-server
( cd tools/bench/echo-server && cargo build --release )
# 产物路径:tools/bench/echo-server/target/release/echo-server
```

脚本默认使用上述两个路径,二进制缺失时自动编译(可用 `--no-build` 跳过)。

### 方式 B:预编译二进制(纯压测/跨机器场景)

将编译好的二进制放置到默认路径,或通过参数指定任意路径:

```bash
# 方式 B-1:放到默认路径,脚本自动识别
cp /path/to/galax target/release/galax
cp /path/to/echo-server tools/bench/echo-server/target/release/echo-server
bash tools/bench/forward/auto-bench.sh --no-build

# 方式 B-2:用参数指定任意路径(脚本跳过编译检查)
bash tools/bench/forward/auto-bench.sh \
  --galax-bin /path/to/galax \
  --echo-bin  /path/to/echo-server \
  --no-build
```

### 调试信息要求(火焰图必需)

CPU 火焰图依赖二进制内的 DWARF 调试信息(`.debug_*` 段)解析函数名。确认:

```bash
objdump -h target/release/galax | grep debug_info   # 应有输出
```

- `cargo build --release` 默认保留调试信息(`strip = true` 只 strip 符号表,DWARF 段仍在)。
- **strip 过符号的二进制仍可压测 QPS/内存**,但火焰图函数名会缺失(显示为十六进制地址)。
- 跨机器拷贝预编译二进制时,确保源机器的编译保留了调试信息。

## 环境准备

### 依赖

```bash
sudo apt install -y wrk                          # HTTP 压测工具
sudo apt install -y linux-tools-common linux-tools-generic  # perf
# flamegraph.pl / stackcollapse-perf.pl 缺失时脚本自动从 GitHub 下载
```

### perf 权限

perf 采样需要 `perf_event_paranoid <= 1`,或通过 sudo 提权:

```bash
# 查看当前值
cat /proc/sys/kernel/perf_event_paranoid    # 默认 2(普通用户不能采样进程)

# 方案 A:调低(重启失效)
sudo sysctl -w kernel.perf_event_paranoid=1

# 方案 B:配置 sudo 免密后,脚本自动用 sudo perf(本仓库的默认方式)
```

脚本启动时会自检:若 paranoid>1 且 sudo 不可免密,直接报错退出。

## 被测架构

```
wrk 客户端 ──HTTP──> galax 网关(:8000) ──HTTP──> echo-server×2(:18080/:18081)
                          │
                          └── metrics(:9000)
```

- **echo-server**:基于 hyper 1.x 的极简上游,响应 body 预分配为静态 `Bytes`,每请求零拷贝切片(`arc` 共享),避免上游本身成为瓶颈。端点 `/64` `/256` `/1k` `/4k` `/64k` `/echo/{n}`。
- **galax 网关**:8 工作线程(pingora),路由 `/user1/{size}` 经 `strip_prefix=1` 转发到上游 `/{size}`,负载均衡 `round_robin` 到两个 echo-server 实例,全局 `AddResponseHeader` 插件注入响应头。
- **配置区别于生产**:`gateway-test.yaml` 关闭 TLS、关闭 dynamic_route 兜底、日志降到 warn(每请求有 2 条 info 日志会拖垮 QPS)、pingora 线程调到 8。

> **启动目录注意**:galax 必须从 `tools/bench/forward/` 目录启动,因为 `dynamic_config.path: "./gateway-test-dynamic.yaml"` 是相对路径,以进程工作目录为基准。脚本已处理;手动启动见[手动操作](#手动操作)。

## QPS 压测

### 原理

用 wrk 以固定并发/线程/时长压测,对比「直连 echo-server」与「经 galax 网关」的 QPS、p50、p99,衡量网关引入的损耗。覆盖多档 body 大小(64B ~ 64k),区分 CPU 密集(小 body)与带宽密集(大 body)场景。

### 方法

```bash
bash tools/bench/forward/auto-bench.sh --mode qps
```

产物 `qps.txt` 形如:

```
body     路径            QPS       p50延迟      p99延迟
64B      直连         <实测>     <实测>       <实测>
64B      经网关       <实测>     <实测>       <实测>
```

关注「经网关/直连」的 QPS 比值,即网关保留的吞吐比例;小 body 看框架开销,大 body 看带宽损耗。

## CPU 火焰图

### 原理

`perf record` 以 99Hz 采样目标进程的调用栈,`--call-graph=dwarf` 用 DWARF 信息展开栈(Rust release 默认无帧指针,不能用 fp 模式)。`perf script` 输出栈,`stackcollapse-perf.pl` 折叠为 `调用链 样本数` 格式,`flamegraph.pl` 生成可交互的 SVG。

> **已知局限**:DWARF 模式下,采样命中内核态(如网络 softirq)时无法展开用户栈,这部分样本在火焰图里只显示进程名(`GalaxGatewayPro`)。内核态占比越高,火焰图里"未知栈"比例越大。这是方法固有限制,不是程序问题。

### 方法

```bash
bash tools/bench/forward/auto-bench.sh --mode cpu
# 产物:
#   flamegraph-<size>b.svg  浏览器打开,鼠标悬停看函数,点击可放大子栈
#   cpu-hotspots.txt        self time Top 30
#   cpu.folded              折叠栈文本(可重新生成 SVG)
#   perf.data               perf 原始数据(可二次分析)
```

WSL 下打开 SVG:`explorer.exe tools/bench/results/<时间戳>/flamegraph-*.svg`,或资源管理器访问 `\\wsl$\...`。

### 看图要点

- 横向宽度 = CPU 占比,从下到上是调用栈。
- 顶层最宽的函数是 self time 热点;用 `perf report --children` 看累积开销定位调用链。
- 关注 `galax_*` 命名的帧是否过宽——过宽说明业务代码有优化空间;若 galax 业务帧很窄而 pingora/tokio/内核帧很宽,说明瓶颈在底层框架或环境,业务层优化收益有限。

### 切换全局分配器(可选对比)

galax 默认用 mimalloc(见 `apps/galax/src/main.rs` 的 `#[global_allocator]`)。如需对比 glibc malloc 等其他分配器,临时注释 `main.rs` 中的全局分配器声明后重新编译:

```rust
// apps/galax/src/main.rs
// #[cfg(not(target_env = "msvc"))]
// #[global_allocator]
// static GLOBAL: MiMalloc = MiMalloc;
```

```bash
cargo build --release --package galax
bash tools/bench/forward/auto-bench.sh --mode qps --no-build   # 对比 QPS
```

测完记得恢复声明并重新编译。

## 内存占用

### 原理

周期性读取 `/proc/<pid>/status` 的 `VmRSS`(常驻物理内存)与 `RssAnon`(匿名页,即实际堆分配),结合 `ss -tn` 的活跃连接数,观察:空载基线 → 压测瞬态(连接建立)→ 压测稳态 → 停止后回落。由此得出 per-connection 内存成本与增长趋势。

### 方法

```bash
bash tools/bench/forward/auto-bench.sh --mode mem
# 产物:memory.txt(采样曲线 + 分析)、memory.csv(便于绘图)
```

### 关注点

- **空载 RSS**:服务启动后无流量时的基线内存。
- **瞬态跳变**:压测开始瞬间连接建立带来的内存增量,除以连接数(下游+上游=并发×2)得 per-connection 成本。
- **稳态是否平稳**:压测期间 RSS 是否持续爬升。若趋于平稳,属正常(mimalloc arena 自适应收敛);若线性增长,可能存在泄漏,需更长压测确认。
- **停止后是否回落**:mimalloc 默认保留 arena 不归还 OS,压测停止后 RSS 不回落属**正常**行为(arena 供后续分配复用,避免反复 brk/mmap)。若内存预算紧张,需结合实际峰值评估。
- **VSZ 与 RSS 的差**:mimalloc 预留大量虚拟 arena(VSZ 可能达数 GB),但只提交少量物理页(RSS 远小于 VSZ),这是正常现象。

> 排查泄漏建议:跑 5 分钟以上长压测,看 RSS 是否最终趋平;或多轮压测看 RSS 增量是否递减(收敛)而非恒定/增长(泄漏)。

## 自动化脚本 (auto-bench.sh)

### 参数

| 参数 | 默认 | 说明 |
|---|---|---|
| `--mode` | all | `qps` / `cpu` / `mem` / `all` |
| `--conc` | 500 | 并发连接数 |
| `--duration` | 30 | 单次压测时长(秒) |
| `--threads` | 4 | wrk 线程数 |
| `--body` | "64 256 1k 4k 64k" | body 大小列表;CPU/内存模块用首个 |
| `--galax-bin` | 默认路径 | galax 二进制路径(指定后跳过编译) |
| `--echo-bin` | 默认路径 | echo-server 二进制路径(指定后跳过编译) |
| `--keep` | 否 | 结束后保留被测进程(便于手动探查) |
| `--no-build` | 否 | 跳过编译检查(假定二进制已就绪) |

### 示例

```bash
# 全流程,1000 并发
bash tools/bench/forward/auto-bench.sh --conc 1000

# 仅 CPU 火焰图,1k body,压 60s
bash tools/bench/forward/auto-bench.sh --mode cpu --body 1k --duration 60

# 使用预编译二进制(跨机器压测)
bash tools/bench/forward/auto-bench.sh --galax-bin /opt/galax --echo-bin /opt/echo-server --no-build

# 仅内存,跑完保留进程以便用 pmap 等深入查看
bash tools/bench/forward/auto-bench.sh --mode mem --keep
```

### 产物(`tools/bench/results/<时间戳>/`)

| 文件 | 内容 |
|---|---|
| `qps.txt` | QPS 对比表(直连 vs 网关,各 body size) |
| `flamegraph-<size>b.svg` | CPU 火焰图(浏览器打开,可交互) |
| `cpu-hotspots.txt` | CPU 热点函数 Top 30 |
| `cpu.folded` | 折叠栈文本(可重新生成 SVG) |
| `memory.txt` / `memory.csv` | 内存采样曲线与分析 |
| `perf.data` | perf 原始数据(root 所有,可二次分析) |
| `galax.log` / `echo-*.log` / `wrk-*.log` | 各服务与压测日志 |

脚本退出时自动清理被测进程(`--keep` 除外),通过 `trap` 保证异常退出也会清理。

## 结果解读

- **QPS 表**:关注「经网关/直连」比值。小 body 受框架 CPU 开销主导,大 body 受带宽限制。
- **火焰图 SVG**:横向宽度 = CPU 占比。顶层最宽为 self 热点;`galax_*` 帧过宽才有业务层优化空间。
- **热点表**:`self` 列定位具体函数;`--children` 视图定位调用链。
- **内存曲线**:看瞬态跳变幅度(连接成本)、稳态是否平稳(泄漏迹象)、停止后是否回落(mimalloc 不回落属正常)。

## WSL2 环境注意事项

> 当前仓库若在 WSL2 上运行压测,数据**仅适合做相对对比与趋势分析**,不能作为性能基线。

两个固有局限:

1. **内核态网络开销大**:WSL2 的 Hyper-V 虚拟网卡(netvsc)+ softirq 会占去可观比例的 CPU,显著掩盖用户态网关的真实效率。这部分不是 galax 代码能优化的。
2. **QPS 波动大**:同样的压测参数,不同时刻 QPS 可能大幅波动,内存分析也受流量波动影响。

**建议**:在裸机 Linux 上建立性能基线。WSL2 数据仅适合做相对对比(如 mimalloc vs glibc、不同代码版本)与趋势分析。

## 手动操作

若需单独执行某步骤(调试或自定义):

```bash
# 0. 准备二进制(二选一)
#    A) 源码编译:
cargo build --release --package galax
( cd tools/bench/echo-server && cargo build --release )
#    B) 预编译二进制:放置到 target/release/galax 与 tools/bench/echo-server/target/release/echo-server

# 1. 启动被测服务(必须从 tools/bench/forward 目录启动 galax)
nohup ./tools/bench/echo-server/target/release/echo-server 18080 >/tmp/echo-18080.log 2>&1 &
nohup ./tools/bench/echo-server/target/release/echo-server 18081 >/tmp/echo-18081.log 2>&1 &
( cd tools/bench/forward && nohup ../../../target/release/galax -c gateway-test.yaml >/tmp/galax.log 2>&1 & )

# 2. QPS 压测
wrk -t4 -c500 -d30s --latency http://127.0.0.1:8000/user1/256

# 3. CPU 火焰图
GALAX_PID=$(pgrep -f "target/release/galax -c gateway-test.yaml")
wrk -t4 -c500 -d30s http://127.0.0.1:8000/user1/256 >/tmp/wrk.log 2>&1 &
sleep 3
sudo perf record -F 99 -p $GALAX_PID -g --call-graph=dwarf -o /tmp/perf.data -- sleep 25
sudo perf script -i /tmp/perf.data | perl tools/bench/forward/stackcollapse-perf.pl > /tmp/folded
perl tools/bench/forward/flamegraph.pl /tmp/folded > /tmp/flamegraph.svg

# 4. 内存采样(单次)
grep "^VmRSS:" /proc/$GALAX_PID/status
```
