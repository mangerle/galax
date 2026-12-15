use std::collections::HashSet;

use super::{ConfigValidationResult, validate_plugins, validation_err};
use crate::route::RouteDefinition;
use crate::upstream::UpstreamTarget;

/// 校验路径模式中的裸通配符(花括号外)只能出现在末尾段(`/**` 或 `/*`)。
///
/// `matchit` 仅识别 `{param}` / `{*param}` 与末尾段的 `*` 语义；模式中间出现的
/// 裸 `*` / `**`（如 `/a/**/b`、`/user/**/`）会被按字面量注册导致永远不匹配，
/// 必须在配置校验阶段直接拒绝，避免静默生成死路由。
fn validate_wildcard_placement(pattern: &str) -> bool {
    let mut in_param = false;
    let bytes = pattern.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'{' => in_param = true,
            b'}' => in_param = false,
            b'*' if !in_param && bytes[i..].iter().any(|&x| x != b'*') => return false,
            _ => {}
        }
    }
    true
}

/// 实体级校验子集:路由 id、uri 非空、目标协议合法、path 断言非空且通配符位置合法、插件名非空。
///
/// # Errors
/// 当路由 ID 为空、URI 格式非法、未配置有效路径断言、包含非末尾裸通配符或存在空插件名时返回 [`crate::config::ConfigValidationError`]。
pub fn validate_route_entity(route: &RouteDefinition) -> ConfigValidationResult<()> {
    if route.id.trim().is_empty() {
        return Err(validation_err("存在空路由 id,路由 id 必须非空"));
    }
    if route.uri.trim().is_empty() {
        return Err(validation_err(format!("路由 [{}] 的 uri 为空", route.id)));
    }

    match UpstreamTarget::parse(&route.uri) {
        UpstreamTarget::Mcp => {
            return Err(validation_err(format!(
                "路由 [{}] 的 uri [{}] 使用了保留的 mcp:// scheme，普通路由不支持直接代理至 MCP",
                route.id, route.uri
            )));
        }
        UpstreamTarget::LoadBalance { service_name, .. } if service_name.is_empty() => {
            return Err(validation_err(format!(
                "路由 [{}] 的 uri [{}] 负载均衡前缀后缺少服务名",
                route.id, route.uri
            )));
        }
        UpstreamTarget::Direct { host, .. } => {
            if host.trim().is_empty() {
                return Err(validation_err(format!(
                    "路由 [{}] 的 uri [{}] 直连主机为空",
                    route.id, route.uri
                )));
            }
            if host.contains("://") {
                return Err(validation_err(format!(
                    "路由 [{}] 的 uri [{}] 使用了未识别的 scheme,仅支持 lb:// lbs:// \
                     lb:ws:// lb:wss:// lb:h2:// lb:h2c:// http:// https:// ws:// wss:// \
                     h2:// h2c:// 前缀或裸主机地址",
                    route.id, route.uri
                )));
            }
        }
        UpstreamTarget::LoadBalance { .. } => {}
    }

    if let Some(methods) = route.predicates.method.as_deref()
        && (methods.is_empty() || methods.iter().any(|m| m.trim().is_empty()))
    {
        return Err(validation_err(format!(
            "路由 [{}] 的 method 断言配置非法：必须至少包含一个非空 HTTP 方法",
            route.id
        )));
    }

    let paths = route.predicates.path.as_ref().ok_or_else(|| {
        validation_err(format!(
            "路由 [{}] 未配置 path 断言谓词，至少需要指定一条有效路径模式",
            route.id
        ))
    })?;
    if !paths.iter().any(|p| !p.trim().is_empty()) {
        return Err(validation_err(format!(
            "路由 [{}] 未配置 path 断言谓词，至少需要指定一条有效路径模式",
            route.id
        )));
    }
    for pattern in paths {
        if !pattern.trim().is_empty() && !validate_wildcard_placement(pattern) {
            return Err(validation_err(format!(
                "路由 [{}] 的路径模式 [{}] 包含非末尾通配符，* / ** 仅允许出现在路径末尾",
                route.id, pattern
            )));
        }
    }

    validate_plugins(&format!("路由 [{}]", route.id), &route.plugins)?;
    Ok(())
}

/// 跨实体:实体级校验 + 路由 id 唯一性。
pub(super) fn validate_routes(routes: &[RouteDefinition]) -> ConfigValidationResult<()> {
    let mut seen = HashSet::with_capacity(routes.len());
    for r in routes {
        validate_route_entity(r)?;
        if !seen.insert(&r.id) {
            return Err(validation_err(format!("路由 id 重复: {}", r.id)));
        }
    }
    Ok(())
}
