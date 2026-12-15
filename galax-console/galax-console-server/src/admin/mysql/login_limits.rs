//! 管理端 MySQL 登录失败共享限流存储实现。

use async_trait::async_trait;

use super::{MysqlAdminStore, run_db};
use crate::admin::{AdminError, AdminResult, LoginLimitStore, normalize_username};

/// 登录失败限流窗口（秒）。
const LOGIN_WINDOW_SECS: i64 = 300;
/// 用户名维度失败阈值（5 分钟内）。
pub(super) const USERNAME_MAX_FAILURES: i64 = 30;
/// IP 维度失败阈值（5 分钟内）。
pub(super) const IP_MAX_FAILURES: i64 = 20;

impl MysqlAdminStore {
    async fn count_failures(&self, limit_key: &str, cutoff: i64) -> AdminResult<i64> {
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
impl LoginLimitStore for MysqlAdminStore {
    async fn is_login_limited(
        &self,
        username: &str,
        ip: Option<&str>,
        now: i64,
    ) -> Result<bool, AdminError> {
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
    ) -> Result<(), AdminError> {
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

    async fn clear_login_limits(&self, username: &str, ip: Option<&str>) -> Result<(), AdminError> {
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
