//! 高性能 echo 上游,用于网关转发能力压测。
//!
//! 提供不同 body 大小的端点,支持以下路径(字节数):
//! - `/64` `/256` `/1k` `/4k` `/64k` `/1m`:常用固定档位
//! - `/echo/{n}`:动态指定 n 字节(也可带单位,如 `/echo/2k`)
//! - `/health`:返回 "ok"(健康检查)
//!
//! body 内容预分配为静态 [`Bytes`],每请求通过 `slice(..n)` 零拷贝切片(arc 共享),
//! 避免在热路径分配。基于 hyper 1.x,keep-alive 默认开启,多线程 tokio runtime。
//!
//! 用法: `echo-server [port]`(默认 18080)

use bytes::Bytes;
use http_body_util::Full;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use lazy_static::lazy_static;
use std::convert::Infallible;
use tokio::net::TcpListener;

/// 预分配的最大 body 大小:1MB。请求超过此值会被截断到 1MB。
const MAX_SIZE: usize = 1024 * 1024;

lazy_static! {
    /// 预分配 1MB 填充 buffer,所有响应 body 均从此切片(arc 共享,零拷贝)。
    static ref BUFFER: Bytes = {
        let v = vec![b'x'; MAX_SIZE];
        Bytes::from(v)
    };
}

/// 响应 body 类型:已知长度的完整 body。
type ResBody = Full<Bytes>;

/// 将请求路径解析为响应 body 的字节数。
///
/// 解析规则:
/// - `/health` -> 2
/// - `/{n}` 或 `/echo/{n}` -> n(n 为正整数)
/// - `/{n}k` 或 `/echo/{n}k` -> n * 1024
/// - `/{n}m` 或 `/echo/{n}m` -> n * 1024 * 1024
/// - 空路径或无法解析 -> 64(安全默认)
/// - 超过 [`MAX_SIZE`] -> 截断到 1MB
fn parse_size(path: &str) -> usize {
    let s = path.trim_start_matches('/');
    let s = s.strip_prefix("echo/").unwrap_or(s);
    if s == "health" {
        return 2;
    }
    if s.is_empty() {
        return 64;
    }
    let (num_str, unit) = if let Some(stripped) = s.strip_suffix('k') {
        (stripped, 1024)
    } else if let Some(stripped) = s.strip_suffix('m') {
        (stripped, 1024 * 1024)
    } else {
        (s, 1)
    };
    num_str
        .parse::<usize>()
        .ok()
        .map(|n| n.saturating_mul(unit).min(MAX_SIZE))
        .unwrap_or(64)
}

async fn handle(req: Request<hyper::body::Incoming>) -> Result<Response<ResBody>, Infallible> {
    let size = parse_size(req.uri().path());
    // slice 返回新的 Bytes,共享底层 buffer(arc 引用计数),零拷贝
    let body = BUFFER.slice(..size);
    Ok(Response::builder()
        .header("content-type", "text/plain")
        .header("content-length", size.to_string())
        .body(Full::new(body))
        .unwrap())
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(18080);
    let addr = format!("127.0.0.1:{}", port);
    let listener = TcpListener::bind(&addr).await?;
    eprintln!(
        "echo-server 监听 {} (端点: /64 /256 /1k /4k /64k /1m /echo/{{n}} /health)",
        addr
    );
    loop {
        let (stream, _) = listener.accept().await?;
        // hyper 1.x 不直接依赖 tokio,需用 TokioIo 包装 TcpStream 以适配 hyper::rt::{Read,Write}
        let io = TokioIo::new(stream);
        // 每连接独立 task,hyper 内部驱动 keep-alive 上的多请求
        tokio::spawn(async move {
            if let Err(e) = http1::Builder::new()
                .keep_alive(true)
                .serve_connection(io, service_fn(handle))
                .await
            {
                eprintln!("连接错误: {e}");
            }
        });
    }
}
