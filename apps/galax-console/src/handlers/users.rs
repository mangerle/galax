//! 控制台用户管理 handler(admin only):列表 / 创建 / 改密改角色 / 删除。
//!
//! 用户数据存于独立的管理端数据库，具体业务规则由
//! [`UserApplication`] 负责，HTTP handler 仅处理鉴权上下文与响应映射。

use std::sync::Arc;

use axum::{
    Extension,
    extract::{Path, State},
};

use super::common::*;
use crate::models::{ChangeOwnPasswordRequest, CreateUserRequest, UpdateUserRequest, UserView};
use crate::server::AppState;

/// 列出全部用户，不返回 password_hash。
pub async fn list_users(State(state): State<Arc<AppState>>) -> ApiResult<Vec<UserView>> {
    let users = state.user_app().list().await?;
    ok_json(users.iter().map(UserView::from_def).collect())
}

/// 创建用户（201 Created + 标准 JSON 响应体）。
pub async fn create_user(
    State(state): State<Arc<AppState>>,
    ApiJson(payload): ApiJson<CreateUserRequest>,
) -> ApiCreated<()> {
    state
        .user_app()
        .create(payload.username, payload.role, payload.password)
        .await?;
    created_json(())
}

/// 更新用户密码或角色，至少填写一项。
pub async fn update_user(
    State(state): State<Arc<AppState>>,
    Path(username): Path<String>,
    ApiJson(payload): ApiJson<UpdateUserRequest>,
) -> ApiResult<()> {
    state
        .user_app()
        .update(&username, payload.password, payload.role)
        .await?;
    ok_json(())
}

/// 删除用户。禁止删除当前登录用户与最后一个管理员。
pub async fn delete_user(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Path(username): Path<String>,
) -> ApiResult<()> {
    if current.username.eq_ignore_ascii_case(&username) {
        return Err(ApiError::conflict("不能删除当前登录的用户"));
    }
    state.user_app().delete(&username).await?;
    ok_json(())
}

/// 当前登录用户自助修改密码，成功后原有 JWT 将在下一次校验时失效。
pub async fn change_own_password_handler(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    ApiJson(payload): ApiJson<ChangeOwnPasswordRequest>,
) -> ApiResult<()> {
    state
        .user_app()
        .change_own_password(
            &current.username,
            payload.old_password,
            payload.new_password,
        )
        .await?;
    ok_json(())
}
