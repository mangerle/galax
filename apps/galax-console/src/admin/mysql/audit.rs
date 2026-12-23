//! 管理端 MySQL 审计日志存储实现。

use async_trait::async_trait;

use sqlx::{MySql, QueryBuilder};

use super::{MysqlAdminStore, run_db, truncate_chars};
use crate::admin::{
    AdminError, AuditLogEntry, AuditLogFilter, AuditLogStore, AuditStatusFilter, NewAuditLog,
    is_audit_action_category, normalize_username,
};

type AuditRow = (i64, String, String, String, String, i32, String, i64);

/// 向参数化查询构造器追加可选的审计日志筛选条件，避免字符串拼接 SQL。
fn push_audit_filters(builder: &mut QueryBuilder<MySql>, filter: &AuditLogFilter) {
    let mut has_where = false;
    let mut push_and = |b: &mut QueryBuilder<MySql>| {
        b.push(if has_where { " AND " } else { " WHERE " });
        has_where = true;
    };

    if let Some(username_lower) = filter
        .username
        .as_deref()
        .map(normalize_username)
        .filter(|v| !v.is_empty())
    {
        push_and(builder);
        builder.push("username_lower = ").push_bind(username_lower);
    }
    if let Some(before_id) = filter.before_id {
        push_and(builder);
        builder.push("id < ").push_bind(before_id);
    }
    if let Some(start_at) = filter.start_at {
        push_and(builder);
        builder.push("created_at >= ").push_bind(start_at);
    }
    if let Some(end_at) = filter.end_at {
        push_and(builder);
        builder.push("created_at <= ").push_bind(end_at);
    }
    if let Some(method) = filter.method.as_deref() {
        push_and(builder);
        builder.push("method = ").push_bind(method);
    }
    if let Some(status) = filter.status {
        push_and(builder);
        let clause = match status {
            AuditStatusFilter::Success => "status_code < 400",
            AuditStatusFilter::Failed => "status_code >= 400",
        };
        builder.push(clause);
    }
    if let Some(action) = filter.action.as_deref() {
        push_and(builder);
        push_audit_action_filter(builder, action);
    }
}

/// 追加动作过滤条件：受控分类键按 `=` 或 `category:%` 匹配，其余精确匹配。
fn push_audit_action_filter(builder: &mut QueryBuilder<MySql>, action: &str) {
    if is_audit_action_category(action) {
        builder
            .push("(action = ")
            .push_bind(action)
            .push(" OR action LIKE ")
            .push_bind(format!("{action}:%"))
            .push(")");
    } else {
        builder.push("action = ").push_bind(action);
    }
}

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
        filter: &AuditLogFilter,
    ) -> Result<Vec<AuditLogEntry>, AdminError> {
        let limit = i64::from(filter.limit.clamp(1, 500));
        let rows: Vec<AuditRow> = run_db("查询审计日志", async {
            let mut builder = QueryBuilder::<MySql>::new(
                "SELECT id, username, action, method, path, status_code, detail, created_at FROM console_audit_logs",
            );
            push_audit_filters(&mut builder, filter);
            builder.push(" ORDER BY id DESC LIMIT ").push_bind(limit);
            builder.build_query_as::<AuditRow>().fetch_all(&self.pool).await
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
