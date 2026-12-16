//! 独立管理端 HTTP 服务启动与生命周期管理。

use std::net::SocketAddr;
use std::sync::Arc;

use crate::admin::{
    AUDIT_PRUNE_INTERVAL_SECS, AUDIT_RETENTION_SECS, AdminStore, AuditLogStore, MysqlAdminStore,
    NODE_EXPIRE_AFTER_SECS, NODE_PRUNE_INTERVAL_SECS, NodeRegistryStore,
};
use crate::router::build_app_router;
use crate::runtime::NodeRuntimeClient;
use galax_common::SystemInfo;
use galax_config::{ConfigRuntime, ConsoleAdminConfig};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Validation};
use tokio_util::sync::CancellationToken;

use super::{AppState, AppStateInit, ConsoleMetrics};

struct ConsoleServerParams {
    port: u16,
    config_store: Arc<dyn ConfigRuntime>,
    admin_store: Arc<dyn AdminStore>,
    runtime_client: Arc<NodeRuntimeClient>,
    system_info: SystemInfo,
    metrics: Arc<ConsoleMetrics>,
    jwt_secret: String,
    tls_cert: Option<String>,
    tls_key: Option<String>,
    node_token: String,
    shutdown_token: CancellationToken,
}

async fn start_console_server(
    params: ConsoleServerParams,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let ConsoleServerParams {
        port,
        config_store,
        admin_store,
        runtime_client,
        system_info,
        metrics,
        jwt_secret,
        tls_cert,
        tls_key,
        node_token,
        shutdown_token,
    } = params;
    log::info!("正在初始化管理端后台 API 并读取配置源...");

    // jwt_secret 为 base64 编码,解码后用作 JWT HMAC 签名密钥字节。
    // 合法性已在启动期 validate_console 校验,此处解码失败属防御性处理。
    use base64::Engine;
    let jwt_secret_bytes = base64::engine::general_purpose::STANDARD
        .decode(jwt_secret.trim())
        .map_err(|e| format!("console.jwt_secret base64 解码失败: {e}"))?;
    let jwt_encoding_key = EncodingKey::from_secret(&jwt_secret_bytes)
        .map_err(|e| format!("初始化管理端 JWT 签名密钥失败: {e}"))?;
    let jwt_decoding_key = DecodingKey::from_secret(&jwt_secret_bytes)
        .map_err(|e| format!("初始化管理端 JWT 验签密钥失败: {e}"))?;
    let mut jwt_validation = Validation::new(Algorithm::HS256);
    jwt_validation.validate_nbf = true;
    jwt_validation.set_required_spec_claims(&["exp", "sub"]);

    let state = Arc::new(AppState::new(AppStateInit {
        config_store,
        admin_store: admin_store.clone(),
        runtime_client,
        system_info: Arc::new(system_info),
        metrics,
        jwt_encoding_key,
        jwt_decoding_key,
        jwt_validation,
        node_token,
    }));

    let app = build_app_router(state);

    let addr = format!("0.0.0.0:{}", port);
    // into_make_service_with_connect_info:登录限流按客户端 IP 维度计数需要真实源地址
    let make_svc = app.into_make_service_with_connect_info::<SocketAddr>();

    let node_store: Arc<dyn NodeRegistryStore> = admin_store.clone();
    let audit_store: Arc<dyn AuditLogStore> = admin_store;
    let background_tasks = vec![
        spawn_node_prune_task(node_store, shutdown_token.child_token()),
        spawn_audit_prune_task(audit_store, shutdown_token.child_token()),
    ];

    let serve_result = match (tls_cert, tls_key) {
        (Some(cert), Some(key)) => {
            let tls_config = axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert, &key)
                .await
                .map_err(|e| format!("加载管理端 TLS 证书失败(cert={cert}): {e}"))?;
            let socket_addr: SocketAddr = addr.parse()?;
            let handle = axum_server::Handle::<SocketAddr>::new();
            let handle_clone = handle.clone();
            let token_clone = shutdown_token.clone();
            let watch_task = tokio::spawn(async move {
                token_clone.cancelled().await;
                handle_clone.graceful_shutdown(Some(std::time::Duration::from_secs(5)));
            });
            log::info!("管理端服务已成功启动，正在监听地址: https://{}", addr);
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
            log::info!("管理端服务已成功启动，正在监听地址: http://{}", addr);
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
    admin_store: Arc<dyn NodeRegistryStore>,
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

fn spawn_audit_prune_task(
    audit_store: Arc<dyn AuditLogStore>,
    token: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval =
            tokio::time::interval(std::time::Duration::from_secs(AUDIT_PRUNE_INTERVAL_SECS));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = token.cancelled() => {
                    log::info!("过期审计日志清理任务收到停机信号，退出");
                    break;
                }
                _ = interval.tick() => {
                    let cutoff = now_secs().saturating_sub(AUDIT_RETENTION_SECS);
                    match audit_store.prune_audit_logs(cutoff).await {
                        Ok(0) => {}
                        Ok(count) => log::info!(
                            "已清理 {} 条过期审计日志 [cutoff={}]",
                            count,
                            cutoff
                        ),
                        Err(error) => log::warn!(
                            "清理过期审计日志失败，保留现有记录并等待下次重试: {error}"
                        ),
                    }
                }
            }
        }
    })
}

/// 独立部署管理端所需的运行参数。
pub struct StandaloneConsoleConfig {
    /// 动态配置仓库（管理端用其读写网关配置）
    pub config_store: Arc<dyn ConfigRuntime>,
    /// 静态管理端配置（jwt_secret / port / TLS / 管理端数据库）
    pub console: ConsoleAdminConfig,
    /// 节点内部接口与心跳共享令牌
    pub node_token: String,
    /// 管理端本地系统信息（监听端口、日志与配置源展示兜底）
    pub system_info: SystemInfo,
    /// 全局停机令牌
    pub shutdown_token: CancellationToken,
}

/// 以独立进程模式运行管理端服务器（不启动网关数据面）。
///
/// # Errors
/// 配置缺失、管理端数据库连接失败、JWT 密钥非法、TLS 证书加载失败或 HTTP 服务异常退出时返回错误。
pub async fn run_standalone_console(
    config: StandaloneConsoleConfig,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let database = config
        .console
        .database
        .as_ref()
        .ok_or("独立管理端缺少 console.database 配置")?;
    let admin_store = Arc::new(MysqlAdminStore::new(database).await?);
    let node_store: Arc<dyn NodeRegistryStore> = admin_store.clone();
    let runtime_client = Arc::new(NodeRuntimeClient::new(
        node_store,
        config.node_token.clone(),
    )?);
    let admin_store: Arc<dyn AdminStore> = admin_store;
    let metrics = Arc::new(ConsoleMetrics::try_new()?);
    start_console_server(ConsoleServerParams {
        port: config.console.port,
        config_store: config.config_store,
        admin_store,
        runtime_client,
        system_info: config.system_info,
        metrics,
        jwt_secret: config.console.jwt_secret.expose_secret().to_string(),
        tls_cert: config.console.tls_cert.clone(),
        tls_key: config.console.tls_key.clone(),
        node_token: config.node_token,
        shutdown_token: config.shutdown_token,
    })
    .await
}
