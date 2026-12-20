//! 子进程 RAII 生命周期守卫、物理核隔离与健康探测工具。

use std::fs::File;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// 子进程 RAII 守卫：析构时强制销毁并 `wait()` 回收进程控制块，杜绝僵尸/孤儿进程。
pub struct ManagedChild {
    child: Child,
    label: &'static str,
}

impl ManagedChild {
    /// 启动受管子进程（可选通过 `taskset` 绑定物理核）。
    pub fn spawn(
        label: &'static str,
        bin: &Path,
        args: &[&str],
        cwd: Option<&Path>,
        log_file: Option<File>,
        cpu_pin: Option<&str>,
    ) -> Result<Self> {
        let mut cmd = if let Some(spec) = cpu_pin {
            let mut c = Command::new("taskset");
            c.arg("-c").arg(spec).arg(bin);
            c
        } else {
            Command::new(bin)
        };
        cmd.args(args);
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        if let Some(file) = log_file {
            let err_file = file.try_clone().context("复制日志文件句柄失败")?;
            cmd.stdout(Stdio::from(file)).stderr(Stdio::from(err_file));
        } else {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
        let child = cmd
            .spawn()
            .with_context(|| format!("启动子进程 [{label}] 失败: {}", bin.display()))?;
        Ok(Self { child, label })
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// 检查子进程是否已提前退出。
    pub fn has_exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = self.label;
    }
}

/// 计算物理核切分方案（仅当显式开启 `--pin-cpu` 且总核数充足且系统存在 `taskset` 时生效）。
pub fn allocate_cpu_slices(
    total_cores: usize,
    gw_threads: usize,
    pin_cpu: bool,
) -> (Option<String>, Option<String>) {
    if !pin_cpu || total_cores < gw_threads + 4 {
        return (None, None);
    }
    let has_taskset = Command::new("taskset")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok();
    if !has_taskset {
        return (None, None);
    }
    let gw = format!("0-{}", gw_threads - 1);
    let up = format!("{}-{}", gw_threads, gw_threads + 1);
    (Some(gw), Some(up))
}

/// 轮询本地 HTTP 端点直至返回 `200 OK`，返回耗时（毫秒）。
pub async fn wait_http_ok(port: u16, path: &str, timeout: Duration) -> Result<f64> {
    let start = Instant::now();
    let deadline = start + timeout;
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");

    loop {
        if let Ok(Ok(mut stream)) = tokio::time::timeout(
            Duration::from_millis(500),
            TcpStream::connect(("127.0.0.1", port)),
        )
        .await
            && stream.write_all(req.as_bytes()).await.is_ok()
        {
            let mut buf = [0u8; 512];
            if let Ok(Ok(n)) =
                tokio::time::timeout(Duration::from_millis(500), stream.read(&mut buf)).await
                && n > 12
                && buf[..n].starts_with(b"HTTP/1.1 200")
            {
                return Ok(start.elapsed().as_secs_f64() * 1000.0);
            }
        }
        if Instant::now() >= deadline {
            anyhow::bail!("等待 http://127.0.0.1:{port}{path} 返回 200 超时 ({timeout:?})");
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

/// 读取 Galax `/health` 返回的 `applied_local_revision`（失败返回 0）。
pub async fn read_health_revision(obs_port: u16) -> u64 {
    let req = "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    let Ok(Ok(mut stream)) = tokio::time::timeout(
        Duration::from_secs(1),
        TcpStream::connect(("127.0.0.1", obs_port)),
    )
    .await
    else {
        return 0;
    };
    if stream.write_all(req.as_bytes()).await.is_err() {
        return 0;
    }
    let mut buf = Vec::with_capacity(2048);
    if tokio::time::timeout(Duration::from_secs(1), stream.read_to_end(&mut buf))
        .await
        .is_err()
    {
        return 0;
    }
    let text = String::from_utf8_lossy(&buf);
    let Some((_, body)) = text.split_once("\r\n\r\n") else {
        return 0;
    };
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("applied_local_revision")?.as_u64())
        .unwrap_or(0)
}
