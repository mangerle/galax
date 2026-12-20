use std::collections::HashSet;

use http::header::HeaderName;
use std::str::FromStr;

use super::{ConfigValidationResult, validate_host_pattern, validate_plugins, validation_err};
use crate::route::{RouteDefinition, is_valid_wildcard_placement, static_alias_prefix_segments};
use crate::static_site::StaticMountMode;
use crate::upstream::UpstreamTarget;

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
        UpstreamTarget::Static { site_id } => {
            if site_id.trim().is_empty() {
                return Err(validation_err(format!(
                    "路由 [{}] 的 uri [{}] 静态站点前缀后缺少站点 id",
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
        if !pattern.trim().is_empty() && !is_valid_wildcard_placement(pattern) {
            return Err(validation_err(format!(
                "路由 [{}] 的路径模式 [{}] 包含非末尾通配符，* / ** 仅允许出现在路径末尾",
                route.id, pattern
            )));
        }
    }

    let is_static = matches!(
        UpstreamTarget::parse(&route.uri),
        UpstreamTarget::Static { .. }
    );
    if route.static_mount.is_some() && !is_static {
        return Err(validation_err(format!(
            "路由 [{}] 配置了 static_mount，但目标 uri [{}] 不是 static:// 静态站点路由",
            route.id, route.uri
        )));
    }
    if is_static && route.static_mount == Some(StaticMountMode::Alias) {
        let counts: Vec<usize> = paths
            .iter()
            .filter(|pattern| !pattern.trim().is_empty())
            .map(|pattern| static_alias_prefix_segments(pattern))
            .collect();
        if let Some(first) = counts.first()
            && counts.iter().any(|count| count != first)
        {
            return Err(validation_err(format!(
                "路由 [{}] 配置 alias 挂载语义时，所有 path 断言的挂载前缀段数必须一致，\
                 避免同一路由内不同路径产生歧义的前缀裁剪深度",
                route.id
            )));
        }
    }

    if let Some(hosts) = route.predicates.host.as_deref() {
        if hosts.is_empty() {
            return Err(validation_err(format!(
                "路由 [{}] 的 host 断言不能为空列表",
                route.id
            )));
        }
        for host in hosts {
            if host == "*" {
                return Err(validation_err(format!(
                    "路由 [{}] 的 host 断言不得使用全局通配符 *，省略 host 即匹配任意主机",
                    route.id
                )));
            }
            validate_host_pattern(host).map_err(|error| {
                validation_err(format!(
                    "路由 [{}] 的 host 断言非法: {}",
                    route.id,
                    error.message()
                ))
            })?;
        }
    }
    if let Some(headers) = route.predicates.header.as_ref() {
        for (name, rule) in headers {
            if HeaderName::from_str(name).is_err() {
                return Err(validation_err(format!(
                    "路由 [{}] 的 header 断言包含非法请求头名称 [{name}]",
                    route.id
                )));
            }
            match rule {
                crate::predicates::HeaderMatch::Exact(value)
                | crate::predicates::HeaderMatch::Prefix(value)
                    if value.trim().is_empty() =>
                {
                    return Err(validation_err(format!(
                        "路由 [{}] 的 header 断言 [{name}] 匹配值不能为空",
                        route.id
                    )));
                }
                _ => {}
            }
        }
    }
    if let Some(ref retry) = route.retry {
        retry
            .validate(&format!("路由 [{}]", route.id))
            .map_err(validation_err)?;
    }
    validate_plugins(&format!("路由 [{}]", route.id), &route.plugins)?;
    Ok(())
}

/// 跨实体:实体级校验 + 路由 id 唯一性 + `static://` 站点引用存在性。
pub(super) fn validate_routes(
    routes: &[RouteDefinition],
    static_site_ids: &HashSet<&str>,
) -> ConfigValidationResult<()> {
    let mut seen = HashSet::with_capacity(routes.len());
    for r in routes {
        validate_route_entity(r)?;
        if !seen.insert(&r.id) {
            return Err(validation_err(format!("路由 id 重复: {}", r.id)));
        }
        if let UpstreamTarget::Static { site_id } = UpstreamTarget::parse(&r.uri)
            && !static_site_ids.contains(site_id.as_str())
        {
            return Err(validation_err(format!(
                "路由 [{}] 引用的静态站点 [{}] 不存在，请先在 static_sites 中声明",
                r.id, site_id
            )));
        }
    }
    Ok(())
}
