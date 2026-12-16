//! 独立部署模式下，网关节点周期性向控制台注册表上报心跳。
//!
//! 作为降级后台任务并入 `ControlPlaneService` 的统一 `JoinSet` 运行，
//! 复用控制面共享 Tokio Runtime，避免为低频心跳单独拉起一套线程池。

use std::sync::OnceLock;
use std::time::Duration;

use galax_common::{NodeHeartbeat, detect_local_ip_for_url, paths::NODE_TOKEN_HEADER};
use galax_model::SecretString;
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

/// 节点心跳后台循环，由 `ControlPlaneService` 的统一 `JoinSet` 托管生命周期。
pub(crate) async fn run_node_heartbeat_loop(
    mut heartbeat: NodeHeartbeat,
    console_url: String,
    token: SecretString,
    shutdown_token: CancellationToken,
) {
    let client = match shared_client() {
        Ok(client) => client,
        Err(error) => {
            log::error!("节点心跳 HTTP 客户端初始化失败，节点注册心跳任务退出: {error}");
            return;
        }
    };
    let console_url = console_url.trim_end_matches('/').to_string();
    let url = format!("{console_url}/api/internal/nodes/heartbeat");
    if heartbeat.ip.trim().is_empty()
        && let Some(ip) = detect_local_ip_for_url(&console_url).await
    {
        heartbeat.ip = ip.to_string();
    }
    if heartbeat.ip.trim().is_empty() {
        log::error!(
            "无法推导本机到控制台 {} 的出站 IP，节点心跳将因缺少 ip 被控制台拒绝；请检查本机网络配置",
            console_url
        );
    }
    let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown_token.cancelled() => {
                log::info!("节点注册心跳任务收到全局停机信号，退出");
                break;
            }
            _ = interval.tick() => {
                if heartbeat.ip.trim().is_empty()
                    && let Some(ip) = detect_local_ip_for_url(&console_url).await
                {
                    heartbeat.ip = ip.to_string();
                }
                let request = client
                    .post(&url)
                    .header(NODE_TOKEN_HEADER, token.expose_secret())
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
