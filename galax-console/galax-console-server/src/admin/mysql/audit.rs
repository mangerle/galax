//! 管理端 MySQL 审计日志存储实现。

use async_trait::async_trait;

use super::{MysqlAdminStore, run_db, truncate_chars};
use crate::admin::{AdminError, AuditLogEntry, AuditLogStore, NewAuditLog};

#[async_trait]
impl AuditLogStore for MysqlAdminStore {
    async fn record_audit(&self, entry: NewAuditLog) -> Result<(), AdminError> {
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
    ) -> Result<Vec<AuditLogEntry>, AdminError> {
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
}
