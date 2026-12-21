#!/usr/bin/env python3
"""Nacos 规模与稳定性场景：大量服务/实例、频繁上下线、性能剖析与故障恢复。"""

from __future__ import annotations

import json
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import requests

from churn import ChurnDriver
from common import (
    Gateway,
    NacosClient,
    NacosServer,
    Sampler,
    endpoint_pool,
    ensure_dir,
    fetch_batch,
    read_proc_stats,
    run_wrk,
    wait_until,
    write_dynamic_config,
    write_gateway_static_config,
)
from scenarios_basic import delete_service_with_retry
from scenarios_extra import write_perf_artifacts


def _save(summary: dict[str, Any], path: Path) -> None:
    path.write_text(json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8")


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


def _trim_wrk(wrk: dict[str, Any]) -> dict[str, Any]:
    return {key: value for key, value in wrk.items() if key != "raw"}


def _seed_nacos(
    client: NacosClient,
    service_names: list[str],
    instances_per_service: int,
    big_service: str,
    big_instances: int,
) -> dict[str, Any]:
    small_pool = endpoint_pool(instances_per_service)
    big_pool = endpoint_pool(big_instances)
    small_items = [
        (service, ip, port)
        for service in service_names
        for ip, port in small_pool
    ]
    t0 = time.monotonic()
    small_result = client.register_many(small_items, workers=32)
    big_result = client.register_many(
        [(big_service, ip, port) for ip, port in big_pool], workers=32
    )
    elapsed = time.monotonic() - t0
    ok = small_result["ok"] + big_result["ok"]
    return {
        "small": small_result,
        "big": big_result,
        "total_items": len(small_items) + big_instances,
        "elapsed_seconds": round(elapsed, 3),
        "achieved_rate": round(ok / max(elapsed, 0.001), 1),
    }


def _nacos_service_fingerprint(client: NacosClient, service: str) -> dict[str, Any]:
    hosts = client.list_instances(service)
    healthy = [h for h in hosts if h.get("healthy") and h.get("enabled")]
    return {
        "listed": len(hosts),
        "healthy_enabled": len(healthy),
    }


def _warm_progressively(
    gw: Gateway,
    nacos_client: NacosClient,
    nacos_pid: int | None,
    service_names: list[str],
    batches: list[int],
    summary: dict[str, Any],
    workdir: Path,
) -> None:
    warmed = 0
    for target in batches:
        target = min(target, len(service_names))
        if target <= warmed:
            continue
        urls = [
            f"{gw.base_url}/{service_names[index]}/64" for index in range(warmed, target)
        ]
        result = fetch_batch(urls, workers=16, timeout=15.0)
        warmed = target
        time.sleep(0.8)
        entry = {
            "target_services": target,
            "new_services": len(urls),
            "warm_result": result,
            "gateway": _proc_view(gw.pid),
            "nacos": _proc_view(nacos_pid),
            "metrics": gw.metrics_summary(),
        }
        summary["warm_batches"].append(entry)
        _save(summary, workdir / "summary.json")


def _run_churn_phase(
    name: str,
    client: NacosClient,
    services: list[str],
    extra: tuple[str, int],
    rate: float,
    duration: float,
    sampler: Sampler,
    gw: Gateway,
    *,
    wrk_target: str | None = None,
    wrk_duration: int = 8,
) -> dict[str, Any]:
    driver = ChurnDriver(client, services, extra, rate=rate)
    wrk_result: dict[str, Any] | None = None
    wrk_window: dict[str, Any] | None = None
    t0 = time.monotonic()
    driver.start()
    try:
        if wrk_target is not None:
            time.sleep(1.2)
            wt0 = time.monotonic()
            wrk = run_wrk(
                f"{gw.base_url}{wrk_target}",
                threads=4,
                conns=200,
                duration=wrk_duration,
            )
            wt1 = time.monotonic()
            wrk_result = _trim_wrk(wrk)
            wrk_window = sampler.summary(wt0, wt1)
            remaining = duration - (time.monotonic() - t0)
            if remaining > 0:
                time.sleep(remaining)
        else:
            time.sleep(duration)
    finally:
        t_end = time.monotonic()
        driver.stop(cleanup=True)
    elapsed = t_end - t0
    time.sleep(1.2)
    result: dict[str, Any] = {
        "name": name,
        "driver": driver.stats(elapsed),
        "gateway_window": sampler.summary(t0, t_end),
    }
    if wrk_result is not None:
        result["wrk"] = wrk_result
        result["wrk_window"] = wrk_window
    return result


def _profile_churn(
    gw: Gateway,
    client: NacosClient,
    services: list[str],
    extra: tuple[str, int],
    rate: float,
    duration: int,
    case_dir: Path,
) -> dict[str, Any]:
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
        str(duration),
    ]
    driver = ChurnDriver(client, services, extra, rate=rate)
    t0 = time.monotonic()
    driver.start()
    time.sleep(0.5)
    perf_proc = subprocess.Popen(
        perf_cmd,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _, perf_stderr = perf_proc.communicate(timeout=duration + 30)
    except subprocess.TimeoutExpired:
        perf_proc.kill()
        _, perf_stderr = perf_proc.communicate()
    t_end = time.monotonic()
    driver.stop(cleanup=True)
    time.sleep(1.0)
    result: dict[str, Any] = {
        "perf_returncode": perf_proc.returncode,
        "driver": driver.stats(t_end - t0),
        "perf_stderr_tail": (perf_stderr or "")[-800:],
    }
    if perf_proc.returncode == 0 and perf_data.exists() and perf_data.stat().st_size > 0:
        result.update(write_perf_artifacts(perf_data, case_dir))
        for mode in ("self", "children"):
            result[f"perf_top_{mode}"] = result.get(f"top_{mode}", [])
    return result


def _wave_services(
    gw: Gateway,
    client: NacosClient,
    base_count: int,
    endpoint: tuple[str, int],
    sampler: Sampler,
    case_dir: Path,
) -> dict[str, Any]:
    wave_names = [f"wave-{index:04d}" for index in range(1, 11)]
    items = [(name, endpoint[0], endpoint[1]) for name in wave_names]

    t0 = time.monotonic()
    register_result = client.register_many(items, workers=8)
    wait_until(
        lambda: int(gw.health().get("route_count", -1)) == base_count + len(wave_names),
        timeout=45,
        interval=0.2,
        description="wave 服务动态路由新增",
    )
    t_add_end = time.monotonic()
    warm = fetch_batch([f"{gw.base_url}/{name}/64" for name in wave_names], workers=4)
    add_phase = {
        "register": register_result,
        "route_add_seconds": round(t_add_end - t0, 3),
        "warm": warm,
        "gateway_window": sampler.summary(t0, t_add_end),
    }

    clean_t0 = time.monotonic()
    deregister_result = client.deregister_many(items, workers=8)
    for name in wave_names:
        delete_service_with_retry(client, name)
    wait_until(
        lambda: int(gw.health().get("route_count", -1)) == base_count,
        timeout=45,
        interval=0.2,
        description="wave 服务动态路由回收",
    )
    t_remove_end = time.monotonic()
    remove_phase = {
        "deregister": deregister_result,
        "route_remove_seconds": round(t_remove_end - clean_t0, 3),
        "gateway_window": sampler.summary(clean_t0, t_remove_end),
    }
    return {"add": add_phase, "remove": remove_phase}


class _FixedBodyHandler(BaseHTTPRequestHandler):
    body = b""

    def do_GET(self) -> None:
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(self.body)))
        self.end_headers()
        self.wfile.write(self.body)

    def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
        return


def _start_fixed_body_server(port: int, body: bytes) -> ThreadingHTTPServer:
    handler = type(f"ChaosHandler{port}", (_FixedBodyHandler,), {"body": body})
    server = ThreadingHTTPServer(("127.0.0.1", port), handler)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def _chaos_recovery(
    gw: Gateway,
    client: NacosClient,
    sampler: Sampler,
    service_names: list[str],
    extra_endpoint: tuple[str, int],
    summary: dict[str, Any],
    workdir: Path,
) -> dict[str, Any]:
    target_service = service_names[0]
    chaos_service = "chaos-http-svc"
    old_port = 18085
    new_port = 18086
    old_server = _start_fixed_body_server(old_port, b"old")
    new_server = _start_fixed_body_server(new_port, b"new")

    def fetch_chaos_body() -> str | None:
        try:
            resp = requests.get(f"{gw.base_url}/{chaos_service}/64", timeout=5)
            return resp.text if resp.status_code == 200 else f"status:{resp.status_code}"
        except requests.RequestException:
            return None

    try:
        # 预先注册一个可观测实例：下线旧实例并上线新实例后，响应体从 old 变为 new
        client.register(chaos_service, "127.0.0.1", old_port)
        wait_until(
            lambda: fetch_chaos_body() == "old",
            timeout=15,
            interval=0.1,
            description="chaos 观测服务首次生效",
        )
        before_status = requests.get(f"{gw.base_url}/{target_service}/64", timeout=5).status_code

        log_mark = len(gw.log_text())
        stop_seconds = NacosServer.stop()
        time.sleep(2.0)
        t0 = time.monotonic()
        wrk_outage = run_wrk(
            f"{gw.base_url}/{target_service}/64", threads=4, conns=200, duration=5
        )
        t1 = time.monotonic()
        outage_metrics = gw.metrics_summary()
        outage_log = gw.log_text()[log_mark:]
        outage_chaos_body = fetch_chaos_body()

        restart_t0 = time.monotonic()
        NacosServer.start(timeout=150.0)
        restart_seconds = time.monotonic() - restart_t0
        wait_until(NacosServer.is_ready, timeout=30, interval=0.5, description="Nacos 恢复就绪")

        recovery_mark = time.monotonic()
        try:
            client.deregister(chaos_service, "127.0.0.1", old_port)
        except Exception:  # noqa: BLE001 - Nacos 重启后若旧实例未恢复则忽略注销失败
            pass
        client.register(chaos_service, "127.0.0.1", new_port)
        recovered = False
        recovery_latency = None
        try:
            wait_until(
                lambda: fetch_chaos_body() == "new",
                timeout=30,
                interval=0.1,
                description="Nacos 重启后推送链路恢复",
            )
            recovered = True
            recovery_latency = round(time.monotonic() - recovery_mark, 3)
        except Exception:  # noqa: BLE001 - 恢复失败按结果上报
            pass
        status_after = requests.get(
            f"{gw.base_url}/{target_service}/64", timeout=5
        ).status_code
        post_metrics = gw.metrics_summary()

        # 清理额外实例与观测服务
        for port in (old_port, new_port):
            try:
                client.deregister(chaos_service, "127.0.0.1", port)
            except Exception:  # noqa: BLE001
                pass
        try:
            client.deregister(target_service, *extra_endpoint)
        except Exception:  # noqa: BLE001
            pass
        try:
            delete_service_with_retry(client, chaos_service, attempts=5)
        except Exception:  # noqa: BLE001
            pass

        result = {
            "status_before": before_status,
            "outage_chaos_body": outage_chaos_body,
            "nacos_stop_seconds": round(stop_seconds, 3),
            "outage_wrk": _trim_wrk(wrk_outage),
            "outage_gateway_window": sampler.summary(t0, t1),
            "outage_metrics": outage_metrics,
            "outage_log_warnings": [
                line
                for line in outage_log.splitlines()
                if "WARN" in line or "ERROR" in line
            ][:10],
            "nacos_restart_seconds": round(restart_seconds, 3),
            "push_recovered": recovered,
            "push_recovery_seconds": recovery_latency,
            "status_after": status_after,
            "post_metrics": post_metrics,
        }
        summary["chaos"] = result
        _save(summary, workdir / "summary.json")
        return result
    finally:
        for server in (old_server, new_server):
            server.shutdown()
            server.server_close()


def scenario_nacos_scale(
    workdir: Path,
    *,
    service_count: int = 500,
    instances_per_service: int = 20,
    big_service: str = "big-svc",
    big_instances: int = 1000,
    churn_rates: list[float] | None = None,
    churn_duration: float = 10.0,
    with_perf: bool = True,
    with_wave: bool = True,
    with_chaos: bool = True,
) -> dict[str, Any]:
    if churn_rates is None:
        churn_rates = [50.0, 150.0, 300.0]
    case_dir = ensure_dir(workdir / f"nacos_{service_count}x{instances_per_service}")
    summary_path = case_dir / "summary.json"
    reset_info = NacosServer.reset()
    nacos_pid = NacosServer.pid()
    client = NacosClient()
    service_names = [f"svc-{index + 1:04d}" for index in range(service_count)]
    base_endpoints = endpoint_pool(instances_per_service)
    extra_endpoint = endpoint_pool(instances_per_service + 1)[instances_per_service]
    big_endpoints = endpoint_pool(big_instances)
    big_extra = endpoint_pool(big_instances + 1)[big_instances]
    summary: dict[str, Any] = {
        "scenario": "nacos_scale",
        "config": {
            "service_count": service_count,
            "instances_per_service": instances_per_service,
            "big_service": big_service,
            "big_instances": big_instances,
            "churn_rates": churn_rates,
            "churn_duration": churn_duration,
        },
        "nacos_reset": reset_info,
        "warm_batches": [],
    }
    _save(summary, summary_path)

    seed = _seed_nacos(
        client, service_names, instances_per_service, big_service, big_instances
    )
    summary["seed"] = seed
    summary["nacos_after_seed"] = _proc_view(nacos_pid)
    wait_until(
        lambda: _nacos_service_fingerprint(client, service_names[0])["healthy_enabled"]
        == instances_per_service,
        timeout=20,
        description="服务实例注册健康确认",
    )
    summary["nacos_verify"] = {
        "service_count": len(client.list_services()),
        "sample_small": _nacos_service_fingerprint(client, service_names[0]),
        "sample_big": _nacos_service_fingerprint(client, big_service),
    }
    _save(summary, summary_path)

    dynamic = {
        "routes": [],
        "global_plugins": [],
        "services": {
            name: {"lb_policy": "round_robin", "protocol": "http", "tls": False}
            for name in [*service_names, big_service]
        },
        "discovery_sources": [
            {
                "type": "Nacos",
                "id": "nacos-bench",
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
    sampler = Sampler(interval=0.5)
    try:
        gw.start()
        summary["gateway_startup_seconds"] = round(gw.startup_seconds or 0.0, 3)
        summary["route_settle_seconds"] = round(
            gw.wait_route_count(service_count + 1, timeout=45), 3
        )
        summary["gateway_before_warm"] = _proc_view(gw.pid)
        summary["nacos_before_warm"] = _proc_view(nacos_pid)
        sampler.track("gateway", gw.pid)
        if nacos_pid is not None:
            sampler.track("nacos", nacos_pid)
        sampler.start()
        _save(summary, summary_path)

        # 渐进预热：观察每订阅一个服务的常驻内存与任务增量
        target_batches = sorted(
            {min(service_count, value) for value in (100, 250, 500)}
        )
        _warm_progressively(
            gw, client, nacos_pid, service_names, target_batches, summary, case_dir
        )
        big_before = _proc_view(gw.pid)
        big_warm = fetch_batch([f"{gw.base_url}/{big_service}/64"] * 10, workers=2)
        time.sleep(0.8)
        summary["big_service_warm"] = {
            "result": big_warm,
            "before": big_before,
            "after": _proc_view(gw.pid),
            "metrics": gw.metrics_summary(),
        }
        _save(summary, summary_path)

        # 空载与稳定态请求基线
        idle_t0 = time.monotonic()
        time.sleep(3.0)
        idle_t1 = time.monotonic()
        summary["idle_window"] = sampler.summary(idle_t0, idle_t1)
        quiet = run_wrk(
            f"{gw.base_url}/{service_names[0]}/64", threads=4, conns=200, duration=8
        )
        summary["quiet_wrk"] = _trim_wrk(quiet)
        summary["quiet_window"] = sampler.summary(idle_t1, time.monotonic())
        big_quiet_t0 = time.monotonic()
        big_quiet = run_wrk(
            f"{gw.base_url}/{big_service}/64", threads=4, conns=200, duration=6
        )
        summary["big_quiet_wrk"] = _trim_wrk(big_quiet)
        summary["big_quiet_window"] = sampler.summary(big_quiet_t0, time.monotonic())
        _save(summary, summary_path)

        # 频繁上下线：仅推送负载
        churn_phases: list[dict[str, Any]] = []
        for rate in churn_rates:
            phase = _run_churn_phase(
                f"churn_{int(rate)}ops",
                client,
                service_names,
                extra_endpoint,
                rate,
                churn_duration,
                sampler,
                gw,
            )
            churn_phases.append(phase)
            summary["churn_phases"] = churn_phases
            _save(summary, summary_path)

        # 频繁上下线叠加请求流量
        churn_wrk_rate = churn_rates[len(churn_rates) // 2] if churn_rates else 100.0
        churn_wrk = _run_churn_phase(
            f"churn_{int(churn_wrk_rate)}ops_with_wrk",
            client,
            service_names,
            extra_endpoint,
            churn_wrk_rate,
            churn_duration + 2,
            sampler,
            gw,
            wrk_target=f"/{service_names[0]}/64",
            wrk_duration=8,
        )
        summary["churn_with_wrk"] = churn_wrk
        _save(summary, summary_path)

        # 1000 实例单服务单实例变更：重编 1001 节点快照成本
        big_churn = _run_churn_phase(
            "big_service_churn_10ops",
            client,
            [big_service],
            big_extra,
            10.0,
            8.0,
            sampler,
            gw,
        )
        summary["big_churn"] = big_churn
        _save(summary, summary_path)

        if with_perf:
            summary["perf_profile"] = _profile_churn(
                gw,
                client,
                service_names,
                extra_endpoint,
                churn_rates[-1] if churn_rates else 200.0,
                12,
                case_dir,
            )
            _save(summary, summary_path)

        if with_wave:
            try:
                summary["wave"] = _wave_services(
                    gw, client, service_count + 1, base_endpoints[0], sampler, case_dir
                )
            except Exception as exc:  # noqa: BLE001 - 波形测试失败不中断后续
                summary["wave_error"] = str(exc)
            _save(summary, summary_path)

        summary["metrics_final_before_chaos"] = gw.metrics_summary()
        summary["gateway_final_before_chaos"] = _proc_view(gw.pid)

        if with_chaos:
            try:
                _chaos_recovery(
                    gw,
                    client,
                    sampler,
                    service_names,
                    extra_endpoint,
                    summary,
                    case_dir,
                )
            except Exception as exc:  # noqa: BLE001
                summary["chaos_error"] = str(exc)
                _save(summary, summary_path)

        summary["shutdown_seconds"] = round(gw.stop(), 3)
    finally:
        sampler.stop()
        if gw.proc is not None:
            try:
                gw.stop()
            except Exception:  # noqa: BLE001
                pass
        _save(summary, summary_path)
    return summary
