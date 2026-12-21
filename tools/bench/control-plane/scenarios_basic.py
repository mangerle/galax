#!/usr/bin/env python3
"""基础服务侧场景：大量直连路由、静态直连服务、万实例 LB 策略与 Nacos 正确性验证。"""

from __future__ import annotations

import json
import threading
import time
from pathlib import Path
from typing import Any

import requests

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


def _save(summary: dict[str, Any], path: Path) -> None:
    path.write_text(
        json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8"
    )


def _gw_stats(pid: int) -> dict[str, Any]:
    stats = read_proc_stats(pid)
    if stats is None:
        return {}
    return {
        "rss_mb": round(stats["rss_kb"] / 1024, 2),
        "threads": stats["threads"],
        "fds": stats["fds"],
    }


def _burst_get(url: str, count: int, timeout: float = 20.0) -> dict[str, Any]:
    """用屏障让 count 个请求尽量同时发出，验证首笔懒加载 SingleFlight。"""
    barrier = threading.Barrier(count)
    results: list[tuple[int, float]] = []
    lock = threading.Lock()

    def worker() -> None:
        session = requests.Session()
        try:
            barrier.wait(timeout=10)
            t0 = time.monotonic()
            try:
                resp = session.get(url, timeout=timeout)
                status = resp.status_code
            except requests.RequestException:
                status = 0
            elapsed = (time.monotonic() - t0) * 1000.0
            with lock:
                results.append((status, elapsed))
        finally:
            session.close()

    threads = [threading.Thread(target=worker, daemon=True) for _ in range(count)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    latencies = sorted(item[1] for item in results)
    status_counts: dict[str, int] = {}
    for status, _ in results:
        status_counts[str(status)] = status_counts.get(str(status), 0) + 1
    return {
        "count": len(results),
        "status_counts": status_counts,
        "latency_ms_avg": round(sum(latencies) / len(latencies), 2) if latencies else 0.0,
        "latency_ms_p50": round(latencies[len(latencies) // 2], 2) if latencies else 0.0,
        "latency_ms_p99": round(latencies[min(len(latencies) - 1, int(len(latencies) * 0.99))], 2)
        if latencies
        else 0.0,
        "latency_ms_max": round(latencies[-1], 2) if latencies else 0.0,
    }


# ---------------------------------------------------------------------------
# 场景一：大量直连上游路由（uri: http://127.0.0.1:18080）
# ---------------------------------------------------------------------------


def scenario_direct_routes(workdir: Path, *, scales: list[int]) -> dict[str, Any]:
    summary: dict[str, Any] = {"scenario": "direct_routes", "scales": []}
    _save(summary, workdir / "summary.json")

    for count in scales:
        case_dir = ensure_dir(workdir / f"routes_{count}")
        routes = [
            {
                "id": f"direct-{index:05d}",
                "uri": "http://127.0.0.1:18080",
                "order": 0,
                "predicates": {"path": [f"/r{index:05d}/**"]},
                "strip_prefix": 1,
            }
            for index in range(count)
        ]
        write_gateway_static_config(case_dir, dynamic_route=False)
        write_dynamic_config(case_dir, {"routes": routes, "global_plugins": [], "services": {}})

        gw = Gateway(case_dir)
        record: dict[str, Any] = {"routes": count}
        try:
            gw.start()
            route_count = gw.health().get("route_count")
            ready_stats = _gw_stats(gw.pid)
            record = {
                "routes": count,
                "startup_seconds": round(gw.startup_seconds or 0.0, 3),
                "route_count": route_count,
                "ready_stats": ready_stats,
            }
            if count == 10000:
                mid = count // 2
                sampler = Sampler(interval=0.5).start()
                sampler.track("gateway", gw.pid)
                t0 = time.monotonic()
                hit = run_wrk(
                    f"{gw.base_url}/r{mid:05d}/64", threads=4, conns=200, duration=8
                )
                t1 = time.monotonic()
                miss = run_wrk(
                    f"{gw.base_url}/missing-route/64", threads=4, conns=200, duration=8
                )
                t2 = time.monotonic()
                record["wrk_hit"] = {k: v for k, v in hit.items() if k != "raw"}
                record["wrk_miss"] = {k: v for k, v in miss.items() if k != "raw"}
                record["hit_cpu"] = sampler.summary(t0, t1)
                record["miss_cpu"] = sampler.summary(t1, t2)
                sampler.stop()
                record["metrics"] = gw.metrics_summary()
        finally:
            if gw.proc is not None:
                record["shutdown_seconds"] = round(gw.stop(), 3)
            summary["scales"].append(record)
            _save(summary, workdir / "summary.json")
    return summary


# ---------------------------------------------------------------------------
# 场景二：大量静态直连服务（Static 发现源，多服务 × 多实例）
# ---------------------------------------------------------------------------


def scenario_static_services(
    workdir: Path,
    *,
    service_count: int = 1000,
    instances_per_service: int = 10,
    warm_batches: list[int] | None = None,
) -> dict[str, Any]:
    if warm_batches is None:
        warm_batches = [100, 500, 1000]
    case_dir = ensure_dir(workdir / f"static_{service_count}x{instances_per_service}")
    endpoints = endpoint_pool(instances_per_service)
    services_cfg: dict[str, Any] = {}
    static_services: dict[str, Any] = {}
    for index in range(service_count):
        name = f"svc-{index:04d}"
        services_cfg[name] = {
            "lb_policy": "round_robin",
            "protocol": "http",
            "tls": False,
        }
        static_services[name] = [
            {"ip": ip, "port": port, "weight": 100} for ip, port in endpoints
        ]
    dynamic = {
        "routes": [],
        "global_plugins": [],
        "services": services_cfg,
        "discovery_sources": [
            {
                "type": "Static",
                "id": "static-bench",
                "enabled": True,
                "services": static_services,
            }
        ],
    }
    write_gateway_static_config(case_dir, dynamic_route=True)
    write_dynamic_config(case_dir, dynamic)

    from common import Gateway

    gw = Gateway(case_dir)
    summary: dict[str, Any] = {
        "scenario": "static_services",
        "service_count": service_count,
        "instances_per_service": instances_per_service,
        "total_instances": service_count * instances_per_service,
        "batches": [],
    }
    sampler = Sampler(interval=0.5)
    try:
        gw.start()
        summary["startup_seconds"] = round(gw.startup_seconds or 0.0, 3)
        summary["route_settle_seconds"] = round(
            gw.wait_route_count(service_count, timeout=60), 3
        )
        summary["ready_stats"] = _gw_stats(gw.pid)
        summary["metrics_before_warm"] = gw.metrics_summary()
        sampler.track("gateway", gw.pid)
        sampler.start()

        warmed = 0
        for batch_target in warm_batches:
            if batch_target > service_count:
                continue
            urls = [
                f"{gw.base_url}/svc-{index:04d}/64"
                for index in range(warmed, batch_target)
            ]
            result = fetch_batch(urls, workers=16)
            warmed = batch_target
            time.sleep(0.6)
            entry = {
                "target_services": batch_target,
                "new_services": len(urls),
                "warm_result": result,
                "gateway": _gw_stats(gw.pid),
                "metrics": gw.metrics_summary(),
            }
            summary["batches"].append(entry)
            _save(summary, workdir / "summary.json")

        t0 = time.monotonic()
        wrk = run_wrk(
            f"{gw.base_url}/svc-{service_count // 2:04d}/64",
            threads=4,
            conns=200,
            duration=8,
        )
        t1 = time.monotonic()
        summary["wrk_service"] = {k: v for k, v in wrk.items() if k != "raw"}
        summary["wrk_cpu"] = sampler.summary(t0, t1)
        summary["final_gateway"] = _gw_stats(gw.pid)
        summary["final_metrics"] = gw.metrics_summary()
        summary["shutdown_seconds"] = round(gw.stop(), 3)
    finally:
        sampler.stop()
        if gw.proc is not None:
            gw.stop()
        _save(summary, workdir / "summary.json")
    return summary


# ---------------------------------------------------------------------------
# 场景三：单服务 1000 实例下不同 LB 策略与热切换
# ---------------------------------------------------------------------------


def scenario_lb_policies(
    workdir: Path,
    *,
    instance_count: int = 1000,
    policies: list[str] | None = None,
) -> dict[str, Any]:
    if policies is None:
        policies = [
            "round_robin",
            "weighted_round_robin",
            "random",
            "least_connections",
            "p2c",
            "consistent_hash",
        ]
    case_dir = ensure_dir(workdir / f"lb_{instance_count}_instances")
    endpoints = endpoint_pool(instance_count)
    instances = [{"ip": ip, "port": port, "weight": 100} for ip, port in endpoints]
    base_dynamic: dict[str, Any] = {
        "routes": [
            {
                "id": "big-route",
                "uri": "lb://big-svc",
                "order": 0,
                "predicates": {"path": ["/big/**"]},
                "strip_prefix": 1,
            }
        ],
        "global_plugins": [],
        "services": {
            "big-svc": {
                "lb_policy": "round_robin",
                "protocol": "http",
                "tls": False,
            }
        },
        "discovery_sources": [
            {
                "type": "Static",
                "id": "static-big",
                "enabled": True,
                "services": {"big-svc": instances},
            }
        ],
    }
    write_gateway_static_config(case_dir, dynamic_route=False)
    write_dynamic_config(case_dir, base_dynamic)

    from common import Gateway

    gw = Gateway(case_dir)
    summary: dict[str, Any] = {
        "scenario": "lb_policies",
        "instance_count": instance_count,
        "policies": [],
    }
    sampler = Sampler(interval=0.5)
    try:
        gw.start()
        summary["startup_seconds"] = round(gw.startup_seconds or 0.0, 3)
        summary["ready_stats"] = _gw_stats(gw.pid)
        warm = fetch_batch([f"{gw.base_url}/big/64"] * 20, workers=4)
        summary["warm"] = warm
        sampler.track("gateway", gw.pid)
        sampler.start()

        for policy in policies:
            log_offset = len(gw.log_text())
            switch_t0 = time.monotonic()
            if policy != "round_robin":
                updated = json.loads(json.dumps(base_dynamic))
                updated["services"]["big-svc"]["lb_policy"] = policy
                write_dynamic_config(case_dir, updated)
                wait_until(
                    lambda: "LB 策略原位热更新" in gw.log_text()[log_offset:],
                    timeout=5.0,
                    interval=0.05,
                    description=f"LB 策略切换为 {policy}",
                )
            switch_ms = (time.monotonic() - switch_t0) * 1000.0
            time.sleep(0.3)
            t0 = time.monotonic()
            wrk = run_wrk(f"{gw.base_url}/big/64", threads=4, conns=200, duration=6)
            t1 = time.monotonic()
            entry = {
                "policy": policy,
                "switch_ms": round(switch_ms, 2),
                "wrk": {k: v for k, v in wrk.items() if k != "raw"},
                "cpu": sampler.summary(t0, t1),
            }
            summary["policies"].append(entry)
            _save(summary, workdir / "summary.json")

        summary["final_gateway"] = _gw_stats(gw.pid)
        summary["shutdown_seconds"] = round(gw.stop(), 3)
    finally:
        sampler.stop()
        if gw.proc is not None:
            gw.stop()
        _save(summary, workdir / "summary.json")
    return summary


# ---------------------------------------------------------------------------
# 场景四：Nacos 正确性边界（SingleFlight / 空快照推送 / 服务增删检测延迟）
# ---------------------------------------------------------------------------


def scenario_correctness(workdir: Path, tmp_upstream_port: int = 18099) -> dict[str, Any]:
    from common import Gateway, UPSTREAM_BIN

    case_dir = ensure_dir(workdir / "nacos_correctness")
    reset_info = NacosServer.reset()
    client = NacosClient()
    summary: dict[str, Any] = {
        "scenario": "correctness",
        "nacos_reset": reset_info,
    }
    _save(summary, workdir / "summary.json")

    # 为验证「最后实例下线后快照是否清空」，准备一个独立可关闭的上游端口。
    import subprocess

    upstream_log = open(case_dir / "tmp-upstream.log", "wb")
    tmp_upstream = subprocess.Popen(
        [str(UPSTREAM_BIN), "--bind", "0.0.0.0", str(tmp_upstream_port)],
        stdout=upstream_log,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    wait_until(
        lambda: _port_open("127.0.0.1", tmp_upstream_port),
        timeout=5,
        description="临时上游监听",
    )

    try:
        client.register("sf-svc", *endpoint_pool(2)[0])
        client.register("sf-svc", *endpoint_pool(2)[1])
        client.register("empty-svc", "127.0.0.1", tmp_upstream_port)

        write_gateway_static_config(
            case_dir,
            dynamic_route=True,
            log_level="info,nacos_sdk=warn,tracing=warn",
        )
        write_dynamic_config(
            case_dir,
            {
                "routes": [],
                "global_plugins": [],
                "services": {},
                "discovery_sources": [
                    {
                        "type": "Nacos",
                        "id": "nacos-correctness",
                        "enabled": True,
                        "server_addr": "http://127.0.0.1:8848",
                        "group": "DEFAULT_GROUP",
                    }
                ],
            },
        )
        gw = Gateway(case_dir)
        try:
            gw.start()
            summary["startup_seconds"] = round(gw.startup_seconds or 0.0, 3)
            summary["route_settle_seconds"] = round(
                gw.wait_route_count(2, timeout=15), 3
            )

            # 1. 并发首请求 SingleFlight
            burst = _burst_get(f"{gw.base_url}/sf-svc/64", 100)
            log = gw.log_text()
            burst["first_hit_log_count"] = log.count(
                "首笔请求命中了服务 [sf-svc] 的路由"
            )
            burst["watch_init_log_count"] = log.count(
                "已成功为服务 [service=sf-svc] 建立实例变更 watch 监听"
            )
            summary["singleflight"] = burst
            _save(summary, workdir / "summary.json")

            # 2. 最后一个实例下线后，网关是否清空旧快照
            warm = fetch_batch([f"{gw.base_url}/empty-svc/64"] * 5, workers=2)
            summary["empty_warm"] = warm
            log_mark = len(gw.log_text())
            tmp_upstream.terminate()
            tmp_upstream.wait(timeout=3)
            client.deregister("empty-svc", "127.0.0.1", tmp_upstream_port)
            wait_until(
                lambda: len(
                    [h for h in client.list_instances("empty-svc") if h.get("healthy")]
                )
                == 0,
                timeout=10,
                description="Nacos 实例列表清空",
            )
            checks = []
            for wait_seconds in (2, 5, 8):
                time.sleep(
                    max(0.0, wait_seconds - (checks[-1]["after_seconds"] if checks else 0))
                )
                statuses = []
                latencies = []
                for _ in range(3):
                    t0 = time.monotonic()
                    try:
                        resp = requests.get(f"{gw.base_url}/empty-svc/64", timeout=10)
                        statuses.append(resp.status_code)
                    except requests.RequestException as exc:
                        statuses.append(str(exc)[:40])
                    latencies.append(round((time.monotonic() - t0) * 1000.0, 1))
                checks.append(
                    {
                        "after_seconds": wait_seconds,
                        "statuses": statuses,
                        "latency_ms": latencies,
                        "nacos_hosts": [
                            {
                                "ip": h.get("ip"),
                                "healthy": h.get("healthy"),
                                "enabled": h.get("enabled"),
                            }
                            for h in client.list_instances("empty-svc")
                        ],
                    }
                )
            summary["last_instance_offline"] = {
                "checks": checks,
                "sdk_warning_lines": [
                    line
                    for line in gw.log_text()[log_mark:].splitlines()
                    if "empty or error push" in line
                ][:5],
            }
            _save(summary, workdir / "summary.json")

            # 3. 服务新增/删除后的动态路由检测延迟（30 秒兜底轮询）
            route_before = gw.health().get("route_count")
            client.register("late-svc", *endpoint_pool(1)[0])
            t0 = time.monotonic()
            wait_until(
                lambda: int(gw.health().get("route_count", -1)) > route_before,
                timeout=45,
                interval=0.2,
                description="新增服务生成动态路由",
            )
            add_latency = time.monotonic() - t0
            late_resp = requests.get(f"{gw.base_url}/late-svc/64", timeout=5)
            client.deregister("late-svc", *endpoint_pool(1)[0])
            delete_service_with_retry(client, "late-svc")
            t0 = time.monotonic()
            wait_until(
                lambda: int(gw.health().get("route_count", -1)) == route_before,
                timeout=45,
                interval=0.2,
                description="删除服务回收动态路由",
            )
            remove_latency = time.monotonic() - t0
            summary["service_add_remove"] = {
                "add_detection_seconds": round(add_latency, 3),
                "late_service_status": late_resp.status_code,
                "remove_detection_seconds": round(remove_latency, 3),
            }
            summary["metrics"] = gw.metrics_summary()
            summary["gateway_log_tail"] = gw.log_tail(20)
            summary["shutdown_seconds"] = round(gw.stop(), 3)
        finally:
            if gw.proc is not None:
                gw.stop()
    finally:
        if tmp_upstream.poll() is None:
            tmp_upstream.terminate()
            try:
                tmp_upstream.wait(timeout=3)
            except Exception:  # noqa: BLE001
                tmp_upstream.kill()
        upstream_log.close()

    # 清理 Nacos 中本场景创建的服务
    try:
        for service in ("sf-svc", "empty-svc", "late-svc"):
            for host in client.list_instances(service):
                client.deregister(service, host["ip"], int(host["port"]))
            try:
                client.delete_service(service)
            except Exception:  # noqa: BLE001
                pass
    except Exception:  # noqa: BLE001
        pass
    _save(summary, workdir / "summary.json")
    return summary


def delete_service_with_retry(client: NacosClient, service: str, attempts: int = 10) -> None:
    last_error: Exception | None = None
    for _ in range(attempts):
        try:
            client.delete_service(service)
            return
        except Exception as exc:  # noqa: BLE001
            last_error = exc
            time.sleep(0.3)
    raise RuntimeError(f"删除 Nacos 服务 [{service}] 失败: {last_error}")


def _port_open(host: str, port: int) -> bool:
    import socket

    try:
        with socket.create_connection((host, port), timeout=0.5):
            return True
    except OSError:
        return False
