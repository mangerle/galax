//! 管理端 MySQL 存储实现（独立 schema 与独立连接池），按领域拆分实现文件。

mod audit;
mod login_limits;
mod nodes;
mod users;

#[cfg(test)]
mod tests;

use std::future::Future;
use std::time::Duration;

use galax_config::AdminDatabaseConfig;
use sqlx::MySqlPool;
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions};

use super::{AdminError, AdminResult};

/// 管理端数据库操作超时。
pub(super) const ADMIN_DB_TIMEOUT: Duration = Duration::from_secs(5);
/// 管理端必需表清单。
const REQUIRED_TABLES: [&str; 5] = [
    "console_meta",
    "console_users",
    "console_audit_logs",
    "console_login_failures",
    "console_nodes",
];

/// 基于独立 MySQL 数据库的管理端存储。
pub(crate) struct MysqlAdminStore {
    pub(super) pool: MySqlPool,
}

impl MysqlAdminStore {
    /// 连接管理端数据库并校验表结构已初始化。
    pub(crate) async fn new(config: &AdminDatabaseConfig) -> AdminResult<Self> {
        let masked_url = galax_model::secret::mask_mysql_url(config.url.trim());
        let options = parse_connect_options(config, &masked_url)?;
        let pool = tokio::time::timeout(
            ADMIN_DB_TIMEOUT,
            MySqlPoolOptions::new()
                .max_connections(8)
                .acquire_timeout(ADMIN_DB_TIMEOUT)
                .connect_with(options),
        )
        .await
        .map_err(|_| timeout_error(&format!("连接管理端 MySQL({masked_url})")))?
        .map_err(|error| {
            AdminError::Backend(format!("连接管理端 MySQL 失败({masked_url}): {error}"))
        })?;

        verify_schema(&pool, &masked_url).await?;
        run_db("初始化管理端元数据锁行", async {
            sqlx::query(
                "INSERT IGNORE INTO console_meta (meta_key, meta_value) VALUES ('bootstrap', '')",
            )
            .execute(&pool)
            .await?;
            Ok(())
        })
        .await?;
        Ok(Self { pool })
    }
}

fn parse_connect_options(
    config: &AdminDatabaseConfig,
    masked_url: &str,
) -> AdminResult<MySqlConnectOptions> {
    let raw = config.url.trim();
    let mut options: MySqlConnectOptions = raw.parse().map_err(|error| {
        AdminError::Validation(format!(
            "解析管理端 MySQL 连接串失败({masked_url}): {error}"
        ))
    })?;
    if options.get_host().trim().is_empty() {
        return Err(AdminError::Validation(format!(
            "管理端 MySQL 连接串缺少 host({masked_url})"
        )));
    }
    if options.get_port() == 0 {
        return Err(AdminError::Validation(format!(
            "管理端 MySQL 连接串端口不能为 0({masked_url})"
        )));
    }
    if options.get_database().unwrap_or("").trim().is_empty() {
        return Err(AdminError::Validation(format!(
            "管理端 MySQL 连接串缺少数据库名({masked_url})"
        )));
    }
    if let Some(sni) = config.tls_sni_servername.as_deref() {
        let sni = sni.trim();
        if sni.is_empty() {
            return Err(AdminError::Validation(
                "console.database.tls_sni_servername 不能为空".to_string(),
            ));
        }
        options = options.tls_sni_servername(sni);
    }
    Ok(options)
}

async fn verify_schema(pool: &MySqlPool, masked_url: &str) -> AdminResult<()> {
    for table in REQUIRED_TABLES {
        let count: i64 = run_db("检查管理端数据库表结构", async {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = DATABASE() AND table_name = ?",
            )
            .bind(table)
            .fetch_one(pool)
            .await
        })
        .await?;
        if count == 0 {
            return Err(AdminError::Backend(format!(
                "管理端数据库表 [{table}] 未创建({masked_url})，请先执行 docs/sql/console.sql 初始化"
            )));
        }
    }
    Ok(())
}

pub(super) async fn run_db<T, F>(operation: &str, future: F) -> AdminResult<T>
where
    F: Future<Output = Result<T, sqlx::Error>>,
{
    tokio::time::timeout(ADMIN_DB_TIMEOUT, future)
        .await
        .map_err(|_| timeout_error(operation))?
        .map_err(|error| AdminError::Backend(format!("{operation}失败: {error}")))
}

pub(super) fn timeout_error(operation: &str) -> AdminError {
    AdminError::Timeout {
        operation: operation.to_string(),
        timeout_ms: ADMIN_DB_TIMEOUT.as_millis() as u64,
    }
}

pub(super) fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    value.chars().take(max_chars).collect()
}
