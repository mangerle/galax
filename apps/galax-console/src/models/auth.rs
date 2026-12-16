use serde::{Deserialize, Serialize};
use std::fmt::{Debug, Formatter, Result as FmtResult};

/// 管理端用户角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UserRole {
    /// 管理员：可管理用户、审计与全部业务配置
    Admin,
    /// 普通用户：仅可操作业务配置
    User,
}

/// 初始令牌版本号。
pub const INITIAL_TOKEN_VERSION: i64 = 1;

fn default_token_version() -> i64 {
    INITIAL_TOKEN_VERSION
}

/// 管理端用户记录（由独立管理端数据库持久化）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserDefinition {
    pub username: String,
    pub role: UserRole,
    pub password_hash: String,
    /// 单调递增的会话令牌版本号：改密、改角色、主动登出时递增，用于无竞态精确撤销旧 JWT。
    #[serde(default = "default_token_version")]
    pub token_version: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 手写 Debug：password_hash 始终脱敏，避免凭据哈希进入日志。
impl Debug for UserDefinition {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("UserDefinition")
            .field("username", &self.username)
            .field("role", &self.role)
            .field("password_hash", &"******")
            .field("token_version", &self.token_version)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

/// 登录请求,与前端登录表单字段对齐。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub remember: bool,
}

/// 登录成功后返回的会话凭证与用户信息。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginResponse {
    pub token: String,
    pub user: UserInfo,
}

/// 控制台用户信息。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInfo {
    pub username: String,
    pub display_name: String,
    pub r#type: String,
    pub avatar_url: String,
    pub gateway_protocol: String,
    pub gateway_port: u16,
}

impl UserInfo {
    pub fn from_username_and_role(
        username: &str,
        role: UserRole,
        gateway_protocol: &str,
        gateway_port: u16,
    ) -> Self {
        Self {
            username: username.to_string(),
            display_name: username.to_string(),
            r#type: match role {
                UserRole::Admin => "admin",
                UserRole::User => "user",
            }
            .to_string(),
            avatar_url: String::new(),
            gateway_protocol: gateway_protocol.to_string(),
            gateway_port,
        }
    }
}

/// 首次初始化请求:设置首个管理员用户名与密码。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupRequest {
    pub username: String,
    pub password: String,
}

/// 创建用户请求。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateUserRequest {
    pub username: String,
    pub password: String,
    pub role: UserRole,
}

/// 更新用户请求(密码与角色均可选,至少填一项)。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateUserRequest {
    pub password: Option<String>,
    pub role: Option<UserRole>,
}

/// 当前登录用户自助修改密码请求。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeOwnPasswordRequest {
    pub old_password: String,
    pub new_password: String,
}

/// 用户列表展示视图(不含 password_hash)。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserView {
    pub username: String,
    pub role: UserRole,
    pub created_at: i64,
    pub updated_at: i64,
}

impl UserView {
    pub fn from_def(u: &UserDefinition) -> Self {
        Self {
            username: u.username.clone(),
            role: u.role,
            created_at: u.created_at,
            updated_at: u.updated_at,
        }
    }
}
