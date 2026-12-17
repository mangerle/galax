#!/usr/bin/env python3
"""配置中心压测场景：大配置高频热更新对网关 CPU、内存与请求 QPS 的影响。"""

from __future__ import annotations

import json
import subprocess
import threading
import time
from pathlib import Path
from typing import Any

import requests
import yaml

from common import (
    BenchError,
    Gateway,
    NacosServer,
    Sampler,
    ensure_dir,
    read_proc_stats,
    run_wrk,
    write_dynamic_config,
    write_gateway_static_config,
)
from scenarios_extra import write_perf_artifacts

CONFIG_MID_ROUTE = 500
CONFIG_SEQ_HEADER = "X-Config-Seq"


def _build_dynamic_config(seq: int, route_count: int) -> dict[str, Any]:
    routes = [
        {
            "id": f"cfg-{index:04d}",
            "uri": "http://127.0.0.1:18080",
            "order": 0,
            "predicates": {"path": [f"/cr{index:04d}/**"]},
            "strip_prefix": 1,
        }
        for index in range(route_count)
    ]
    return {
        "routes": routes,
        "global_plugins": [
            {
                "name": "Header",
                "args": {
                    "rules": [
                        {
                            "action": "add",
                            "target": "response",
                            "name": CONFIG_SEQ_HEADER,
                            "value": str(seq),
                        }
                    ]
                },
                "order": -100,
            }
        ],
        "services": {},
    }


def _render_yaml(config: dict[str, Any]) -> str:
    return yaml.safe_dump(
        config,
        allow_unicode=True,
        sort_keys=False,
        default_flow_style=False,
        width=10000,
    )


def _publish_nacos_config(
    session: requests.Session,
    data_id: str,
    group: str,
    content: str,
) -> None:
    resp = session.post(
        "http://127.0.0.1:8848/nacos/v1/cs/configs",
        data={
            "dataId": data_id,
            "group": group,
            "content": content,
            "type": "yaml",
        },
        timeout=15,
    )
    if resp.status_code != 200 or resp.text.strip().lower() not in ("true", "ok"):
        raise RuntimeError(
            f"Nacos 发布配置失败: HTTP {resp.status_code} {resp.text[:200]}"
        )


def _delete_nacos_config(session: requests.Session, data_id: str, group: str) -> None:
    try:
        session.delete(
            "http://127.0.0.1:8848/nacos/v1/cs/configs",
            params={"dataId": data_id, "group": group},
            timeout=10,
        )
    except requests.RequestException:
        pass


def _wait_nacos_config_available(
    session: requests.Session,
    data_id: str,
    group: str,
    expected_content: str,
    *,
    timeout: float = 15.0,
) -> None:
    """Nacos 发布返回后配置可能稍晚才可读，启动网关前等待读接口一致。"""
    deadline = time.monotonic() + timeout
    last_detail = ""
    while time.monotonic() < deadline:
        try:
            resp = session.get(
                "http://127.0.0.1:8848/nacos/v1/cs/configs",
                params={"dataId": data_id, "group": group},
                timeout=10,
            )
            last_detail = f"HTTP {resp.status_code} len={len(resp.text)}"
            if resp.status_code == 200 and resp.text == expected_content:
                return
        except requests.RequestException as exc:
            last_detail = str(exc)
        time.sleep(0.1)
    raise BenchError(f"Nacos 配置发布后不可读 [{data_id}/{group}]: {last_detail}")


def _seq_from_header(gateway: Gateway, session: requests.Session) -> str | None:
    try:
        resp = session.get(
            f"{gateway.base_url}/cr{CONFIG_MID_ROUTE:04d}/64", timeout=5
        )
        if resp.status_code == 200:
            return resp.headers.get(CONFIG_SEQ_HEADER)
    except requests.RequestException:
        pass
    return None


def _wait_seq_applied(
    gateway: Gateway,
    expected_seq: int,
    *,
    timeout: float = 10.0,
) -> float:
    session = requests.Session()
    t0 = time.monotonic()
    deadline = t0 + timeout
    while time.monotonic() < deadline:
        if _seq_from_header(gateway, session) == str(expected_seq):
            return (time.monotonic() - t0) * 1000.0
        time.sleep(0.02)
    got = _seq_from_header(gateway, session)
    session.close()
    raise BenchError(
        f"等待配置序号 {expected_seq} 生效超时，当前响应头序号: {got}"
    )


def _apply_update(
    kind: str,
    case_dir: Path,
    session: requests.Session,
    data_id: str,
    group: str,
    seq: int,
    route_count: int,
) -> None:
    config = _build_dynamic_config(seq, route_count)
    if kind == "file":
        write_dynamic_config(case_dir, config)
    else:
        _publish_nacos_config(session, data_id, group, _render_yaml(config))


def _profile_updates(
    gateway: Gateway,
    kind: str,
    case_dir: Path,
    session: requests.Session,
    data_id: str,
    group: str,
    start_seq: int,
    route_count: int,
    duration: int,
) -> tuple[dict[str, Any], int]:
    perf_data = case_dir / f"perf-{kind}-config.data"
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
        str(gateway.pid),
        "-o",
        str(perf_data),
        "--",
        "sleep",
        str(duration),
    ]
    proc = subprocess.Popen(
        perf_cmd,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        text=True,
    )
    seq = start_seq
    t0 = time.monotonic()
    interval = 0.4 if kind == "file" else 0.1
    next_time = t0
    while time.monotonic() - t0 < duration:
        now = time.monotonic()
        if now < next_time:
            time.sleep(min(next_time - now, 0.05))
            continue
        seq += 1
        _apply_update(kind, case_dir, session, data_id, group, seq, route_count)
        next_time += interval
        if next_time < time.monotonic():
            next_time = time.monotonic() + interval
    try:
        _, perf_stderr = proc.communicate(timeout=30)
    except subprocess.TimeoutExpired:
        proc.kill()
        _, perf_stderr = proc.communicate()
    result: dict[str, Any] = {
        "perf_returncode": proc.returncode,
        "stderr_tail": (perf_stderr or "")[-500:],
        "updates_sent": seq - start_seq,
        "final_seq": seq,
    }
    if proc.returncode == 0 and perf_data.exists() and perf_data.stat().st_size > 0:
        result.update(write_perf_artifacts(perf_data, case_dir))
    # 等最后一个序号生效，避免影响后续阶段
    if seq > start_seq:
        try:
            result["final_apply_ms"] = round(_wait_seq_applied(gateway, seq, timeout=15.0), 2)
        except BenchError as exc:
            result["final_apply_error"] = str(exc)
    return result, seq


def _run_config_source(
    workdir: Path,
    kind: str,
    *,
    route_count: int,
    update_count: int,
    update_interval_ms: int,
    perf_seconds: int,
    with_chaos: bool,
) -> dict[str, Any]:
    case_dir = ensure_dir(workdir / f"config_{kind}_{route_count}r")
    data_id = "galax-bench-dynamic.yaml"
    group = "DEFAULT_GROUP"
    session = requests.Session()
    summary: dict[str, Any] = {
        "scenario": "config_center",
        "source": kind,
        "route_count": route_count,
        "initial_config_bytes": len(_render_yaml(_build_dynamic_config(0, route_count))),
    }
    summary_path = case_dir / "summary.json"

    def save() -> None:
        summary_path.write_text(
            json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8"
        )

    if kind == "nacos":
        summary["nacos_reset"] = NacosServer.reset()
        initial_content = _render_yaml(_build_dynamic_config(0, route_count))
        _publish_nacos_config(session, data_id, group, initial_content)
        _wait_nacos_config_available(session, data_id, group, initial_content)
        write_gateway_static_config(
            case_dir,
            dynamic_route=False,
            dynamic_config={
                "type": "Nacos",
                "server_addr": "http://127.0.0.1:8848",
                "group": group,
                "data_id": data_id,
            },
        )
    else:
        write_gateway_static_config(case_dir, dynamic_route=False)
        write_dynamic_config(case_dir, _build_dynamic_config(0, route_count))
    save()

    gw = Gateway(case_dir)
    sampler = Sampler(interval=0.5)
    try:
        gw.start()
        summary["startup_seconds"] = round(gw.startup_seconds or 0.0, 3)
        summary["initial_apply_ms"] = round(_wait_seq_applied(gw, 0, timeout=10.0), 2)
        stats = read_proc_stats(gw.pid)
        summary["gateway_after_start"] = {
            "rss_mb": round(stats["rss_kb"] / 1024, 2) if stats else None
        }
        sampler.track("gateway", gw.pid)
        sampler.start()

        # 安静态基线
        quiet_t0 = time.monotonic()
        quiet_wrk = run_wrk(
            f"{gw.base_url}/cr{CONFIG_MID_ROUTE:04d}/64",
            threads=4,
            conns=200,
            duration=6,
        )
        quiet_t1 = time.monotonic()
        summary["quiet_wrk"] = {k: v for k, v in quiet_wrk.items() if k != "raw"}
        summary["quiet_window"] = sampler.summary(quiet_t0, quiet_t1)
        save()

        # 热更新叠加持续请求：后台 wrk，同时逐次发布配置并等待响应头确认生效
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
        latencies_ms: list[float] = []
        for seq in range(1, update_count + 1):
            _apply_update(kind, case_dir, session, data_id, group, seq, route_count)
            latencies_ms.append(round(_wait_seq_applied(gw, seq, timeout=10.0), 2))
            if update_interval_ms > 0:
                time.sleep(update_interval_ms / 1000.0)
        reload_t1 = time.monotonic()
        wrk_thread.join()
        reload_wrk = wrk_holder.get("wrk", {})
        summary["reload"] = {
            "updates": update_count,
            "latency_ms_avg": round(sum(latencies_ms) / len(latencies_ms), 2),
            "latency_ms_p50": round(sorted(latencies_ms)[len(latencies_ms) // 2], 2),
            "latency_ms_p99": round(
                sorted(latencies_ms)[min(len(latencies_ms) - 1, int(len(latencies_ms) * 0.99))],
                2,
            ),
            "latency_ms_max": round(max(latencies_ms), 2),
            "latencies_ms": latencies_ms,
            "elapsed_seconds": round(reload_t1 - reload_t0, 3),
            "wrk": {k: v for k, v in reload_wrk.items() if k != "raw"},
            "window": sampler.summary(reload_t0, reload_t1),
        }
        save()

        # 仅热更新、无请求压力下的 CPU 采样与火焰图
        perf_result = None
        next_seq = update_count
        if perf_seconds > 0:
            perf_t0 = time.monotonic()
            perf_result, next_seq = _profile_updates(
                gw,
                kind,
                case_dir,
                session,
                data_id,
                group,
                next_seq,
                route_count,
                perf_seconds,
            )
            perf_t1 = time.monotonic()
            perf_result["window"] = sampler.summary(perf_t0, perf_t1)
            summary["perf"] = perf_result
            save()

        # Nacos 配置中心故障恢复（可选）
        if kind == "nacos" and with_chaos:
            stop_seconds = NacosServer.stop()
            time.sleep(2.0)
            status_during_outage = _seq_from_header(gw, session)
            restart_t0 = time.monotonic()
            NacosServer.start(timeout=150.0)
            restart_seconds = time.monotonic() - restart_t0
            next_seq += 1
            recovery_ok = False
            recovery_latency = None
            recovery_error = None
            publish_t0 = time.monotonic()
            try:
                _apply_update(
                    kind, case_dir, session, data_id, group, next_seq, route_count
                )
                recovery_latency = round(
                    _wait_seq_applied(gw, next_seq, timeout=30.0), 2
                )
                recovery_ok = True
            except Exception as exc:  # noqa: BLE001
                recovery_error = str(exc)
            summary["chaos"] = {
                "nacos_stop_seconds": round(stop_seconds, 3),
                "status_during_outage": status_during_outage,
                "nacos_restart_seconds": round(restart_seconds, 3),
                "recovery_ok": recovery_ok,
                "recovery_latency_ms": recovery_latency,
                "recovery_error": recovery_error,
                "total_seconds": round(time.monotonic() - publish_t0, 3),
            }
            save()

        summary["final_gateway"] = sampler.summary()
        summary["shutdown_seconds"] = round(gw.stop(), 3)
        save()
    finally:
        sampler.stop()
        if gw.proc is not None:
            try:
                gw.stop()
            except Exception:  # noqa: BLE001
                pass
        if kind == "nacos":
            _delete_nacos_config(session, data_id, group)
        session.close()
        save()
    return summary


def scenario_config_center(
    workdir: Path,
    *,
    route_count: int = 1000,
    file_updates: int = 12,
    nacos_updates: int = 25,
    perf_seconds: int = 8,
    with_chaos: bool = True,
) -> dict[str, Any]:
    file_summary = _run_config_source(
        workdir,
        "file",
        route_count=route_count,
        update_count=file_updates,
        update_interval_ms=50,
        perf_seconds=perf_seconds,
        with_chaos=False,
    )
    nacos_summary = _run_config_source(
        workdir,
        "nacos",
        route_count=route_count,
        update_count=nacos_updates,
        update_interval_ms=30,
        perf_seconds=perf_seconds,
        with_chaos=with_chaos,
    )
    return {"file": file_summary, "nacos": nacos_summary}
