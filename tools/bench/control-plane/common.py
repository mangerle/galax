#!/usr/bin/env python3
"""Galax 服务侧压测公共工具：进程管理、Nacos 客户端、采样器与 wrk 解析。"""

from __future__ import annotations

import json
import os
import re
import shutil
import signal
import socket
import subprocess
import threading
import time
from pathlib import Path
from typing import Any, Callable, Iterable

import requests
import yaml

SERVICE_DIR = Path(__file__).resolve().parent
REPO_ROOT = SERVICE_DIR.parents[2]
GALAX_BIN = REPO_ROOT / "target" / "bench-release" / "galax"
UPSTREAM_BIN = SERVICE_DIR.parent / "echo-server" / "target" / "release" / "echo-server"
RESULTS_ROOT = SERVICE_DIR / "results"
NACOS_HOME = Path("/home/wangle/.cache/galax-bench-nacos/server/nacos")
NACOS_JAVA_HOME = "/usr/lib/jvm/java-8-openjdk-amd64"
NACOS_BASE = "http://127.0.0.1:8848"
NACOS_PID_FILE = Path("/home/wangle/.cache/galax-bench-nacos/nacos.pid")
NACOS_NOTEBOOK_CACHE = Path("/home/wangle/nacos/naming")

GATEWAY_HTTP_PORT = 18000
GATEWAY_OBS_PORT = 19000
UPSTREAM_PORTS = [18080, 18081, 18082, 18083, 18084]
CLK_TCK = os.sysconf("SC_CLK_TCK")


class BenchError(RuntimeError):
    """压测编排失败的统一异常类型。"""


def ensure_dir(path: Path) -> Path:
    path.mkdir(parents=True, exist_ok=True)
    return path


def wait_until(
    predicate: Callable[[], Any],
    timeout: float,
    interval: float = 0.1,
    description: str = "条件",
) -> Any:
    """轮询等待谓词返回真值；超时抛出 BenchError。"""
    deadline = time.monotonic() + timeout
    last_error: Exception | None = None
    while time.monotonic() < deadline:
        try:
            value = predicate()
            if value:
                return value
        except Exception as exc:  # noqa: BLE001 - 轮询期间的瞬时网络/解析错误可重试
            last_error = exc
        time.sleep(interval)
    detail = f"，最后一次异常: {last_error}" if last_error else ""
    raise BenchError(f"等待{description}超时（{timeout}s）{detail}")


_local = threading.local()


def thread_session() -> requests.Session:
    """每个线程复用独立连接池，避免高频登记时反复握手。"""
    session = getattr(_local, "session", None)
    if session is None:
        session = requests.Session()
        adapter = requests.adapters.HTTPAdapter(pool_connections=4, pool_maxsize=8)
        session.mount("http://", adapter)
        session.mount("https://", adapter)
        _local.session = session
    return session


def atomic_write_text(path: Path, content: str) -> None:
    tmp = path.with_name(f".{path.name}.tmp")
    tmp.write_text(content, encoding="utf-8")
    os.replace(tmp, path)


def write_gateway_static_config(
    workdir: Path,
    *,
    dynamic_route: bool,
    log_level: str = "info,nacos_sdk=error,tracing=warn",
    threads: int = 8,
    background_threads: int = 2,
    filename: str = "gateway.yaml",
    dynamic_config: dict[str, Any] | None = None,
) -> Path:
    """生成压测用静态启动配置：关闭 TLS 与访问日志，开启独立可观测端口。"""
    if dynamic_config is None:
        dynamic_config = {"type": "File", "path": "./dynamic.yaml"}
    dynamic_block = yaml.safe_dump(
        {"dynamic_config": dynamic_config},
        allow_unicode=True,
        sort_keys=False,
        default_flow_style=False,
    ).rstrip()
    content = f"""# 压测专用静态配置（自动生成）
http:
  enabled: true
  host: 127.0.0.1
  port: {GATEWAY_HTTP_PORT}
tls:
  enabled: false
dynamic_route: {str(dynamic_route).lower()}
background_threads: {background_threads}
pingora:
  threads: {threads}
  daemon: false
  error_log: "./pingora-error.log"
  upstream_keepalive_pool_size: 512
  grace_period_seconds: 3
timeout:
  idle: 60
  tcp_keepalive:
    idle: 30
    interval: 10
    count: 3
log:
  level: "{log_level}"
  format: compact
  file:
    enabled: false
  console:
    enabled: true
    target: stdout
  access_log:
    enabled: false
observability:
  enabled: true
  host: 127.0.0.1
  port: {GATEWAY_OBS_PORT}
{dynamic_block}
"""
    path = workdir / filename
    path.write_text(content, encoding="utf-8")
    return path


def write_dynamic_config(workdir: Path, config: dict[str, Any]) -> Path:
    """以原子替换写入动态配置；关闭排序以保持生成结构可读。"""
    path = workdir / "dynamic.yaml"
    content = yaml.safe_dump(
        config,
        allow_unicode=True,
        sort_keys=False,
        default_flow_style=False,
        width=10000,
    )
    tmp = workdir / ".dynamic.yaml.tmp"
    tmp.write_text(content, encoding="utf-8")
    os.replace(tmp, path)
    return path


class Upstream:
    """多端口回显上游进程管理器。"""

    def __init__(self, log_path: Path):
        self.log_path = log_path
        self.proc: subprocess.Popen[bytes] | None = None

    def start(self) -> "Upstream":
        log_file = open(self.log_path, "wb")
        self.proc = subprocess.Popen(
            [str(UPSTREAM_BIN), "--bind", "0.0.0.0", *[str(p) for p in UPSTREAM_PORTS]],
            stdout=log_file,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        for port in (UPSTREAM_PORTS[0], UPSTREAM_PORTS[-1]):
            wait_until(
                lambda p=port: _tcp_reachable("127.0.0.1", p),
                timeout=10,
                interval=0.1,
                description=f"上游端口 {port} 监听",
            )
        return self

    def stop(self) -> None:
        if self.proc is None:
            return
        _terminate_process(self.proc, grace=3.0)
        self.proc = None


def _tcp_reachable(host: str, port: int) -> bool:
    try:
        with socket.create_connection((host, port), timeout=0.5):
            return True
    except OSError:
        return False


def _terminate_process(proc: subprocess.Popen[bytes], grace: float) -> float:
    """发送 SIGTERM 并等待退出，超时后 SIGKILL；返回退出耗时秒数。"""
    if proc.poll() is not None:
        return 0.0
    t0 = time.monotonic()
    proc.terminate()
    try:
        proc.wait(timeout=grace)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)
    return time.monotonic() - t0


class Gateway:
    """galax 网关进程管理器与只读接口封装。"""

    def __init__(self, workdir: Path):
        self.workdir = workdir
        self.log_path = workdir / "gateway.log"
        self.proc: subprocess.Popen[bytes] | None = None
        self.startup_seconds: float | None = None
        self._log_file = None

    @property
    def pid(self) -> int:
        if self.proc is None:
            raise BenchError("网关尚未启动")
        return self.proc.pid

    @property
    def base_url(self) -> str:
        return f"http://127.0.0.1:{GATEWAY_HTTP_PORT}"

    @property
    def obs_url(self) -> str:
        return f"http://127.0.0.1:{GATEWAY_OBS_PORT}"

    def start(self, timeout: float = 180.0) -> "Gateway":
        self._log_file = open(self.log_path, "wb")
        t0 = time.monotonic()
        self.proc = subprocess.Popen(
            [str(GALAX_BIN), "-c", "gateway.yaml"],
            cwd=self.workdir,
            stdout=self._log_file,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                tail = self.log_tail(40)
                raise BenchError(f"网关提前退出（code={self.proc.returncode}）:\n{tail}")
            try:
                resp = requests.get(f"{self.obs_url}/ready", timeout=1.0)
                if resp.status_code == 200:
                    self.startup_seconds = time.monotonic() - t0
                    return self
            except requests.RequestException:
                pass
            time.sleep(0.05)
        raise BenchError(f"等待网关就绪超时:\n{self.log_tail(40)}")

    def stop(self, grace: float = 30.0) -> float:
        if self.proc is None:
            return 0.0
        elapsed = _terminate_process(self.proc, grace=grace)
        self.proc = None
        if self._log_file is not None:
            self._log_file.close()
            self._log_file = None
        return elapsed

    def health(self) -> dict[str, Any]:
        resp = requests.get(f"{self.obs_url}/health", timeout=3.0)
        resp.raise_for_status()
        return resp.json()

    def log_text(self) -> str:
        if not self.log_path.exists():
            return ""
        return self.log_path.read_text(encoding="utf-8", errors="replace")

    def log_tail(self, lines: int = 30) -> str:
        return "\n".join(self.log_text().splitlines()[-lines:])

    def metrics(self) -> tuple[str, float, int]:
        """返回 /metrics 文本、抓取耗时毫秒、响应字节数。"""
        t0 = time.monotonic()
        resp = requests.get(f"{self.obs_url}/metrics", timeout=10.0)
        elapsed_ms = (time.monotonic() - t0) * 1000.0
        resp.raise_for_status()
        return resp.text, elapsed_ms, len(resp.content)

    def metrics_summary(self) -> dict[str, Any]:
        text, elapsed_ms, size = self.metrics()
        series = [line for line in text.splitlines() if line and not line.startswith("#")]
        watch_connected = sum(
            1 for line in series if line.startswith("galax_lb_instance_watch_connected{")
        )
        discovery_connected = sum(
            1 for line in series if line.startswith("galax_discovery_watch_connected{")
        )
        reconnect_total = _metric_value(text, "galax_discovery_watch_reconnects_total")
        reconnect_failures = _metric_value(
            text, "galax_discovery_watch_reconnect_failures_total"
        )
        return {
            "scrape_ms": round(elapsed_ms, 3),
            "bytes": size,
            "series_count": len(series),
            "lb_watch_connected_series": watch_connected,
            "discovery_watch_connected_series": discovery_connected,
            "watch_reconnects_total": reconnect_total,
            "watch_reconnect_failures_total": reconnect_failures,
        }

    def wait_route_count(self, expected: int, timeout: float = 60.0) -> float:
        """等待 health.route_count 达到期望值，返回耗时秒数。"""
        t0 = time.monotonic()

        def _check() -> bool:
            try:
                return int(self.health().get("route_count", -1)) == expected
            except (requests.RequestException, ValueError):
                return False

        wait_until(_check, timeout=timeout, interval=0.1, description=f"路由数到达 {expected}")
        return time.monotonic() - t0


def _metric_value(text: str, name: str) -> float:
    for line in text.splitlines():
        if line.startswith(name + " "):
            try:
                return float(line.rsplit(" ", 1)[1])
            except (IndexError, ValueError):
                return 0.0
    return 0.0


class NacosServer:
    """本地 Nacos standalone 进程启停与数据重置。"""

    @staticmethod
    def pid() -> int | None:
        try:
            out = subprocess.check_output(
                ["pgrep", "-f", "nacos-server.jar"], text=True
            ).strip()
        except subprocess.CalledProcessError:
            return None
        pids = [int(line) for line in out.splitlines() if line.strip().isdigit()]
        return pids[0] if pids else None

    @classmethod
    def stop(cls, timeout: float = 30.0) -> float:
        pid = cls.pid()
        if pid is None:
            return 0.0
        t0 = time.monotonic()
        env = cls._env()
        subprocess.run(
            ["bash", "bin/shutdown.sh"],
            cwd=NACOS_HOME,
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=15,
            check=False,
        )
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if cls.pid() is None:
                return time.monotonic() - t0
            time.sleep(0.2)
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        time.sleep(0.5)
        return time.monotonic() - t0

    @staticmethod
    def _env() -> dict[str, str]:
        env = os.environ.copy()
        env["JAVA_HOME"] = NACOS_JAVA_HOME
        env["PATH"] = f"{NACOS_JAVA_HOME}/bin:" + env.get("PATH", "")
        env["CUSTOM_NACOS_MEMORY"] = "-Xms1g -Xmx1g -Xmn512m"
        return env

    @classmethod
    def reset(cls, timeout: float = 90.0) -> dict[str, Any]:
        """停止 Nacos、清空嵌入存储与 SDK 本地缓存后重新启动。"""
        stop_seconds = cls.stop()
        data_dir = NACOS_HOME / "data"
        if data_dir.exists():
            shutil.rmtree(data_dir)
        logs_dir = NACOS_HOME / "logs"
        if logs_dir.exists():
            for item in logs_dir.iterdir():
                if item.is_file():
                    item.unlink(missing_ok=True)
        if NACOS_NOTEBOOK_CACHE.exists():
            shutil.rmtree(NACOS_NOTEBOOK_CACHE)
        t0 = time.monotonic()
        subprocess.run(
            ["bash", "bin/startup.sh", "-m", "standalone"],
            cwd=NACOS_HOME,
            env=cls._env(),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=30,
            check=True,
        )
        wait_until(cls.is_ready, timeout=timeout, interval=0.5, description="Nacos 就绪")
        return {
            "stop_seconds": round(stop_seconds, 3),
            "start_seconds": round(time.monotonic() - t0, 3),
            "pid": cls.pid(),
        }

    @classmethod
    def start(cls, timeout: float = 90.0) -> dict[str, Any]:
        """在保留现有数据目录的前提下启动 Nacos。"""
        if cls.pid() is not None:
            return {"pid": cls.pid(), "start_seconds": 0.0}
        t0 = time.monotonic()
        subprocess.run(
            ["bash", "bin/startup.sh", "-m", "standalone"],
            cwd=NACOS_HOME,
            env=cls._env(),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=30,
            check=True,
        )
        wait_until(cls.is_ready, timeout=timeout, interval=0.5, description="Nacos 就绪")
        return {"pid": cls.pid(), "start_seconds": round(time.monotonic() - t0, 3)}

    @staticmethod
    def is_ready() -> bool:
        try:
            resp = requests.get(f"{NACOS_BASE}/nacos/v1/console/health/readiness", timeout=1.0)
            return resp.status_code == 200
        except requests.RequestException:
            return False


class NacosClient:
    """Nacos v1 OpenAPI 轻量客户端（线程安全，线程内复用 HTTP 连接）。"""

    def __init__(self, base: str = NACOS_BASE):
        self.base = base.rstrip("/")

    def _request(
        self,
        method: str,
        path: str,
        *,
        params: dict[str, Any] | None = None,
        data: dict[str, Any] | None = None,
        timeout: float = 15.0,
        retries: int = 2,
    ) -> str:
        session = thread_session()
        last_error: Exception | None = None
        for attempt in range(retries + 1):
            try:
                resp = session.request(
                    method,
                    self.base + path,
                    params=params,
                    data=data,
                    timeout=timeout,
                )
                if resp.status_code >= 400:
                    raise BenchError(
                        f"Nacos {method} {path} 失败: HTTP {resp.status_code} {resp.text[:200]}"
                    )
                return resp.text
            except (requests.RequestException, BenchError) as exc:
                last_error = exc
                if attempt == retries:
                    break
                time.sleep(0.1 * (attempt + 1))
        raise BenchError(f"Nacos {method} {path} 请求失败: {last_error}")

    def register(
        self,
        service: str,
        ip: str,
        port: int,
        *,
        enabled: bool = True,
        weight: float = 1.0,
    ) -> None:
        self._request(
            "POST",
            "/nacos/v1/ns/instance",
            data={
                "serviceName": service,
                "ip": ip,
                "port": port,
                "weight": weight,
                "enabled": str(enabled).lower(),
                "healthy": "true",
                "ephemeral": "false",
                "clusterName": "DEFAULT",
            },
        )

    def deregister(self, service: str, ip: str, port: int) -> None:
        self._request(
            "DELETE",
            "/nacos/v1/ns/instance",
            params={
                "serviceName": service,
                "ip": ip,
                "port": port,
                "ephemeral": "false",
                "clusterName": "DEFAULT",
            },
        )

    def update(
        self,
        service: str,
        ip: str,
        port: int,
        *,
        enabled: bool,
        weight: float = 1.0,
    ) -> None:
        self._request(
            "PUT",
            "/nacos/v1/ns/instance",
            data={
                "serviceName": service,
                "ip": ip,
                "port": port,
                "weight": weight,
                "enabled": str(enabled).lower(),
                "healthy": "true",
                "ephemeral": "false",
                "clusterName": "DEFAULT",
            },
        )

    def list_instances(self, service: str) -> list[dict[str, Any]]:
        text = self._request(
            "GET",
            "/nacos/v1/ns/instance/list",
            params={"serviceName": service},
        )
        data = json.loads(text)
        return data.get("hosts", [])

    def list_services(self, page_size: int = 1000) -> list[str]:
        all_services: list[str] = []
        page = 1
        while True:
            text = self._request(
                "GET",
                "/nacos/v1/ns/service/list",
                params={
                    "pageNo": page,
                    "pageSize": page_size,
                    "groupName": "DEFAULT_GROUP",
                },
            )
            data = json.loads(text)
            doms = data.get("doms", [])
            all_services.extend(doms)
            if len(doms) < page_size:
                break
            page += 1
        return all_services

    def delete_service(self, service: str) -> None:
        self._request(
            "DELETE",
            "/nacos/v1/ns/service",
            params={"serviceName": service, "groupName": "DEFAULT_GROUP"},
        )

    def register_many(
        self,
        items: Iterable[tuple[str, str, int]],
        *,
        workers: int = 32,
    ) -> dict[str, Any]:
        """并发批量注册实例，返回成功数、失败数与耗时。"""
        return self._batch(items, workers, lambda svc, ip, port: self.register(svc, ip, port))

    def deregister_many(
        self,
        items: Iterable[tuple[str, str, int]],
        *,
        workers: int = 32,
    ) -> dict[str, Any]:
        return self._batch(
            items, workers, lambda svc, ip, port: self.deregister(svc, ip, port)
        )

    def _batch(
        self,
        items: Iterable[tuple[str, str, int]],
        workers: int,
        action: Callable[[str, str, int], None],
    ) -> dict[str, Any]:
        item_list = list(items)
        if not item_list:
            return {"ok": 0, "failed": 0, "elapsed_seconds": 0.0, "errors": []}
        chunk_size = max(1, (len(item_list) + workers - 1) // workers)
        chunks = [
            item_list[i : i + chunk_size] for i in range(0, len(item_list), chunk_size)
        ]
        ok = 0
        errors: list[str] = []
        lock = threading.Lock()
        t0 = time.monotonic()

        def run_chunk(chunk: list[tuple[str, str, int]]) -> None:
            nonlocal ok
            local_ok = 0
            local_errors: list[str] = []
            for svc, ip, port in chunk:
                try:
                    action(svc, ip, port)
                    local_ok += 1
                except Exception as exc:  # noqa: BLE001 - 统计失败并继续批量灌入
                    local_errors.append(f"{svc}/{ip}:{port}: {exc}")
            with lock:
                ok += local_ok
                errors.extend(local_errors)

        threads = [
            threading.Thread(target=run_chunk, args=(chunk,), daemon=True)
            for chunk in chunks
        ]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        return {
            "ok": ok,
            "failed": len(errors),
            "elapsed_seconds": round(time.monotonic() - t0, 3),
            "errors": errors[:10],
        }


def endpoint_pool(count: int) -> list[tuple[str, int]]:
    """生成 count 个可达的回环实例地址（250 个回环 IP × 多个监听端口）。"""
    if count > 250 * len(UPSTREAM_PORTS):
        raise BenchError(f"实例数 {count} 超过回环地址池上限 {250 * len(UPSTREAM_PORTS)}")
    endpoints = []
    for index in range(count):
        ip = f"127.0.0.{2 + index % 250}"
        port = UPSTREAM_PORTS[index // 250]
        endpoints.append((ip, port))
    return endpoints


class Sampler:
    """后台采样指定进程的 CPU、RSS、线程数与 FD 数。"""

    def __init__(self, interval: float = 0.5):
        self.interval = interval
        self._pids: dict[str, int] = {}
        self._history: list[dict[str, Any]] = []
        self._lock = threading.Lock()
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None
        self._prev_ticks: dict[str, tuple[int, float]] = {}

    def track(self, name: str, pid: int) -> None:
        self._pids[name] = pid
        self._prev_ticks.pop(name, None)

    def untrack(self, name: str) -> None:
        self._pids.pop(name, None)
        self._prev_ticks.pop(name, None)

    def start(self) -> "Sampler":
        self._stop.clear()
        self._sample_once()
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()
        return self

    def stop(self) -> None:
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=2)
            self._thread = None

    def reset(self) -> None:
        with self._lock:
            self._history.clear()

    def history(self) -> list[dict[str, Any]]:
        """返回采样历史副本，供长稳压测导出 RSS/CPU 时间序列。"""
        with self._lock:
            return list(self._history)

    def _run(self) -> None:
        while not self._stop.wait(self.interval):
            self._sample_once()

    def _sample_once(self) -> None:
        now = time.monotonic()
        record: dict[str, Any] = {"t": round(now, 3), "procs": {}}
        with self._lock:
            pids = dict(self._pids)
        for name, pid in pids.items():
            stats = read_proc_stats(pid)
            if stats is None:
                continue
            prev = self._prev_ticks.get(name)
            cpu_pct = 0.0
            if prev is not None and now > prev[1]:
                delta_ticks = stats["cpu_ticks"] - prev[0]
                cpu_pct = delta_ticks / CLK_TCK / (now - prev[1]) * 100.0
            self._prev_ticks[name] = (stats["cpu_ticks"], now)
            stats["cpu_pct"] = round(cpu_pct, 2)
            record["procs"][name] = stats
        with self._lock:
            self._history.append(record)

    def summary(self, t_start: float | None = None, t_end: float | None = None) -> dict[str, Any]:
        """按进程聚合指定时间窗内的采样指标。"""
        with self._lock:
            records = list(self._history)
        window = [
            rec
            for rec in records
            if (t_start is None or rec["t"] >= t_start)
            and (t_end is None or rec["t"] <= t_end)
        ]
        result: dict[str, Any] = {"samples": len(window), "procs": {}}
        names = sorted({name for rec in window for name in rec["procs"]})
        for name in names:
            values = [rec["procs"][name] for rec in window if name in rec["procs"]]
            if not values:
                continue
            rss = [v["rss_kb"] for v in values]
            cpu = [v["cpu_pct"] for v in values]
            threads = [v["threads"] for v in values]
            fds = [v["fds"] for v in values]
            result["procs"][name] = {
                "rss_mb_avg": round(sum(rss) / len(rss) / 1024, 2),
                "rss_mb_min": round(min(rss) / 1024, 2),
                "rss_mb_max": round(max(rss) / 1024, 2),
                "cpu_pct_avg": round(sum(cpu) / len(cpu), 2),
                "cpu_pct_max": round(max(cpu), 2),
                "threads_avg": round(sum(threads) / len(threads), 1),
                "threads_max": max(threads),
                "fds_avg": round(sum(fds) / len(fds), 1),
                "fds_max": max(fds),
            }
        return result


def read_proc_stats(pid: int) -> dict[str, int] | None:
    """读取 /proc/<pid> 的 CPU ticks、RSS、线程数与 FD 数。"""
    try:
        stat_text = Path(f"/proc/{pid}/stat").read_text()
        status_text = Path(f"/proc/{pid}/status").read_text()
        fds = len(os.listdir(f"/proc/{pid}/fd"))
    except (FileNotFoundError, ProcessLookupError, PermissionError, OSError):
        return None
    rparen = stat_text.rfind(")")
    fields = stat_text[rparen + 2 :].split()
    utime = int(fields[11])
    stime = int(fields[12])
    rss_kb = 0
    threads = 0
    for line in status_text.splitlines():
        if line.startswith("VmRSS:"):
            rss_kb = int(line.split()[1])
        elif line.startswith("Threads:"):
            threads = int(line.split()[1])
    return {
        "cpu_ticks": utime + stime,
        "rss_kb": rss_kb,
        "threads": threads,
        "fds": fds,
    }


def run_wrk(
    url: str,
    *,
    threads: int = 4,
    conns: int = 200,
    duration: int = 8,
    timeout: float | None = None,
) -> dict[str, Any]:
    """执行 wrk 并解析吞吐与延迟分布。"""
    cmd = [
        "wrk",
        f"-t{threads}",
        f"-c{conns}",
        f"-d{duration}s",
        "--latency",
        url,
    ]
    result = subprocess.run(
        cmd,
        capture_output=True,
        text=True,
        timeout=timeout or duration + 30,
        check=False,
    )
    text = result.stdout + result.stderr
    parsed: dict[str, Any] = {
        "url": url,
        "threads": threads,
        "conns": conns,
        "duration": duration,
        "raw": text,
    }
    patterns = {
        "qps": r"Requests/sec:\s+([\d.]+)",
        "transfer": r"Transfer/sec:\s+([\d.]+\w+)",
        "latency_avg": r"Latency\s+([\d.]+\w+)",
        "latency_stdev": r"Latency\s+[\d.]+\w+\s+([\d.]+\w+)",
        "latency_max": r"Latency\s+[\d.]+\w+\s+[\d.]+\w+\s+([\d.]+\w+)",
        "p50": r"50%\s+([\d.]+\w+)",
        "p75": r"75%\s+([\d.]+\w+)",
        "p90": r"90%\s+([\d.]+\w+)",
        "p99": r"99%\s+([\d.]+\w+)",
    }
    for key, pattern in patterns.items():
        match = re.search(pattern, text)
        if not match:
            continue
        value = match.group(1)
        if key in ("transfer",):
            parsed[key] = value
        elif key == "qps":
            parsed[key] = float(value)
        elif key.startswith("latency_"):
            parsed[key] = round(_to_ms(value), 3)
        else:
            parsed[key] = round(_to_ms(value), 3)
    errors = re.search(r"Socket errors:\s+connect\s+(\d+),\s+read\s+(\d+),\s+write\s+(\d+),\s+timeout\s+(\d+)", text)
    if errors:
        parsed["socket_errors"] = {
            "connect": int(errors.group(1)),
            "read": int(errors.group(2)),
            "write": int(errors.group(3)),
            "timeout": int(errors.group(4)),
        }
    non2xx = re.search(r"Non-2xx or 3xx responses:\s+(\d+)", text)
    if non2xx:
        parsed["non2xx"] = int(non2xx.group(1))
    parsed["returncode"] = result.returncode
    return parsed


def _to_ms(value: str) -> float:
    value = value.strip()
    if value.endswith("us"):
        return float(value[:-2]) / 1000.0
    if value.endswith("ms"):
        return float(value[:-2])
    if value.endswith("s"):
        return float(value[:-1]) * 1000.0
    return float(value)


def fetch_batch(
    urls: list[str],
    *,
    workers: int = 16,
    timeout: float = 10.0,
) -> dict[str, Any]:
    """并发 GET 一批 URL（每线程独立连接池），用于预热/验证服务可用性。"""
    results: list[tuple[int, float, str]] = []
    lock = threading.Lock()
    index = 0
    counter_lock = threading.Lock()

    def next_url() -> str | None:
        nonlocal index
        with counter_lock:
            if index >= len(urls):
                return None
            url = urls[index]
            index += 1
            return url

    def worker() -> None:
        session = thread_session()
        while True:
            url = next_url()
            if url is None:
                break
            t0 = time.monotonic()
            status = 0
            err = ""
            try:
                resp = session.get(url, timeout=timeout)
                status = resp.status_code
            except requests.RequestException as exc:
                err = str(exc)[:120]
            elapsed_ms = (time.monotonic() - t0) * 1000.0
            with lock:
                results.append((status, elapsed_ms, err))

    t0 = time.monotonic()
    threads = [threading.Thread(target=worker, daemon=True) for _ in range(workers)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    elapsed = time.monotonic() - t0
    latencies = sorted(item[1] for item in results)
    status_counts: dict[str, int] = {}
    failure_samples: list[str] = []
    for status, _, err in results:
        key = str(status)
        status_counts[key] = status_counts.get(key, 0) + 1
        if status != 200 and len(failure_samples) < 5:
            failure_samples.append(f"status={status} err={err}")
    return {
        "count": len(results),
        "elapsed_seconds": round(elapsed, 3),
        "status_counts": status_counts,
        "latency_ms_avg": round(sum(latencies) / len(latencies), 2) if latencies else 0.0,
        "latency_ms_p50": round(latencies[len(latencies) // 2], 2) if latencies else 0.0,
        "latency_ms_p99": round(latencies[min(len(latencies) - 1, int(len(latencies) * 0.99))], 2)
        if latencies
        else 0.0,
        "latency_ms_max": round(latencies[-1], 2) if latencies else 0.0,
        "failure_samples": failure_samples,
    }


def save_gateway_logs(gateway_dir: Path) -> dict[str, Any]:
    """从网关日志中提取关键事件时间戳（供即时写入结果）。"""
    log_path = gateway_dir / "gateway.log"
    if not log_path.exists():
        return {}
    text = log_path.read_text(encoding="utf-8", errors="replace")
    return {
        "line_count": len(text.splitlines()),
        "route_rebuild_lines": [
            line for line in text.splitlines() if "配置热更新成功" in line or "增量热更新" in line
        ][-20:],
    }
