//! 基于 Pingora 的主动健康检查探针实现（注入 `galax-lb` 依赖倒置契约）。
//!
//! # 设计原理（Why）
//! `galax-lb` 保持纯 Rust 负载均衡与健康状态机职责，不引入 Pingora 或第二套 TLS 协议栈；
//! 网关宿主 `galax-core` 本身运行在 Pingora + OpenSSL 之上，在此提供薄适配层复用
//! `pingora-load-balancing` 的 `TcpHealthCheck` / `HttpHealthCheck`，既避免手写原始 HTTP/1.1
//! 与双 TLS 栈割裂，又确保探活与代理数据面的 TLS 握手行为保持一致。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use galax_lb::{HealthProbe, HealthProbeFactory, ProbeFuture};
use galax_model::{HealthCheckConfig, HealthCheckType};
use pingora_http::RequestHeader;
use pingora_load_balancing::Backend;
use pingora_load_balancing::health_check::{HealthCheck, HttpHealthCheck, TcpHealthCheck};

/// 包装 Pingora 内置探活器的轻量适配器。
struct PingoraHealthProbe {
    inner: Arc<dyn HealthCheck + Send + Sync>,
    effective_host: Option<String>,
}

impl HealthProbe for PingoraHealthProbe {
    fn health_threshold(&self, success: bool) -> usize {
        self.inner.health_threshold(success)
    }

    fn check<'a>(&'a self, target: SocketAddr) -> ProbeFuture<'a> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let backend = Backend::new(&target.to_string())
                .map_err(|error| format!("构造健康检查目标失败 [{target}]: {error}"))?;
            inner
                .check(&backend)
                .await
                .map_err(|error| format!("{error}"))
        })
    }

    fn effective_host(&self) -> Option<&str> {
        self.effective_host.as_deref()
    }
}

/// 基于 Pingora 协议栈的主动健康检查探针工厂。
pub(crate) struct PingoraHealthProbeFactory;

impl HealthProbeFactory for PingoraHealthProbeFactory {
    fn build(&self, cfg: &HealthCheckConfig, host_header: &str) -> Arc<dyn HealthProbe> {
        let timeout = Duration::from_millis(cfg.timeout_ms);
        match cfg.check_type {
            HealthCheckType::Tcp => Arc::new(PingoraHealthProbe {
                inner: build_tcp_checker(timeout, cfg),
                effective_host: None,
            }),
            HealthCheckType::Http | HealthCheckType::Https => {
                let is_tls = cfg.check_type == HealthCheckType::Https;
                let host_value = match http::HeaderValue::from_str(host_header) {
                    Ok(value) => value,
                    Err(error) => {
                        log::error!(
                            "健康检查 Host 请求头非法 [host='{}']: {}，回落使用 'localhost'",
                            host_header,
                            error
                        );
                        http::HeaderValue::from_static("localhost")
                    }
                };
                let host_for_check = host_value.to_str().unwrap_or("localhost").to_string();
                let mut hc = HttpHealthCheck::new(&host_for_check, is_tls);
                hc.consecutive_success = cfg.consecutive_success;
                hc.consecutive_failure = cfg.consecutive_failure;
                hc.peer_template.options.connection_timeout = Some(timeout);
                hc.peer_template.options.read_timeout = Some(timeout);
                hc.peer_template.options.write_timeout = Some(timeout);

                match RequestHeader::build("GET", cfg.path.as_bytes(), None) {
                    Ok(mut req) => {
                        if let Err(error) = req.insert_header("Host", host_value) {
                            log::error!(
                                "健康检查 Host 请求头写入失败 [host='{}']: {}，回落使用 TCP 健康检查",
                                host_for_check,
                                error
                            );
                            return Arc::new(PingoraHealthProbe {
                                inner: build_tcp_checker(timeout, cfg),
                                effective_host: None,
                            });
                        }
                        hc.req = req;
                        Arc::new(PingoraHealthProbe {
                            inner: Arc::new(hc),
                            effective_host: Some(host_for_check),
                        })
                    }
                    Err(error) => {
                        log::error!(
                            "构建健康检查请求路径失败 [path='{}']: {:?}，回落使用 TCP 健康检查",
                            cfg.path,
                            error
                        );
                        Arc::new(PingoraHealthProbe {
                            inner: build_tcp_checker(timeout, cfg),
                            effective_host: None,
                        })
                    }
                }
            }
        }
    }
}

fn build_tcp_checker(
    timeout: Duration,
    cfg: &HealthCheckConfig,
) -> Arc<dyn HealthCheck + Send + Sync> {
    let mut hc = TcpHealthCheck::new();
    hc.consecutive_success = cfg.consecutive_success;
    hc.consecutive_failure = cfg.consecutive_failure;
    hc.peer_template.options.connection_timeout = Some(timeout);
    Arc::new(*hc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn invalid_host_header_falls_back_to_localhost() {
        let cfg = HealthCheckConfig {
            check_type: HealthCheckType::Http,
            interval_secs: 5,
            timeout_ms: 1000,
            consecutive_success: 2,
            consecutive_failure: 3,
            path: "/health".to_string(),
            parallel: false,
        };
        let probe = PingoraHealthProbeFactory.build(&cfg, "服务_invalid_名称_测试");
        assert_eq!(probe.health_threshold(true), 2);
        assert_eq!(probe.health_threshold(false), 3);
        assert_eq!(probe.effective_host(), Some("localhost"));
    }

    #[test]
    fn invalid_path_falls_back_to_tcp_probe() {
        let cfg = HealthCheckConfig {
            check_type: HealthCheckType::Http,
            interval_secs: 5,
            timeout_ms: 1000,
            consecutive_success: 2,
            consecutive_failure: 3,
            path: "/health\r\n".to_string(),
            parallel: false,
        };
        let probe = PingoraHealthProbeFactory.build(&cfg, "my-service");
        assert_eq!(probe.health_threshold(true), 2);
        assert_eq!(probe.health_threshold(false), 3);
        assert_eq!(probe.effective_host(), None);
    }

    #[tokio::test]
    async fn http_probe_accepts_200_and_rejects_503() {
        async fn serve_once(
            response: &'static str,
        ) -> (SocketAddr, tokio::task::JoinHandle<String>) {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("绑定监听端口");
            let addr = listener.local_addr().expect("读取监听地址");
            let handle = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("接受探活连接");
                let mut buf = [0u8; 512];
                let read_len = stream.read(&mut buf).await.expect("读取探活请求");
                let request = String::from_utf8_lossy(&buf[..read_len]).to_string();
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
                request
            });
            (addr, handle)
        }

        let cfg = HealthCheckConfig {
            check_type: HealthCheckType::Http,
            interval_secs: 5,
            timeout_ms: 500,
            consecutive_success: 1,
            consecutive_failure: 1,
            path: "/health".to_string(),
            parallel: false,
        };
        let probe = PingoraHealthProbeFactory.build(&cfg, "example.com");

        let (addr, handle) = serve_once("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
        assert!(probe.check(addr).await.is_ok());
        let request = handle.await.expect("等待探活任务");
        assert!(request.starts_with("GET /health HTTP/1.1\r\n"));
        assert!(request.contains("Host: example.com\r\n"));

        let (addr, handle) = serve_once("HTTP/1.1 503 Service Unavailable\r\n\r\n").await;
        assert!(probe.check(addr).await.is_err());
        let _ = handle.await;
    }
}
