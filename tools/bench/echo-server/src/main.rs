//! 高性能统一回显上游，供 `galax-bench`、`service` 与 `mcp` 压测套件共享。
//!
//! 提供不同 body 大小的端点，支持以下路径（字节数）：
//! - `/64` `/256` `/1k` `/4k` `/64k` `/1m`：常用固定档位
//! - `/echo/{n}`：动态指定 n 字节（也可带单位，如 `/echo/2k`）
//! - `/health`：返回 2 字节健康检查响应
//! - `/websocket`：支持 WebSocket 升级与文本/二进制回显
//!
//! body 内容预分配为静态 [`Bytes`]，每请求通过 `slice(..n)` 零拷贝切片（Arc 共享），
//! 避免在热路径堆分配。基于 hyper 1.x，keep-alive 默认开启，多线程 tokio runtime。
//!
//! 用法：
//! - 单端口（默认）：`echo-server [port]`（默认 `127.0.0.1:18080`）
//! - 多端口与自定义绑定地址：`echo-server --bind 0.0.0.0 18080 18081 18082`

use std::convert::Infallible;
use std::sync::LazyLock;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http_body_util::Full;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

/// 预分配的最大 body 大小：1MB。请求超过此值会被截断到 1MB。
const MAX_SIZE: usize = 1024 * 1024;

/// 预分配 1MB 填充 buffer，所有响应 body 均从此切片（Arc 共享，零拷贝）。
static BUFFER: LazyLock<Bytes> = LazyLock::new(|| Bytes::from(vec![b'x'; MAX_SIZE]));

/// 响应 body 类型：已知长度的完整 body。
type ResBody = Full<Bytes>;

/// 命令行监听参数。
struct ServerArgs {
    bind_host: String,
    ports: Vec<u16>,
}

/// 解析命令行参数：支持可选 `--bind <host>` 与任意个监听端口（缺省为 `127.0.0.1:18080`）。
fn parse_args() -> ServerArgs {
    let mut bind_host = "127.0.0.1".to_string();
    let mut ports = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--bind" {
            if let Some(host) = args.next() {
                bind_host = host;
            }
        } else if let Some(host) = arg.strip_prefix("--bind=") {
            bind_host = host.to_string();
        } else if let Ok(port) = arg.parse::<u16>() {
            ports.push(port);
        }
    }
    if ports.is_empty() {
        ports.push(18080);
    }
    ServerArgs { bind_host, ports }
}

/// 将请求路径解析为响应 body 的字节数。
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

fn is_websocket_upgrade(req: &Request<hyper::body::Incoming>) -> bool {
    req.headers()
        .get("upgrade")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.eq_ignore_ascii_case("websocket"))
}

async fn handle(mut req: Request<hyper::body::Incoming>) -> Result<Response<ResBody>, Infallible> {
    if req.uri().path() == "/websocket" && is_websocket_upgrade(&req) {
        let Some(key) = req
            .headers()
            .get("sec-websocket-key")
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned)
        else {
            return Ok(Response::builder()
                .status(400)
                .body(Full::new(Bytes::from_static(b"Missing sec-websocket-key")))
                .expect("静态 400 响应头构造不会失败"));
        };

        let accept_val = derive_accept_key(key.as_bytes());
        let upgraded_future = hyper::upgrade::on(&mut req);

        let response = Response::builder()
            .status(101)
            .header("upgrade", "websocket")
            .header("connection", "upgrade")
            .header("sec-websocket-accept", accept_val)
            .body(Full::new(Bytes::new()))
            .expect("静态 101 升级响应头构造不会失败");

        tokio::spawn(async move {
            let Ok(upgraded) = upgraded_future.await else {
                return;
            };
            let io = TokioIo::new(upgraded);
            let mut ws_stream = WebSocketStream::from_raw_socket(io, Role::Server, None).await;
            while let Some(Ok(msg)) = ws_stream.next().await {
                if msg.is_text() || msg.is_binary() {
                    let reply = match msg.to_text() {
                        Ok(text) => Message::Text(format!("Echo: {text}")),
                        Err(_) => msg,
                    };
                    if ws_stream.send(reply).await.is_err() {
                        break;
                    }
                } else if msg.is_close() {
                    break;
                }
            }
        });

        return Ok(response);
    }

    let size = parse_size(req.uri().path());
    let body = BUFFER.slice(..size);
    Ok(Response::builder()
        .header("content-type", "text/plain")
        .header("content-length", size.to_string())
        .body(Full::new(body))
        .expect("静态 200 响应头构造不会失败"))
}

async fn serve_port(bind_host: String, port: u16) -> Result<(), std::io::Error> {
    let addr = format!("{bind_host}:{port}");
    let listener = TcpListener::bind(&addr).await?;
    eprintln!(
        "echo-server 监听 {addr} (端点: /64 /256 /1k /4k /64k /1m /echo/{{n}} /health /websocket)"
    );
    loop {
        let (stream, _) = listener.accept().await?;
        let io = TokioIo::new(stream);
        tokio::spawn(async move {
            let _ = http1::Builder::new()
                .keep_alive(true)
                .serve_connection(io, service_fn(handle))
                .with_upgrades()
                .await;
        });
    }
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let args = parse_args();
    if args.ports.len() == 1 {
        serve_port(args.bind_host, args.ports[0]).await?;
        return Ok(());
    }
    let mut tasks = Vec::with_capacity(args.ports.len());
    for port in args.ports {
        tasks.push(tokio::spawn(serve_port(args.bind_host.clone(), port)));
    }
    for task in tasks {
        task.await??;
    }
    Ok(())
}
