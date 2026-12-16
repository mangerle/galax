//! JWT 认证中间件与管理员角色校验。

use std::sync::Arc;

use axum::{
    Extension,
    extract::{Request, State},
    http::{Method, StatusCode, header},
    middleware::Next,
    response::Response,
};
use jsonwebtoken::decode;

use super::super::common::*;
use super::Claims;
use crate::admin::NewAuditLog;
use crate::application::security::now_secs;
use crate::models::{UserDefinition, UserRole};
use crate::service::AppState;

/// 认证中间件:无状态验签 JWT (Authorization: Bearer <token>),通过后注入 [`CurrentUser`]。
pub async fn auth_middleware(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.to_string());

    let token = match token {
        Some(t) => t,
        None => return unauthorized("未登录或缺少认证信息"),
    };

    match decode::<Claims>(&token, &state.jwt_decoding_key, &state.jwt_validation) {
        Ok(token_data) => {
            // 撤销语义:被删除的用户、被降级的管理员、改密或主动登出前的旧 token 在有效期内
            // 不得继续生效。回查管理端数据库中的用户存在性、角色与单调递增令牌版本号(token_version)。
            let username = token_data.claims.sub;
            let role = token_data.claims.role;
            let token_version = token_data.claims.tv;
            let still_valid = check_user_valid(&state, &username, role, token_version).await;
            if !still_valid {
                return unauthorized("账号不存在、已改密或权限已变更,请重新登录");
            }
            let current = CurrentUser {
                username: username.clone(),
                role,
            };
            let method = request.method().clone();
            // 嵌套在 /api 下的路由在中间件内 uri 已剥离前缀，审计路径统一补回 /api 前缀
            let nested_path = request.uri().path().to_string();
            let path = format!("/api{nested_path}");
            let mut request = request;
            request.extensions_mut().insert(current);
            let response = next.run(request).await;

            // 受保护写操作写入管理端审计日志；只记录方法/路径/状态码，不记录请求体。
            if matches!(
                method,
                Method::POST | Method::PUT | Method::DELETE | Method::PATCH
            ) {
                let action = audit_action_for_mutation(method.as_str(), &nested_path);
                record_audit_best_effort(
                    &state.audit_store,
                    NewAuditLog {
                        username,
                        action,
                        method: method.to_string(),
                        path,
                        status_code: i32::from(response.status().as_u16()),
                        detail: String::new(),
                        created_at: now_secs() as i64,
                    },
                )
                .await;
            }
            response
        }
        Err(e) => {
            log::warn!("JWT 签名验证失败: {:?}", e);
            unauthorized("登录已过期或凭证无效,请重新登录")
        }
    }
}

/// 校验用户记录与令牌声明是否一致（存在、角色未变、且令牌版本号精确匹配）。
fn is_user_record_valid(user: Option<&UserDefinition>, role: UserRole, token_version: i64) -> bool {
    user.is_some_and(|user| user.role == role && user.token_version == token_version)
}

/// 鉴权回查管理端数据库：管理请求 QPS 低，直接查库保证删除/改密/降级/登出后即时失效。
/// 数据库故障时按 fail-closed 拒绝放行并递增指标，防止异常期间旧令牌绕过撤销检查。
async fn check_user_valid(
    state: &Arc<AppState>,
    username: &str,
    role: UserRole,
    token_version: i64,
) -> bool {
    match state.user_store.find_user(username).await {
        Ok(user) => is_user_record_valid(user.as_ref(), role, token_version),
        Err(error) => {
            log::error!("鉴权回查管理端数据库失败，按 fail-closed 策略拒绝放行: {error}");
            state.metrics.record_auth_fail_closed();
            false
        }
    }
}

/// 管理员鉴权中间件:校验当前用户角色为 admin,否则 403。挂在用户管理路由组上。
pub async fn require_admin(
    Extension(current): Extension<CurrentUser>,
    request: Request,
    next: Next,
) -> Response {
    if current.role != UserRole::Admin {
        return error_response(StatusCode::FORBIDDEN, 403, "需要管理员权限");
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_user(token_version: i64) -> UserDefinition {
        UserDefinition {
            username: "Admin".to_string(),
            role: UserRole::Admin,
            password_hash: "$argon2id$dummy".to_string(),
            token_version,
            created_at: 1000,
            updated_at: 1000,
        }
    }

    #[test]
    fn test_is_user_record_valid_revokes_token_by_token_version() {
        let user = sample_user(2);
        assert!(!is_user_record_valid(Some(&user), UserRole::Admin, 1));
        assert!(is_user_record_valid(Some(&user), UserRole::Admin, 2));
        assert!(!is_user_record_valid(Some(&user), UserRole::User, 2));
        assert!(!is_user_record_valid(None, UserRole::Admin, 2));
    }
}
