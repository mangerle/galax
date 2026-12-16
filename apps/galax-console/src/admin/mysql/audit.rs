//! 管理端 MySQL 审计日志存储实现。

use async_trait::async_trait;

use super::{MysqlAdminStore, run_db, truncate_chars};
use crate::admin::{AdminError, AuditLogEntry, AuditLogStore, NewAuditLog, normalize_username};

type AuditRow = (i64, String, String, String, String, i32, String, i64);

#[async_trait]
impl AuditLogStore for MysqlAdminStore {
    async fn record_audit(&self, entry: NewAuditLog) -> Result<(), AdminError> {
        let username = truncate_chars(&entry.username, 64);
        let username_lower = normalize_username(&username);
        let action = truncate_chars(&entry.action, 128);
        let path = truncate_chars(&entry.path, 255);
        let detail = truncate_chars(&entry.detail, 512);
        run_db("写入审计日志", async {
            sqlx::query(
                "INSERT INTO console_audit_logs (username, username_lower, action, method, path, status_code, detail, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(username)
            .bind(username_lower)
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
        before_id: Option<i64>,
    ) -> Result<Vec<AuditLogEntry>, AdminError> {
        let limit = i64::from(limit.clamp(1, 500));
        let username_lower = username
            .map(normalize_username)
            .filter(|value| !value.is_empty());
        let rows: Vec<AuditRow> = run_db("查询审计日志", async {
            match (username_lower, before_id) {
                (Some(username_lower), Some(before_id)) => {
                    sqlx::query_as(
                        "SELECT id, username, action, method, path, status_code, detail, created_at FROM console_audit_logs WHERE username_lower = ? AND id < ? ORDER BY id DESC LIMIT ?",
                    )
                    .bind(username_lower)
                    .bind(before_id)
                    .bind(limit)
                    .fetch_all(&self.pool)
                    .await
                }
                (Some(username_lower), None) => {
                    sqlx::query_as(
                        "SELECT id, username, action, method, path, status_code, detail, created_at FROM console_audit_logs WHERE username_lower = ? ORDER BY id DESC LIMIT ?",
                    )
                    .bind(username_lower)
                    .bind(limit)
                    .fetch_all(&self.pool)
                    .await
                }
                (None, Some(before_id)) => {
                    sqlx::query_as(
                        "SELECT id, username, action, method, path, status_code, detail, created_at FROM console_audit_logs WHERE id < ? ORDER BY id DESC LIMIT ?",
                    )
                    .bind(before_id)
                    .bind(limit)
                    .fetch_all(&self.pool)
                    .await
                }
                (None, None) => {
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

    async fn prune_audit_logs(&self, cutoff: i64) -> Result<u64, AdminError> {
        let result = run_db("清理过期审计日志", async {
            sqlx::query("DELETE FROM console_audit_logs WHERE created_at < ?")
                .bind(cutoff)
                .execute(&self.pool)
                .await
        })
        .await?;
        Ok(result.rows_affected())
    }
}
