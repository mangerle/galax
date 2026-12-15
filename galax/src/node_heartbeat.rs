//! 独立部署模式下，网关节点周期性向控制台注册表上报心跳。

use std::sync::OnceLock;
use std::time::Duration;

use async_trait::async_trait;
use galax_console_server::NodeHeartbeat;
use galax_console_server::runtime::detect_local_ip_for_url;
use galax_console_server::runtime::paths::NODE_TOKEN_HEADER;
use reqwest::Client;
use tokio_util::sync::CancellationToken;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(5);

fn shared_client() -> Result<&'static Client, &'static str> {
    static CLIENT: OnceLock<std::result::Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .timeout(HEARTBEAT_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|error| format!("{error:#}"))
        })
        .as_ref()
        .map_err(String::as_str)
}

/// 节点心跳服务（Pingora 后台 Service）。
pub struct NodeHeartbeatService {
    heartbeat: NodeHeartbeat,
    console_url: String,
    token: String,
    shutdown_token: CancellationToken,
    background_threads: usize,
}

impl NodeHeartbeatService {
    pub fn new(
        heartbeat: NodeHeartbeat,
        console_url: String,
        token: String,
        shutdown_token: CancellationToken,
        background_threads: usize,
    ) -> Self {
        Self {
            heartbeat,
            console_url: console_url.trim_end_matches('/').to_string(),
            token,
            shutdown_token,
            background_threads,
        }
    }
}

#[async_trait]
impl pingora::services::Service for NodeHeartbeatService {
    async fn start_service(
        &mut self,
        #[cfg(unix)] _fds: Option<pingora::server::ListenFds>,
        mut shutdown: pingora::server::ShutdownWatch,
        _listeners_per_fd: usize,
    ) {
        let client = match shared_client() {
            Ok(client) => client,
            Err(error) => {
                log::error!("节点心跳 HTTP 客户端初始化失败，节点注册心跳服务退出: {error}");
                return;
            }
        };
        let url = format!("{}/api/internal/nodes/heartbeat", self.console_url);
        let mut heartbeat = self.heartbeat.clone();
        if heartbeat.ip.trim().is_empty()
            && let Some(ip) = detect_local_ip_for_url(&self.console_url).await
        {
            heartbeat.ip = ip.to_string();
        }
        if heartbeat.ip.trim().is_empty() {
            log::error!(
                "无法推导本机到控制台 {} 的出站 IP，节点心跳将因缺少 ip 被控制台拒绝；请检查本机网络配置",
                self.console_url
            );
        }
        let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    log::info!("节点注册心跳服务收到 Pingora 停机信号，退出");
                    break;
                }
                _ = self.shutdown_token.cancelled() => {
                    log::info!("节点注册心跳服务收到全局停机信号，退出");
                    break;
                }
                _ = interval.tick() => {
                    if heartbeat.ip.trim().is_empty()
                        && let Some(ip) = detect_local_ip_for_url(&self.console_url).await
                    {
                        heartbeat.ip = ip.to_string();
                    }
                    let request = client
                        .post(&url)
                        .header(NODE_TOKEN_HEADER, &self.token)
                        .json(&heartbeat);
                    match tokio::time::timeout(HEARTBEAT_TIMEOUT, request.send()).await {
                        Ok(Ok(response)) if response.status().is_success() => {}
                        Ok(Ok(response)) => {
                            log::warn!(
                                "节点注册心跳被控制台拒绝 [url={}, status={}]",
                                url,
                                response.status()
                            );
                        }
                        Ok(Err(error)) => {
                            log::warn!("节点注册心跳发送失败 [url={}]: {error}", url);
                        }
                        Err(_) => {
                            log::warn!("节点注册心跳请求超时 [url={}]", url);
                        }
                    }
                }
            }
        }
    }

    fn name(&self) -> &str {
        "NodeHeartbeatService"
    }

    fn threads(&self) -> Option<usize> {
        Some(self.background_threads)
    }
}
