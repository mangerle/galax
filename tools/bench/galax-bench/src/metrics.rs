//! 硬件指纹采集、Linux 进程 RSS/PSS 定时采样与多轮中位数聚合。

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde::Serialize;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// 测试机硬件与代码版本指纹。
#[derive(Debug, Clone, Serialize)]
pub struct HostInfo {
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub cpu_model: String,
    pub cpu_cores: usize,
    pub mem_total_gb: f64,
    pub git_commit: String,
}

/// 进程内存采样统计结果（单位 MiB）。
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct MemoryStats {
    pub rss_avg_mb: f64,
    pub rss_peak_mb: f64,
    pub pss_avg_mb: f64,
    pub pss_peak_mb: f64,
}

/// 单轮压测完整指标记录。
#[derive(Debug, Clone, Serialize)]
pub struct RoundMetrics {
    pub qps: f64,
    pub requests: u64,
    pub avg_ms: f64,
    pub p50_ms: f64,
    pub p75_ms: f64,
    pub p90_ms: f64,
    pub p99_ms: f64,
    pub p999_ms: f64,
    pub max_ms: f64,
    pub non_2xx: u64,
    pub socket_errors: u64,
    pub rss_avg_mb: f64,
    pub rss_peak_mb: f64,
    pub pss_avg_mb: f64,
    pub pss_peak_mb: f64,
    pub startup_ready_ms: f64,
    pub idle_rss_mb: f64,
    pub idle_pss_mb: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reload_count: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub per_sec_p99_ms: Vec<f64>,
}

/// 采集当前宿主机硬件与 Git 提交指纹。
pub fn collect_host_info(repo_root: &Path) -> HostInfo {
    let cpu_model = fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|text| {
            text.lines()
                .find(|l| l.starts_with("model name"))
                .and_then(|l| l.split_once(':'))
                .map(|(_, v)| v.trim().to_string())
        })
        .unwrap_or_else(|| std::env::consts::ARCH.to_string());

    let mem_total_gb = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            text.lines()
                .find(|l| l.starts_with("MemTotal:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|n| n.parse::<f64>().ok())
                .map(|kb| (kb / (1024.0 * 1024.0) * 100.0).round() / 100.0)
        })
        .unwrap_or(0.0);

    let hostname = fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localhost".to_string());

    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let os = if kernel.is_empty() {
        std::env::consts::OS.to_string()
    } else {
        format!("{} {kernel}", std::env::consts::OS)
    };

    let git_commit = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(repo_root)
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());

    let cpu_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    HostInfo {
        hostname,
        os,
        arch: std::env::consts::ARCH.to_string(),
        cpu_model,
        cpu_cores,
        mem_total_gb,
        git_commit,
    }
}

/// 读取进程 RSS 与 PSS（单位 MiB），优先解析 `/proc/<pid>/smaps_rollup`。
pub fn read_process_memory_mb(pid: u32) -> (f64, f64) {
    let mut rss_kb = 0u64;
    let mut pss_kb = 0u64;
    if let Ok(text) = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Rss:") {
                rss_kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|n| n.parse::<u64>().ok())
                    .unwrap_or(rss_kb);
            } else if let Some(rest) = line.strip_prefix("Pss:") {
                pss_kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|n| n.parse::<u64>().ok())
                    .unwrap_or(pss_kb);
            }
        }
    } else if let Ok(text) = fs::read_to_string(format!("/proc/{pid}/status")) {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                rss_kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|n| n.parse::<u64>().ok())
                    .unwrap_or(0);
                pss_kb = rss_kb;
                break;
            }
        }
    }
    let to_mb = |kb: u64| ((kb as f64 / 1024.0) * 100.0).round() / 100.0;
    (to_mb(rss_kb), to_mb(pss_kb))
}

/// 异步后台内存采样器句柄。
pub struct MemorySamplerHandle {
    cancel: CancellationToken,
    join: JoinHandle<MemoryStats>,
}

impl MemorySamplerHandle {
    pub fn start(pid: u32, interval: Duration) -> Self {
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let join = tokio::spawn(async move {
            let mut rss_samples = Vec::with_capacity(64);
            let mut pss_samples = Vec::with_capacity(64);
            let mut ticker = tokio::time::interval(interval);
            loop {
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = ticker.tick() => {
                        let (rss, pss) = read_process_memory_mb(pid);
                        if rss > 0.0 {
                            rss_samples.push(rss);
                            pss_samples.push(pss);
                        }
                    }
                }
            }
            if rss_samples.is_empty() {
                let (rss, pss) = read_process_memory_mb(pid);
                return MemoryStats {
                    rss_avg_mb: rss,
                    rss_peak_mb: rss,
                    pss_avg_mb: pss,
                    pss_peak_mb: pss,
                };
            }
            let avg = |vals: &[f64]| {
                ((vals.iter().sum::<f64>() / vals.len() as f64) * 100.0).round() / 100.0
            };
            let peak = |vals: &[f64]| vals.iter().copied().fold(0.0_f64, f64::max);
            MemoryStats {
                rss_avg_mb: avg(&rss_samples),
                rss_peak_mb: peak(&rss_samples),
                pss_avg_mb: avg(&pss_samples),
                pss_peak_mb: peak(&pss_samples),
            }
        });
        Self { cancel, join }
    }

    pub async fn stop(self) -> MemoryStats {
        self.cancel.cancel();
        self.join.await.unwrap_or_default()
    }
}

fn median_f64(mut vals: Vec<f64>) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_by(f64::total_cmp);
    let mid = vals.len() / 2;
    let raw = if vals.len().is_multiple_of(2) {
        (vals[mid - 1] + vals[mid]) / 2.0
    } else {
        vals[mid]
    };
    (raw * 1000.0).round() / 1000.0
}

fn median_u64(mut vals: Vec<u64>) -> u64 {
    if vals.is_empty() {
        return 0;
    }
    vals.sort_unstable();
    vals[vals.len() / 2]
}

/// 对多轮压测结果聚合中位数（错误计数取最大值，保守暴露异常）。
pub fn aggregate_median(rounds: &[RoundMetrics]) -> RoundMetrics {
    if rounds.len() == 1 {
        return rounds[0].clone();
    }
    let reload_count = if rounds.iter().any(|r| r.reload_count.is_some()) {
        Some(median_u64(
            rounds.iter().filter_map(|r| r.reload_count).collect(),
        ))
    } else {
        None
    };
    let per_sec_p99_ms = rounds
        .get(rounds.len() / 2)
        .map(|r| r.per_sec_p99_ms.clone())
        .unwrap_or_default();

    RoundMetrics {
        qps: median_f64(rounds.iter().map(|r| r.qps).collect()),
        requests: median_u64(rounds.iter().map(|r| r.requests).collect()),
        avg_ms: median_f64(rounds.iter().map(|r| r.avg_ms).collect()),
        p50_ms: median_f64(rounds.iter().map(|r| r.p50_ms).collect()),
        p75_ms: median_f64(rounds.iter().map(|r| r.p75_ms).collect()),
        p90_ms: median_f64(rounds.iter().map(|r| r.p90_ms).collect()),
        p99_ms: median_f64(rounds.iter().map(|r| r.p99_ms).collect()),
        p999_ms: median_f64(rounds.iter().map(|r| r.p999_ms).collect()),
        max_ms: median_f64(rounds.iter().map(|r| r.max_ms).collect()),
        non_2xx: rounds.iter().map(|r| r.non_2xx).max().unwrap_or(0),
        socket_errors: rounds.iter().map(|r| r.socket_errors).max().unwrap_or(0),
        rss_avg_mb: median_f64(rounds.iter().map(|r| r.rss_avg_mb).collect()),
        rss_peak_mb: median_f64(rounds.iter().map(|r| r.rss_peak_mb).collect()),
        pss_avg_mb: median_f64(rounds.iter().map(|r| r.pss_avg_mb).collect()),
        pss_peak_mb: median_f64(rounds.iter().map(|r| r.pss_peak_mb).collect()),
        startup_ready_ms: median_f64(rounds.iter().map(|r| r.startup_ready_ms).collect()),
        idle_rss_mb: median_f64(rounds.iter().map(|r| r.idle_rss_mb).collect()),
        idle_pss_mb: median_f64(rounds.iter().map(|r| r.idle_pss_mb).collect()),
        reload_count,
        per_sec_p99_ms,
    }
}
