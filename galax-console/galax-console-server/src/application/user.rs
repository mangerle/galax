use std::sync::Arc;

use galax_config::{ConfigStore, ConfigStoreResult, StoreError};
use galax_model::{UserDefinition, UserRole};

use super::load_config_snapshot;
use super::security::{
    hash_password, now_secs, validate_password_strength, validate_username_format, verify_password,
};

/// 控制台用户配置应用服务。
#[derive(Clone)]
pub(crate) struct UserApplication {
    store: Arc<dyn ConfigStore>,
}

impl UserApplication {
    pub(crate) fn new(store: Arc<dyn ConfigStore>) -> Self {
        Self { store }
    }

    pub(crate) async fn list(&self) -> anyhow::Result<Vec<UserDefinition>> {
        Ok(load_config_snapshot(&self.store)
            .await?
            .admin()
            .users
            .clone())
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
        let user = UserDefinition {
            username: username.clone(),
            role,
            password_hash,
            created_at: now,
            updated_at: now,
        };
        self.store
            .modify_all(Box::new(move |config| {
                let admin = config.admin_mut();
                if admin
                    .users
                    .iter()
                    .any(|item| item.username.eq_ignore_ascii_case(&user.username))
                {
                    return Err(
                        StoreError::Conflict(format!("用户 [{}] 已存在", user.username)).into(),
                    );
                }
                admin.users.push(user);
                Ok(())
            }))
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
        let target = username.to_string();
        self.store
            .modify_all(Box::new(move |config| {
                let admin = config.admin_mut();
                let index = admin
                    .users
                    .iter()
                    .position(|item| item.username.eq_ignore_ascii_case(&target))
                    .ok_or_else(|| StoreError::NotFound(format!("用户 [{target}] 不存在")))?;
                if role == Some(UserRole::User) && admin.users[index].role == UserRole::Admin {
                    let admin_count = admin
                        .users
                        .iter()
                        .filter(|item| item.role == UserRole::Admin)
                        .count();
                    if admin_count <= 1 {
                        return Err(StoreError::Conflict(
                            "至少保留一个 admin 角色用户".to_string(),
                        )
                        .into());
                    }
                }
                let existing = &mut admin.users[index];
                if let Some(hash) = &new_hash {
                    existing.password_hash = hash.clone();
                    existing.updated_at = now;
                }
                if let Some(role) = role {
                    existing.role = role;
                    existing.updated_at = now;
                }
                Ok(())
            }))
            .await?;
        log::info!("成功更新用户 [username={}]", username);
        Ok(())
    }

    pub(crate) async fn delete(&self, username: &str) -> ConfigStoreResult<()> {
        let target = username.to_string();
        self.store
            .modify_all(Box::new(move |config| {
                let admin = config.admin_mut();
                let index = admin
                    .users
                    .iter()
                    .position(|item| item.username.eq_ignore_ascii_case(&target))
                    .ok_or_else(|| StoreError::NotFound(format!("用户 [{target}] 不存在")))?;
                if admin.users[index].role == UserRole::Admin {
                    let admin_count = admin
                        .users
                        .iter()
                        .filter(|item| item.role == UserRole::Admin)
                        .count();
                    if admin_count <= 1 {
                        return Err(StoreError::Conflict(
                            "至少保留一个 admin 角色用户".to_string(),
                        )
                        .into());
                    }
                }
                admin.users.remove(index);
                Ok(())
            }))
            .await?;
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
        let user = UserDefinition {
            username: username.clone(),
            role: UserRole::Admin,
            password_hash,
            created_at: now,
            updated_at: now,
        };
        self.store
            .modify_all(Box::new(move |config| {
                let admin = config.admin_mut();
                if !admin.users.is_empty() {
                    return Err(
                        StoreError::Conflict("控制台已初始化,请使用登录接口".to_string()).into(),
                    );
                }
                admin.users.push(user);
                Ok(())
            }))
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

        let snapshot = load_config_snapshot(&self.store)
            .await
            .map_err(|error| StoreError::from_anyhow("读取用户配置", error))?;
        let current_hash = snapshot
            .admin()
            .users
            .iter()
            .find(|item| item.username.eq_ignore_ascii_case(username))
            .map(|item| item.password_hash.clone())
            .ok_or_else(|| StoreError::NotFound(format!("用户 [{username}] 不存在")))?;

        if !verify_password(old_password, current_hash).await {
            return Err(StoreError::Validation("原密码错误".to_string()));
        }

        let new_hash = hash_password(new_password)
            .await
            .map_err(|error| StoreError::from_anyhow("哈希用户新密码", error))?;
        let now = now_secs() as i64;
        let target = username.to_string();
        self.store
            .modify_all(Box::new(move |config| {
                let admin = config.admin_mut();
                let user = admin
                    .users
                    .iter_mut()
                    .find(|item| item.username.eq_ignore_ascii_case(&target))
                    .ok_or_else(|| StoreError::NotFound(format!("用户 [{target}] 不存在")))?;
                user.password_hash = new_hash;
                user.updated_at = now;
                Ok(())
            }))
            .await?;
        log::info!("用户 [username={}] 自助修改密码成功", username);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use galax_config::FileConfigStore;
    use std::fs;
    use tempfile::{TempDir, tempdir};

    use super::*;

    fn test_user_app() -> (TempDir, UserApplication) {
        let dir = tempdir().expect("临时目录应创建成功");
        let path = dir.path().join("gateway-dynamic.yaml");
        fs::write(&path, "{}\n").expect("测试配置应写入成功");
        let store: Arc<dyn ConfigStore> =
            Arc::new(FileConfigStore::new(path).expect("测试配置仓库应创建成功"));
        (dir, UserApplication::new(store))
    }

    #[tokio::test]
    async fn change_own_password_validates_old_password_and_updates_hash() {
        let (_dir, app) = test_user_app();
        app.initialize_admin("admin".to_string(), "Admin12345".to_string())
            .await
            .expect("初始化管理员应成功");
        app.create("alice".to_string(), UserRole::User, "Pass12345".to_string())
            .await
            .expect("创建用户应成功");

        // 原密码错误应返回校验失败
        let err = app
            .change_own_password("alice", "WrongPass1".to_string(), "NewPass123".to_string())
            .await
            .expect_err("原密码错误应拒绝");
        assert!(matches!(err, StoreError::Validation(_)));

        // 新旧密码相同应拒绝
        let same_err = app
            .change_own_password("alice", "Pass12345".to_string(), "Pass12345".to_string())
            .await
            .expect_err("新旧密码相同应拒绝");
        assert!(matches!(same_err, StoreError::Validation(_)));

        // 正确原密码应更新成功且可用新密码验签
        app.change_own_password("alice", "Pass12345".to_string(), "NewPass123".to_string())
            .await
            .expect("正常改密应成功");
        let users = app.list().await.expect("读取用户列表应成功");
        let alice = users
            .iter()
            .find(|u| u.username == "alice")
            .expect("应存在 alice 用户");
        assert!(
            verify_password("NewPass123".to_string(), alice.password_hash.clone()).await,
            "新密码应能通过 argon2 验证"
        );
    }
}
