#!/usr/bin/env python3
"""补充发现源与健康检查场景：主动健康检查、Eureka 轮询、DNS 周期解析。"""

from __future__ import annotations

import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import requests

from common import (
    Gateway,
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


def _metric_value(gateway: Gateway, name: str) -> float:
    text, _, _ = gateway.metrics()
    for line in text.splitlines():
        if line.startswith(name + " "):
            try:
                return float(line.rsplit(" ", 1)[1])
            except (IndexError, ValueError):
                return 0.0
    return 0.0


def _metric_snapshot(gateway: Gateway, extra_metrics: list[str]) -> dict[str, Any]:
    metrics = gateway.metrics_summary()
    metrics["health_extra"] = {
        name: round(_metric_value(gateway, name), 2) for name in extra_metrics
    }
    return metrics


def scenario_health_check(
    workdir: Path,
    *,
    instance_count: int = 1000,
    dead_instances: int = 10,
) -> dict[str, Any]:
    cases = [
        ("tcp_parallel", "tcp", True),
        ("http_parallel", "http", True),
    ]
    results: dict[str, Any] = {"scenario": "health_check", "cases": {}}
    for label, check_type, parallel in cases:
        case_dir = ensure_dir(workdir / f"health_{label}_{instance_count}")
        live_endpoints = endpoint_pool(instance_count)
        dead_endpoints = [
            ("127.0.0.1", 19090 + index) for index in range(dead_instances)
        ]
        instances = [
            {"ip": ip, "port": port, "weight": 100}
            for ip, port in live_endpoints
        ] + [
            {"ip": ip, "port": port, "weight": 100}
            for ip, port in dead_endpoints
        ]
        dynamic = {
            "routes": [
                {
                    "id": "hc-route",
                    "uri": "lb://hc-svc",
                    "order": 0,
                    "predicates": {"path": ["/hc/**"]},
                    "strip_prefix": 1,
                }
            ],
            "global_plugins": [],
            "services": {
                "hc-svc": {
                    "lb_policy": "round_robin",
                    "protocol": "http",
                    "tls": False,
                    "health_check": {
                        "type": check_type,
                        "path": "/health",
                        "interval_secs": 2,
                        "timeout_ms": 1000,
                        "consecutive_success": 2,
                        "consecutive_failure": 3,
                        "parallel": parallel,
                    },
                }
            },
            "discovery_sources": [
                {
                    "type": "Static",
                    "id": "static-health",
                    "enabled": True,
                    "services": {"hc-svc": instances},
                }
            ],
        }
        write_gateway_static_config(case_dir, dynamic_route=False)
        write_dynamic_config(case_dir, dynamic)
        gw = Gateway(case_dir)
        sampler = Sampler(interval=0.5)
        summary: dict[str, Any] = {
            "label": label,
            "check_type": check_type,
            "parallel": parallel,
            "total_instances": len(instances),
            "dead_instances": dead_instances,
            "total_health_map_instances": len(instances),
        }
        try:
            gw.start()
            summary["startup_seconds"] = round(gw.startup_seconds or 0.0, 3)
            # 负载均衡器为懒加载，先制造首请求建立 LB 并启动主动探活
            summary["lb_init"] = fetch_batch([f"{gw.base_url}/hc/64"] * 10, workers=4)
            # 等待 10 个不可达实例完成连续失败判定
            wait_until(
                lambda: _metric_value(gw, "galax_hc_failures_total") >= dead_instances,
                timeout=20,
                interval=0.5,
                description="主动健康检查识别不可达实例",
            )
            summary["hc_failures_after_detect"] = _metric_value(
                gw, "galax_hc_failures_total"
            )
            warm = fetch_batch([f"{gw.base_url}/hc/64"] * 50, workers=8)
            summary["warm"] = warm
            sampler.track("gateway", gw.pid)
            sampler.start()
            idle_t0 = time.monotonic()
            time.sleep(8.0)
            idle_t1 = time.monotonic()
            summary["idle_window"] = sampler.summary(idle_t0, idle_t1)
            summary["idle_gateway"] = _proc_view(gw.pid)
            summary["metrics"] = _metric_snapshot(
                gw,
                [
                    "galax_hc_failures_total",
                    "galax_hc_recoveries_total",
                ],
            )
            wrk_t0 = time.monotonic()
            wrk = run_wrk(f"{gw.base_url}/hc/64", threads=4, conns=200, duration=6)
            wrk_t1 = time.monotonic()
            summary["wrk"] = {k: v for k, v in wrk.items() if k != "raw"}
            summary["wrk_window"] = sampler.summary(wrk_t0, wrk_t1)
            summary["final_gateway"] = _proc_view(gw.pid)
            summary["shutdown_seconds"] = round(gw.stop(), 3)
        finally:
            sampler.stop()
            if gw.proc is not None:
                gw.stop()
        results["cases"][label] = summary
        _save(results, workdir / "summary.json")
    return results


class EurekaMock:
    """最小 Eureka /eureka/apps JSON 服务端，用于刷新与检测延迟测试。"""

    def __init__(self, port: int):
        self.port = port
        self._payload = b"{}"
        self._lock = threading.Lock()
        self.requests = 0
        self._server = ThreadingHTTPServer(("127.0.0.1", port), self._handler())
        self._server.daemon_threads = True
        self._server.mock = self
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def set_payload(self, payload: bytes) -> None:
        with self._lock:
            self._payload = payload

    def get_payload(self) -> bytes:
        with self._lock:
            return self._payload

    def _handler(self) -> type[BaseHTTPRequestHandler]:
        mock = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                mock.requests += 1
                body = mock.get_payload()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                return

        return Handler

    def stop(self) -> None:
        self._server.shutdown()
        self._server.server_close()


def _eureka_payload(service_names: list[str], endpoints: list[tuple[str, int]]) -> bytes:
    applications = []
    for name in service_names:
        instances = []
        for index, (ip, port) in enumerate(endpoints):
            instances.append(
                {
                    "instanceId": f"{name}#{index}",
                    "ipAddr": ip,
                    "port": {"$": port, "@enabled": "true"},
                    "status": "UP",
                    "metadata": {},
                }
            )
        applications.append({"name": name.upper(), "instance": instances})
    payload = {
        "applications": {
            "apps_hashcode": f"UP_{len(service_names) * len(endpoints)}_",
            "application": applications,
        }
    }
    return json.dumps(payload, ensure_ascii=False).encode()


def scenario_eureka(workdir: Path, *, service_count: int = 200, per_service: int = 10) -> dict[str, Any]:
    case_dir = ensure_dir(workdir / f"eureka_{service_count}x{per_service}")
    port = 18761
    endpoints = endpoint_pool(per_service)
    initial_services = [f"eu-svc-{index:04d}" for index in range(1, service_count + 1)]
    mock = EurekaMock(port)
    mock.set_payload(_eureka_payload(initial_services, endpoints))
    summary: dict[str, Any] = {
        "scenario": "eureka",
        "service_count": service_count,
        "per_service": per_service,
        "total_instances": service_count * per_service,
        "payload_bytes": len(mock.get_payload()),
    }
    _save(summary, workdir / "summary.json")

    dynamic = {
        "routes": [],
        "global_plugins": [],
        "services": {},
        "discovery_sources": [
            {
                "type": "Eureka",
                "id": "eureka-bench",
                "enabled": True,
                "service_urls": [f"http://127.0.0.1:{port}/eureka"],
                "refresh_interval_secs": 1,
            }
        ],
    }
    write_gateway_static_config(case_dir, dynamic_route=True)
    write_dynamic_config(case_dir, dynamic)
    gw = Gateway(case_dir)
    sampler = Sampler(interval=0.5)
    try:
        gw.start()
        summary["startup_seconds"] = round(gw.startup_seconds or 0.0, 3)
        summary["route_settle_seconds"] = round(
            gw.wait_route_count(service_count, timeout=20), 3
        )
        summary["ready_gateway"] = _proc_view(gw.pid)
        warm = fetch_batch(
            [f"{gw.base_url}/{name}/64" for name in initial_services], workers=16
        )
        summary["warm"] = warm
        sampler.track("gateway", gw.pid)
        sampler.start()
        req_before = mock.requests
        idle_t0 = time.monotonic()
        time.sleep(10.0)
        idle_t1 = time.monotonic()
        idle_requests = mock.requests - req_before
        summary["idle_window"] = sampler.summary(idle_t0, idle_t1)
        summary["eureka_requests_in_10s"] = idle_requests
        summary["idle_gateway"] = _proc_view(gw.pid)
        wrk_t0 = time.monotonic()
        wrk = run_wrk(
            f"{gw.base_url}/{initial_services[service_count // 2]}/64",
            threads=4,
            conns=200,
            duration=6,
        )
        wrk_t1 = time.monotonic()
        summary["wrk"] = {k: v for k, v in wrk.items() if k != "raw"}
        summary["wrk_window"] = sampler.summary(wrk_t0, wrk_t1)
        summary["metrics"] = gw.metrics_summary()

        added_services = [
            f"eu-svc-{service_count + index:04d}" for index in range(1, 11)
        ]
        change_t0 = time.monotonic()
        mock.set_payload(_eureka_payload(initial_services + added_services, endpoints))
        wait_until(
            lambda: int(gw.health().get("route_count", -1)) == service_count + 10,
            timeout=15,
            interval=0.1,
            description="Eureka 新增服务路由生效",
        )
        change_t1 = time.monotonic()
        added_resp = requests.get(f"{gw.base_url}/{added_services[0]}/64", timeout=5)
        removed_services = initial_services[:10]
        remaining = initial_services[10:] + added_services
        remove_t0 = time.monotonic()
        mock.set_payload(_eureka_payload(remaining, endpoints))
        wait_until(
            lambda: int(gw.health().get("route_count", -1))
            == len(initial_services) + 10 - 10,
            timeout=15,
            interval=0.1,
            description="Eureka 删除服务路由回收",
        )
        remove_t1 = time.monotonic()
        removed_resp = requests.get(f"{gw.base_url}/{removed_services[0]}/64", timeout=5)
        summary["service_change"] = {
            "added_detection_seconds": round(change_t1 - change_t0, 3),
            "removed_detection_seconds": round(remove_t1 - remove_t0, 3),
            "added_service_status": added_resp.status_code,
            "removed_service_status": removed_resp.status_code,
            "change_window": sampler.summary(change_t0, remove_t1),
        }
        summary["final_gateway"] = _proc_view(gw.pid)
        summary["shutdown_seconds"] = round(gw.stop(), 3)
    finally:
        sampler.stop()
        if gw.proc is not None:
            gw.stop()
        mock.stop()
        _save(summary, workdir / "summary.json")
    return summary


def scenario_dns(workdir: Path) -> dict[str, Any]:
    case_dir = ensure_dir(workdir / "dns_localhost")
    dynamic = {
        "routes": [
            {
                "id": "dns-route",
                "uri": "lb://dns-svc",
                "order": 0,
                "predicates": {"path": ["/dns/**"]},
                "strip_prefix": 1,
            }
        ],
        "global_plugins": [],
        "services": {
            "dns-svc": {"lb_policy": "round_robin", "protocol": "http", "tls": False}
        },
        "discovery_sources": [
            {
                "type": "Dns",
                "id": "dns-bench",
                "enabled": True,
                "service_name": "dns-svc",
                "domain": "localhost",
                "port": 18080,
                "resolve_interval_secs": 1,
                "ip_version": "ipv4",
            }
        ],
    }
    write_gateway_static_config(case_dir, dynamic_route=False)
    write_dynamic_config(case_dir, dynamic)
    gw = Gateway(case_dir)
    sampler = Sampler(interval=0.5)
    summary: dict[str, Any] = {"scenario": "dns"}
    try:
        gw.start()
        summary["startup_seconds"] = round(gw.startup_seconds or 0.0, 3)
        wait_until(
            lambda: requests.get(f"{gw.base_url}/dns/64", timeout=3).status_code == 200,
            timeout=10,
            interval=0.2,
            description="DNS 发现服务可用",
        )
        sampler.track("gateway", gw.pid)
        sampler.start()
        t0 = time.monotonic()
        time.sleep(6.0)
        t1 = time.monotonic()
        summary["idle_window"] = sampler.summary(t0, t1)
        summary["idle_gateway"] = _proc_view(gw.pid)
        summary["metrics"] = gw.metrics_summary()
        summary["shutdown_seconds"] = round(gw.stop(), 3)
    finally:
        sampler.stop()
        if gw.proc is not None:
            gw.stop()
        _save(summary, workdir / "summary.json")
    return summary
