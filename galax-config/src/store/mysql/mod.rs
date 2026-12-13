//! MySQL 配置仓库后端（单表版本化快照）。
//!
//! # 设计原理（Why）
//! 网关动态配置属于低写频、强跨实体一致性约束的快照型数据。采用单表 `config_snapshots`
//! 存储完整序列化 JSON + 单调 `version` 列：
//! - 彻底消除 10 张表 2N 串行 SQL 引发的 5s 事务超时与多处重复校验逻辑；
//! - `modify_all` 在单行 `FOR UPDATE` 事务内执行「读取 -> 闭包修改 -> 统一 `validate()` -> 更新版本号」，
//!   天然保证跨实体语义一致性并完整透传 `StoreError`；
//! - 轮询协程仅在 `version` 变化时拉取完整快照并产出轻量 [`ChangeMask`]。

#[cfg(test)]
mod tests;

use std::collections::hash_map::RandomState;
use std::future::Future;
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use parking_lot::Mutex;
use sqlx::MySqlPool;
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions};
use tokio::sync::{OnceCell, broadcast};
use tokio_util::sync::CancellationToken;

use super::contracts::notify_external_snapshot;
use crate::store::{ConfigModify, ConfigNotification, ConfigStore, ConfigStoreResult, StoreError};

use galax_model::DynamicConfig;

/// 配置表作用域键。
const GLOBAL_CONFIG_KEY: &str = "global";
/// 建池超时(秒)。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// 单次数据库读写或事务操作超时。
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);
/// 轮询版本号变更的查询超时。
const VERSION_POLL_TIMEOUT: Duration = Duration::from_secs(1);
/// 轮询基准周期(毫秒)。
const POLL_INTERVAL_MS: u64 = 1000;
/// 轮询抖动上限(毫秒)。
const POLL_JITTER_MAX_MS: u64 = 200;

/// 为异步数据库操作包裹统一超时，超时返回 [`StoreError::Timeout`]，内部业务错误原样透传。
async fn with_query_timeout<T, F>(operation: &str, fut: F) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    tokio::time::timeout(QUERY_TIMEOUT, fut)
        .await
        .map_err(|_| {
            anyhow::Error::new(StoreError::Timeout {
                operation: operation.to_string(),
                timeout_ms: QUERY_TIMEOUT.as_millis() as u64,
            })
        })?
}

pub use galax_model::secret::mask_mysql_url;

/// 校验并解析 `mysql://` 连接串，可选覆盖 TLS SNI 服务器名。
fn parse_mysql_options(raw: &str, tls_sni_servername: Option<&str>) -> Result<MySqlConnectOptions> {
    let mut opts: MySqlConnectOptions = raw
        .parse()
        .with_context(|| format!("解析 MySQL 连接串失败: {}", mask_mysql_url(raw)))?;
    let host = opts.get_host().trim();
    if host.is_empty() {
        anyhow::bail!("MySQL 连接串缺少 host: {}", mask_mysql_url(raw));
    }
    if opts.get_port() == 0 {
        anyhow::bail!("MySQL 连接串端口不能为 0: {}", mask_mysql_url(raw));
    }
    let db = opts.get_database().unwrap_or("").trim();
    if db.is_empty() {
        anyhow::bail!("MySQL 连接串缺少数据库名: {}", mask_mysql_url(raw));
    }
    if let Some(sni) = tls_sni_servername {
        let sni = sni.trim();
        if sni.is_empty() {
            anyhow::bail!("MySQL 配置的 tls_sni_servername 不能为空");
        }
        opts = opts.tls_sni_servername(sni);
    }
    Ok(opts)
}

/// 从 JSON 文本反序列化 [`DynamicConfig`] 并兜底生成发现源 ID。
fn decode_snapshot(json_str: &str) -> Result<DynamicConfig> {
    let mut cfg: DynamicConfig =
        serde_json::from_str(json_str).context("反序列化 MySQL 配置快照 JSON 失败")?;
    for src in &mut cfg.discovery_sources {
        src.ensure_id();
    }
    crate::store::validate_dynamic_config(&mut cfg)?;
    Ok(cfg)
}

/// 基于 MySQL 单表版本化快照的动态配置仓库。
pub struct MysqlConfigStore {
    pool: MySqlPool,
    event_tx: broadcast::Sender<ConfigNotification>,
    poller_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    shutdown_token: CancellationToken,
    /// `subscribe()` 首轮全量建基线时暂存，供紧随其后的 `load_config()` 复用，避免启动期双倍查库。
    initial_cache: Arc<Mutex<Option<DynamicConfig>>>,
    /// 后台轮询与本地写入共享的最新已知数据库版本号，避免本地写回后触发自重读与双重解析。
    last_version: Arc<AtomicI64>,
    poller_started: OnceCell<()>,
}

impl MysqlConfigStore {
    fn stop_poller(&self) {
        self.shutdown_token.cancel();
        if let Some(handle) = self.poller_task.lock().take() {
            handle.abort();
        }
    }
}

impl Drop for MysqlConfigStore {
    fn drop(&mut self) {
        self.stop_poller();
    }
}

impl MysqlConfigStore {
    /// 异步连接 MySQL 校验 `config_snapshots` 表存在性并构造配置仓库。
    ///
    /// # Errors
    /// 连接串非法、建池超时或表未就绪时返回错误。
    pub async fn new(url: &str) -> ConfigStoreResult<Self> {
        Self::with_tls_sni(url, None).await
    }

    /// 异步连接 MySQL 并支持显式覆盖 TLS SNI 服务器名，校验 `config_snapshots` 表存在性后构造配置仓库。
    ///
    /// # Errors
    /// 连接串或 SNI 非法、建池超时或表未就绪时返回错误。
    pub async fn with_tls_sni(
        url: &str,
        tls_sni_servername: Option<&str>,
    ) -> ConfigStoreResult<Self> {
        Self::try_new(url, tls_sni_servername)
            .await
            .map_err(|error| StoreError::from_anyhow("构造 MySQL 配置仓库", error))
    }

    async fn try_new(url: &str, tls_sni_servername: Option<&str>) -> Result<Self> {
        let masked = mask_mysql_url(url);
        let opts = parse_mysql_options(url, tls_sni_servername)?;
        let pool = tokio::time::timeout(
            CONNECT_TIMEOUT,
            MySqlPoolOptions::new()
                .max_connections(8)
                .connect_with(opts),
        )
        .await
        .map_err(|_| anyhow::anyhow!("连接 MySQL 配置仓库超时(5s): {masked}"))?
        .with_context(|| format!("连接 MySQL 配置仓库失败: {masked}"))?;

        with_query_timeout(
            "检查 MySQL 配置快照表",
            Self::verify_schema_ready(&pool, &masked),
        )
        .await?;

        let (event_tx, _) = broadcast::channel(64);
        Ok(Self {
            pool,
            event_tx,
            poller_task: Mutex::new(None),
            shutdown_token: CancellationToken::new(),
            initial_cache: Arc::new(Mutex::new(None)),
            last_version: Arc::new(AtomicI64::new(-1)),
            poller_started: OnceCell::new(),
        })
    }

    async fn verify_schema_ready(pool: &MySqlPool, masked: &str) -> Result<()> {
        let exists: Option<String> = sqlx::query_scalar("SHOW TABLES LIKE 'config_snapshots'")
            .fetch_optional(pool)
            .await
            .with_context(|| format!("检查 MySQL 配置表失败: {masked}"))?;
        if exists.is_none() {
            anyhow::bail!(
                "MySQL 配置表 [config_snapshots] 未创建 (url: {masked})，请先执行 docs/sql/mysql.sql 初始化"
            );
        }
        Ok(())
    }

    /// 读取当前全局快照并在阻塞线程池完成 JSON 解析与全量校验。
    async fn fetch_snapshot(pool: &MySqlPool) -> Result<Option<(i64, DynamicConfig)>> {
        let row: Option<(i64, String)> =
            sqlx::query_as("SELECT version, content FROM config_snapshots WHERE config_key = ?")
                .bind(GLOBAL_CONFIG_KEY)
                .fetch_optional(pool)
                .await
                .context("查询 MySQL 配置快照失败")?;

        match row {
            Some((ver, raw)) => {
                let cfg = tokio::task::spawn_blocking(move || decode_snapshot(&raw))
                    .await
                    .context("解析 MySQL 配置快照任务 join 失败")??;
                Ok(Some((ver, cfg)))
            }
            None => Ok(None),
        }
    }

    /// 首次调用 `subscribe` 时惰性启动单实例版本轮询协程（通过 `OnceCell` 保证并发调用等待基线与协程均就绪）。
    async fn ensure_poller_started(&self) {
        self.poller_started
            .get_or_init(|| async move {
                let initial_ver = match with_query_timeout(
                    "MySQL poller 初始基线",
                    Self::fetch_snapshot(&self.pool),
                )
                .await
                {
                    Ok(Some((ver, cfg))) => {
                        *self.initial_cache.lock() = Some(cfg);
                        ver
                    }
                    Ok(None) => 0,
                    Err(e) => {
                        log::warn!("MySQL poller 初始基线加载失败，首轮变更将全量重载: {:?}", e);
                        -1
                    }
                };
                self.last_version.fetch_max(initial_ver, Ordering::AcqRel);

                let pool = self.pool.clone();
                let event_tx = self.event_tx.clone();
                let token = self.shutdown_token.clone();
                let last_version = self.last_version.clone();
                let handle = tokio::spawn(async move {
                    run_poller_loop(pool, event_tx, token, last_version).await;
                });
                *self.poller_task.lock() = Some(handle);
            })
            .await;
    }
}

/// 后台版本号轮询循环：每 ~1s 检查一次 `version`，仅外部版本变化时拉取完整快照并交由上层统一 diff。
async fn run_poller_loop(
    pool: MySqlPool,
    event_tx: broadcast::Sender<ConfigNotification>,
    shutdown: CancellationToken,
    last_version: Arc<AtomicI64>,
) {
    let seq = AtomicU64::new(0);
    let mut jitter_state = RandomState::new().build_hasher().finish().wrapping_add(1);

    loop {
        jitter_state = jitter_state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let jitter = (jitter_state >> 32) % POLL_JITTER_MAX_MS;
        let sleep_dur = Duration::from_millis(POLL_INTERVAL_MS + jitter);

        tokio::select! {
            _ = tokio::time::sleep(sleep_dur) => {}
            _ = shutdown.cancelled() => {
                log::info!("MySQL 配置版本轮询任务收到优雅停机信号，退出");
                break;
            }
        }

        let current_ver = match tokio::time::timeout(
            VERSION_POLL_TIMEOUT,
            sqlx::query_scalar::<_, i64>(
                "SELECT version FROM config_snapshots WHERE config_key = ?",
            )
            .bind(GLOBAL_CONFIG_KEY)
            .fetch_optional(&pool),
        )
        .await
        {
            Ok(Ok(Some(v))) => v,
            Ok(Ok(None)) => 0,
            Ok(Err(e)) => {
                log::warn!("MySQL 轮询查询配置版本失败: {:?}", e);
                continue;
            }
            Err(_) => {
                log::warn!("MySQL 轮询查询配置版本超时(1s)");
                continue;
            }
        };

        if current_ver == last_version.load(Ordering::Acquire) {
            continue;
        }

        let fetched = with_query_timeout("MySQL poller 拉取新版本快照", async {
            MysqlConfigStore::fetch_snapshot(&pool).await
        })
        .await;

        let (fetched_ver, new_cfg) = match fetched {
            Ok(Some((v, cfg))) => (v, cfg),
            Ok(None) => (0, DynamicConfig::default()),
            Err(e) => {
                log::warn!("MySQL poller 拉取新版本快照失败，保留旧基线: {:?}", e);
                continue;
            }
        };

        last_version.store(fetched_ver, Ordering::Release);
        notify_external_snapshot(&event_tx, &seq, Arc::new(new_cfg));
    }
}

#[async_trait]
impl ConfigStore for MysqlConfigStore {
    async fn load_config(&self) -> ConfigStoreResult<DynamicConfig> {
        if let Some(cached) = self.initial_cache.lock().take() {
            return Ok(cached);
        }
        let snapshot = with_query_timeout("读取 MySQL 配置快照", Self::fetch_snapshot(&self.pool))
            .await
            .map_err(|error| StoreError::from_anyhow("读取 MySQL 配置快照", error))?;
        Ok(snapshot.map(|(_, cfg)| cfg).unwrap_or_default())
    }

    async fn modify_all_snapshot(
        &self,
        modify: ConfigModify<'_>,
    ) -> ConfigStoreResult<Arc<DynamicConfig>> {
        let mut tx = with_query_timeout("开启 MySQL 配置事务", async {
            self.pool.begin().await.context("开启 MySQL 事务失败")
        })
        .await
        .map_err(|error| StoreError::from_anyhow("开启 MySQL 配置事务", error))?;

        let row: Option<(i64, String)> = with_query_timeout("锁定并读取 MySQL 配置快照", async {
            sqlx::query_as(
                "SELECT version, content FROM config_snapshots WHERE config_key = ? FOR UPDATE",
            )
            .bind(GLOBAL_CONFIG_KEY)
            .fetch_optional(&mut *tx)
            .await
            .context("锁定读取 MySQL 配置快照失败")
        })
        .await
        .map_err(|error| StoreError::from_anyhow("锁定并读取 MySQL 配置快照", error))?;

        let (prev_ver, mut config) = match row {
            Some((ver, raw)) => {
                let decoded = tokio::task::spawn_blocking(move || decode_snapshot(&raw))
                    .await
                    .map_err(|error| {
                        StoreError::from_anyhow("解析 MySQL 配置快照任务 join 失败", error.into())
                    })?
                    .map_err(|error| StoreError::from_anyhow("解析 MySQL 配置快照", error))?;
                (ver, decoded)
            }
            None => (0, DynamicConfig::default()),
        };

        // 直接透传闭包及全量校验返回的原始 StoreError，绝不以字符串化覆盖错误类型
        modify(&mut config).map_err(|error| StoreError::from_anyhow("修改 MySQL 配置", error))?;

        let (config, json) = tokio::task::spawn_blocking(move || {
            crate::store::validate_dynamic_config(&mut config)?;
            serde_json::to_string(&config)
                .map(|json| (config, json))
                .map_err(|e| StoreError::Backend(format!("序列化 MySQL 配置快照 JSON: {e}")))
        })
        .await
        .map_err(|error| {
            StoreError::from_anyhow("校验或序列化 MySQL 配置快照任务 join 失败", error.into())
        })??;
        *self.initial_cache.lock() = None;

        with_query_timeout("写回 MySQL 配置快照并提交", async {
            sqlx::query(
                "INSERT INTO config_snapshots (config_key, version, content)
                 VALUES (?, 1, ?)
                 ON DUPLICATE KEY UPDATE version = version + 1, content = VALUES(content)",
            )
            .bind(GLOBAL_CONFIG_KEY)
            .bind(&json)
            .execute(&mut *tx)
            .await
            .context("更新 MySQL 配置快照失败")?;
            tx.commit().await.context("提交 MySQL 事务失败")?;
            Ok(())
        })
        .await
        .map_err(|error| StoreError::from_anyhow("写回 MySQL 配置快照", error))?;
        self.last_version
            .fetch_max(prev_ver.saturating_add(1), Ordering::AcqRel);
        Ok(Arc::new(config))
    }

    async fn subscribe(&self) -> ConfigStoreResult<broadcast::Receiver<ConfigNotification>> {
        self.ensure_poller_started().await;
        Ok(self.event_tx.subscribe())
    }

    fn shutdown(&self) {
        self.stop_poller();
    }

    fn notification_carries_snapshot(&self) -> bool {
        true
    }
}
