//! 认证处理器子模块：会话签发/登录/首次初始化与 JWT 认证中间件。
//!
//! 共享的 JWT 声明、登录响应签发与网关监听信息解析集中在本模块，
//! 具体职责拆分到 `middleware`、`login` 与 `setup` 子模块。

use std::sync::Arc;

use jsonwebtoken::{EncodingKey, Header, encode};
use serde::{Deserialize, Serialize};

use super::common::*;
use crate::application::NewAuditLog;
use crate::application::security::{now_secs, now_secs_i64};
use crate::models::{LoginResponse, UserInfo, UserRole};
use crate::server::AppState;
use galax_common::NodeSelector;

mod login;
mod middleware;
mod setup;

pub use login::*;
pub use middleware::*;
pub use setup::*;

/// JWT 荷载实体
#[derive(Debug, Serialize, Deserialize)]
pub struct Claims {
    /// 登录用户名
    pub sub: String,
    /// 用户角色,用于接口鉴权
    pub role: UserRole,
    /// 令牌版本号（与数据库 `console_users.token_version` 精确比对，消除秒级时间戳竞态并支持主动登出）
    #[serde(default)]
    pub tv: i64,
    /// 鉴权到期时间戳(Unix 秒)
    pub exp: u64,
    /// 签发时间戳(Unix 秒)
    pub iat: u64,
}

/// 签发登录会话响应参数对象。
pub(super) struct IssueLoginParams<'a> {
    pub username: &'a str,
    pub role: UserRole,
    pub token_version: i64,
    pub remember: bool,
    pub encoding_key: &'a EncodingKey,
    pub gateway_protocol: &'a str,
    pub gateway_port: u16,
}

/// 签发 JWT 并组装登录成功响应(登录与首次初始化共用)。
fn issue_login_response(params: IssueLoginParams<'_>) -> ApiResult<LoginResponse> {
    let now = now_secs();
    let ttl_secs = session_ttl(params.remember).as_secs();
    let claims = Claims {
        sub: params.username.to_string(),
        role: params.role,
        tv: params.token_version,
        exp: now + ttl_secs,
        iat: now,
    };
    let token = encode(&Header::default(), &claims, params.encoding_key)
        .map_err(|e| ApiError::internal("控制台内部错误: 无法签发会话 Token", e))?;
    let user_info = UserInfo::from_username_and_role(
        params.username,
        params.role,
        params.gateway_protocol,
        params.gateway_port,
    );
    ok_json(LoginResponse {
        token,
        user: user_info,
    })
}

async fn resolve_gateway_listen_info(state: &Arc<AppState>) -> (String, u16) {
    match state
        .runtime_client()
        .system_info(&NodeSelector::Latest)
        .await
    {
        Ok(info) => {
            let (protocol, port) = info.gateway_listen_info();
            (protocol.to_string(), port)
        }
        Err(error) => {
            log::warn!("查询节点系统信息失败，使用控制台本地配置兜底: {error}");
            let (protocol, port) = state.system_info.gateway_listen_info();
            (protocol.to_string(), port)
        }
    }
}

async fn record_auth_audit(
    state: &Arc<AppState>,
    username: &str,
    action: &str,
    path: &str,
    status_code: i32,
    detail: &str,
) {
    state
        .audit_app()
        .record_best_effort(NewAuditLog {
            username: username.to_string(),
            action: action.to_string(),
            method: "POST".to_string(),
            path: path.to_string(),
            status_code,
            detail: detail.to_string(),
            created_at: now_secs_i64(),
        })
        .await;
}
