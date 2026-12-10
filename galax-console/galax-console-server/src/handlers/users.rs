//! 控制台用户管理 handler(admin only):列表 / 创建 / 改密改角色 / 删除。
//!
//! 用户数据存于动态配置的管理面 `AdminConfig.users`，具体业务规则由
//! [`UserApplication`] 负责，HTTP handler 仅处理鉴权上下文与响应映射。

use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};

use super::common::*;
use crate::application::UserApplication;
use crate::models::{CreateUserRequest, UpdateUserRequest, UserView};
use crate::service::{ApiResponse, AppState};

/// 列出全部用户，不返回 password_hash。
pub async fn list_users(State(state): State<Arc<AppState>>) -> Response {
    let app = UserApplication::new(state.config_store.clone());
    match app.list().await {
        Ok(users) => {
            let views: Vec<UserView> = users.iter().map(UserView::from_def).collect();
            Json(ApiResponse::success(views)).into_response()
        }
        Err(error) => {
            log::error!("读取用户配置失败: {:?}", error);
            internal_server_error("读取配置失败")
        }
    }
}

/// 创建用户。
pub async fn create_user(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<CreateUserRequest>,
) -> Response {
    let app = UserApplication::new(state.config_store.clone());
    match app
        .create(payload.username, payload.role, payload.password)
        .await
    {
        Ok(()) => StatusCode::CREATED.into_response(),
        Err(error) => map_store_err(error),
    }
}

/// 更新用户密码或角色，至少填写一项。
pub async fn update_user(
    State(state): State<Arc<AppState>>,
    Path(username): Path<String>,
    Json(payload): Json<UpdateUserRequest>,
) -> Response {
    let app = UserApplication::new(state.config_store.clone());
    match app.update(&username, payload.password, payload.role).await {
        Ok(()) => Json(ApiResponse::success(())).into_response(),
        Err(error) => map_store_err(error),
    }
}

/// 删除用户。禁止删除当前登录用户与最后一个管理员。
pub async fn delete_user(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Path(username): Path<String>,
) -> Response {
    if current.username.eq_ignore_ascii_case(&username) {
        return error_response(StatusCode::CONFLICT, 409, "不能删除当前登录的用户");
    }
    let app = UserApplication::new(state.config_store.clone());
    match app.delete(&username).await {
        Ok(()) => Json(ApiResponse::success(())).into_response(),
        Err(error) => map_store_err(error),
    }
}
