#!/usr/bin/env python3
"""Galax 服务侧性能压测入口：按场景组织配置、进程、负载与结果汇总。"""

from __future__ import annotations

import argparse
import json
import time
from pathlib import Path

from common import (
    RESULTS_ROOT,
    Upstream,
    ensure_dir,
)
from scenarios_basic import (
    scenario_correctness,
    scenario_direct_routes,
    scenario_lb_policies,
    scenario_static_services,
)
from scenarios_extra import scenario_soak_perf
from scenarios_config import scenario_config_center
from scenarios_config_extra import scenario_config_etcd, scenario_config_mysql
from scenarios_nacos import scenario_nacos_scale
from scenarios_sources import scenario_dns, scenario_eureka, scenario_health_check


def main() -> None:
    parser = argparse.ArgumentParser(description="Galax 服务侧性能压测")
    parser.add_argument(
        "--scenario",
        default="all",
        choices=[
            "all",
            "direct",
            "static",
            "lb",
            "correctness",
            "nacos-scale",
            "soak",
            "config",
            "config-mysql",
            "config-etcd",
            "health",
            "eureka",
            "dns",
        ],
        help="要执行的场景",
    )
    parser.add_argument("--results-dir", default=None, help="结果目录（默认自动按时间戳创建）")
    parser.add_argument("--service-count", type=int, default=500, help="Nacos 服务数")
    parser.add_argument("--instances", type=int, default=20, help="每服务实例数")
    parser.add_argument("--big-instances", type=int, default=1000, help="单大服务实例数")
    parser.add_argument("--churn-duration", type=float, default=10.0, help="每轮压测秒数")
    parser.add_argument("--skip-perf", action="store_true", help="跳过 perf 采样")
    parser.add_argument("--skip-wave", action="store_true", help="跳过服务增删波次")
    parser.add_argument("--skip-chaos", action="store_true", help="跳过 Nacos 故障恢复")
    parser.add_argument("--soak-seconds", type=float, default=60.0, help="长稳压测时长")
    parser.add_argument("--soak-rate", type=float, default=150.0, help="长稳压测上下线速率")
    parser.add_argument("--skip-config-chaos", action="store_true", help="跳过 Nacos 配置中心故障恢复")
    args = parser.parse_args()

    timestamp = time.strftime("%Y%m%d-%H%M%S")
    results_dir = (
        Path(args.results_dir)
        if args.results_dir
        else ensure_dir(RESULTS_ROOT / timestamp)
    )
    ensure_dir(results_dir)
    upstream = Upstream(results_dir / "upstream.log")
    started = time.monotonic()
    all_summary: dict = {
        "started_at": time.strftime("%Y-%m-%dT%H:%M:%S"),
        "results_dir": str(results_dir),
        "scenarios": {},
    }
    scenarios = (
        ["direct", "static", "lb", "correctness", "nacos-scale", "soak", "config", "health", "eureka", "dns"]
        if args.scenario == "all"
        else [args.scenario]
    )
    try:
        upstream.start()
        for name in scenarios:
            print(f"[{time.strftime('%T')}] 开始场景: {name}", flush=True)
            s0 = time.monotonic()
            if name == "direct":
                summary = scenario_direct_routes(results_dir, scales=[1000, 10000, 50000])
            elif name == "static":
                summary = scenario_static_services(results_dir)
            elif name == "lb":
                summary = scenario_lb_policies(results_dir)
            elif name == "correctness":
                summary = scenario_correctness(results_dir)
            elif name == "config":
                summary = scenario_config_center(
                    results_dir,
                    with_chaos=not args.skip_config_chaos,
                )
            elif name == "config-mysql":
                summary = scenario_config_mysql(results_dir)
            elif name == "config-etcd":
                summary = scenario_config_etcd(results_dir)
            elif name == "health":
                summary = scenario_health_check(results_dir)
            elif name == "eureka":
                summary = scenario_eureka(results_dir)
            elif name == "dns":
                summary = scenario_dns(results_dir)
            elif name == "soak":
                summary = scenario_soak_perf(
                    results_dir,
                    service_count=min(200, args.service_count),
                    instances_per_service=args.instances,
                    churn_rate=args.soak_rate,
                    soak_seconds=args.soak_seconds,
                )
            elif name == "nacos-scale":
                summary = scenario_nacos_scale(
                    results_dir,
                    service_count=args.service_count,
                    instances_per_service=args.instances,
                    big_instances=args.big_instances,
                    churn_duration=args.churn_duration,
                    with_perf=not args.skip_perf,
                    with_wave=not args.skip_wave,
                    with_chaos=not args.skip_chaos,
                )
            else:
                raise ValueError(f"未知场景: {name}")
            elapsed = time.monotonic() - s0
            all_summary["scenarios"][name] = {
                "elapsed_seconds": round(elapsed, 2),
                "summary": summary,
            }
            print(f"[{time.strftime('%T')}] 场景 {name} 完成，耗时 {elapsed:.1f}s", flush=True)
    finally:
        upstream.stop()
        all_summary["total_elapsed_seconds"] = round(time.monotonic() - started, 2)
        (results_dir / "all_summary.json").write_text(
            json.dumps(all_summary, ensure_ascii=False, indent=2), encoding="utf-8"
        )
        print(f"结果已写入: {results_dir}", flush=True)


if __name__ == "__main__":
    main()
