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

use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use sqlx::MySqlPool;
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions};

use super::change::RevisionedBackend;
use super::contracts::{
    ConfigBackend, ConfigModify, ConfigRevision, ConfigStoreResult, StoreError, VersionedConfig,
    decode_json_snapshot_blocking, deserialize_json_snapshot_blocking,
    validate_and_serialize_json_blocking, with_timeout,
};

use galax_model::DynamicConfig;

/// 配置表作用域键。
const GLOBAL_CONFIG_KEY: &str = "global";
/// 建池超时(秒)。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// 单次数据库读写或事务操作超时。
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);
/// 轮询版本号变更的查询超时。
const VERSION_POLL_TIMEOUT: Duration = Duration::from_secs(1);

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

/// 基于 MySQL 单表版本化快照的动态配置仓库。
pub struct MysqlConfigStore {
    pool: MySqlPool,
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
        let pool = with_timeout(
            format!("连接 MySQL 配置仓库({masked})"),
            CONNECT_TIMEOUT,
            async {
                MySqlPoolOptions::new()
                    .max_connections(8)
                    .connect_with(opts)
                    .await
                    .with_context(|| format!("连接 MySQL 配置仓库失败: {masked}"))
            },
        )
        .await
        .map_err(anyhow::Error::new)?;

        with_timeout(
            "检查 MySQL 配置快照表",
            QUERY_TIMEOUT,
            Self::verify_schema_ready(&pool, &masked),
        )
        .await
        .map_err(anyhow::Error::new)?;

        Ok(Self { pool })
    }

    async fn verify_schema_ready(pool: &MySqlPool, masked: &str) -> Result<()> {
        let exists: Option<String> = sqlx::query_scalar("SHOW TABLES LIKE 'config_snapshots'")
            .fetch_optional(pool)
            .await
            .with_context(|| format!("检查 MySQL 配置表失败: {masked}"))?;
        if exists.is_none() {
            anyhow::bail!(
                "MySQL 配置表 [config_snapshots] 未创建 (url: {masked})，请先执行 sql/mysql.sql 初始化"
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
                let cfg = decode_json_snapshot_blocking(raw, "解析 MySQL 配置快照")
                    .await
                    .map_err(anyhow::Error::new)?;
                Ok(Some((ver, cfg)))
            }
            None => Ok(None),
        }
    }
}

#[async_trait]
impl ConfigBackend for MysqlConfigStore {
    async fn load_config(&self) -> ConfigStoreResult<VersionedConfig> {
        let snapshot = with_timeout(
            "读取 MySQL 配置快照",
            QUERY_TIMEOUT,
            Self::fetch_snapshot(&self.pool),
        )
        .await?;
        Ok(match snapshot {
            Some((version, config)) => {
                VersionedConfig::new(config, version.max(0) as ConfigRevision)
            }
            None => VersionedConfig::new(DynamicConfig::default(), 0),
        })
    }

    async fn modify_all(&self, modify: ConfigModify) -> ConfigStoreResult<VersionedConfig> {
        let mut tx = with_timeout("开启 MySQL 配置事务", QUERY_TIMEOUT, async {
            self.pool.begin().await.context("开启 MySQL 事务失败")
        })
        .await?;

        // 首次写入时快照行尚不存在，直接 SELECT ... FOR UPDATE 无法锁定“未来插入的行”，
        // 两个并发事务会各自基于空配置修改后互相覆盖。先在事务内确保占位行存在并取得行锁，
        // 再读取最新内容，后续冲突插入会被该锁串行化。
        with_timeout("确保 MySQL 配置快照占位行", QUERY_TIMEOUT, async {
            sqlx::query(
                "INSERT INTO config_snapshots (config_key, version, content)
                 VALUES (?, 0, '{}')
                 ON DUPLICATE KEY UPDATE config_key = VALUES(config_key)",
            )
            .bind(GLOBAL_CONFIG_KEY)
            .execute(&mut *tx)
            .await
            .context("创建 MySQL 配置快照占位行失败")
        })
        .await?;

        let row: Option<(i64, String)> =
            with_timeout("锁定并读取 MySQL 配置快照", QUERY_TIMEOUT, async {
                sqlx::query_as(
                    "SELECT version, content FROM config_snapshots WHERE config_key = ? FOR UPDATE",
                )
                .bind(GLOBAL_CONFIG_KEY)
                .fetch_optional(&mut *tx)
                .await
                .context("锁定读取 MySQL 配置快照失败")
            })
            .await?;

        let mut config = match row {
            Some((_version, raw)) => {
                deserialize_json_snapshot_blocking(raw, "解析 MySQL 配置快照").await?
            }
            None => DynamicConfig::default(),
        };

        // 直接透传闭包及全量校验返回的原始 StoreError，绝不以字符串化覆盖错误类型
        modify(&mut config).map_err(|error| StoreError::from_anyhow("修改 MySQL 配置", error))?;

        let (config, json) =
            validate_and_serialize_json_blocking(config, "校验并序列化 MySQL 配置快照").await?;

        let revision = with_timeout("写回 MySQL 配置快照并提交", QUERY_TIMEOUT, async {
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
            let version: i64 =
                sqlx::query_scalar("SELECT version FROM config_snapshots WHERE config_key = ?")
                    .bind(GLOBAL_CONFIG_KEY)
                    .fetch_one(&mut *tx)
                    .await
                    .context("读取 MySQL 写入后配置版本失败")?;
            tx.commit().await.context("提交 MySQL 事务失败")?;
            Ok::<ConfigRevision, anyhow::Error>(version.max(0) as ConfigRevision)
        })
        .await?;
        Ok(VersionedConfig::new(config, revision))
    }
}

#[async_trait]
impl RevisionedBackend for MysqlConfigStore {
    async fn poll_revision(&self) -> ConfigStoreResult<Option<u64>> {
        let version = with_timeout("MySQL 轮询查询配置版本", VERSION_POLL_TIMEOUT, async {
            sqlx::query_scalar::<_, i64>(
                "SELECT version FROM config_snapshots WHERE config_key = ?",
            )
            .bind(GLOBAL_CONFIG_KEY)
            .fetch_optional(&self.pool)
            .await
            .context("MySQL 轮询查询配置版本失败")
        })
        .await?;
        Ok(Some(version.unwrap_or(0).max(0) as u64))
    }
}
