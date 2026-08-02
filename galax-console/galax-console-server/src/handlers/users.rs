//! 控制台用户管理 handler(admin only):列表 / 创建 / 改密改角色 / 删除。
//!
//! 用户数据存于动态配置 `DynamicConfig.users`,经 ConfigStore 持久化与热更新。
//! 密码以 argon2id 哈希存储,绝不返回 password_hash。详见 docs/console_auth_design.md。

use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};

use super::common::*;
use crate::models::{CreateUserRequest, UpdateUserRequest, UserView};
use crate::service::{ApiResponse, AppState};
use galax_common::{UserDefinition, UserRole};

/// 列出全部用户(不返回 password_hash)。
pub async fn list_users(State(state): State<Arc<AppState>>) -> Response {
    let config = match state.config_store.load_config().await {
        Ok(c) => c,
        Err(e) => {
            log::error!("读取动态配置失败: {:?}", e);
            return internal_server_error("读取配置失败");
        }
    };
    let users: Vec<UserView> = config.users.iter().map(UserView::from_def).collect();
    Json(ApiResponse::success(users)).into_response()
}

/// 创建用户。
pub async fn create_user(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<CreateUserRequest>,
) -> Response {
    if let Err(e) = validate_username_format(&payload.username) {
        return bad_request(e.to_string());
    }
    if let Err(e) = validate_password_strength(&payload.password) {
        return bad_request(e.to_string());
    }
    let now = now_secs() as i64;
    let password_hash = match hash_password(payload.password.clone()).await {
        Ok(h) => h,
        Err(e) => {
            log::error!("哈希用户 [{}] 密码失败: {:?}", payload.username, e);
            return internal_server_error("创建用户失败");
        }
    };
    let new_user = UserDefinition {
        username: payload.username.clone(),
        role: payload.role,
        password_hash,
        created_at: now,
        updated_at: now,
    };
    let target = new_user.username.clone();
    // 闭包内检查用户名是否已存在,存在则 ConflictErr -> 409,避免 upsert 静默覆盖。
    let result = state
        .config_store
        .modify_all(Box::new(move |cfg| -> anyhow::Result<()> {
            // 大小写不敏感去重:防止 "Admin"/"admin" 并存造成账号歧义(登录/权限混淆)。
            if cfg
                .users
                .iter()
                .any(|u| u.username.eq_ignore_ascii_case(&target))
            {
                return Err(ConflictErr(format!("用户 [{}] 已存在", target)).into());
            }
            cfg.users.push(new_user);
            Ok(())
        }))
        .await;
    match result {
        Ok(()) => {
            // 用户快照缓存失效:新用户立即可登录并访问 API,
            // 不再受最长 5s 的鉴权回查缓存滞后影响(否则 5s 内 API 请求 401)
            *state.user_cache.lock() = None;
            // 配置快照缓存一并失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            StatusCode::CREATED.into_response()
        }
        Err(e) => {
            log::warn!("创建用户 [{}] 失败: {:?}", payload.username, e);
            map_store_err(e)
        }
    }
}

/// 更新用户密码或角色(至少填一项)。
pub async fn update_user(
    State(state): State<Arc<AppState>>,
    Path(username): Path<String>,
    Json(payload): Json<UpdateUserRequest>,
) -> Response {
    if payload.password.is_none() && payload.role.is_none() {
        return bad_request("至少需要指定 password 或 role 之一");
    }
    // 先校验并哈希新密码(慢操作,在锁外执行,避免持锁期间占用)。
    let new_hash = match &payload.password {
        Some(p) => {
            if let Err(e) = validate_password_strength(p) {
                return bad_request(e.to_string());
            }
            match hash_password(p.clone()).await {
                Ok(h) => Some(h),
                Err(e) => {
                    log::error!("哈希用户 [{}] 密码失败: {:?}", username, e);
                    return internal_server_error("更新用户失败");
                }
            }
        }
        None => None,
    };
    let now = now_secs() as i64;
    let role = payload.role;
    let target = username.clone();
    // 闭包内原位修改:读现有用户 -> 应用变更 -> 由 modify_all 调 validate 校验。
    // 相比原先"乐观读 + upsert",消除两步之间的丢失更新;用户不存在以 NotFoundErr
    // 抛出,经 map_store_err 映射为 404。
    let result = state
        .config_store
        .modify_all(Box::new(move |cfg| -> anyhow::Result<()> {
            let idx = cfg
                .users
                .iter()
                .position(|u| u.username.eq_ignore_ascii_case(&target))
                .ok_or_else(|| NotFoundErr(format!("用户 [{}] 不存在", target)))?;
            // 若将最后一个 admin 降级为 user,拒绝(至少保留一个 admin)。
            if role == Some(UserRole::User) && cfg.users[idx].role == UserRole::Admin {
                let admin_count = cfg
                    .users
                    .iter()
                    .filter(|u| u.role == UserRole::Admin)
                    .count();
                if admin_count <= 1 {
                    return Err(ConflictErr("至少保留一个 admin 角色用户".to_string()).into());
                }
            }
            let existing = &mut cfg.users[idx];
            if let Some(h) = &new_hash {
                existing.password_hash = h.clone();
                existing.updated_at = now;
            }
            if let Some(r) = role {
                existing.role = r;
                existing.updated_at = now;
            }
            Ok(())
        }))
        .await;
    match result {
        Ok(()) => {
            // 用户快照缓存失效:角色/密码变更立即生效(被降级的管理员旧 token 不再放行)
            *state.user_cache.lock() = None;
            // 配置快照缓存一并失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            Json(ApiResponse::success(())).into_response()
        }
        Err(e) => {
            log::warn!("更新用户 [{}] 失败: {:?}", username, e);
            map_store_err(e)
        }
    }
}

/// 删除用户。禁止删当前登录用户(409);禁止删最后一个 admin(闭包内 ConflictErr -> 409)。
pub async fn delete_user(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Path(username): Path<String>,
) -> Response {
    // 大小写不敏感(与 create_user 的去重口径一致):否则 Admin 用户无法
    // 通过路径 admin 删除自己,而 admin 又因大小写不敏感去重无法被创建。
    if current.username.eq_ignore_ascii_case(&username) {
        return error_response(StatusCode::CONFLICT, 409, "不能删除当前登录的用户");
    }
    let target = username.clone();
    // 闭包内检查:若被删用户是最后一个 admin,拒绝(至少保留一个 admin)。
    let result = state
        .config_store
        .modify_all(Box::new(move |cfg| -> anyhow::Result<()> {
            let idx = cfg
                .users
                .iter()
                .position(|u| u.username.eq_ignore_ascii_case(&target))
                .ok_or_else(|| NotFoundErr(format!("用户 [{}] 不存在", target)))?;
            // 若被删用户是最后一个 admin,拒绝(至少保留一个 admin)。
            if cfg.users[idx].role == UserRole::Admin {
                let admin_count = cfg
                    .users
                    .iter()
                    .filter(|u| u.role == UserRole::Admin)
                    .count();
                if admin_count <= 1 {
                    return Err(ConflictErr("至少保留一个 admin 角色用户".to_string()).into());
                }
            }
            cfg.users.remove(idx);
            Ok(())
        }))
        .await;
    match result {
        Ok(()) => {
            // 用户快照缓存失效:被删用户的 token 立即失效(不再最长 5s 内仍可访问 API)
            *state.user_cache.lock() = None;
            // 配置快照缓存一并失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            Json(ApiResponse::success(())).into_response()
        }
        Err(e) => {
            log::warn!("删除用户 [{}] 失败: {:?}", username, e);
            map_store_err(e)
        }
    }
}
