//! 管理端 MySQL 存储实现（独立 schema 与独立连接池）。

use std::future::Future;
use std::time::Duration;

use async_trait::async_trait;
use galax_config::{AdminDatabaseConfig, StoreError};
use sqlx::MySqlPool;
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions};

use super::{
    AdminStore, AuditLogEntry, NODE_ONLINE_TTL_SECS, NewAuditLog, NodeRecord, NodeRegistration,
    normalize_username, role_from_str, role_to_str,
};
use crate::models::{UserDefinition, UserRole};

/// 管理端数据库操作超时。
const ADMIN_DB_TIMEOUT: Duration = Duration::from_secs(5);
/// 登录失败限流窗口（秒），与旧内存实现保持一致。
const LOGIN_WINDOW_SECS: i64 = 300;
/// 用户名维度失败阈值（5 分钟内）。
const USERNAME_MAX_FAILURES: i64 = 30;
/// IP 维度失败阈值（5 分钟内）。
const IP_MAX_FAILURES: i64 = 20;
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
    pool: MySqlPool,
}

impl MysqlAdminStore {
    /// 连接管理端数据库并校验表结构已初始化。
    pub(crate) async fn new(config: &AdminDatabaseConfig) -> Result<Self, StoreError> {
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
        .map_err(|_| StoreError::Timeout {
            operation: format!("连接管理端 MySQL({masked_url})"),
            timeout_ms: ADMIN_DB_TIMEOUT.as_millis() as u64,
        })?
        .map_err(|error| {
            StoreError::Backend(format!("连接管理端 MySQL 失败({masked_url}): {error}"))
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

    async fn count_failures(&self, limit_key: &str, cutoff: i64) -> Result<i64, StoreError> {
        run_db("查询登录失败计数", async {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM console_login_failures WHERE limit_key = ? AND occurred_at > ?",
            )
            .bind(limit_key)
            .bind(cutoff)
            .fetch_one(&self.pool)
            .await
        })
        .await
    }
}

#[async_trait]
impl AdminStore for MysqlAdminStore {
    async fn setup_initialized(&self) -> Result<bool, StoreError> {
        let count: i64 = run_db("查询控制台初始化状态", async {
            sqlx::query_scalar("SELECT COUNT(*) FROM console_users")
                .fetch_one(&self.pool)
                .await
        })
        .await?;
        Ok(count > 0)
    }

    async fn list_users(&self) -> Result<Vec<UserDefinition>, StoreError> {
        let rows: Vec<(String, String, String, i64, i64)> = run_db("查询用户列表", async {
            sqlx::query_as(
                "SELECT username, role, password_hash, created_at, updated_at FROM console_users ORDER BY username",
            )
            .fetch_all(&self.pool)
            .await
        })
        .await?;
        rows.into_iter().map(row_to_user).collect()
    }

    async fn find_user(&self, username: &str) -> Result<Option<UserDefinition>, StoreError> {
        let lower = normalize_username(username);
        let row: Option<(String, String, String, i64, i64)> = run_db("查询用户", async {
            sqlx::query_as(
                "SELECT username, role, password_hash, created_at, updated_at FROM console_users WHERE username_lower = ?",
            )
            .bind(lower)
            .fetch_optional(&self.pool)
            .await
        })
        .await?;
        row.map(row_to_user).transpose()
    }

    async fn create_user(
        &self,
        username: &str,
        role: UserRole,
        password_hash: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        let lower = normalize_username(username);
        let result = tokio::time::timeout(
            ADMIN_DB_TIMEOUT,
            sqlx::query(
                "INSERT INTO console_users (username, username_lower, role, password_hash, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(username)
            .bind(&lower)
            .bind(role_to_str(role))
            .bind(password_hash)
            .bind(now)
            .bind(now)
            .execute(&self.pool),
        )
        .await
        .map_err(|_| timeout_error("创建用户"))?;
        match result {
            Ok(_) => Ok(()),
            Err(sqlx::Error::Database(error)) if error.is_unique_violation() => {
                Err(StoreError::Conflict(format!("用户 [{username}] 已存在")))
            }
            Err(error) => Err(StoreError::Backend(format!(
                "创建用户失败(username={username}): {error}"
            ))),
        }
    }

    async fn update_user(
        &self,
        username: &str,
        password_hash: Option<&str>,
        role: Option<UserRole>,
        now: i64,
    ) -> Result<(), StoreError> {
        let lower = normalize_username(username);
        run_db("更新用户", async {
            let mut tx = self.pool.begin().await?;
            let rows: Vec<(String, String, String, i64, i64)> = sqlx::query_as(
                "SELECT username, role, password_hash, created_at, updated_at FROM console_users FOR UPDATE",
            )
            .fetch_all(&mut *tx)
            .await?;
            let Some(target) = rows.iter().find(|row| row.0.eq_ignore_ascii_case(username)) else {
                return Ok(Err::<(), StoreError>(StoreError::NotFound(format!(
                    "用户 [{username}] 不存在"
                ))));
            };
            if role == Some(UserRole::User) && target.1 == "admin" {
                let admin_count = rows.iter().filter(|row| row.1 == "admin").count();
                if admin_count <= 1 {
                    return Ok(Err(StoreError::Conflict(
                        "至少保留一个 admin 角色用户".to_string(),
                    )));
                }
            }
            let next_hash = password_hash.unwrap_or(target.2.as_str());
            let next_role = role.map(role_to_str).unwrap_or(target.1.as_str());
            sqlx::query(
                "UPDATE console_users SET password_hash = ?, role = ?, updated_at = ? WHERE username_lower = ?",
            )
            .bind(next_hash)
            .bind(next_role)
            .bind(now)
            .bind(&lower)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(Ok(()))
        })
        .await?
    }

    async fn delete_user(&self, username: &str) -> Result<(), StoreError> {
        let lower = normalize_username(username);
        run_db("删除用户", async {
            let mut tx = self.pool.begin().await?;
            let rows: Vec<(String, String)> =
                sqlx::query_as("SELECT username, role FROM console_users FOR UPDATE")
                    .fetch_all(&mut *tx)
                    .await?;
            let Some(target) = rows.iter().find(|row| row.0.eq_ignore_ascii_case(username)) else {
                return Ok(Err::<(), StoreError>(StoreError::NotFound(format!(
                    "用户 [{username}] 不存在"
                ))));
            };
            if target.1 == "admin" {
                let admin_count = rows.iter().filter(|row| row.1 == "admin").count();
                if admin_count <= 1 {
                    return Ok(Err(StoreError::Conflict(
                        "至少保留一个 admin 角色用户".to_string(),
                    )));
                }
            }
            sqlx::query("DELETE FROM console_users WHERE username_lower = ?")
                .bind(&lower)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(Ok(()))
        })
        .await?
    }

    async fn initialize_admin(
        &self,
        username: &str,
        password_hash: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        let lower = normalize_username(username);
        run_db("初始化管理员", async {
            let mut tx = self.pool.begin().await?;
            let locked: Option<(String,)> = sqlx::query_as(
                "SELECT meta_value FROM console_meta WHERE meta_key = 'bootstrap' FOR UPDATE",
            )
            .fetch_optional(&mut *tx)
            .await?;
            if locked.is_none() {
                return Ok(Err::<(), StoreError>(StoreError::Backend(
                    "管理端元数据锁行缺失，请重新执行 docs/sql/console.sql".to_string(),
                )));
            }
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM console_users")
                .fetch_one(&mut *tx)
                .await?;
            if count > 0 {
                return Ok(Err(StoreError::Conflict(
                    "控制台已初始化,请使用登录接口".to_string(),
                )));
            }
            sqlx::query(
                "INSERT INTO console_users (username, username_lower, role, password_hash, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(username)
            .bind(&lower)
            .bind("admin")
            .bind(password_hash)
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            sqlx::query("UPDATE console_meta SET meta_value = ? WHERE meta_key = 'bootstrap'")
                .bind(now.to_string())
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(Ok(()))
        })
        .await?
    }

    async fn change_own_password(
        &self,
        username: &str,
        password_hash: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        let lower = normalize_username(username);
        let result = run_db("修改用户密码", async {
            sqlx::query(
                "UPDATE console_users SET password_hash = ?, updated_at = ? WHERE username_lower = ?",
            )
            .bind(password_hash)
            .bind(now)
            .bind(&lower)
            .execute(&self.pool)
            .await
        })
        .await?;
        if result.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("用户 [{username}] 不存在")));
        }
        Ok(())
    }

    async fn is_login_limited(
        &self,
        username: &str,
        ip: Option<&str>,
        now: i64,
    ) -> Result<bool, StoreError> {
        let cutoff = now.saturating_sub(LOGIN_WINDOW_SECS);
        if let Some(ip) = ip {
            let count = self.count_failures(&ip_key(ip), cutoff).await?;
            if count >= IP_MAX_FAILURES {
                return Ok(true);
            }
        }
        let count = self.count_failures(&user_key(username), cutoff).await?;
        Ok(count >= USERNAME_MAX_FAILURES)
    }

    async fn record_login_failure(
        &self,
        username: &str,
        ip: Option<&str>,
        now: i64,
    ) -> Result<(), StoreError> {
        let keys = failure_keys(username, ip);
        let cutoff = now.saturating_sub(LOGIN_WINDOW_SECS);
        run_db("记录登录失败", async {
            let mut tx = self.pool.begin().await?;
            // 全局清理过期失败记录，避免随机用户名洪泛导致表无限增长（依赖 occurred_at 索引）。
            sqlx::query("DELETE FROM console_login_failures WHERE occurred_at <= ?")
                .bind(cutoff)
                .execute(&mut *tx)
                .await?;
            for key in &keys {
                sqlx::query(
                    "INSERT INTO console_login_failures (limit_key, occurred_at) VALUES (?, ?)",
                )
                .bind(key)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(())
        })
        .await
    }

    async fn clear_login_limits(&self, username: &str, ip: Option<&str>) -> Result<(), StoreError> {
        let keys = failure_keys(username, ip);
        run_db("清理登录失败记录", async {
            for key in &keys {
                sqlx::query("DELETE FROM console_login_failures WHERE limit_key = ?")
                    .bind(key)
                    .execute(&self.pool)
                    .await?;
            }
            Ok(())
        })
        .await
    }

    async fn record_audit(&self, entry: NewAuditLog) -> Result<(), StoreError> {
        let username = truncate_chars(&entry.username, 64);
        let action = truncate_chars(&entry.action, 128);
        let path = truncate_chars(&entry.path, 255);
        let detail = truncate_chars(&entry.detail, 512);
        run_db("写入审计日志", async {
            sqlx::query(
                "INSERT INTO console_audit_logs (username, action, method, path, status_code, detail, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(username)
            .bind(action)
            .bind(entry.method)
            .bind(path)
            .bind(entry.status_code)
            .bind(detail)
            .bind(entry.created_at)
            .execute(&self.pool)
            .await?;
            Ok(())
        })
        .await
    }

    async fn list_audit_logs(
        &self,
        limit: u32,
        username: Option<&str>,
    ) -> Result<Vec<AuditLogEntry>, StoreError> {
        let limit = i64::from(limit.clamp(1, 500));
        type AuditRow = (i64, String, String, String, String, i32, String, i64);
        let rows: Vec<AuditRow> = run_db("查询审计日志", async {
            match username.map(str::trim).filter(|value| !value.is_empty()) {
                Some(username) => {
                    sqlx::query_as(
                        "SELECT id, username, action, method, path, status_code, detail, created_at FROM console_audit_logs WHERE LOWER(username) = LOWER(?) ORDER BY id DESC LIMIT ?",
                    )
                    .bind(username)
                    .bind(limit)
                    .fetch_all(&self.pool)
                    .await
                }
                None => {
                    sqlx::query_as(
                        "SELECT id, username, action, method, path, status_code, detail, created_at FROM console_audit_logs ORDER BY id DESC LIMIT ?",
                    )
                    .bind(limit)
                    .fetch_all(&self.pool)
                    .await
                }
            }
        })
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(id, username, action, method, path, status_code, detail, created_at)| {
                    AuditLogEntry {
                        id,
                        username,
                        action,
                        method,
                        path,
                        status_code,
                        detail,
                        created_at,
                    }
                },
            )
            .collect())
    }

    async fn upsert_node_heartbeat(
        &self,
        registration: NodeRegistration,
        now: i64,
    ) -> Result<(), StoreError> {
        let node_id = truncate_chars(&registration.node_id, 128);
        let api_url = truncate_chars(&registration.api_url, 512);
        let version = truncate_chars(&registration.version, 64);
        let metadata = truncate_chars(&registration.metadata, 1024);
        run_db("更新节点心跳", async {
            sqlx::query(
                "INSERT INTO console_nodes (node_id, api_url, version, started_at, last_heartbeat_at, metadata) VALUES (?, ?, ?, ?, ?, ?) \
                 ON DUPLICATE KEY UPDATE api_url = VALUES(api_url), version = VALUES(version), started_at = VALUES(started_at), last_heartbeat_at = VALUES(last_heartbeat_at), metadata = VALUES(metadata)",
            )
            .bind(node_id)
            .bind(api_url)
            .bind(version)
            .bind(registration.started_at)
            .bind(now)
            .bind(metadata)
            .execute(&self.pool)
            .await?;
            Ok(())
        })
        .await
    }

    async fn list_nodes(&self, now: i64) -> Result<Vec<NodeRecord>, StoreError> {
        type NodeRow = (String, String, String, i64, i64, String);
        let rows: Vec<NodeRow> = run_db("查询注册节点", async {
            sqlx::query_as(
                "SELECT node_id, api_url, version, started_at, last_heartbeat_at, metadata FROM console_nodes ORDER BY last_heartbeat_at DESC",
            )
            .fetch_all(&self.pool)
            .await
        })
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(node_id, api_url, version, started_at, last_heartbeat_at, metadata)| {
                    let online = now.saturating_sub(last_heartbeat_at) <= NODE_ONLINE_TTL_SECS;
                    NodeRecord {
                        node_id,
                        api_url,
                        version,
                        started_at,
                        last_heartbeat_at,
                        metadata,
                        online,
                    }
                },
            )
            .collect())
    }

    async fn prune_expired_nodes(&self, cutoff: i64) -> Result<u64, StoreError> {
        let result = run_db("清理过期节点记录", async {
            sqlx::query("DELETE FROM console_nodes WHERE last_heartbeat_at < ?")
                .bind(cutoff)
                .execute(&self.pool)
                .await
        })
        .await?;
        Ok(result.rows_affected())
    }
}

fn parse_connect_options(
    config: &AdminDatabaseConfig,
    masked_url: &str,
) -> Result<MySqlConnectOptions, StoreError> {
    let raw = config.url.trim();
    let mut options: MySqlConnectOptions = raw.parse().map_err(|error| {
        StoreError::Validation(format!(
            "解析管理端 MySQL 连接串失败({masked_url}): {error}"
        ))
    })?;
    if options.get_host().trim().is_empty() {
        return Err(StoreError::Validation(format!(
            "管理端 MySQL 连接串缺少 host({masked_url})"
        )));
    }
    if options.get_port() == 0 {
        return Err(StoreError::Validation(format!(
            "管理端 MySQL 连接串端口不能为 0({masked_url})"
        )));
    }
    if options.get_database().unwrap_or("").trim().is_empty() {
        return Err(StoreError::Validation(format!(
            "管理端 MySQL 连接串缺少数据库名({masked_url})"
        )));
    }
    if let Some(sni) = config.tls_sni_servername.as_deref() {
        let sni = sni.trim();
        if sni.is_empty() {
            return Err(StoreError::Validation(
                "console.database.tls_sni_servername 不能为空".to_string(),
            ));
        }
        options = options.tls_sni_servername(sni);
    }
    Ok(options)
}

async fn verify_schema(pool: &MySqlPool, masked_url: &str) -> Result<(), StoreError> {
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
            return Err(StoreError::Backend(format!(
                "管理端数据库表 [{table}] 未创建({masked_url})，请先执行 docs/sql/console.sql 初始化"
            )));
        }
    }
    Ok(())
}

fn row_to_user(row: (String, String, String, i64, i64)) -> Result<UserDefinition, StoreError> {
    let (username, role, password_hash, created_at, updated_at) = row;
    Ok(UserDefinition {
        username,
        role: role_from_str(&role)?,
        password_hash,
        created_at,
        updated_at,
    })
}

async fn run_db<T, F>(operation: &str, future: F) -> Result<T, StoreError>
where
    F: Future<Output = Result<T, sqlx::Error>>,
{
    tokio::time::timeout(ADMIN_DB_TIMEOUT, future)
        .await
        .map_err(|_| timeout_error(operation))?
        .map_err(|error| StoreError::Backend(format!("{operation}失败: {error}")))
}

fn timeout_error(operation: &str) -> StoreError {
    StoreError::Timeout {
        operation: operation.to_string(),
        timeout_ms: ADMIN_DB_TIMEOUT.as_millis() as u64,
    }
}

fn user_key(username: &str) -> String {
    format!("user:{}", normalize_username(username))
}

fn ip_key(ip: &str) -> String {
    format!("ip:{ip}")
}

fn failure_keys(username: &str, ip: Option<&str>) -> Vec<String> {
    let mut keys = Vec::with_capacity(2);
    keys.push(user_key(username));
    if let Some(ip) = ip {
        keys.push(ip_key(ip));
    }
    keys
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    value.chars().take(max_chars).collect()
}

#[cfg(test)]
#[path = "mysql/tests.rs"]
mod tests;
