use std::sync::Arc;

use galax_config::{ConfigStore, ConfigStoreResult, StoreError};
use galax_model::{UserDefinition, UserRole};

use super::load_config_snapshot;
use crate::handlers::common::{
    hash_password, now_secs, validate_password_strength, validate_username_format,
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
}
