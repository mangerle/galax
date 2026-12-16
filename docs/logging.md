# Galax 日志子系统说明与配置文档

本文档说明 Galax 网关日志子系统的架构、配置项含义与使用方式。配置对应 `configs/gateway.yaml` 的 `log` 段,类型定义见 `galax-config::startup::LogConfig`。

---

## 1. 架构概述

Galax 日志基于 **tracing 生态** 实现,并通过兼容层让现有代码零改动接入:

| 组件 | 作用 |
| :--- | :--- |
| `tracing-subscriber` | 提供格式化输出(`fmt::Layer`)与级别过滤(`EnvFilter`) |
| `tracing-appender` | 提供文件输出与按时间轮转(`RollingFileAppender`) |
| `tracing-log`(`LogTracer`) | 桥接 `log` facade,使 `log::` 宏的事件被 tracing subscriber 捕获 |

**关键特性**:

- **`log::` 宏零改动**:Galax 自身代码与 Pingora 内部均使用 `log::` 宏,经 `LogTracer` 桥接后统一走 tracing subscriber,共用同一套 filter 与输出格式。
- **双通道输出**:文件(默认启用)与终端(默认关闭)可同时开启,通过 `Tee` writer 双写。
- **两阶段初始化**:全局 subscriber 只能安装一次,故启动配置加载期间不发日志;配置加载完成后由 `init_logger` 一次性构建 subscriber,并由 `main` 用 `info!` 补报"已加载网关启动配置文件"。

---

## 2. 配置项总览

`log` 段所有字段均带默认值,省略整个 `log` 段时回落到:文件输出 + `full` 格式 + `info` 级别,终端不输出。

| 字段 | 类型 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- |
| `level` | String(可选) | `None` | 级别过滤器,语法同 `RUST_LOG`,支持 per-module。 |
| `format` | enum | `full` | 输出格式:`full` / `compact` / `pretty` / `json`。 |
| `file` | object | 见下 | 文件输出配置。 |
| `console` | object | 见下 | 终端输出配置。 |
| `timestamp` | object | 见下 | 时间戳配置。 |
| `show_target` | bool | `true` | 是否显示 module path(target)。 |
| `show_thread` | bool | `false` | 是否显示线程名与线程 id。 |
| `ansi` | enum | `auto` | ANSI 颜色:`auto` / `always` / `never`。 |
| `access_log` | object | 见下 | 访问日志配置（含 `enabled` / `format` / `path` / `console` / `query`）。 |

### 2.1 `file`:文件输出

| 字段 | 类型 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- |
| `enabled` | bool | `true` | 是否启用文件输出。 |
| `path` | String | `logs/galax.log` | 日志文件路径。 |
| `rotation` | enum | `daily` | 轮转策略:`never` / `hourly` / `daily`。 |
| `max_files` | usize | `10` | 最多保留的轮转日志文件数量。配置为 `0` 时实际回落为默认值 `30`（非不限制）。 |

**文件命名**:tracing-appender 将路径拆分为 `prefix` + `date` + `suffix`,以 `.` 连接。例如 `logs/galax.log`(`prefix=galax`、`suffix=log`)按天轮转生成 `logs/galax.2026-07-04.log`。

### 2.2 `console`:终端输出

| 字段 | 类型 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- |
| `enabled` | bool | `false` | 是否启用终端输出。开启后与文件双写。 |
| `target` | enum | `stdout` | 终端目标:`stdout` / `stderr`。 |

### 2.3 `timestamp`:时间戳

| 字段 | 类型 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- |
| `enabled` | bool | `true` | 是否输出时间戳。关闭后日志不含时间。 |

> 当前时间戳固定为 tracing-subscriber 默认的 RFC3339 UTC(纳秒精度)。精度与本地时区配置暂未开放,后续如需本地时区展示将统一复用 `jiff`。

### 2.4 `access_log`:访问日志

| 字段 | 类型 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- |
| `enabled` | bool | `true` | 是否启用访问日志。 |
| `format` | enum | `text` | 输出格式:`text` / `json`。 |
| `path` | String | `logs/access.log` | 访问日志文件路径。 |
| `console` | bool | `false` | 是否同时输出访问日志到终端。 |
| `query` | enum | `redacted` | Query 参数记录策略:`full` / `redacted` / `none`。 |

---

## 3. 级别与过滤

`level` 字段语法与 `RUST_LOG` 完全一致,支持 per-module 过滤。**优先级**:

```
log.level(配置文件) > RUST_LOG(环境变量) > 内置默认 "info"
```

- 配置文件中显式写 `level`:以配置为准。
- 配置文件省略 `level`:回落到 `RUST_LOG` 环境变量。
- 两者都未设置:使用内置默认 `"info"`。

示例:`level: "info,nacos_sdk=error,tracing=warn"` 表示全局 INFO,但 `nacos_sdk` 模块只输出 ERROR 及以上,`tracing` 模块只输出 WARN 及以上。

filter 同时作用于文件与终端两个通道,级别过滤统一。

---

## 4. ANSI 颜色规则

为避免文件中混入无意义的 ANSI 转义码,颜色按以下规则处理:

- **`file` 启用时**(无论 `console` 是否开启):**强制关闭颜色**。此时终端输出也无颜色(双通道共用一个 `fmt::Layer`)。
- **仅 `console` 启用**(`file` 关闭):按 `ansi` 配置:
  - `auto`:检测终端,是 TTY 才着色(避免重定向到文件时混入转义码);
  - `always`:总是着色;
  - `never`:从不着色。

---

## 5. 配置示例

### 5.1 默认(仅文件)

```yaml
log:
  level: "info,nacos_sdk=error,tracing=warn"
```

等价于:文件输出到 `logs/galax.log`、按天轮转、`full` 格式、终端不输出。

### 5.2 文件 + 终端双写(开发调试)

```yaml
log:
  level: "debug"
  format: pretty
  file:
    enabled: true
    path: "logs/galax.log"
    rotation: daily
  console:
    enabled: true
    target: stdout
```

终端用 `pretty` 多行格式便于阅读,文件同时记录。注意:此时颜色强制关闭(`file` 启用)。

### 5.3 仅终端(不落盘)

```yaml
log:
  level: "info"
  file:
    enabled: false
  console:
    enabled: true
    target: stderr
    # ansi: auto  # 仅 console 时按配置着色
```

### 5.4 JSON 格式(日志采集)

```yaml
log:
  level: "info"
  format: json
  file:
    path: "logs/galax.json.log"
    rotation: hourly
```

适合接入 ELK / Loki 等日志采集系统。

### 5.5 完整配置(含全部字段)

```yaml
log:
  level: "info,nacos_sdk=error,tracing=warn"
  format: full
  file:
    enabled: true
    path: "logs/galax.log"
    rotation: daily
  console:
    enabled: false
    target: stdout
  timestamp:
    enabled: true
  show_target: true
  show_thread: false
  ansi: auto
```

---

## 6. 约束与限制

| 限制 | 说明 |
| :--- | :--- |
| **不支持按大小轮转** | tracing-appender 仅支持按时间(`never` / `hourly` / `daily`)轮转。 |
| **已支持历史日志自动清理** | 通过 `file.max_files` 配置(默认 10)，轮转或启动时自动剔除最旧日志，防止磁盘满。 |
| **时间戳精度/时区不可配** | 固定 RFC3339 UTC 纳秒;本地时区与精度控制暂未开放。 |
| **双写时颜色统一关闭** | `file` 启用时 `ansi` 强制 `false`(避免文件颜色码)。 |
| **仅 `log.level` 支持热更新** | `log.level` 已支持通过启动配置 watcher 零重启热更新（同时联动 `log::set_max_level`）；其余日志输出目标、路径与格式仍为启动期静态配置，修改后需重启网关生效。 |

### 访问日志 Query 脱敏

`log.access_log.query` 控制访问日志中的 Query 参数记录策略：

| 值 | 行为 |
|---|---|
| `full` | 完整记录 Query，仅适合确认不存在敏感参数的受控环境 |
| `redacted` | 默认值；保留参数顺序，对 token、api_key、password、signature 等敏感键值脱敏为 `******` |
| `none` | 只记录路径，不记录 Query |

请求 URI 与 `upstream_uri` 使用同一策略，encoded 参数名会先解码后再匹配敏感键。

---

## 7. 设计说明

### 7.1 为什么用 tracing 而非 env_logger

- `tracing` 已是 Pingora 的间接依赖,引入 `tracing-subscriber` 增量小。
- `tracing-log` 兼容层让现有 `log::` 宏零改动接入,与 Pingora 内部日志统一管控。
- 未来可平滑扩展到结构化日志、链路追踪(OpenTelemetry)。

### 7.2 两阶段初始化

全局 subscriber 只能 `set_global_default` 一次,而日志配置在 `configs/gateway.yaml` 中、需先读配置才能初始化日志。解决方式:

1. **配置加载阶段**:`GatewayConfig::load_from_path` 期间日志系统尚未初始化,不发日志。
2. **日志初始化**:配置加载完成后,`main` 调用 `logging::init_logger(&config.log)` 一次性构建并安装 subscriber(含 `LogTracer` 桥接)。
3. **补报**:subscriber 就绪后,`main` 用 `info!` 输出"已加载网关启动配置文件"。

此后所有 `log::` / `tracing::` 宏(含 Pingora 内部日志)统一走该 subscriber。

### 7.3 代码位置

| 位置 | 职责 |
| :--- | :--- |
| `crates/galax-config/src/startup/models.rs` | `LogConfig` 及子类型定义(配置语义层) |
| `apps/galax/src/logging.rs` | `init_logger`:subscriber 构建、LogTracer 桥接、`set_global_default` |
| `apps/galax/src/lib.rs` | 调用 `init_logger`,补报启动日志 |
