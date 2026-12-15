//! 控制台 HTTP 服务启动与生命周期管理（嵌入式和独立部署共用）。

use std::net::SocketAddr;
use std::sync::Arc;

use crate::admin::{
    AdminStore, MysqlAdminStore, NODE_EXPIRE_AFTER_SECS, NODE_PRUNE_INTERVAL_SECS, NodeRegistration,
};
use crate::router::build_app_router;
use crate::runtime::{RemoteRuntimeView, RuntimeView};
use galax_config::{AdminConsoleConfig, ConfigStore};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Validation};
use tokio_util::sync::CancellationToken;

use super::{AppState, AppStateInit, ConsoleMetrics, ConsoleMode, SystemInfo};

/// 嵌入式控制台本地节点心跳周期（秒）。
const LOCAL_NODE_HEARTBEAT_SECS: u64 = 10;

pub(super) struct ConsoleServerParams {
    pub(super) config_store: Arc<dyn ConfigStore>,
    pub(super) admin_store: Arc<dyn AdminStore>,
    pub(super) runtime_view: Arc<dyn RuntimeView>,
    pub(super) system_info: SystemInfo,
    pub(super) metrics: Arc<ConsoleMetrics>,
    pub(super) jwt_secret: String,
    pub(super) tls_cert: Option<String>,
    pub(super) tls_key: Option<String>,
    pub(super) node_token: String,
    pub(super) console_mode: ConsoleMode,
    pub(super) local_node: Option<NodeRegistration>,
    pub(super) shutdown_token: CancellationToken,
}

pub(super) async fn start_console_server(
    params: ConsoleServerParams,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let ConsoleServerParams {
        config_store,
        admin_store,
        runtime_view,
        system_info,
        metrics,
        jwt_secret,
        tls_cert,
        tls_key,
        node_token,
        console_mode,
        local_node,
        shutdown_token,
    } = params;
    let port = system_info.console_port;
    log::info!("正在初始化控制台后台 API 并读取配置源...");

    // jwt_secret 为 base64 编码,解码后用作 JWT HMAC 签名密钥字节。
    // 合法性已在启动期 validate_console 校验,此处解码失败属防御性处理。
    use base64::Engine;
    let jwt_secret_bytes = base64::engine::general_purpose::STANDARD
        .decode(jwt_secret.trim())
        .map_err(|e| format!("console.jwt_secret base64 解码失败: {e}"))?;
    let jwt_encoding_key = EncodingKey::from_secret(&jwt_secret_bytes)
        .map_err(|e| format!("初始化控制台 JWT 签名密钥失败: {e}"))?;
    let jwt_decoding_key = DecodingKey::from_secret(&jwt_secret_bytes)
        .map_err(|e| format!("初始化控制台 JWT 验签密钥失败: {e}"))?;
    let mut jwt_validation = Validation::new(Algorithm::HS256);
    jwt_validation.validate_nbf = true;
    jwt_validation.set_required_spec_claims(&["exp", "sub"]);

    let state = Arc::new(AppState::new(AppStateInit {
        config_store,
        admin_store: admin_store.clone(),
        runtime_view,
        system_info: Arc::new(system_info),
        metrics,
        jwt_encoding_key,
        jwt_decoding_key,
        jwt_validation,
        node_token,
        console_mode,
    }));

    let app = build_app_router(state);

    let addr = format!("0.0.0.0:{}", port);
    // into_make_service_with_connect_info:登录限流按客户端 IP 维度计数需要真实源地址
    let make_svc = app.into_make_service_with_connect_info::<SocketAddr>();

    let mut background_tasks = Vec::with_capacity(2);
    background_tasks.push(spawn_node_prune_task(
        admin_store.clone(),
        shutdown_token.child_token(),
    ));
    if let Some(heartbeat) = local_node {
        background_tasks.push(spawn_local_node_heartbeat(
            admin_store,
            heartbeat,
            shutdown_token.child_token(),
        ));
    }

    let serve_result = match (tls_cert, tls_key) {
        (Some(cert), Some(key)) => {
            let tls_config = axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert, &key)
                .await
                .map_err(|e| format!("加载控制台 TLS 证书失败(cert={cert}): {e}"))?;
            let socket_addr: SocketAddr = addr.parse()?;
            let handle = axum_server::Handle::<SocketAddr>::new();
            let handle_clone = handle.clone();
            let token_clone = shutdown_token.clone();
            let watch_task = tokio::spawn(async move {
                token_clone.cancelled().await;
                handle_clone.graceful_shutdown(Some(std::time::Duration::from_secs(5)));
            });
            log::info!("控制台服务已成功启动，正在监听地址: https://{}", addr);
            let res = axum_server::bind_rustls(socket_addr, tls_config)
                .handle(handle)
                .serve(make_svc)
                .await;
            watch_task.abort();
            let _ = watch_task.await;
            res.map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)
        }
        _ => {
            let listener = tokio::net::TcpListener::bind(&addr).await?;
            log::info!("控制台服务已成功启动，正在监听地址: http://{}", addr);
            let token_clone = shutdown_token.clone();
            axum::serve(listener, make_svc)
                .with_graceful_shutdown(async move {
                    token_clone.cancelled().await;
                })
                .await
                .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)
        }
    };

    for handle in background_tasks {
        handle.abort();
        let _ = handle.await;
    }
    serve_result
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

fn spawn_node_prune_task(
    admin_store: Arc<dyn AdminStore>,
    token: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval =
            tokio::time::interval(std::time::Duration::from_secs(NODE_PRUNE_INTERVAL_SECS));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = token.cancelled() => {
                    log::info!("过期节点清理任务收到停机信号，退出");
                    break;
                }
                _ = interval.tick() => {
                    let cutoff = now_secs().saturating_sub(NODE_EXPIRE_AFTER_SECS);
                    match admin_store.prune_expired_nodes(cutoff).await {
                        Ok(0) => {}
                        Ok(count) => log::info!(
                            "已清理 {} 条过期节点记录 [cutoff={}]",
                            count,
                            cutoff
                        ),
                        Err(error) => log::warn!(
                            "清理过期节点记录失败，保留现有记录并等待下次重试: {}",
                            error
                        ),
                    }
                }
            }
        }
    })
}

fn spawn_local_node_heartbeat(
    admin_store: Arc<dyn AdminStore>,
    heartbeat: NodeRegistration,
    token: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval =
            tokio::time::interval(std::time::Duration::from_secs(LOCAL_NODE_HEARTBEAT_SECS));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = token.cancelled() => break,
                _ = interval.tick() => {
                    let now = now_secs();
                    if let Err(error) = admin_store.upsert_node_heartbeat(heartbeat.clone(), now).await {
                        log::warn!("写入本地节点心跳失败 [node_id={}]: {error}", heartbeat.node_id);
                    }
                }
            }
        }
    })
}

/// 独立部署控制台所需的运行参数。
pub struct StandaloneConsoleConfig {
    /// 动态配置仓库（控制台用其读写网关配置）
    pub config_store: Arc<dyn ConfigStore>,
    /// 静态控制台配置（jwt_secret / port / TLS / 管理端数据库）
    pub console: AdminConsoleConfig,
    /// 节点内部接口与心跳共享令牌
    pub node_token: String,
    /// 控制台本地系统信息（监听端口、日志与配置源展示兜底）
    pub system_info: SystemInfo,
    /// 全局停机令牌
    pub shutdown_token: CancellationToken,
}

/// 以独立进程模式运行控制台服务器（不启动网关数据面）。
pub async fn run_standalone_console(
    config: StandaloneConsoleConfig,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let database = config
        .console
        .database
        .as_ref()
        .ok_or("独立控制台缺少 console.database 配置")?;
    let admin_store: Arc<dyn AdminStore> = Arc::new(MysqlAdminStore::new(database).await?);
    let runtime_view: Arc<dyn RuntimeView> = Arc::new(RemoteRuntimeView::new(
        admin_store.clone(),
        config.node_token.clone(),
    )?);
    let metrics = Arc::new(ConsoleMetrics::try_new()?);
    start_console_server(ConsoleServerParams {
        config_store: config.config_store,
        admin_store,
        runtime_view,
        system_info: config.system_info,
        metrics,
        jwt_secret: config.console.jwt_secret.expose_secret().to_string(),
        tls_cert: config.console.tls_cert.clone(),
        tls_key: config.console.tls_key.clone(),
        node_token: config.node_token,
        console_mode: ConsoleMode::Standalone,
        local_node: None,
        shutdown_token: config.shutdown_token,
    })
    .await
}
