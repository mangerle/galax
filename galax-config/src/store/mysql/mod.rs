//! MySQL 动态配置(兼容 MySQL 5.7,见设计文档 §7)。
//!
//! 表结构见初始化脚本 `docs/sql/mysql.sql`,由用户手动执行建表;
//! 本后端构造时仅校验种子行(`config_meta` 全局版本行 + `mcp_global` 单行)存在性,
//! 缺失即 fail-fast 并提示执行初始化脚本,不自动建表。
//!
//! ## 并发模型与集群扩展
//!
//! - 全量写 [`modify_all`](ConfigStore::modify_all):单事务内先 `SELECT ... FROM config_meta FOR UPDATE`
//!   取全局行锁,再「事务内读全量 → 闭包 → validate → 全量写回 → 版本自增 → 提交」;
//! - 行级 CRUD:统一先取同一把 `config_meta` 全局行锁再操作实体行(锁序与 modify_all 一致),
//!   避免锁序反转死锁,并使行级写与全量写天然互斥。行锁由 MySQL 跨连接仲裁,跨进程(多实例 Console)同样安全;
//! - 事件广播机制:由 `subscribe()` 延迟启动后台 Poller 定时任务(支持随机 Jitter 抖动与 1s 超时保护),
//!   定时轮询 `config_meta.version`。检测到 `db_version != local_version` 时读取最新配置并基于 `diff_configs` 广播细粒度 `ConfigEvent`（基线缺失时平滑退化为 `FullReload`）。
//!   写路径只负责写库与 `bump_version`,彻底解耦写与广播,天然支持多节点网关集群无缝扩展。

mod operations;
mod rows;
#[cfg(test)]
mod tests;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use parking_lot::Mutex;
use sqlx::Transaction;
use sqlx::mysql::{MySql, MySqlPool, MySqlPoolOptions};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use galax_common::store::{
    ConfigEvent, ConfigModify, ConfigNotification, ConfigStore, RouteModify, diff_configs,
};
use galax_common::{
    CertificateConfig, DiscoveryConfig, DomainConfig, DynamicConfig, McpServiceConfig,
    PluginDefinition, RouteDefinition, ServiceConfig, validate_certificate_entity,
    validate_domain_entity, validate_mcp_entity, validate_route_entity, validate_service_entity,
};

/// 连接池获取连接超时:启动期拿不到连接即 fail-fast。
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);

/// 语句级查询超时。连接建立(`acquire_timeout`)后的查询本身可无限挂起——
/// DB 半死/网络分区后连接不报错、服务端卡死时,await 永不返回:
/// - poller 挂死 → 版本变更事件不再广播,数据面永久陈旧且退避逻辑(只对
///   Err 生效)无法触发;
/// - 启动期种子查询挂死 → 网关启动无限阻塞,违背 fail-fast 承诺;
/// - 控制台读写挂死 → 保存请求永久悬挂。
///
/// 全部 MySQL 路径统一包此超时,超时按失败处理(退避重试/报错)。
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);

/// 把事务化查询整体包入 [`QUERY_TIMEOUT`]:超时即视为失败(返回 Err),
/// 由调用方按失败路径处置(退避重试)。超时后 future 被 drop,进行中的
/// 事务随之回滚,无残留状态。
///
/// 错误类型泛化:sqlx 查询为 `sqlx::Error`,全量加载为 `anyhow::Error`,
/// 统一映射为 anyhow::Error(超时与查询失败都带可读上下文)。
async fn tx_timeout<T, E>(fut: impl Future<Output = Result<T, E>>) -> Result<T>
where
    E: std::fmt::Debug,
{
    tokio::time::timeout(QUERY_TIMEOUT, fut)
        .await
        .map_err(|_| anyhow::anyhow!("MySQL 配置查询超时({:?}),数据库可能无响应", QUERY_TIMEOUT))?
        .map_err(|e| anyhow::anyhow!("MySQL 配置查询失败: {e:?}"))
}

/// 基于 MySQL 的动态配置。
///
/// 每个配置实体(路由/插件/服务/证书/域名/MCP 服务)独占一行,
/// 写操作走行级 CRUD(覆盖 trait 默认实现)或全量原子入口 [`modify_all`](ConfigStore::modify_all);
/// 写入事务提交后自增全局版本号,由后台定时轮询任务(Poller)感知版本变更并广播更新事件。
pub struct MysqlConfigStore {
    pool: MySqlPool,
    /// 事件广播通道(构造时创建一次,subscribe 复用)
    event_tx: broadcast::Sender<ConfigNotification>,
    /// Poller 轮询任务启动标记,防止多次调用 subscribe() 重复启动多个 Poller 协程
    poller_started: AtomicBool,
    /// Poller 任务句柄:store 被 Drop(优雅停机)时 abort,避免分离任务在关闭期继续查库
    poller_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// 优雅停机取消令牌
    shutdown_token: CancellationToken,
}

impl Drop for MysqlConfigStore {
    fn drop(&mut self) {
        self.shutdown_token.cancel();
        if let Some(handle) = self.poller_task.lock().take() {
            handle.abort();
        }
    }
}

// JoinHandle 不实现 Debug,手动实现以保留测试/日志中的调试格式化能力。
impl std::fmt::Debug for MysqlConfigStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MysqlConfigStore")
            .field("pool", &self.pool)
            .field("poller_started", &self.poller_started)
            .finish_non_exhaustive()
    }
}

/// 遮盖查询串中的敏感键值(保留键名与其余参数,便于排障)。
fn mask_query_string(query: &str) -> String {
    const SENSITIVE_KEYS: &[&str] = &[
        "password",
        "passwd",
        "pwd",
        "secret",
        "token",
        "ssl-key",
        "ssl_password",
        "ssl-password",
    ];
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, _)) if SENSITIVE_KEYS.contains(&key.to_ascii_lowercase().as_str()) => {
                format!("{key}=******")
            }
            _ => pair.to_string(),
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// 脱敏 mysql:// 连接串,用于日志与系统信息展示。
///
/// 遮盖 userinfo 段(用户名:密码)与查询串中的敏感键(password/passwd/pwd/secret/
/// token/ssl-key 等)值;解析失败时按 '@' 兜底切分(无法脱敏也比假装脱敏安全)。
/// 用户信息以最后一个 '@' 为界(密码中可能含 '@'),交由 url crate 解析处理。
pub fn mask_mysql_url(url: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(url) else {
        // 解析失败(如密码含未编码的 /、# 等特殊字符):绝不能原样返回——该串会
        // 出现在连接失败日志与控制台系统信息里,原样返回等于明文泄露密码。
        // 兜底按最后一个 '@' 切分遮盖 userinfo 段;无 '@' 时无法可靠切分
        // userinfo,整体遮盖 host 之后的全部内容(牺牲排障信息,杜绝泄露)。
        // query 串同样必须遮盖敏感键:解析失败场景(密码含 '#' 等)下
        // ?password=... 可能完整保留在 after 段,原样输出等于泄露。
        return match url.split_once("://") {
            Some((scheme, rest)) => match rest.rsplit_once('@') {
                Some((_, after)) => match after.split_once('?') {
                    Some((host_part, query_part)) => format!(
                        "{scheme}://******@{host_part}?{}",
                        mask_query_string(query_part)
                    ),
                    None => format!("{scheme}://******@{after}"),
                },
                None => format!("{scheme}://******"),
            },
            None => url.to_string(),
        };
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        // 统一输出 `******@`:用户名与密码一并遮盖,不泄露是否存在密码
        let _ = parsed.set_username("******");
        let _ = parsed.set_password(None);
    }
    let masked_query = mask_query_string(parsed.query().unwrap_or(""));
    if !masked_query.is_empty() {
        parsed.set_query(Some(&masked_query));
    }
    parsed.to_string()
}

impl MysqlConfigStore {
    /// 连接 MySQL 配置库并校验 schema 已初始化。
    pub async fn new(url: &str) -> Result<Self> {
        let masked = mask_mysql_url(url);
        let pool = MySqlPoolOptions::new()
            .max_connections(8)
            .acquire_timeout(ACQUIRE_TIMEOUT)
            .connect(url)
            .await
            .with_context(|| format!("连接 MySQL 配置库失败({masked})"))?;

        // 种子查询带 QUERY_TIMEOUT:DB 半死(接受连接后卡死)时查询本身可无限
        // 挂起,无超时则启动流程无限阻塞,违背 fail-fast 承诺(与 Nacos 侧
        // 5s 超时防护一致)。
        let version: i64 = tx_timeout(sqlx::query_scalar::<_, i64>(
            "SELECT version FROM config_meta WHERE meta_key = 'global'",
        )
        .fetch_optional(&pool))
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "MySQL 配置库 schema 校验失败(config_meta 表可能不存在),请先执行初始化脚本 docs/sql/mysql.sql: {e:?}"
            )
        })?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "MySQL 配置库缺少 config_meta 全局版本种子行(meta_key='global'),请重新执行初始化脚本 docs/sql/mysql.sql"
            )
        })?;

        tx_timeout(
            sqlx::query_scalar::<_, String>("SELECT path_prefix FROM mcp_global WHERE id = 1")
                .fetch_optional(&pool),
        )
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "MySQL 配置库 schema 校验失败(mcp_global 表可能不存在),请先执行初始化脚本 docs/sql/mysql.sql: {e:?}"
            )
        })?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "MySQL 配置库缺少 mcp_global 单行种子数据(id=1),请重新执行初始化脚本 docs/sql/mysql.sql"
            )
        })?;

        log::info!("MySQL 动态配置已就绪 [connection={masked}, version={version}]");

        let (event_tx, _rx) = broadcast::channel(64);
        Ok(Self {
            pool,
            event_tx,
            poller_started: AtomicBool::new(false),
            poller_task: Mutex::new(None),
            shutdown_token: CancellationToken::new(),
        })
    }

    /// 通过连接池开启读事务全量加载最新配置快照。
    pub(crate) async fn fetch_config_by_pool(pool: &MySqlPool) -> Result<DynamicConfig> {
        let mut tx = pool.begin().await.context("开启配置读事务失败")?;
        let config = Self::load_config_inner(&mut tx).await?;
        tx.commit().await.context("提交配置读事务失败")?;
        // 读取路径同样执行语义校验:File/Nacos 在 parse 后 fail-fast,MySQL 若跳过,
        // 被手工 SQL/越权写入的非法配置(如 mcp upstream 悬空)会被直接交给数据面。
        // 校验失败时上层(Poller/控制台)走既有错误路径,数据面保留旧配置。
        config.validate().context("MySQL 配置语义校验失败")?;
        Ok(config)
    }

    /// 获取 config_meta 全局行锁。
    ///
    /// 行级 CRUD 与 modify_all 统一走「先 config_meta 行锁、后实体行」的锁序,
    /// 消除锁序反转(InnoDB 死锁随机中止一方)窗口,并让行级写与全量写天然互斥。
    async fn lock_config_meta(tx: &mut Transaction<'_, MySql>) -> Result<()> {
        sqlx::query_scalar::<_, i64>(
            "SELECT version FROM config_meta WHERE meta_key = 'global' FOR UPDATE",
        )
        .fetch_one(&mut **tx)
        .await
        .context("获取 config_meta 全局行锁失败(请确认已执行初始化脚本 docs/sql/mysql.sql)")?;
        Ok(())
    }

    /// 在统一 [`QUERY_TIMEOUT`] 保护下执行行级写事务：
    /// 开启事务 -> 获取 `config_meta` 全局行锁 -> 执行业务闭包 -> 若 `changed` 为真则递增版本号 -> 提交事务。
    ///
    /// 提取统一事务模板不仅消除了 15 个行级 CRUD 方法的重复样板，更从结构上保证
    /// 每一条 MySQL 写路径都受 `QUERY_TIMEOUT` 保护，杜绝后续新增方法遗漏超时。
    async fn with_write_tx<T, F>(&self, op: F) -> Result<T>
    where
        F: for<'t> FnOnce(
            &'t mut Transaction<'_, MySql>,
        ) -> Pin<Box<dyn Future<Output = Result<(T, bool)>> + Send + 't>>,
    {
        let pool = &self.pool;
        tx_timeout(async move {
            let mut tx = pool.begin().await.context("开启配置写事务失败")?;
            Self::lock_config_meta(&mut tx).await?;
            let (res, changed) = op(&mut tx).await?;
            if changed {
                Self::bump_version(&mut tx).await?;
            }
            tx.commit().await.context("提交配置写事务失败")?;
            Ok::<T, anyhow::Error>(res)
        })
        .await
    }

    /// 行级写入 MCP 服务时的跨实体与路径冲突校验（与全量 `validate_mcp` 对齐）。
    async fn validate_mcp_cross_entities(
        service: &McpServiceConfig,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<()> {
        let path_prefix: String =
            sqlx::query_scalar::<_, String>("SELECT path_prefix FROM mcp_global WHERE id = 1")
                .fetch_optional(&mut **tx)
                .await
                .context("查询 mcp_global 失败")?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "mcp_global 单行记录(id=1)不存在,请执行初始化脚本 docs/sql/mysql.sql"
                    )
                })?;
        validate_mcp_entity(service, &path_prefix)?;
        if let Some(upstream) = &service.upstream {
            if upstream.starts_with("mcp://") {
                anyhow::bail!(
                    "MCP 服务 [{}] 的 upstream [{}] 不能使用 mcp:// scheme，仅支持 lb:// 前缀或裸服务名",
                    service.id,
                    upstream
                );
            }
            let svc_name = galax_common::mcp::strip_upstream_prefix(upstream);
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM services WHERE name = ?)")
                    .bind(svc_name)
                    .fetch_one(&mut **tx)
                    .await
                    .context("查询 services 存在性失败")?;
            if !exists {
                anyhow::bail!(
                    "MCP 服务 [{}] 的 upstream [{}] 未在 services 段声明(剥前缀后为 [{}])",
                    service.id,
                    upstream,
                    svc_name
                );
            }
        }
        if let Some(bp) = &service.base_path {
            let bp_trimmed = bp.trim_end_matches('/');
            if !bp_trimmed.is_empty() {
                galax_common::config::validate_mcp_base_path_against_prefix(
                    &service.id,
                    bp_trimmed,
                    &path_prefix,
                )?;
                let others: Vec<(String, Option<String>)> =
                    sqlx::query_as("SELECT id, base_path FROM mcp_services WHERE id <> ?")
                        .bind(&service.id)
                        .fetch_all(&mut **tx)
                        .await
                        .context("查询既有 mcp_services 的 base_path 失败")?;
                for (id_j, bp_j) in others {
                    if let Some(bp_j) = bp_j {
                        let bp_j_trimmed = bp_j.trim_end_matches('/');
                        if !bp_j_trimmed.is_empty() {
                            galax_common::config::validate_mcp_base_path_pair(
                                &service.id,
                                bp_trimmed,
                                &id_j,
                                bp_j_trimmed,
                            )?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
impl ConfigStore for MysqlConfigStore {
    async fn load_config(&self) -> Result<DynamicConfig> {
        // 带 QUERY_TIMEOUT:配置事件循环在 DB 挂起时必须拿到 Err 走重试,
        // 而非 await 永不返回(事件循环单次重试挂死,数据面停留旧配置)。
        tx_timeout(Self::fetch_config_by_pool(&self.pool)).await
    }

    async fn modify_all(&self, modify: ConfigModify<'_>) -> Result<()> {
        tx_timeout::<(), anyhow::Error>(async {
            let mut tx = self.pool.begin().await.context("开启配置写事务失败")?;
            Self::lock_config_meta(&mut tx).await?;

            let mut config = Self::load_config_inner(&mut tx).await?;
            modify(&mut config).context("修改配置失败")?;
            config.validate().context("修改后配置语义校验失败")?;
            Self::save_config_inner(&config, &mut tx).await?;
            Self::bump_version(&mut tx).await?;
            tx.commit().await.context("提交配置写事务失败")?;
            Ok(())
        })
        .await
    }

    async fn subscribe(&self) -> Result<broadcast::Receiver<ConfigNotification>> {
        if self
            .poller_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            let pool = self.pool.clone();
            let event_tx = self.event_tx.clone();
            let poller_shutdown = self.shutdown_token.clone();

            let handle = tokio::spawn(async move {
                // 查询失败/超时时的退避间隔:1s -> 2s -> 4s -> ... 上限 30s,
                // 成功恢复后复位。避免数据库故障期间按 1s 间隔无限刷警告日志。
                let mut backoff_secs: u64 = 1;
                let max_backoff_secs: u64 = 30;
                // 初始版本读取:失败不再静默吞掉——以 -1 起步会让首次成功轮询
                // 误判「版本变更」触发一次全量重载(重复但无害),真正的隐患是
                // 失败原因无日志可查;显式记录,便于启动期 DB 抖动排障。
                let mut local_version: i64 = match tx_timeout(
                    sqlx::query_scalar::<_, i64>(
                        "SELECT version FROM config_meta WHERE meta_key = 'global'",
                    )
                    .fetch_optional(&pool),
                )
                .await
                {
                    Ok(Some(v)) => v,
                    Ok(None) => {
                        log::warn!(
                            "MySQL 动态配置轮询初始版本读取: config_meta 缺失 global 种子行,以 -1 起步(首次成功轮询将触发一次全量重载)"
                        );
                        -1
                    }
                    Err(e) => {
                        log::warn!(
                            "MySQL 动态配置轮询初始版本读取失败,以 -1 起步(首次成功轮询将触发一次全量重载): {:?}",
                            e
                        );
                        -1
                    }
                };

                // 初始基线配置读取: 若初始版本读取成功, 尝试加载初始配置快照供 diff_configs 复用;
                // 失败时记录警告, 首次版本变更将平滑退化为 FullReload
                let mut prev_config: Option<DynamicConfig> = if local_version >= 0 {
                    match tx_timeout(Self::fetch_config_by_pool(&pool)).await {
                        Ok(cfg) => Some(cfg),
                        Err(e) => {
                            log::warn!(
                                "MySQL 动态配置轮询初始基线配置读取失败(首次版本变更将退化为全量重载): {:?}",
                                e
                            );
                            None
                        }
                    }
                } else {
                    None
                };

                loop {
                    // 用 sleep 而非 interval:interval 重建后首次 tick 立即返回,
                    // 会使退避失效并退化为 ~100ms 热循环。
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                        _ = poller_shutdown.cancelled() => {
                            log::info!("MySQL 动态配置轮询任务收到优雅停机信号，退出");
                            break;
                        }
                    }

                    let jitter_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.subsec_nanos() % 200)
                        .unwrap_or(0) as u64;
                    if jitter_ms > 0 {
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_millis(jitter_ms)) => {}
                            _ = poller_shutdown.cancelled() => {
                                log::info!("MySQL 动态配置轮询任务收到优雅停机信号，退出");
                                break;
                            }
                        }
                    }

                    let query_fut = sqlx::query_scalar::<_, i64>(
                        "SELECT version FROM config_meta WHERE meta_key = 'global'",
                    )
                    .fetch_optional(&pool);

                    let result = match tokio::time::timeout(Duration::from_secs(1), query_fut).await
                    {
                        Ok(Ok(Some(db_version))) => {
                            if db_version != local_version {
                                // 全量加载同样带 QUERY_TIMEOUT:加载查询挂起时
                                // 返回 Err 使退避生效,否则 poller 永久卡死、
                                // 数据面停留旧配置且无任何收敛信号。
                                match tx_timeout(Self::fetch_config_by_pool(&pool)).await {
                                    Ok(config) => {
                                        log::info!(
                                            "MySQL 动态配置轮询检测到全局版本变更: {} -> {}",
                                            local_version,
                                            db_version
                                        );
                                        local_version = db_version;
                                        let config_arc = Arc::new(config);
                                        let events = match prev_config.take() {
                                            Some(prev) => {
                                                let evs = diff_configs(&prev, &config_arc);
                                                if evs.is_empty() {
                                                    // 若版本自增但配置实体无内容差异，广播 FullReload 确保数据面收敛
                                                    vec![ConfigEvent::FullReload(
                                                        (*config_arc).clone(),
                                                    )]
                                                } else {
                                                    evs
                                                }
                                            }
                                            None => {
                                                vec![ConfigEvent::FullReload((*config_arc).clone())]
                                            }
                                        };
                                        prev_config = Some((*config_arc).clone());
                                        if !events.is_empty() {
                                            let _ = event_tx.send(ConfigNotification {
                                                config: config_arc,
                                                events,
                                            });
                                        }
                                        Ok(())
                                    }
                                    Err(e) => {
                                        log::warn!(
                                            "MySQL 动态配置轮询检测到版本变更 [version={}] 但加载最新配置失败 (指数退避重试): {:?}",
                                            db_version,
                                            e
                                        );
                                        // 加载失败必须向上传播 Err 使退避生效:
                                        // 旧实现吞掉错误返回 Ok,backoff 每轮复位 1s,
                                        // 持久损坏的配置行会以 1s 间隔无限刷警告日志。
                                        Err(())
                                    }
                                }
                            } else {
                                Ok(())
                            }
                        }
                        Ok(Ok(None)) => {
                            log::warn!(
                                "MySQL 动态配置轮询查询失败: config_meta 缺失 global 种子行"
                            );
                            Err(())
                        }
                        Ok(Err(e)) => {
                            log::warn!("MySQL 动态配置轮询查询版本失败 (自动重试): {:?}", e);
                            Err(())
                        }
                        Err(_) => {
                            log::warn!("MySQL 动态配置轮询查询版本超时 (自动重试)");
                            Err(())
                        }
                    };
                    // 失败指数退避,成功复位(下一轮 sleep 按新间隔等待)
                    backoff_secs = match result {
                        Ok(()) => 1,
                        Err(()) => (backoff_secs * 2).min(max_backoff_secs),
                    };
                }
            });
            *self.poller_task.lock() = Some(handle);
            log::info!("MySQL 动态配置轮询任务已成功启动");
        }

        Ok(self.event_tx.subscribe())
    }

    fn shutdown(&self) {
        self.shutdown_token.cancel();
    }

    // ==================== 行级 CRUD(统一经 with_write_tx 纳入 QUERY_TIMEOUT 保护) ====================

    async fn create_route(&self, route: RouteDefinition) -> Result<()> {
        validate_route_entity(&route)
            .map_err(|e| anyhow::anyhow!(galax_common::StoreError::Validation(e.to_string())))?;
        self.with_write_tx(|tx| {
            Box::pin(async move {
                if Self::entity_exists_inner(tx, "routes", "id", &route.id).await? {
                    anyhow::bail!(galax_common::StoreError::Conflict(format!(
                        "路由名称 [{}] 已存在",
                        route.id
                    )));
                }
                Self::upsert_route_inner(&route, tx).await?;
                Ok(((), true))
            })
        })
        .await
    }

    async fn delete_route_strict(&self, id: &str) -> Result<()> {
        let id = id.to_string();
        self.with_write_tx(|tx| {
            Box::pin(async move {
                let deleted = Self::delete_route_inner(&id, tx).await?;
                if !deleted {
                    anyhow::bail!(galax_common::StoreError::NotFound(format!(
                        "未找到要删除的路由: {}",
                        id
                    )));
                }
                Ok(((), true))
            })
        })
        .await
    }

    async fn upsert_route(&self, route: RouteDefinition) -> Result<bool> {
        validate_route_entity(&route)
            .map_err(|e| anyhow::anyhow!(galax_common::StoreError::Validation(e.to_string())))?;
        self.with_write_tx(|tx| {
            Box::pin(async move {
                let is_new = Self::upsert_route_inner(&route, tx).await?;
                Ok((is_new, true))
            })
        })
        .await
    }

    async fn delete_route(&self, id: &str) -> Result<()> {
        let id = id.to_string();
        self.with_write_tx(|tx| {
            Box::pin(async move {
                let deleted = Self::delete_route_inner(&id, tx).await?;
                Ok(((), deleted))
            })
        })
        .await
    }

    async fn update_route_with(&self, id: &str, modify: RouteModify<'_>) -> Result<bool> {
        let pool = &self.pool;
        tx_timeout(async move {
            let mut tx = pool.begin().await.context("开启配置写事务失败")?;
            Self::lock_config_meta(&mut tx).await?;
            let Some(row) = sqlx::query_as::<_, rows::RouteRow>(
                "SELECT id, uri, `order`, predicates, plugins, strip_prefix, strip_index, timeout
                 FROM routes WHERE id = ? FOR UPDATE",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .with_context(|| format!("锁定路由 [{}] 失败", id))?
            else {
                tx.commit().await.context("提交配置写事务失败")?;
                return Ok::<bool, anyhow::Error>(false);
            };
            let mut route = row.into_def()?;
            modify(&mut route).context("修改路由失败")?;
            validate_route_entity(&route).map_err(|e| {
                anyhow::anyhow!(galax_common::StoreError::Validation(e.to_string()))
            })?;
            if route.id != id {
                anyhow::bail!(galax_common::StoreError::Validation(format!(
                    "路由 id 不可修改(禁止重命名): {} -> {}",
                    id, route.id
                )));
            }
            Self::upsert_route_inner(&route, &mut tx).await?;
            Self::bump_version(&mut tx).await?;
            tx.commit().await.context("提交配置写事务失败")?;
            Ok(true)
        })
        .await
    }

    async fn upsert_global_plugin(&self, plugin: PluginDefinition) -> Result<bool> {
        self.with_write_tx(|tx| {
            Box::pin(async move {
                let is_new = Self::upsert_plugin_inner("global_plugins", &plugin, tx).await?;
                Ok((is_new, true))
            })
        })
        .await
    }

    async fn delete_global_plugin(&self, name: &str) -> Result<()> {
        let name = name.to_string();
        self.with_write_tx(|tx| {
            Box::pin(async move {
                let deleted = Self::delete_plugin_inner("global_plugins", &name, tx).await?;
                Ok(((), deleted))
            })
        })
        .await
    }

    async fn upsert_service(&self, name: String, service: ServiceConfig) -> Result<bool> {
        validate_service_entity(&name, &service)
            .map_err(|e| anyhow::anyhow!(galax_common::StoreError::Validation(e.to_string())))?;
        self.with_write_tx(|tx| {
            Box::pin(async move {
                let is_new = Self::upsert_service_inner(&name, &service, tx).await?;
                Ok((is_new, true))
            })
        })
        .await
    }

    async fn delete_service(&self, name: &str) -> Result<()> {
        let name = name.to_string();
        self.with_write_tx(|tx| {
            Box::pin(async move {
                // 悬空引用检查:若被 mcp_services 的 upstream 引用则拒绝删除
                let referenced: Vec<String> = sqlx::query_scalar::<_, String>(
                    "SELECT upstream FROM mcp_services WHERE upstream IS NOT NULL",
                )
                .fetch_all(&mut **tx)
                .await
                .context("查询 mcp_services 的 upstream 引用失败")?;
                if referenced
                    .iter()
                    .any(|u| galax_common::mcp::strip_upstream_prefix(u) == name)
                {
                    return Err(anyhow::anyhow!(galax_common::StoreError::Conflict(
                        format!("服务 [{name}] 仍被 MCP 服务的 upstream 引用,请先解除引用再删除")
                    )));
                }
                let deleted = Self::delete_service_inner(&name, tx).await?;
                Ok(((), deleted))
            })
        })
        .await
    }

    async fn upsert_certificate(&self, cert: CertificateConfig) -> Result<bool> {
        validate_certificate_entity(&cert)
            .map_err(|e| anyhow::anyhow!(galax_common::StoreError::Validation(e.to_string())))?;
        self.with_write_tx(|tx| {
            Box::pin(async move {
                let is_new = Self::upsert_certificate_inner(&cert, tx).await?;
                Ok((is_new, true))
            })
        })
        .await
    }

    async fn delete_certificate_strict(&self, id: &str) -> Result<()> {
        let id = id.to_string();
        self.with_write_tx(|tx| {
            Box::pin(async move {
                let deleted = Self::delete_certificate_inner(&id, tx).await?;
                Ok(((), deleted))
            })
        })
        .await
    }

    async fn delete_certificate(&self, id: &str) -> Result<()> {
        let id = id.to_string();
        self.with_write_tx(|tx| {
            Box::pin(async move {
                let deleted = Self::delete_certificate_inner(&id, tx).await?;
                Ok(((), deleted))
            })
        })
        .await
    }

    async fn upsert_domain(&self, domain: DomainConfig) -> Result<bool> {
        validate_domain_entity(&domain)
            .map_err(|e| anyhow::anyhow!(galax_common::StoreError::Validation(e.to_string())))?;
        self.with_write_tx(|tx| {
            Box::pin(async move {
                let is_new = Self::upsert_domain_inner(&domain, tx).await?;
                Ok((is_new, true))
            })
        })
        .await
    }

    async fn delete_domain(&self, host: &str) -> Result<()> {
        let host = host.to_string();
        self.with_write_tx(|tx| {
            Box::pin(async move {
                let deleted = Self::delete_domain_inner(&host, tx).await?;
                Ok(((), deleted))
            })
        })
        .await
    }

    async fn create_mcp_service(&self, service: McpServiceConfig) -> Result<()> {
        self.with_write_tx(|tx| {
            Box::pin(async move {
                Self::validate_mcp_cross_entities(&service, tx)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(galax_common::StoreError::Validation(e.to_string()))
                    })?;
                if Self::entity_exists_inner(tx, "mcp_services", "id", &service.id).await? {
                    anyhow::bail!(galax_common::StoreError::Conflict(format!(
                        "MCP 服务 ID [{}] 已存在",
                        service.id
                    )));
                }
                Self::upsert_mcp_service_inner(&service, tx).await?;
                Ok(((), true))
            })
        })
        .await
    }

    async fn delete_mcp_service_strict(&self, id: &str) -> Result<()> {
        let id = id.to_string();
        self.with_write_tx(|tx| {
            Box::pin(async move {
                let deleted = Self::delete_mcp_service_inner(&id, tx).await?;
                if !deleted {
                    anyhow::bail!(galax_common::StoreError::NotFound(format!(
                        "未找到要删除的 MCP 服务: {}",
                        id
                    )));
                }
                Ok(((), true))
            })
        })
        .await
    }

    async fn upsert_mcp_service(&self, service: McpServiceConfig) -> Result<bool> {
        self.with_write_tx(|tx| {
            Box::pin(async move {
                Self::validate_mcp_cross_entities(&service, tx)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(galax_common::StoreError::Validation(e.to_string()))
                    })?;
                let is_new = Self::upsert_mcp_service_inner(&service, tx).await?;
                Ok((is_new, true))
            })
        })
        .await
    }

    async fn delete_mcp_service(&self, id: &str) -> Result<()> {
        let id = id.to_string();
        self.with_write_tx(|tx| {
            Box::pin(async move {
                let deleted = Self::delete_mcp_service_inner(&id, tx).await?;
                Ok(((), deleted))
            })
        })
        .await
    }

    async fn create_discovery_source(&self, source: DiscoveryConfig) -> Result<()> {
        galax_common::config::validate_discovery_source_entity(&source)
            .map_err(|e| anyhow::anyhow!(galax_common::StoreError::Validation(e.to_string())))?;
        self.with_write_tx(|tx| {
            Box::pin(async move {
                if Self::entity_exists_inner(tx, "discovery_sources", "id", source.id()).await? {
                    anyhow::bail!(galax_common::StoreError::Conflict(format!(
                        "发现源 ID [{}] 已存在",
                        source.id()
                    )));
                }
                Self::upsert_discovery_source_inner(&source, tx).await?;
                Ok(((), true))
            })
        })
        .await
    }

    async fn delete_discovery_source_strict(&self, id: &str) -> Result<()> {
        let id = id.to_string();
        self.with_write_tx(|tx| {
            Box::pin(async move {
                let deleted = Self::delete_discovery_source_inner(&id, tx).await?;
                if !deleted {
                    anyhow::bail!(galax_common::StoreError::NotFound(format!(
                        "未找到要删除的发现源: {}",
                        id
                    )));
                }
                Ok(((), true))
            })
        })
        .await
    }

    async fn upsert_discovery_source(&self, source: DiscoveryConfig) -> Result<bool> {
        galax_common::config::validate_discovery_source_entity(&source)
            .map_err(|e| anyhow::anyhow!(galax_common::StoreError::Validation(e.to_string())))?;
        self.with_write_tx(|tx| {
            Box::pin(async move {
                let is_new = Self::upsert_discovery_source_inner(&source, tx).await?;
                Ok((is_new, true))
            })
        })
        .await
    }

    async fn delete_discovery_source(&self, id: &str) -> Result<()> {
        let id = id.to_string();
        self.with_write_tx(|tx| {
            Box::pin(async move {
                let deleted = Self::delete_discovery_source_inner(&id, tx).await?;
                Ok(((), deleted))
            })
        })
        .await
    }

    // upsert_user / delete_user 不覆写:用户管理为低频操作,统一走 trait 默认实现
    // (委托 modify_all),由 modify_all 内的 config.validate() 保证"至少一个 admin"
    // 等跨实体约束在 File/Nacos/MySQL 三后端一致生效。行级 inner 方法仍由
    // save_config_inner 全量写回时复用。
}
