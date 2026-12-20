//! 压测结果 JSON 归档与中文 Markdown 报告渲染器。

use std::fmt::Write as FmtWrite;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;

use crate::metrics::{HostInfo, RoundMetrics};

/// 本次压测的运行参数快照。
#[derive(Debug, Clone, Serialize)]
pub struct BenchParams {
    pub threads: usize,
    pub connections: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_qps: Option<u64>,
    pub warmup_secs: u64,
    pub duration_secs: u64,
    pub repeat: usize,
    pub route_count: usize,
    pub reload_interval_ms: u64,
    pub pin_cpu: bool,
}

/// 单个场景的聚合与明细报告。
#[derive(Debug, Clone, Serialize)]
pub struct ScenarioReport {
    pub name: String,
    pub title: String,
    pub median: RoundMetrics,
    pub rounds: Vec<RoundMetrics>,
}

/// 完整基准测试报告顶层结构。
#[derive(Debug, Clone, Serialize)]
pub struct BenchmarkSummary {
    pub timestamp: String,
    pub host: HostInfo,
    pub params: BenchParams,
    pub reproduce_cmd: String,
    pub scenarios: Vec<ScenarioReport>,
}

/// 写出后的报告文件路径集合。
pub struct ReportPaths {
    pub json_archive: PathBuf,
    pub json_latest: PathBuf,
    pub md_archive: PathBuf,
    pub md_latest: PathBuf,
}

/// 将压测结果归档为 JSON 与中文 Markdown 报告。
pub fn write_reports(results_root: &Path, summary: &BenchmarkSummary) -> Result<ReportPaths> {
    let run_dir = results_root.join(&summary.timestamp);
    fs::create_dir_all(&run_dir)
        .with_context(|| format!("创建压测结果目录失败: {}", run_dir.display()))?;

    let json_text = serde_json::to_string_pretty(summary).context("序列化压测 JSON 报告失败")?;
    let md_text = render_markdown(summary);

    let json_archive = run_dir.join("summary.json");
    let json_latest = results_root.join("latest.json");
    let md_archive = run_dir.join("BENCHMARK.md");
    let md_latest = results_root.join("BENCHMARK.md");

    fs::write(&json_archive, &json_text)
        .with_context(|| format!("写入归档 JSON 失败: {}", json_archive.display()))?;
    fs::write(&json_latest, &json_text)
        .with_context(|| format!("写入最新 JSON 失败: {}", json_latest.display()))?;
    fs::write(&md_archive, &md_text)
        .with_context(|| format!("写入归档 Markdown 失败: {}", md_archive.display()))?;
    fs::write(&md_latest, &md_text)
        .with_context(|| format!("写入最新 Markdown 失败: {}", md_latest.display()))?;

    Ok(ReportPaths {
        json_archive,
        json_latest,
        md_archive,
        md_latest,
    })
}

/// 渲染可直接发布的中文 Markdown 压测报告。
pub fn render_markdown(summary: &BenchmarkSummary) -> String {
    let mut out = String::with_capacity(4096);
    let h = &summary.host;
    let p = &summary.params;
    let mode_desc = match p.target_qps {
        Some(qps) => format!("开环恒定速率（{qps} QPS，消除 Coordinated Omission）"),
        None => "闭环极限吞吐（Closed-loop）".to_string(),
    };

    let _ = writeln!(out, "# Galax 统一基准测试报告");
    let _ = writeln!(out);
    let _ = writeln!(out, "## 测试环境与参数");
    let _ = writeln!(out);
    let _ = writeln!(out, "- 生成时间：`{}`", summary.timestamp);
    let _ = writeln!(out, "- 代码提交：`{}`", h.git_commit);
    let _ = writeln!(
        out,
        "- 宿主机：`{}` | `{}` (`{}`)",
        h.hostname, h.os, h.arch
    );
    let _ = writeln!(
        out,
        "- 硬件规格：`{}` ({} 核) | 内存 `{:.2} GiB`",
        h.cpu_model, h.cpu_cores, h.mem_total_gb
    );
    let _ = writeln!(
        out,
        "- 压测参数：Galax 线程 `{}` | 并发连接 `{}` | 模式：{} | 预热 `{}s` | 正式 `{}s` x `{}` 轮（取中位数） | 路由规模 `{}` | 热更新周期 `{}ms` | 绑核 `{}`",
        p.threads,
        p.connections,
        mode_desc,
        p.warmup_secs,
        p.duration_secs,
        p.repeat,
        p.route_count,
        p.reload_interval_ms,
        p.pin_cpu
    );
    let _ = writeln!(out, "- 复现命令：`{}`", summary.reproduce_cmd);
    let _ = writeln!(out);
    let _ = writeln!(out, "## 场景汇总（多轮中位数）");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "| 场景 | QPS | P50 (ms) | P90 (ms) | P99 (ms) | P999 (ms) | 峰值 RSS / PSS (MiB) | Socket 错误 | 非 2xx | 关键指标备注 |"
    );
    let _ = writeln!(
        out,
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |"
    );

    for sc in &summary.scenarios {
        let m = &sc.median;
        let note = build_scenario_note(&sc.name, m, p.route_count);
        let _ = writeln!(
            out,
            "| {} (`{}`) | {:.2} | {:.3} | {:.3} | {:.3} | {:.3} | {:.2} / {:.2} | {} | {} | {} |",
            sc.title,
            sc.name,
            m.qps,
            m.p50_ms,
            m.p90_ms,
            m.p99_ms,
            m.p999_ms,
            m.rss_peak_mb,
            m.pss_peak_mb,
            m.socket_errors,
            m.non_2xx,
            note
        );
    }

    // 若包含热更新每秒 P99 采样，单独输出每秒变化序列
    for sc in &summary.scenarios {
        if !sc.median.per_sec_p99_ms.is_empty() {
            let _ = writeln!(out);
            let _ = writeln!(out, "## 热更新期间每秒 P99 延迟轨迹（ms）");
            let _ = writeln!(out);
            let series: Vec<String> = sc
                .median
                .per_sec_p99_ms
                .iter()
                .enumerate()
                .map(|(i, v)| format!("第{}秒: {:.3}", i + 1, v))
                .collect();
            let _ = writeln!(out, "- {}", series.join(" | "));
        }
    }

    out
}

fn build_scenario_note(name: &str, m: &RoundMetrics, route_count: usize) -> String {
    match name {
        "routes_scale" => format!(
            "{} 路由就绪 {:.1}ms，空载 RSS/PSS {:.2}/{:.2} MiB",
            route_count, m.startup_ready_ms, m.idle_rss_mb, m.idle_pss_mb
        ),
        "hot_reload" => format!(
            "热更新生效 {} 次，启动就绪 {:.1}ms",
            m.reload_count.unwrap_or(0),
            m.startup_ready_ms
        ),
        "ratelimit_reject" => format!("预期全部返回 429，启动就绪 {:.1}ms", m.startup_ready_ms),
        _ => format!(
            "启动就绪 {:.1}ms，空载 RSS {:.2} MiB",
            m.startup_ready_ms, m.idle_rss_mb
        ),
    }
}
