//! 控制台认证与登录风控应用服务，统一收口用户查询、令牌撤销与登录限流读写。

use std::sync::Arc;

use super::security::now_secs_i64;
use crate::admin::{AdminResult, LoginLimitStore, UserStore};
use crate::models::UserDefinition;

/// 控制台认证与登录限流应用服务。
#[derive(Clone)]
pub(crate) struct AuthApplication {
    user_store: Arc<dyn UserStore>,
    login_limit_store: Arc<dyn LoginLimitStore>,
}

impl AuthApplication {
    pub(crate) fn new(
        user_store: Arc<dyn UserStore>,
        login_limit_store: Arc<dyn LoginLimitStore>,
    ) -> Self {
        Self {
            user_store,
            login_limit_store,
        }
    }

    pub(crate) async fn setup_initialized(&self) -> AdminResult<bool> {
        self.user_store.setup_initialized().await
    }

    pub(crate) async fn find_user(&self, username: &str) -> AdminResult<Option<UserDefinition>> {
        self.user_store.find_user(username).await
    }

    pub(crate) async fn revoke_tokens(&self, username: &str) -> AdminResult<()> {
        self.user_store
            .revoke_tokens(username, now_secs_i64())
            .await
    }

    pub(crate) async fn is_login_limited(
        &self,
        username: &str,
        client_ip: Option<&str>,
        now: i64,
    ) -> AdminResult<bool> {
        self.login_limit_store
            .is_login_limited(username, client_ip, now)
            .await
    }

    pub(crate) async fn record_login_failure_best_effort(
        &self,
        username: &str,
        client_ip: Option<&str>,
        now: i64,
    ) {
        if let Err(error) = self
            .login_limit_store
            .record_login_failure(username, client_ip, now)
            .await
        {
            log::warn!("记录登录失败限流数据失败(username={username}): {error}");
        }
    }

    pub(crate) async fn clear_login_limits_best_effort(
        &self,
        username: &str,
        client_ip: Option<&str>,
    ) {
        if let Err(error) = self
            .login_limit_store
            .clear_login_limits(username, client_ip)
            .await
        {
            log::warn!("清理登录失败记录失败(username={username}): {error}");
        }
    }
}
