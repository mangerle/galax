#!/usr/bin/env python3
"""配置中心补充场景：MySQL 轮询源与 etcd Watch 源的大配置热更新测试。"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import threading
import time
from pathlib import Path
from typing import Any

from common import (
    Gateway,
    Sampler,
    ensure_dir,
    read_proc_stats,
    run_wrk,
    wait_until,
    write_gateway_static_config,
)
from scenarios_config import (
    CONFIG_MID_ROUTE,
    _build_dynamic_config,
    _render_yaml,
    _wait_seq_applied,
)

MYSQL_CONTAINER = "galax-bench-mysql"
MYSQL_PORT = 13308
MYSQL_PASSWORD = "benchpass"
MYSQL_DB = "galax_bench"
MYSQL_URL = f"mysql://root:{MYSQL_PASSWORD}@127.0.0.1:{MYSQL_PORT}/{MYSQL_DB}"
ETCD_DIR = Path(
    os.environ.get(
        "GALAX_BENCH_ETCD_DIR",
        "/home/wangle/.cache/galax-bench-etcd/etcd-v3.5.15/etcd-v3.5.15-linux-amd64",
    )
)
ETCD_BIN = ETCD_DIR / "etcd"
ETCDCTL_BIN = ETCD_DIR / "etcdctl"
ETCD_PORT = 23790
ETCD_PEER_PORT = 23800
ETCD_URL = f"http://127.0.0.1:{ETCD_PORT}"
ETCD_KEY = "/galax/dynamic-config"


def _save(summary: dict[str, Any], path: Path) -> None:
    path.write_text(
        json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8"
    )


def _proc_view(pid: int | None) -> dict[str, Any]:
    if pid is None:
        return {}
    stats = read_proc_stats(pid)
    if stats is None:
        return {}
    return {
        "rss_mb": round(stats["rss_kb"] / 1024, 2),
        "threads": stats["threads"],
        "fds": stats["fds"],
    }


def _trim(wrk: dict[str, Any]) -> dict[str, Any]:
    return {k: v for k, v in wrk.items() if k != "raw"}


def _run_reload_window(
    gw: Gateway,
    sampler: Sampler,
    apply_update: Any,
    *,
    update_count: int,
    route_count: int,
    interval_ms: int,
    summary: dict[str, Any],
) -> None:
    wrk_holder: dict[str, Any] = {}
    wrk_thread = threading.Thread(
        target=lambda: wrk_holder.setdefault(
            "wrk",
            run_wrk(
                f"{gw.base_url}/cr{CONFIG_MID_ROUTE:04d}/64",
                threads=4,
                conns=200,
                duration=8,
            ),
        )
    )
    reload_t0 = time.monotonic()
    wrk_thread.start()
    time.sleep(0.3)
    latencies: list[float] = []
    exec_latencies: list[float] = []
    for seq in range(1, update_count + 1):
        exec_start = time.monotonic()
        apply_update(seq)
        exec_latencies.append(round((time.monotonic() - exec_start) * 1000.0, 2))
        latencies.append(round(_wait_seq_applied(gw, seq, timeout=10.0), 2))
        if interval_ms > 0:
            time.sleep(interval_ms / 1000.0)
    reload_t1 = time.monotonic()
    wrk_thread.join()
    sorted_lat = sorted(latencies)
    summary["reload"] = {
        "updates": update_count,
        "latency_ms_avg": round(sum(latencies) / len(latencies), 2),
        "latency_ms_p50": round(sorted_lat[len(sorted_lat) // 2], 2),
        "latency_ms_p99": round(
            sorted_lat[min(len(sorted_lat) - 1, int(len(sorted_lat) * 0.99))], 2
        ),
        "latency_ms_max": round(max(latencies), 2),
        "write_exec_ms_avg": round(sum(exec_latencies) / len(exec_latencies), 2),
        "latencies_ms": latencies,
        "elapsed_seconds": round(reload_t1 - reload_t0, 3),
        "wrk": _trim(wrk_holder.get("wrk", {})),
        "window": sampler.summary(reload_t0, reload_t1),
    }


def _quiet_baseline(gw: Gateway, sampler: Sampler, summary: dict[str, Any]) -> None:
    quiet_t0 = time.monotonic()
    quiet = run_wrk(
        f"{gw.base_url}/cr{CONFIG_MID_ROUTE:04d}/64",
        threads=4,
        conns=200,
        duration=6,
    )
    quiet_t1 = time.monotonic()
    summary["quiet_wrk"] = _trim(quiet)
    summary["quiet_window"] = sampler.summary(quiet_t0, quiet_t1)


def _wait_config_routes(gw: Gateway, route_count: int) -> None:
    wait_until(
        lambda: int(gw.health().get("route_count", -1)) == route_count,
        timeout=10,
        interval=0.1,
        description="配置路由数量就绪",
    )


def _mysql_exec(sql: str, timeout: float = 20.0) -> None:
    result = subprocess.run(
        [
            "docker",
            "exec",
            "-i",
            MYSQL_CONTAINER,
            "mysql",
            "-h127.0.0.1",
            "-uroot",
            f"-p{MYSQL_PASSWORD}",
            MYSQL_DB,
        ],
        input=sql,
        capture_output=True,
        text=True,
        timeout=timeout,
        check=False,
    )
    if result.returncode != 0:
        raise RuntimeError(f"MySQL 执行失败: {result.stderr[:400]}")


def _start_mysql_container() -> None:
    subprocess.run(
        ["docker", "rm", "-f", MYSQL_CONTAINER],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )
    result = subprocess.run(
        [
            "docker",
            "run",
            "-d",
            "--name",
            MYSQL_CONTAINER,
            "-e",
            f"MYSQL_ROOT_PASSWORD={MYSQL_PASSWORD}",
            "-e",
            f"MYSQL_DATABASE={MYSQL_DB}",
            "-p",
            f"127.0.0.1:{MYSQL_PORT}:3306",
            "mysql:8.0",
        ],
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    if result.returncode != 0:
        raise RuntimeError(f"启动 MySQL 容器失败: {result.stderr[:400]}")

    def ready() -> bool:
        probe = subprocess.run(
            [
                "docker",
                "exec",
                MYSQL_CONTAINER,
                "mysql",
                "-h127.0.0.1",
                "-uroot",
                f"-p{MYSQL_PASSWORD}",
                "-e",
                "SELECT 1",
                MYSQL_DB,
            ],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        return probe.returncode == 0

    wait_until(ready, timeout=90, interval=1.0, description="MySQL 测试容器就绪")


def _stop_mysql_container() -> None:
    subprocess.run(
        ["docker", "rm", "-f", MYSQL_CONTAINER],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        timeout=30,
        check=False,
    )


def _mysql_content_hex(config: dict[str, Any]) -> str:
    """将 JSON 快照编码为 UTF-8 十六进制，避免 SQL 引号/反斜杠转义问题。"""
    payload = json.dumps(config, ensure_ascii=False, separators=(",", ":"))
    return payload.encode("utf-8").hex()


def scenario_config_mysql(
    workdir: Path,
    *,
    route_count: int = 1000,
    update_count: int = 12,
) -> dict[str, Any]:
    case_dir = ensure_dir(workdir / f"config_mysql_{route_count}r")
    repo_root = Path(__file__).resolve().parents[3]
    schema = (repo_root / "sql" / "mysql.sql").read_text(encoding="utf-8")
    summary: dict[str, Any] = {
        "scenario": "config_center",
        "source": "mysql",
        "route_count": route_count,
        "initial_config_bytes": len(_render_yaml(_build_dynamic_config(0, route_count))),
    }
    summary_path = case_dir / "summary.json"

    def save() -> None:
        summary_path.write_text(
            json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8"
        )

    _start_mysql_container()
    gw = Gateway(case_dir)
    sampler = Sampler(interval=0.5)
    try:
        _mysql_exec(schema)
        initial_json = _mysql_content_hex(_build_dynamic_config(0, route_count))
        _mysql_exec(
            "DELETE FROM config_snapshots WHERE config_key='global';"
            "INSERT INTO config_snapshots (config_key, version, content) "
            f"VALUES ('global', 1, CONVERT(UNHEX('{initial_json}') USING utf8mb4));"
        )
        write_gateway_static_config(
            case_dir,
            dynamic_route=False,
            dynamic_config={
                "type": "Mysql",
                "url": MYSQL_URL,
                "poll": {"interval_ms": 200, "jitter_ms": 0},
            },
        )

        def apply_update(seq: int) -> None:
            content = _mysql_content_hex(_build_dynamic_config(seq, route_count))
            _mysql_exec(
                "UPDATE config_snapshots SET version=version+1, "
                f"content=CONVERT(UNHEX('{content}') USING utf8mb4) "
                "WHERE config_key='global';"
            )

        gw.start()
        summary["startup_seconds"] = round(gw.startup_seconds or 0.0, 3)
        summary["initial_apply_ms"] = round(_wait_seq_applied(gw, 0, timeout=10.0), 2)
        _wait_config_routes(gw, route_count)
        sampler.track("gateway", gw.pid)
        sampler.start()
        poll_t0 = time.monotonic()
        time.sleep(5.0)
        poll_t1 = time.monotonic()
        summary["poll_idle_window"] = sampler.summary(poll_t0, poll_t1)
        _quiet_baseline(gw, sampler, summary)
        _run_reload_window(
            gw,
            sampler,
            apply_update,
            update_count=update_count,
            route_count=route_count,
            interval_ms=50,
            summary=summary,
        )
        summary["final_gateway"] = _proc_view(gw.pid)
        summary["final_metrics"] = gw.metrics_summary()
        summary["shutdown_seconds"] = round(gw.stop(), 3)
    finally:
        sampler.stop()
        if gw.proc is not None:
            gw.stop()
        _stop_mysql_container()
        save()
    return summary


def _etcd_env() -> dict[str, str]:
    env = os.environ.copy()
    env["ETCDCTL_API"] = "3"
    return env


def _etcd_put(content: str) -> float:
    t0 = time.monotonic()
    result = subprocess.run(
        [str(ETCDCTL_BIN), f"--endpoints={ETCD_URL}", "put", ETCD_KEY, content],
        capture_output=True,
        text=True,
        timeout=15,
        env=_etcd_env(),
        check=False,
    )
    if result.returncode != 0:
        raise RuntimeError(f"etcdctl put 失败: {result.stderr[:400]}")
    return (time.monotonic() - t0) * 1000.0


def scenario_config_etcd(
    workdir: Path,
    *,
    route_count: int = 1000,
    update_count: int = 25,
) -> dict[str, Any]:
    case_dir = ensure_dir(workdir / f"config_etcd_{route_count}r")
    summary: dict[str, Any] = {
        "scenario": "config_center",
        "source": "etcd",
        "route_count": route_count,
        "initial_config_bytes": len(_render_yaml(_build_dynamic_config(0, route_count))),
    }
    summary_path = case_dir / "summary.json"

    def save() -> None:
        summary_path.write_text(
            json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8"
        )

    data_dir = case_dir / "etcd-data"
    if data_dir.exists():
        shutil.rmtree(data_dir)
    etcd_log = open(case_dir / "etcd.log", "wb")
    etcd_proc = subprocess.Popen(
        [
            str(ETCD_BIN),
            "--data-dir",
            str(data_dir),
            "--listen-client-urls",
            ETCD_URL,
            "--advertise-client-urls",
            ETCD_URL,
            "--listen-peer-urls",
            f"http://127.0.0.1:{ETCD_PEER_PORT}",
            "--initial-advertise-peer-urls",
            f"http://127.0.0.1:{ETCD_PEER_PORT}",
            "--initial-cluster",
            f"default=http://127.0.0.1:{ETCD_PEER_PORT}",
            "--name",
            "default",
            "--log-level",
            "error",
        ],
        stdout=etcd_log,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    gw = Gateway(case_dir)
    sampler = Sampler(interval=0.5)
    try:
        def etcd_ready() -> bool:
            probe = subprocess.run(
                [
                    str(ETCDCTL_BIN),
                    f"--endpoints={ETCD_URL}",
                    "endpoint",
                    "health",
                ],
                capture_output=True,
                text=True,
                timeout=5,
                env=_etcd_env(),
                check=False,
            )
            return probe.returncode == 0

        wait_until(etcd_ready, timeout=20, interval=0.2, description="etcd 就绪")
        initial_yaml = _render_yaml(_build_dynamic_config(0, route_count))
        _etcd_put(initial_yaml)
        write_gateway_static_config(
            case_dir,
            dynamic_route=False,
            dynamic_config={
                "type": "Etcd",
                "endpoints": [ETCD_URL],
                "key": ETCD_KEY,
            },
        )
        gw.start()
        summary["startup_seconds"] = round(gw.startup_seconds or 0.0, 3)
        summary["initial_apply_ms"] = round(_wait_seq_applied(gw, 0, timeout=10.0), 2)
        _wait_config_routes(gw, route_count)
        sampler.track("gateway", gw.pid)
        sampler.start()
        _quiet_baseline(gw, sampler, summary)

        def apply_update(seq: int) -> None:
            _etcd_put(_render_yaml(_build_dynamic_config(seq, route_count)))

        _run_reload_window(
            gw,
            sampler,
            apply_update,
            update_count=update_count,
            route_count=route_count,
            interval_ms=30,
            summary=summary,
        )
        summary["final_gateway"] = _proc_view(gw.pid)
        summary["final_metrics"] = gw.metrics_summary()
        summary["shutdown_seconds"] = round(gw.stop(), 3)
    finally:
        sampler.stop()
        if gw.proc is not None:
            gw.stop()
        etcd_proc.terminate()
        try:
            etcd_proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            etcd_proc.kill()
        etcd_log.close()
        if data_dir.exists():
            shutil.rmtree(data_dir, ignore_errors=True)
        save()
    return summary
