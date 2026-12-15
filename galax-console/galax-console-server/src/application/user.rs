use std::sync::Arc;

use galax_config::{ConfigStoreResult, StoreError};

use super::security::{
    hash_password, now_secs, validate_password_strength, validate_username_format, verify_password,
};
use crate::admin::AdminStore;
use crate::models::{UserDefinition, UserRole};

/// 控制台用户管理应用服务（由独立管理端数据库持久化）。
#[derive(Clone)]
pub(crate) struct UserApplication {
    store: Arc<dyn AdminStore>,
}

impl UserApplication {
    pub(crate) fn new(store: Arc<dyn AdminStore>) -> Self {
        Self { store }
    }

    pub(crate) async fn list(&self) -> ConfigStoreResult<Vec<UserDefinition>> {
        self.store.list_users().await
    }

    pub(crate) async fn create(
        &self,
        username: String,
        role: UserRole,
        password: String,
    ) -> ConfigStoreResult<()> {
        validate_username_format(&username)
            .map_err(|error| StoreError::Validation(error.to_string()))?;
        validate_password_strength(&password)
            .map_err(|error| StoreError::Validation(error.to_string()))?;
        let password_hash = hash_password(password)
            .await
            .map_err(|error| StoreError::from_anyhow("哈希用户密码", error))?;
        let now = now_secs() as i64;
        self.store
            .create_user(&username, role, &password_hash, now)
            .await?;
        log::info!("成功创建用户 [username={}]", username);
        Ok(())
    }

    pub(crate) async fn update(
        &self,
        username: &str,
        password: Option<String>,
        role: Option<UserRole>,
    ) -> ConfigStoreResult<()> {
        if password.is_none() && role.is_none() {
            return Err(StoreError::Validation(
                "至少需要指定 password 或 role 之一".to_string(),
            ));
        }
        let new_hash = if let Some(password) = password {
            validate_password_strength(&password)
                .map_err(|error| StoreError::Validation(error.to_string()))?;
            Some(
                hash_password(password)
                    .await
                    .map_err(|error| StoreError::from_anyhow("哈希用户密码", error))?,
            )
        } else {
            None
        };
        let now = now_secs() as i64;
        self.store
            .update_user(username, new_hash.as_deref(), role, now)
            .await?;
        log::info!("成功更新用户 [username={}]", username);
        Ok(())
    }

    pub(crate) async fn delete(&self, username: &str) -> ConfigStoreResult<()> {
        self.store.delete_user(username).await?;
        log::info!("成功删除用户 [username={}]", username);
        Ok(())
    }

    pub(crate) async fn initialize_admin(
        &self,
        username: String,
        password: String,
    ) -> ConfigStoreResult<()> {
        validate_username_format(&username)
            .map_err(|error| StoreError::Validation(error.to_string()))?;
        validate_password_strength(&password)
            .map_err(|error| StoreError::Validation(error.to_string()))?;
        let password_hash = hash_password(password)
            .await
            .map_err(|error| StoreError::from_anyhow("哈希初始管理员密码", error))?;
        let now = now_secs() as i64;
        self.store
            .initialize_admin(&username, &password_hash, now)
            .await?;
        log::info!("控制台首个管理员初始化完成 [username={}]", username);
        Ok(())
    }

    /// 当前登录用户校验原密码后修改自身密码，同步更新 `updated_at` 以吊销旧会话令牌。
    pub(crate) async fn change_own_password(
        &self,
        username: &str,
        old_password: String,
        new_password: String,
    ) -> ConfigStoreResult<()> {
        if old_password.len() > 72 {
            return Err(StoreError::Validation(
                "原密码长度不能超过 72 字节".to_string(),
            ));
        }
        validate_password_strength(&new_password)
            .map_err(|error| StoreError::Validation(error.to_string()))?;
        if old_password == new_password {
            return Err(StoreError::Validation(
                "新密码不能与当前密码相同".to_string(),
            ));
        }
        let user = self
            .store
            .find_user(username)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("用户 [{username}] 不存在")))?;
        if !verify_password(old_password, user.password_hash).await {
            return Err(StoreError::Validation("原密码错误".to_string()));
        }
        let new_hash = hash_password(new_password)
            .await
            .map_err(|error| StoreError::from_anyhow("哈希用户新密码", error))?;
        let now = now_secs() as i64;
        self.store
            .change_own_password(username, &new_hash, now)
            .await?;
        log::info!("用户 [username={}] 自助修改密码成功", username);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::memory::MemoryAdminStore;

    fn test_user_app() -> UserApplication {
        UserApplication::new(Arc::new(MemoryAdminStore::new()))
    }

    #[tokio::test]
    async fn change_own_password_validates_old_password_and_updates_hash() {
        let app = test_user_app();
        app.initialize_admin("admin".to_string(), "Admin12345".to_string())
            .await
            .expect("初始化管理员应成功");
        app.create("alice".to_string(), UserRole::User, "Pass12345".to_string())
            .await
            .expect("创建用户应成功");

        let err = app
            .change_own_password("alice", "WrongPass1".to_string(), "NewPass123".to_string())
            .await
            .expect_err("原密码错误应拒绝");
        assert!(matches!(err, StoreError::Validation(_)));

        let same_err = app
            .change_own_password("alice", "Pass12345".to_string(), "Pass12345".to_string())
            .await
            .expect_err("新旧密码相同应拒绝");
        assert!(matches!(same_err, StoreError::Validation(_)));

        app.change_own_password("alice", "Pass12345".to_string(), "NewPass123".to_string())
            .await
            .expect("正常改密应成功");
        let users = app.list().await.expect("读取用户列表应成功");
        let alice = users
            .iter()
            .find(|user| user.username == "alice")
            .expect("应存在 alice 用户");
        assert!(
            verify_password("NewPass123".to_string(), alice.password_hash.clone()).await,
            "新密码应能通过 argon2 验证"
        );
    }
}
