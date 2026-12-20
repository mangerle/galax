//! Galax 纯 Rust 一键可复现基准测试套件入口。
//!
//! # 设计原理
//! - 单二进制自包含压测引擎、配置生成器、进程生命周期守卫与报告渲染器，
//!   零 Python / `wrk` / 外部运行时依赖。
//! - 所有受管子进程（上游 `echo-server` 与 `galax`）通过 RAII 守卫管理，
//!   任何异常或退出路径均会确定性终止并回收子进程。

mod config_gen;
mod loadgen;
mod metrics;
mod process;
mod report;

use std::env;
use std::fs::{self, File};
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use tokio_util::sync::CancellationToken;

use crate::config_gen::{
    JWT_SECRET, Scenario, make_hs256_jwt, write_dynamic_yaml, write_gateway_yaml,
};
use crate::loadgen::{LoadConfig, run_load};
use crate::metrics::{
    MemorySamplerHandle, RoundMetrics, aggregate_median, collect_host_info, read_process_memory_mb,
};
use crate::process::{ManagedChild, allocate_cpu_slices, read_health_revision, wait_http_ok};
use crate::report::{BenchParams, BenchmarkSummary, ScenarioReport, write_reports};

/// 命令行解析后的运行选项。
struct CliOptions {
    scenarios: Vec<Scenario>,
    threads: usize,
    connections: usize,
    target_qps: Option<u64>,
    warmup_secs: u64,
    duration_secs: u64,
    repeat: usize,
    route_count: usize,
    reload_interval_ms: u64,
    http_port: u16,
    obs_port: u16,
    upstream_base_port: u16,
    galax_bin: Option<PathBuf>,
    build: bool,
    pin_cpu: bool,
    show_help: bool,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            scenarios: Scenario::ALL.to_vec(),
            threads: 4,
            connections: 200,
            target_qps: None,
            warmup_secs: 5,
            duration_secs: 15,
            repeat: 3,
            route_count: 100_000,
            reload_interval_ms: 3_000,
            http_port: 18_000,
            obs_port: 19_000,
            upstream_base_port: 18_180,
            galax_bin: None,
            build: false,
            pin_cpu: false,
            show_help: false,
        }
    }
}

/// 临时工作目录 RAII 守卫：场景结束时自动清理。
struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn create(prefix: &str) -> Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "galax-bench-{prefix}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir)
            .with_context(|| format!("创建临时配置目录失败: {}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn out_line(msg: &str) {
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "{msg}");
}

fn err_line(msg: &str) {
    let mut stderr = io::stderr().lock();
    let _ = writeln!(stderr, "{msg}");
}

fn print_help() {
    out_line(
        "Galax 纯 Rust 统一基准测试套件\n\n\
用法:\n  galax-bench [选项]\n\n\
选项:\n  \
  --scenarios <列表>          逗号分隔的场景列表，默认全部:\n                              \
                              forward,jwt,ratelimit_allow,ratelimit_reject,routes_scale,hot_reload\n  \
  --threads <数量>            Galax Pingora 工作线程数（默认 4）\n  \
  --connections <数量>        并发 HTTP/1.1 Keep-Alive 连接数（默认 200）\n  \
  --rate <QPS>                启用开环恒定速率压测（不传则为闭环极限吞吐）\n  \
  --warmup <秒>               每场景预热时长（默认 5）\n  \
  --duration <秒>             单轮正式采样时长（默认 15）\n  \
  --repeat <轮次>             每场景重复轮次并取中位数（默认 3）\n  \
  --route-count <数量>        routes_scale 场景的路由条数（默认 100000）\n  \
  --reload-interval-ms <毫秒> hot_reload 场景的原子配置替换周期（默认 3000）\n  \
  --http-port <端口>          Galax HTTP 监听端口（默认 18000）\n  \
  --obs-port <端口>           Galax 可观测性端口（默认 19000）\n  \
  --upstream-base-port <端口> 上游 echo-server 起始端口，占连续 2 个端口（默认 18180）\n  \
  --galax-bin <路径>          指定 galax 可执行文件路径（默认 <repo>/target/release/galax）\n  \
  --build                     压测前自动执行 release 构建 galax 与 echo-server\n  \
  --pin-cpu                   通过 taskset 对网关与上游进行物理核隔离\n  \
  -h, --help                  显示帮助信息",
    );
}

fn parse_cli_args() -> Result<CliOptions> {
    let mut opts = CliOptions::default();
    let args: Vec<String> = env::args().skip(1).collect();
    let mut idx = 0;

    while idx < args.len() {
        let flag = args[idx].as_str();
        let next_val = |i: &mut usize, name: &str| -> Result<String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .with_context(|| format!("参数 {name} 缺少取值"))
        };

        match flag {
            "-h" | "--help" => {
                opts.show_help = true;
                return Ok(opts);
            }
            "--build" => opts.build = true,
            "--pin-cpu" => opts.pin_cpu = true,
            "--scenarios" => {
                let raw = next_val(&mut idx, "--scenarios")?;
                let mut parsed = Vec::new();
                for item in raw.split(',').filter(|s| !s.trim().is_empty()) {
                    parsed.push(Scenario::parse(item)?);
                }
                if parsed.is_empty() {
                    anyhow::bail!("--scenarios 不能为空");
                }
                opts.scenarios = parsed;
            }
            "--threads" => {
                opts.threads = next_val(&mut idx, "--threads")?
                    .parse::<usize>()
                    .context("--threads 必须为正整数")?
                    .max(1);
            }
            "--connections" => {
                opts.connections = next_val(&mut idx, "--connections")?
                    .parse::<usize>()
                    .context("--connections 必须为正整数")?
                    .max(1);
            }
            "--rate" => {
                let v = next_val(&mut idx, "--rate")?
                    .parse::<u64>()
                    .context("--rate 必须为正整数")?;
                opts.target_qps = if v > 0 { Some(v) } else { None };
            }
            "--warmup" => {
                opts.warmup_secs = next_val(&mut idx, "--warmup")?
                    .parse::<u64>()
                    .context("--warmup 必须为非负整数")?;
            }
            "--duration" => {
                opts.duration_secs = next_val(&mut idx, "--duration")?
                    .parse::<u64>()
                    .context("--duration 必须为正整数")?
                    .max(1);
            }
            "--repeat" => {
                opts.repeat = next_val(&mut idx, "--repeat")?
                    .parse::<usize>()
                    .context("--repeat 必须为正整数")?
                    .max(1);
            }
            "--route-count" => {
                opts.route_count = next_val(&mut idx, "--route-count")?
                    .parse::<usize>()
                    .context("--route-count 必须为正整数")?
                    .max(1);
            }
            "--reload-interval-ms" => {
                opts.reload_interval_ms = next_val(&mut idx, "--reload-interval-ms")?
                    .parse::<u64>()
                    .context("--reload-interval-ms 必须为正整数")?
                    .max(100);
            }
            "--http-port" => {
                opts.http_port = next_val(&mut idx, "--http-port")?
                    .parse::<u16>()
                    .context("--http-port 必须为合法端口号")?;
            }
            "--obs-port" => {
                opts.obs_port = next_val(&mut idx, "--obs-port")?
                    .parse::<u16>()
                    .context("--obs-port 必须为合法端口号")?;
            }
            "--upstream-base-port" => {
                opts.upstream_base_port = next_val(&mut idx, "--upstream-base-port")?
                    .parse::<u16>()
                    .context("--upstream-base-port 必须为合法端口号")?;
            }
            "--galax-bin" => {
                opts.galax_bin = Some(PathBuf::from(next_val(&mut idx, "--galax-bin")?));
            }
            other => anyhow::bail!("未知命令行参数: {other}（使用 --help 查看帮助）"),
        }
        idx += 1;
    }

    Ok(opts)
}

/// 定位 Galax 仓库根目录。
fn locate_repo_root() -> Result<PathBuf> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if let Some(root) = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        && root.join("Cargo.toml").exists()
    {
        return Ok(root.to_path_buf());
    }
    let cwd = env::current_dir().context("获取当前工作目录失败")?;
    for ancestor in cwd.ancestors() {
        if ancestor.join("galax-core").is_dir() && ancestor.join("Cargo.toml").exists() {
            return Ok(ancestor.to_path_buf());
        }
    }
    anyhow::bail!("无法定位 Galax 仓库根目录，请在仓库目录下运行")
}

/// 将用户传入的可执行文件路径解析为绝对路径，避免子进程切换 cwd 后找不到文件。
fn resolve_abs_path(path: &Path) -> Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir().context("获取当前目录失败")?.join(path)
    };
    Ok(fs::canonicalize(&joined).unwrap_or(joined))
}

fn ensure_binaries(repo_root: &Path, opts: &CliOptions) -> Result<(PathBuf, PathBuf)> {
    let echo_dir = repo_root.join("tools/bench/echo-server");
    let echo_bin = echo_dir.join("target/release/echo-server");

    let galax_bin = match &opts.galax_bin {
        Some(custom) => resolve_abs_path(custom)?,
        None => repo_root.join("target/release/galax"),
    };

    if opts.build || !echo_bin.exists() {
        out_line("[准备] 正在构建 release 版 echo-server...");
        let status = Command::new("cargo")
            .args(["build", "--release"])
            .current_dir(&echo_dir)
            .status()
            .context("执行 echo-server 构建命令失败")?;
        if !status.success() {
            anyhow::bail!("构建 echo-server 失败，退出码: {status}");
        }
    }

    if opts.build || (!galax_bin.exists() && opts.galax_bin.is_none()) {
        out_line("[准备] 正在构建 release 版 galax...");
        let status = Command::new("cargo")
            .args(["build", "--release", "--bin", "galax"])
            .current_dir(repo_root)
            .status()
            .context("执行 galax 构建命令失败")?;
        if !status.success() {
            anyhow::bail!("构建 galax 失败，退出码: {status}");
        }
    }

    if !galax_bin.exists() {
        anyhow::bail!("找不到 galax 可执行文件: {}", galax_bin.display());
    }
    if !echo_bin.exists() {
        anyhow::bail!("找不到 echo-server 可执行文件: {}", echo_bin.display());
    }

    Ok((galax_bin, echo_bin))
}

/// 生成 `YYYYMMDD-HHMMSS` 格式 UTC 时间戳（零外部日期库依赖）。
fn utc_timestamp_compact() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}{month:02}{day:02}-{hour:02}{min:02}{sec:02}Z")
}

/// Howard Hinnant 算法：将 Unix 天数转换为公历年月日。
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

async fn run_single_scenario(
    scenario: Scenario,
    opts: &CliOptions,
    galax_bin: &Path,
    upstream_ports: &[u16],
    gw_cpu_pin: Option<&str>,
    jwt_token: &str,
) -> Result<ScenarioReport> {
    out_line(&format!(
        "\n==================== 场景: {} ({}) ====================",
        scenario.title(),
        scenario.as_str()
    ));

    let tmp_dir = TempDirGuard::create(scenario.as_str())?;
    let dynamic_path = tmp_dir.path().join("dynamic.yaml");
    let gateway_path = tmp_dir.path().join("gateway.yaml");
    let log_path = tmp_dir.path().join("galax.log");

    let upgrade_sock =
        (scenario == Scenario::HotUpgrade).then(|| tmp_dir.path().join("upgrade.sock"));
    write_dynamic_yaml(&dynamic_path, scenario, upstream_ports, opts.route_count, 0)?;
    write_gateway_yaml(
        &gateway_path,
        opts.http_port,
        opts.obs_port,
        opts.threads,
        &dynamic_path,
        upgrade_sock.as_deref(),
    )?;

    let log_file = File::create(&log_path)
        .with_context(|| format!("创建网关日志文件失败: {}", log_path.display()))?;
    let gw_arg = gateway_path.to_string_lossy().to_string();
    let mut galax = ManagedChild::spawn(
        "galax",
        galax_bin,
        &["-c", gw_arg.as_str()],
        Some(tmp_dir.path()),
        Some(log_file),
        gw_cpu_pin,
    )?;

    let ready_timeout = if scenario == Scenario::RoutesScale {
        Duration::from_secs(60)
    } else {
        Duration::from_secs(20)
    };
    let startup_ready_ms = match wait_http_ok(opts.obs_port, "/ready", ready_timeout).await {
        Ok(ms) => (ms * 100.0).round() / 100.0,
        Err(err) => {
            let log_tail = fs::read_to_string(&log_path).unwrap_or_default();
            anyhow::bail!(
                "场景 [{}] 网关就绪探测失败: {err}\n--- galax.log ---\n{log_tail}",
                scenario.as_str()
            );
        }
    };

    if galax.has_exited() {
        anyhow::bail!("场景 [{}] 网关进程启动后异常退出", scenario.as_str());
    }

    let (idle_rss_mb, idle_pss_mb) = read_process_memory_mb(galax.pid());
    out_line(&format!(
        "  [就绪] 启动耗时 {:.1} ms | 空载 RSS {:.2} MiB / PSS {:.2} MiB",
        startup_ready_ms, idle_rss_mb, idle_pss_mb
    ));

    let target = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), opts.http_port);

    // 预热阶段
    if opts.warmup_secs > 0 {
        out_line(&format!("  [预热] 持续 {} 秒...", opts.warmup_secs));
        let _ = run_load(LoadConfig {
            target,
            scenario,
            connections: opts.connections,
            duration: Duration::from_secs(opts.warmup_secs),
            target_qps: opts.target_qps,
            route_count: opts.route_count,
            jwt_token: Some(jwt_token.to_string()),
            collect_per_sec: false,
        })
        .await?;
    }

    let mut rounds = Vec::with_capacity(opts.repeat);
    let mut reload_seq = 1usize;
    // 持有热升级后的新进程守卫，确保压测结束时由 RAII 确定性清理
    let mut upgraded_children: Vec<ManagedChild> = Vec::new();

    for round_idx in 0..opts.repeat {
        let rev_before = if scenario == Scenario::HotReload {
            read_health_revision(opts.obs_port).await
        } else {
            0
        };

        let sampler = MemorySamplerHandle::start(galax.pid(), Duration::from_millis(250));

        // 热升级场景：压测进行中拉起 `galax -u` 继承监听 FD，并向旧进程发 SIGQUIT 优雅排空
        let upgrade_handle = if scenario == Scenario::HotUpgrade {
            let old_pid = galax.pid();
            let bin = galax_bin.to_path_buf();
            let cfg_arg = gw_arg.clone();
            let cwd = tmp_dir.path().to_path_buf();
            let new_log_path = tmp_dir
                .path()
                .join(format!("galax-upgrade-{round_idx}.log"));
            let pin = gw_cpu_pin.map(ToString::to_string);
            Some(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(800)).await;
                let log_file = File::create(&new_log_path).ok();
                let child = ManagedChild::spawn(
                    "galax-upgraded",
                    &bin,
                    &["-u", "-c", cfg_arg.as_str()],
                    Some(&cwd),
                    log_file,
                    pin.as_deref(),
                )?;
                // 等待新进程完成 FD 继承并就绪后，向旧进程发送 SIGQUIT 触发优雅退场
                tokio::time::sleep(Duration::from_millis(600)).await;
                let _ = Command::new("kill")
                    .args(["-QUIT", &old_pid.to_string()])
                    .status();
                Ok::<ManagedChild, anyhow::Error>(child)
            }))
        } else {
            None
        };

        // 热更新场景：后台定时原子覆盖 dynamic.yaml
        let reload_cancel = CancellationToken::new();
        let reload_handle = if scenario == Scenario::HotReload {
            let cancel = reload_cancel.clone();
            let dyn_path = dynamic_path.clone();
            let ports = upstream_ports.to_vec();
            let route_count = opts.route_count;
            let interval = Duration::from_millis(opts.reload_interval_ms);
            let start_seq = reload_seq;
            Some(tokio::spawn(async move {
                let mut ticker = tokio::time::interval(interval);
                ticker.tick().await;
                let mut seq = start_seq;
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = ticker.tick() => {
                            let _ = write_dynamic_yaml(&dyn_path, Scenario::HotReload, &ports, route_count, seq);
                            seq = seq.saturating_add(1);
                        }
                    }
                }
                seq
            }))
        } else {
            None
        };

        let load_res = run_load(LoadConfig {
            target,
            scenario,
            connections: opts.connections,
            duration: Duration::from_secs(opts.duration_secs),
            target_qps: opts.target_qps,
            route_count: opts.route_count,
            jwt_token: Some(jwt_token.to_string()),
            collect_per_sec: matches!(scenario, Scenario::HotReload | Scenario::HotUpgrade),
        })
        .await?;

        reload_cancel.cancel();
        if let Some(handle) = reload_handle {
            reload_seq = handle.await.unwrap_or(reload_seq);
        }
        if let Some(handle) = upgrade_handle {
            let new_child = handle.await.context("热升级后台任务异常退出")??;
            out_line(&format!(
                "  [热升级] 新进程 PID={} 已接管监听套接字，旧进程 PID={} 已发送 SIGQUIT 优雅排空",
                new_child.pid(),
                galax.pid()
            ));
            let old_child = std::mem::replace(&mut galax, new_child);
            upgraded_children.push(old_child);
        }

        let mem = sampler.stop().await;
        let reload_count = if scenario == Scenario::HotReload {
            let rev_after = read_health_revision(opts.obs_port).await;
            Some(rev_after.saturating_sub(rev_before))
        } else {
            None
        };

        out_line(&format!(
            "  [第 {}/{} 轮] QPS: {:>10.2} | P50: {:>6.3}ms | P99: {:>6.3}ms | P999: {:>6.3}ms | Peak RSS/PSS: {:.2}/{:.2} MiB | SockErr: {} | Non2xx: {}",
            round_idx + 1,
            opts.repeat,
            load_res.qps,
            load_res.p50_ms,
            load_res.p99_ms,
            load_res.p999_ms,
            mem.rss_peak_mb,
            mem.pss_peak_mb,
            load_res.socket_errors,
            load_res.non_2xx
        ));

        rounds.push(RoundMetrics {
            qps: load_res.qps,
            requests: load_res.requests,
            avg_ms: load_res.avg_ms,
            p50_ms: load_res.p50_ms,
            p75_ms: load_res.p75_ms,
            p90_ms: load_res.p90_ms,
            p99_ms: load_res.p99_ms,
            p999_ms: load_res.p999_ms,
            max_ms: load_res.max_ms,
            non_2xx: load_res.non_2xx,
            socket_errors: load_res.socket_errors,
            rss_avg_mb: mem.rss_avg_mb,
            rss_peak_mb: mem.rss_peak_mb,
            pss_avg_mb: mem.pss_avg_mb,
            pss_peak_mb: mem.pss_peak_mb,
            startup_ready_ms,
            idle_rss_mb,
            idle_pss_mb,
            reload_count,
            per_sec_p99_ms: load_res.per_sec_p99_ms,
        });
    }

    drop(upgraded_children);
    let median = aggregate_median(&rounds);
    Ok(ScenarioReport {
        name: scenario.as_str().to_string(),
        title: scenario.title().to_string(),
        median,
        rounds,
    })
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        err_line(&format!("[错误] 压测执行失败: {err:#}"));
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let opts = parse_cli_args()?;
    if opts.show_help {
        print_help();
        return Ok(());
    }

    let repo_root = locate_repo_root()?;
    let (galax_bin, echo_bin) = ensure_binaries(&repo_root, &opts)?;
    let host = collect_host_info(&repo_root);
    let (gw_cpu_pin, up_cpu_pin) = allocate_cpu_slices(host.cpu_cores, opts.threads, opts.pin_cpu);

    out_line(&format!(
        "[环境] {} | {} ({} 核) | {:.2} GiB RAM | commit {}",
        host.os, host.cpu_model, host.cpu_cores, host.mem_total_gb, host.git_commit
    ));
    out_line(&format!("[目标] galax: {}", galax_bin.display()));
    if let (Some(gw), Some(up)) = (&gw_cpu_pin, &up_cpu_pin) {
        out_line(&format!("[绑核] 网关核集: {gw} | 上游核集: {up}"));
    }

    let upstream_ports = [opts.upstream_base_port, opts.upstream_base_port + 1];
    let mut upstreams = Vec::with_capacity(upstream_ports.len());
    for port in upstream_ports {
        let port_str = port.to_string();
        let child = ManagedChild::spawn(
            "echo-server",
            &echo_bin,
            &[port_str.as_str()],
            None,
            None,
            up_cpu_pin.as_deref(),
        )?;
        wait_http_ok(port, "/health", Duration::from_secs(10)).await?;
        upstreams.push(child);
    }
    out_line(&format!(
        "[上游] 2 个 echo-server 已就绪: 127.0.0.1:{} / 127.0.0.1:{}",
        upstream_ports[0], upstream_ports[1]
    ));

    let jwt_token = make_hs256_jwt(JWT_SECRET, 3600)?;
    let mut scenario_reports = Vec::with_capacity(opts.scenarios.len());

    for &scenario in &opts.scenarios {
        let report = run_single_scenario(
            scenario,
            &opts,
            &galax_bin,
            &upstream_ports,
            gw_cpu_pin.as_deref(),
            &jwt_token,
        )
        .await?;
        scenario_reports.push(report);
    }

    // 显式释放上游守卫，确保退出前完成进程回收
    drop(upstreams);

    let reproduce_cmd = env::args().collect::<Vec<String>>().join(" ");
    let summary = BenchmarkSummary {
        timestamp: utc_timestamp_compact(),
        host,
        params: BenchParams {
            threads: opts.threads,
            connections: opts.connections,
            target_qps: opts.target_qps,
            warmup_secs: opts.warmup_secs,
            duration_secs: opts.duration_secs,
            repeat: opts.repeat,
            route_count: opts.route_count,
            reload_interval_ms: opts.reload_interval_ms,
            pin_cpu: opts.pin_cpu,
        },
        reproduce_cmd,
        scenarios: scenario_reports,
    };

    let results_root = repo_root.join("tools/bench/galax-bench/results");
    let paths = write_reports(&results_root, &summary)?;

    out_line("\n==================== 报告已生成 ====================");
    out_line(&format!("  Markdown 报告: {}", paths.md_latest.display()));
    out_line(&format!("  JSON 明细:     {}", paths.json_latest.display()));
    out_line(&format!("  归档 Markdown: {}", paths.md_archive.display()));
    out_line(&format!(
        "  归档 JSON:     {}",
        paths.json_archive.display()
    ));
    Ok(())
}
