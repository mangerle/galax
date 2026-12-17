#!/usr/bin/env python3
"""Nacos 实例上下线压测驱动：按目标总操作速率并发执行注册/注销。"""

from __future__ import annotations

import threading
import time
from typing import Any

from common import NacosClient


class ChurnDriver:
    """在指定服务集合上循环执行「注册额外实例 / 注销额外实例」生成推送变更。"""

    def __init__(
        self,
        client: NacosClient,
        services: list[str],
        extra_endpoint: tuple[str, int],
        *,
        rate: float,
        workers: int | None = None,
    ):
        if not services:
            raise ValueError("服务集合不能为空")
        if rate <= 0:
            raise ValueError("目标速率必须大于 0")
        self.client = client
        self.services = list(services)
        self.extra_ip, self.extra_port = extra_endpoint
        self.rate = float(rate)
        worker_count = workers or min(64, max(1, int(rate)), len(self.services))
        self.worker_count = max(1, worker_count)
        self._slices = self._partition(self.services, self.worker_count)
        self._stop = threading.Event()
        self._lock = threading.Lock()
        self._ok = 0
        self._errors: list[str] = []
        self._latencies_ms: list[float] = []
        self._online: dict[str, bool] = {svc: False for svc in self.services}
        self._threads: list[threading.Thread] = []

    @staticmethod
    def _partition(items: list[str], buckets: int) -> list[list[str]]:
        result: list[list[str]] = [[] for _ in range(buckets)]
        for index, item in enumerate(items):
            result[index % buckets].append(item)
        return [bucket for bucket in result if bucket]

    def start(self) -> None:
        self._stop.clear()
        self._ok = 0
        self._errors = []
        self._latencies_ms = []
        self._online = {svc: False for svc in self.services}
        active_workers = len(self._slices)
        interval = active_workers / self.rate
        self._threads = [
            threading.Thread(
                target=self._worker,
                args=(bucket, interval),
                daemon=True,
                name=f"churn-{index}",
            )
            for index, bucket in enumerate(self._slices)
        ]
        for thread in self._threads:
            thread.start()

    def stop(self, *, cleanup: bool = True) -> None:
        self._stop.set()
        for thread in self._threads:
            thread.join(timeout=10)
        self._threads = []
        if cleanup:
            self._cleanup_online()

    def _worker(self, bucket: list[str], interval: float) -> None:
        index = 0
        next_deadline = time.monotonic()
        while not self._stop.is_set():
            now = time.monotonic()
            if now < next_deadline:
                self._stop.wait(min(next_deadline - now, 0.02))
                continue
            service = bucket[index % len(bucket)]
            index += 1
            t0 = time.monotonic()
            try:
                if self._online[service]:
                    self.client.deregister(service, self.extra_ip, self.extra_port)
                    self._online[service] = False
                else:
                    self.client.register(service, self.extra_ip, self.extra_port)
                    self._online[service] = True
                elapsed_ms = (time.monotonic() - t0) * 1000.0
                with self._lock:
                    self._ok += 1
                    self._latencies_ms.append(elapsed_ms)
            except Exception as exc:  # noqa: BLE001 - 保留现场并继续压测
                with self._lock:
                    if len(self._errors) < 20:
                        self._errors.append(f"{service}: {exc}")
            next_deadline += interval
            if next_deadline < time.monotonic():
                next_deadline = time.monotonic() + interval

    def _cleanup_online(self) -> None:
        online_services = [svc for svc, state in self._online.items() if state]
        if not online_services:
            return

        def cleanup_worker(items: list[str]) -> None:
            client = NacosClient()
            for svc in items:
                try:
                    client.deregister(svc, self.extra_ip, self.extra_port)
                except Exception:  # noqa: BLE001 - 清理失败不阻断主流程
                    pass

        buckets = self._partition(online_services, min(16, len(online_services)))
        threads = [
            threading.Thread(target=cleanup_worker, args=(bucket,), daemon=True)
            for bucket in buckets
        ]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join(timeout=20)
        self._online = {svc: False for svc in self.services}

    def stats(self, elapsed_seconds: float) -> dict[str, Any]:
        with self._lock:
            latencies = sorted(self._latencies_ms)
            ok = self._ok
            errors = list(self._errors)
        count = len(latencies)
        return {
            "target_rate": self.rate,
            "workers": self.worker_count,
            "elapsed_seconds": round(elapsed_seconds, 3),
            "ops_ok": ok,
            "ops_failed": len(errors),
            "actual_rate": round(ok / elapsed_seconds, 2) if elapsed_seconds > 0 else 0.0,
            "op_latency_ms_avg": round(sum(latencies) / count, 2) if count else 0.0,
            "op_latency_ms_p50": round(latencies[count // 2], 2) if count else 0.0,
            "op_latency_ms_p99": round(latencies[min(count - 1, int(count * 0.99))], 2)
            if count
            else 0.0,
            "op_latency_ms_max": round(latencies[-1], 2) if count else 0.0,
            "errors_sample": errors[:5],
        }
