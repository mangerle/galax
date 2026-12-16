//! 管理端 MySQL 用户账号存储实现。

use async_trait::async_trait;

use super::{ADMIN_DB_TIMEOUT, MysqlAdminStore, run_db, timeout_error};
use crate::admin::{
    AdminError, AdminResult, UserStore, normalize_username, role_from_str, role_to_str,
};
use crate::models::{UserDefinition, UserRole};

#[async_trait]
impl UserStore for MysqlAdminStore {
    async fn setup_initialized(&self) -> Result<bool, AdminError> {
        let count: i64 = run_db("查询控制台初始化状态", async {
            sqlx::query_scalar("SELECT COUNT(*) FROM console_users")
                .fetch_one(&self.pool)
                .await
        })
        .await?;
        Ok(count > 0)
    }

    async fn list_users(&self) -> Result<Vec<UserDefinition>, AdminError> {
        let rows: Vec<(String, String, String, i64, i64, i64)> = run_db("查询用户列表", async {
            sqlx::query_as(
                "SELECT username, role, password_hash, token_version, created_at, updated_at FROM console_users ORDER BY username",
            )
            .fetch_all(&self.pool)
            .await
        })
        .await?;
        rows.into_iter().map(row_to_user).collect()
    }

    async fn find_user(&self, username: &str) -> Result<Option<UserDefinition>, AdminError> {
        let lower = normalize_username(username);
        let row: Option<(String, String, String, i64, i64, i64)> = run_db("查询用户", async {
            sqlx::query_as(
                "SELECT username, role, password_hash, token_version, created_at, updated_at FROM console_users WHERE username_lower = ?",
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
    ) -> Result<(), AdminError> {
        let lower = normalize_username(username);
        let result = tokio::time::timeout(
            ADMIN_DB_TIMEOUT,
            sqlx::query(
                "INSERT INTO console_users (username, username_lower, role, password_hash, token_version, created_at, updated_at) VALUES (?, ?, ?, ?, 1, ?, ?)",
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
                Err(AdminError::Conflict(format!("用户 [{username}] 已存在")))
            }
            Err(error) => Err(AdminError::Backend(format!(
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
    ) -> Result<(), AdminError> {
        let lower = normalize_username(username);
        run_db("更新用户", async {
            let mut tx = self.pool.begin().await?;
            let rows: Vec<(String, String, String, i64, i64)> = sqlx::query_as(
                "SELECT username, role, password_hash, created_at, updated_at FROM console_users FOR UPDATE",
            )
            .fetch_all(&mut *tx)
            .await?;
            let Some(target) = rows.iter().find(|row| row.0.eq_ignore_ascii_case(username)) else {
                return Ok(Err::<(), AdminError>(AdminError::NotFound(format!(
                    "用户 [{username}] 不存在"
                ))));
            };
            if role == Some(UserRole::User) && target.1 == "admin" {
                let admin_count = rows.iter().filter(|row| row.1 == "admin").count();
                if admin_count <= 1 {
                    return Ok(Err(AdminError::Conflict(
                        "至少保留一个 admin 角色用户".to_string(),
                    )));
                }
            }
            let next_hash = password_hash.unwrap_or(target.2.as_str());
            let next_role = role.map(role_to_str).unwrap_or(target.1.as_str());
            sqlx::query(
                "UPDATE console_users SET password_hash = ?, role = ?, token_version = token_version + 1, updated_at = ? WHERE username_lower = ?",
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

    async fn delete_user(&self, username: &str) -> Result<(), AdminError> {
        let lower = normalize_username(username);
        run_db("删除用户", async {
            let mut tx = self.pool.begin().await?;
            let rows: Vec<(String, String)> =
                sqlx::query_as("SELECT username, role FROM console_users FOR UPDATE")
                    .fetch_all(&mut *tx)
                    .await?;
            let Some(target) = rows.iter().find(|row| row.0.eq_ignore_ascii_case(username)) else {
                return Ok(Err::<(), AdminError>(AdminError::NotFound(format!(
                    "用户 [{username}] 不存在"
                ))));
            };
            if target.1 == "admin" {
                let admin_count = rows.iter().filter(|row| row.1 == "admin").count();
                if admin_count <= 1 {
                    return Ok(Err(AdminError::Conflict(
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
    ) -> Result<(), AdminError> {
        let lower = normalize_username(username);
        run_db("初始化管理员", async {
            let mut tx = self.pool.begin().await?;
            let locked: Option<(String,)> = sqlx::query_as(
                "SELECT meta_value FROM console_meta WHERE meta_key = 'bootstrap' FOR UPDATE",
            )
            .fetch_optional(&mut *tx)
            .await?;
            if locked.is_none() {
                return Ok(Err::<(), AdminError>(AdminError::Backend(
                    "管理端元数据锁行缺失，请重新执行 sql/console.sql".to_string(),
                )));
            }
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM console_users")
                .fetch_one(&mut *tx)
                .await?;
            if count > 0 {
                return Ok(Err(AdminError::Conflict(
                    "控制台已初始化,请使用登录接口".to_string(),
                )));
            }
            sqlx::query(
                "INSERT INTO console_users (username, username_lower, role, password_hash, token_version, created_at, updated_at) VALUES (?, ?, ?, ?, 1, ?, ?)",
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
    ) -> Result<(), AdminError> {
        let lower = normalize_username(username);
        let result = run_db("修改用户密码", async {
            sqlx::query(
                "UPDATE console_users SET password_hash = ?, token_version = token_version + 1, updated_at = ? WHERE username_lower = ?",
            )
            .bind(password_hash)
            .bind(now)
            .bind(&lower)
            .execute(&self.pool)
            .await
        })
        .await?;
        if result.rows_affected() == 0 {
            return Err(AdminError::NotFound(format!("用户 [{username}] 不存在")));
        }
        Ok(())
    }

    async fn revoke_tokens(&self, username: &str, now: i64) -> Result<(), AdminError> {
        let lower = normalize_username(username);
        let result = run_db("撤销用户会话令牌", async {
            sqlx::query(
                "UPDATE console_users SET token_version = token_version + 1, updated_at = ? WHERE username_lower = ?",
            )
            .bind(now)
            .bind(&lower)
            .execute(&self.pool)
            .await
        })
        .await?;
        if result.rows_affected() == 0 {
            return Err(AdminError::NotFound(format!("用户 [{username}] 不存在")));
        }
        Ok(())
    }
}

fn row_to_user(row: (String, String, String, i64, i64, i64)) -> AdminResult<UserDefinition> {
    let (username, role, password_hash, token_version, created_at, updated_at) = row;
    Ok(UserDefinition {
        username,
        role: role_from_str(&role)?,
        password_hash,
        token_version,
        created_at,
        updated_at,
    })
}
