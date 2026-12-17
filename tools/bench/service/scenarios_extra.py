#!/usr/bin/env python3
"""长稳与 CPU 细采样场景：持续上下线期间观察内存趋势并采集用户态热点。"""

from __future__ import annotations

import json
import subprocess
import time
from pathlib import Path
from typing import Any

from churn import ChurnDriver
from common import (
    Gateway,
    NacosClient,
    NacosServer,
    Sampler,
    endpoint_pool,
    ensure_dir,
    fetch_batch,
    write_dynamic_config,
    write_gateway_static_config,
)


def _save(summary: dict[str, Any], path: Path) -> None:
    path.write_text(json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8")


def _seed_services(
    client: NacosClient, service_names: list[str], instances: int
) -> dict[str, Any]:
    pool = endpoint_pool(instances)
    items = [(svc, ip, port) for svc in service_names for ip, port in pool]
    return client.register_many(items, workers=32)


def write_perf_artifacts(perf_data: Path, case_dir: Path) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for mode, filename in (("self", "perf_top_self.txt"), ("children", "perf_top_children.txt")):
        cmd = [
            "perf",
            "report",
            "--stdio",
            "--sort",
            "symbol,dso",
            "--percent-limit",
            "0.3",
            "-i",
            str(perf_data),
        ]
        if mode == "self":
            cmd.insert(2, "--no-children")
        else:
            cmd.insert(2, "--children")
        report = subprocess.run(cmd, capture_output=True, text=True, timeout=90)
        (case_dir / filename).write_text(report.stdout, encoding="utf-8")
        lines = [
            line
            for line in report.stdout.splitlines()
            if "%" in line and not line.lstrip().startswith("#")
        ]
        result[f"top_{mode}"] = lines[:30]
    # 尝试生成火焰图（脚本与 perf script 均可用时执行）
    script_path = case_dir / "perf.script"
    folded_path = case_dir / "perf.folded"
    svg_path = case_dir / "flamegraph.svg"
    repo_forward = case_dir.parents[3] / "forward"
    try:
        script = subprocess.run(
            ["perf", "script", "-i", str(perf_data)],
            capture_output=True,
            text=True,
            timeout=120,
        )
        script_path.write_text(script.stdout, encoding="utf-8")
        collapse = subprocess.run(
            ["perl", str(repo_forward / "stackcollapse-perf.pl"), str(script_path)],
            capture_output=True,
            text=True,
            timeout=120,
        )
        folded_path.write_text(collapse.stdout, encoding="utf-8")
        flame = subprocess.run(
            [
                "perl",
                str(repo_forward / "flamegraph.pl"),
                str(folded_path),
            ],
            capture_output=True,
            text=True,
            timeout=120,
        )
        if flame.returncode == 0 and flame.stdout.strip():
            svg_path.write_text(flame.stdout, encoding="utf-8")
            result["flamegraph"] = str(svg_path)
    except Exception as exc:  # noqa: BLE001 - 火焰图失败不影响主结果
        result["flamegraph_error"] = str(exc)
    return result


def scenario_soak_perf(
    workdir: Path,
    *,
    service_count: int = 200,
    instances_per_service: int = 20,
    churn_rate: float = 150.0,
    soak_seconds: float = 60.0,
    perf_seconds: int = 15,
) -> dict[str, Any]:
    case_dir = ensure_dir(workdir / f"soak_{service_count}x{instances_per_service}")
    summary_path = case_dir / "summary.json"
    reset_info = NacosServer.reset()
    nacos_pid = NacosServer.pid()
    client = NacosClient()
    service_names = [f"svc-{index + 1:04d}" for index in range(service_count)]
    base_pool = endpoint_pool(instances_per_service)
    extra = endpoint_pool(instances_per_service + 1)[instances_per_service]

    summary: dict[str, Any] = {
        "scenario": "soak_perf",
        "config": {
            "service_count": service_count,
            "instances_per_service": instances_per_service,
            "churn_rate": churn_rate,
            "soak_seconds": soak_seconds,
            "perf_seconds": perf_seconds,
        },
        "nacos_reset": reset_info,
    }
    _save(summary, summary_path)
    summary["seed"] = _seed_services(client, service_names, instances_per_service)

    dynamic = {
        "routes": [],
        "global_plugins": [],
        "services": {
            name: {"lb_policy": "round_robin", "protocol": "http", "tls": False}
            for name in service_names
        },
        "discovery_sources": [
            {
                "type": "Nacos",
                "id": "nacos-soak",
                "enabled": True,
                "server_addr": "http://127.0.0.1:8848",
                "group": "DEFAULT_GROUP",
            }
        ],
    }
    write_gateway_static_config(
        case_dir, dynamic_route=True, log_level="info,nacos_sdk=error,tracing=warn"
    )
    write_dynamic_config(case_dir, dynamic)

    gw = Gateway(case_dir)
    sampler = Sampler(interval=1.0)
    try:
        gw.start()
        summary["gateway_startup_seconds"] = round(gw.startup_seconds or 0.0, 3)
        summary["route_settle_seconds"] = round(
            gw.wait_route_count(service_count, timeout=45), 3
        )
        sampler.track("gateway", gw.pid)
        if nacos_pid is not None:
            sampler.track("nacos", nacos_pid)
        sampler.start()
        warm = fetch_batch(
            [f"{gw.base_url}/{name}/64" for name in service_names], workers=16
        )
        summary["warm"] = warm
        time.sleep(1.5)

        driver = ChurnDriver(
            client, service_names, extra, rate=churn_rate
        )
        t0 = time.monotonic()
        driver.start()
        soak_deadline = t0 + soak_seconds
        perf_metrics: dict[str, Any] | None = None

        perf_start_at = soak_deadline - perf_seconds
        while time.monotonic() < min(perf_start_at, soak_deadline):
            time.sleep(0.2)

        if perf_seconds > 0:
            perf_data = case_dir / "perf.data"
            perf_cmd = [
                "perf",
                "record",
                "-e",
                "cpu-clock",
                "-F",
                "499",
                "-g",
                "--call-graph",
                "dwarf",
                "-p",
                str(gw.pid),
                "-o",
                str(perf_data),
                "--",
                "sleep",
                str(perf_seconds),
            ]
            perf_proc = subprocess.Popen(
                perf_cmd,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                _, perf_stderr = perf_proc.communicate(timeout=perf_seconds + 30)
            except subprocess.TimeoutExpired:
                perf_proc.kill()
                _, perf_stderr = perf_proc.communicate()
            perf_metrics = {
                "returncode": perf_proc.returncode,
                "stderr_tail": (perf_stderr or "")[-500:],
            }
            if perf_proc.returncode == 0 and perf_data.exists() and perf_data.stat().st_size > 0:
                perf_metrics.update(write_perf_artifacts(perf_data, case_dir))

        remaining = max(0.0, soak_deadline - time.monotonic())
        if remaining > 0:
            time.sleep(remaining)
        t_end = time.monotonic()
        driver.stop(cleanup=True)
        time.sleep(1.5)

        summary["soak"] = {
            "driver": driver.stats(t_end - t0),
            "window": sampler.summary(t0, t_end),
        }
        summary["perf"] = perf_metrics
        # 导出时间序列并计算网关 RSS 分段趋势
        history = sampler.history()
        series = []
        for record in history:
            if record["t"] < t0 or record["t"] > t_end:
                continue
            gw_stats = record["procs"].get("gateway", {})
            nacos_stats = record["procs"].get("nacos", {})
            series.append(
                {
                    "seconds": round(record["t"] - t0, 2),
                    "gateway_rss_mb": round(gw_stats.get("rss_kb", 0) / 1024, 2),
                    "gateway_cpu_pct": gw_stats.get("cpu_pct"),
                    "gateway_threads": gw_stats.get("threads"),
                    "gateway_fds": gw_stats.get("fds"),
                    "nacos_rss_mb": round(nacos_stats.get("rss_kb", 0) / 1024, 2),
                    "nacos_cpu_pct": nacos_stats.get("cpu_pct"),
                }
            )
        (case_dir / "soak_series.json").write_text(
            json.dumps(series, ensure_ascii=False, indent=2), encoding="utf-8"
        )
        if series:
            window = max(1, len(series) // 3)
            first = sum(item["gateway_rss_mb"] for item in series[:window]) / window
            last = sum(item["gateway_rss_mb"] for item in series[-window:]) / window
            summary["rss_trend"] = {
                "first_third_avg_mb": round(first, 2),
                "last_third_avg_mb": round(last, 2),
                "delta_mb": round(last - first, 2),
                "samples": len(series),
            }
        summary["shutdown_seconds"] = round(gw.stop(), 3)
    finally:
        sampler.stop()
        if gw.proc is not None:
            gw.stop()
        _save(summary, summary_path)
    return summary
