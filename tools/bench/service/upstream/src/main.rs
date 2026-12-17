//! 压测用多端口回显上游：绑定 `0.0.0.0` 的若干端口，供 Nacos 大量实例复用
//! `127.0.0.x:port` 回环地址。响应体大小由路径决定（`/64`、`/256`、`/1k`、`/echo/{n}`），
//! 与 `tools/bench/echo-server` 保持一致的零拷贝静态缓冲区语义。
//!
//! 用法：`galax-bench-upstream <port> [<port> ...]`，默认监听 `18080 18081 18082 18083`。

use std::convert::Infallible;
use std::sync::LazyLock;

use bytes::Bytes;
use http_body_util::Full;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

/// 预分配最大 1MB 缓冲区，所有响应通过切片共享同一块内存。
static BUFFER: LazyLock<Bytes> = LazyLock::new(|| Bytes::from(vec![b'x'; 1024 * 1024]));

fn parse_size(path: &str) -> usize {
    let raw = path.trim_start_matches('/');
    let raw = raw.strip_prefix("echo/").unwrap_or(raw);
    if raw == "health" {
        return 2;
    }
    let (digits, unit) = if let Some(rest) = raw.strip_suffix('k') {
        (rest, 1024usize)
    } else if let Some(rest) = raw.strip_suffix('m') {
        (rest, 1024 * 1024)
    } else {
        (raw, 1usize)
    };
    digits
        .parse::<usize>()
        .ok()
        .map(|n| n.saturating_mul(unit).min(BUFFER.len()))
        .unwrap_or(64)
}

async fn handle(req: Request<hyper::body::Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
    let size = parse_size(req.uri().path());
    let body = BUFFER.slice(..size);
    Ok(Response::builder()
        .header("content-type", "text/plain")
        .header("content-length", size.to_string())
        .body(Full::new(body))
        .expect("静态响应头构造不会失败"))
}

async fn serve_port(port: u16) -> Result<(), std::io::Error> {
    let listener = TcpListener::bind(("0.0.0.0", port)).await?;
    log_line(format!("回显上游已监听 0.0.0.0:{port}"));
    loop {
        let (stream, _) = listener.accept().await?;
        tokio::spawn(async move {
            let io = TokioIo::new(stream);
            let _ = http1::Builder::new()
                .keep_alive(true)
                .serve_connection(io, service_fn(handle))
                .await;
        });
    }
}

fn log_line(message: String) {
    eprintln!("{message}");
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut ports: Vec<u16> = std::env::args()
        .skip(1)
        .filter_map(|arg| arg.parse::<u16>().ok())
        .collect();
    if ports.is_empty() {
        ports = vec![18080, 18081, 18082, 18083];
    }
    let mut tasks = Vec::with_capacity(ports.len());
    for port in ports {
        tasks.push(tokio::spawn(serve_port(port)));
    }
    for task in tasks {
        task.await??;
    }
    Ok(())
}
