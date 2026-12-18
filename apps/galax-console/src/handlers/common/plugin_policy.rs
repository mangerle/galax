//! 插件配置写入权限策略。
//!
//! # 设计原理（Why）
//! 插件直接改变数据面认证与访问控制边界。仅依赖路由级登录校验会让普通 `user`
//! 通过禁用 Jwt/WafLite 等插件实现认证绕过。本模块把“插件是否需要管理员权限”
//! 收敛为单一判定入口，供全局插件、路由级插件与路由创建内嵌插件共同复用。

use super::{ApiError, CurrentUser};
use crate::models::UserRole;
use galax_model::PluginDefinition;

/// 判断插件是否必须由管理员操作。
///
/// 内置插件按 schema 元数据 `category` 判定（`auth` 与 `security` 为敏感插件）；
/// 未注册的自定义插件无法确认其安全影响，一律按敏感插件收归管理员。
pub(crate) fn plugin_requires_admin(plugin_name: &str) -> bool {
    galax_plugin_schema::find_plugin_schema(plugin_name)
        .map(|schema| schema.meta.is_security_sensitive())
        .unwrap_or(true)
}

/// 校验当前用户是否允许修改指定插件。
pub(crate) fn ensure_plugin_mutation_allowed(
    current: &CurrentUser,
    plugin_name: &str,
) -> Result<(), ApiError> {
    if current.role != UserRole::Admin && plugin_requires_admin(plugin_name) {
        log::warn!(
            "拒绝普通用户修改认证/安全敏感插件 [user={}, plugin={}]",
            current.username,
            plugin_name
        );
        return Err(ApiError::forbidden(format!(
            "插件 [{plugin_name}] 属于认证或安全敏感插件，仅管理员可修改"
        )));
    }
    Ok(())
}

/// 校验当前用户是否允许写入包含指定插件集合的路由定义。
pub(crate) fn ensure_route_plugins_allowed(
    current: &CurrentUser,
    plugins: &[PluginDefinition],
) -> Result<(), ApiError> {
    for plugin in plugins {
        ensure_plugin_mutation_allowed(current, &plugin.name)?;
    }
    Ok(())
}

/// 校验当前用户是否为管理员。
pub(crate) fn ensure_admin(current: &CurrentUser, message: &'static str) -> Result<(), ApiError> {
    if current.role != UserRole::Admin {
        log::warn!(
            "拒绝普通用户执行管理员操作 [user={}, action={}]",
            current.username,
            message
        );
        return Err(ApiError::forbidden(message));
    }
    Ok(())
}
