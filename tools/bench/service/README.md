# Galax 服务侧压测工具

本目录用于测试 Galax 网关「服务发现 / 负载均衡 / 动态路由 / 服务上下线」子系统的性能与正确性，覆盖大量直连服务、Nacos 大量服务与实例、频繁上下线、长稳压测、故障恢复与 CPU 火焰图。

完整测试结果与结论见 [REPORT.md](./REPORT.md)。

## 目录结构

```
tools/bench/service/
├── README.md                 本文档
├── REPORT.md                 本轮压测完整报告
├── common.py                 进程管理、Nacos OpenAPI 客户端、/proc 采样、wrk 解析、配置生成
├── churn.py                  按目标速率执行的 Nacos 实例上下线驱动
├── scenarios_basic.py        直连路由、Static 服务、LB 策略、Nacos 正确性场景
├── scenarios_nacos.py        Nacos 大规模服务/实例、churn、perf、服务增删、故障恢复
├── scenarios_extra.py        长稳压测与细粒度 CPU 采样
├── scenarios_config.py       配置中心（File/Nacos）大配置热更新、故障恢复与火焰图
├── scenarios_config_extra.py 配置中心补充源（MySQL 轮询 / etcd Watch）
├── scenarios_sources.py      主动健康检查、Eureka 轮询源、DNS 周期解析
├── run_bench.py              统一入口
├── upstream/                 多端口回显上游（0.0.0.0:18080-18084，供回环多 IP 实例复用）
└── results/<时间戳>/         每次运行的 summary.json、日志、perf 产物与火焰图
```

## 前置依赖

- 已编译的网关二进制：`target/bench-release/galax`
  ```bash
  cargo build --profile bench-release --package galax
  ```
- 多端口回显上游（与 `galax-bench` 共用 `echo-server`）：
  ```bash
  (cd tools/bench/echo-server && cargo build --release)
  ```
- 本机 Nacos 2.4.3 发行包（默认路径 `/home/wangle/.cache/galax-bench-nacos/server/nacos`，如需修改调整 `common.py` 中 `NACOS_HOME` / `NACOS_JAVA_HOME`），并要求 OpenJDK 8 可用。
- 系统工具：`wrk`、`perf`（火焰图可选，需 `perf_event_paranoid <= 1` 或免密 sudo）。
- Python 3 与 `requests`、`pyyaml`。

## 运行方式

```bash
cd tools/bench/service

# 按场景运行
python3 run_bench.py --scenario direct       # 直连路由 1k/10k/50k
python3 run_bench.py --scenario static       # Static 1000 服务 × 10 实例
python3 run_bench.py --scenario lb           # 单服务 1000 实例 × 6 种 LB 策略
python3 run_bench.py --scenario correctness  # SingleFlight / 空快照 / 服务增删延迟
python3 run_bench.py --scenario nacos-scale  # 500 服务 × 20 实例 + 1k 大服务、churn、perf、故障恢复
python3 run_bench.py --scenario soak         # 60s 长稳 + perf
python3 run_bench.py --scenario config       # 配置中心（File/Nacos）大配置热更新 + 火焰图
python3 run_bench.py --scenario config-mysql # MySQL 轮询配置源（需本机 Docker 与 mysql:8.0 镜像）
python3 run_bench.py --scenario config-etcd  # etcd Watch 配置源（需 etcd 二进制）
python3 run_bench.py --scenario health       # 1000 实例主动健康检查（TCP/HTTP）
python3 run_bench.py --scenario eureka       # Eureka 200 服务 × 10 实例轮询与增删感知
python3 run_bench.py --scenario dns          # DNS 周期解析源基础验证
python3 run_bench.py --scenario all          # 全量顺序执行
```

常用参数：

- `--service-count` / `--instances` / `--big-instances`：Nacos 场景规模（默认 500 / 20 / 1000）。
- `--churn-duration`：每轮上下线持续秒数（默认 10）。
- `--soak-seconds`：长稳场景秒数（默认 60）。
- `--soak-rate`：长稳场景上下线速率（默认 150 ops/s）。
- `--skip-perf` / `--skip-wave` / `--skip-chaos`：跳过对应子阶段。
- `--skip-config-chaos`：跳过 Nacos 配置中心故障恢复子阶段。
- `--results-dir`：指定结果目录。

补充说明：`config-mysql` 会自动启动并销毁临时容器 `galax-bench-mysql`（端口 13308）；`config-etcd` 默认使用 `/home/wangle/.cache/galax-bench-etcd/etcd-v3.5.15/etcd-v3.5.15-linux-amd64`，可用环境变量 `GALAX_BENCH_ETCD_DIR` 覆盖。

脚本会自动启动/停止上游，按需重置并启动 Nacos（使用嵌入式存储与 1GB 堆）；运行结束后不会自动停止 Nacos，需要时可用 `NacosServer.stop()` 或 `nacos/bin/shutdown.sh` 停止。

## 结果说明

每个场景目录保存：

- `summary.json`：结构化指标（启动耗时、RSS、CPU、QPS、延迟、内存序列、正确性结果等）。
- `gateway.log`：网关运行日志。
- `perf_top_self.txt` / `perf_top_children.txt` / `flamegraph.svg`：churn CPU 热点与火焰图。
- `soak_series.json`：长稳压测每秒采样（网关 RSS/CPU/线程/FD 与 Nacos 资源）。
