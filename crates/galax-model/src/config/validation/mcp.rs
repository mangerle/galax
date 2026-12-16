use std::collections::{BTreeMap, HashSet};

use super::ConfigValidationResult;
use super::validation_err;
use crate::config::models::{
    MAX_OPENAPI_INLINE_CONTENT_SIZE, McpGlobalConfig, McpServiceConfig, OpenapiLocation,
};
use crate::mcp::{McpUpstreamTarget, RESERVED_SERVICE_NAMES, parse_mcp_upstream};
use crate::service::ServiceConfig;

/// 实体级校验子集:MCP 服务 id 非空、保留字约束、与 `path_prefix` 冲突、id 字符集(禁下划线)、
/// OpenAPI 来源必填。不依赖全量配置中的其他实体,可供控制台预检复用。
///
/// # Errors
/// 当 MCP 服务 id 为空、命中保留字、含非法字符或 OpenAPI 来源非法时返回 [`crate::config::ConfigValidationError`]。
pub fn validate_mcp_entity(
    mcp_service: &McpServiceConfig,
    path_prefix: &str,
) -> ConfigValidationResult<()> {
    if mcp_service.id.trim().is_empty() {
        return Err(validation_err("MCP 服务 id 不能为空"));
    }
    if RESERVED_SERVICE_NAMES.contains(&mcp_service.id.as_str()) {
        return Err(validation_err(format!(
            "MCP 服务 id [{}] 为保留字,不得使用 sse / messages",
            mcp_service.id
        )));
    }
    if mcp_service.id == path_prefix {
        return Err(validation_err(format!(
            "MCP 服务 id [{}] 与全局 path_prefix [{}] 冲突",
            mcp_service.id, path_prefix
        )));
    }
    // 聚合工具名形如 {id}_{tool}，下划线会造成前缀分割歧义
    if mcp_service.id.contains('_') {
        return Err(validation_err(format!(
            "MCP 服务 id [{}] 不得含下划线(避免聚合工具名前缀歧义)",
            mcp_service.id
        )));
    }
    if let Some(bad) = mcp_service
        .id
        .chars()
        .find(|c| matches!(c, '/' | '?' | '#' | ' ' | '\\' | '%' | '.'))
    {
        return Err(validation_err(format!(
            "MCP 服务 id [{}] 含非法字符 [{bad}],不得包含 / ? # 空格 \\ % . 等路径危险字符",
            mcp_service.id
        )));
    }

    match &mcp_service.openapi.source {
        OpenapiLocation::Local { path } if path.trim().is_empty() => {
            return Err(validation_err(format!(
                "MCP 服务 [{}] 的 openapi.source.local.path 不能为空",
                mcp_service.id
            )));
        }
        OpenapiLocation::Remote { url, .. } if url.trim().is_empty() => {
            return Err(validation_err(format!(
                "MCP 服务 [{}] 的 openapi.source.remote.url 不能为空",
                mcp_service.id
            )));
        }
        OpenapiLocation::Inline { content } if content.trim().is_empty() => {
            return Err(validation_err(format!(
                "MCP 服务 [{}] 的 openapi.source.inline.content 不能为空",
                mcp_service.id
            )));
        }
        OpenapiLocation::Inline { content } if content.len() > MAX_OPENAPI_INLINE_CONTENT_SIZE => {
            return Err(validation_err(format!(
                "MCP 服务 [{}] 的 openapi.source.inline.content 超过 8MB 大小限制",
                mcp_service.id
            )));
        }
        _ => {}
    }
    Ok(())
}

/// 跨实体 MCP 校验:实体级规则 + id 唯一性 + upstream 存在性 + `base_path` 冲突。
pub(super) fn validate_mcp(
    global: &McpGlobalConfig,
    mcp_services: &[McpServiceConfig],
    services: &BTreeMap<String, ServiceConfig>,
) -> ConfigValidationResult<()> {
    let prefix = global.path_prefix.as_str();
    if prefix.is_empty() {
        return Err(validation_err("mcp.path_prefix 不能为空"));
    }
    if !prefix.starts_with('/') {
        return Err(validation_err(format!(
            "mcp.path_prefix [{}] 必须以 / 开头",
            prefix
        )));
    }
    if prefix.len() > 1 && prefix.ends_with('/') {
        return Err(validation_err(format!(
            "mcp.path_prefix [{}] 不能以 / 结尾",
            prefix
        )));
    }

    let mut seen: HashSet<&str> = HashSet::with_capacity(mcp_services.len());
    let mut base_paths: Vec<(&str, &str)> = Vec::new();
    for svc in mcp_services {
        validate_mcp_entity(svc, prefix)?;
        if !seen.insert(svc.id.as_str()) {
            return Err(validation_err(format!("MCP 服务 id 重复: {}", svc.id)));
        }
        if let Some(upstream) = &svc.upstream {
            match parse_mcp_upstream(upstream) {
                McpUpstreamTarget::InvalidMcpScheme => {
                    return Err(validation_err(format!(
                        "MCP 服务 [{}] 的 upstream [{}] 不能使用 mcp:// scheme，仅支持 lb:// 类前缀或裸服务名",
                        svc.id, upstream
                    )));
                }
                McpUpstreamTarget::InvalidDirect => {
                    return Err(validation_err(format!(
                        "MCP 服务 [{}] 的 upstream [{}] 不能使用直连协议，仅支持 lb:// 类前缀或裸服务名",
                        svc.id, upstream
                    )));
                }
                McpUpstreamTarget::LoadBalance { service_name, .. } => {
                    if service_name.trim().is_empty() {
                        return Err(validation_err(format!(
                            "MCP 服务 [{}] 的 upstream [{}] 缺少服务名",
                            svc.id, upstream
                        )));
                    }
                    if !services.contains_key(&service_name) {
                        return Err(validation_err(format!(
                            "MCP 服务 [{}] 的 upstream [{}] 未在 services 段声明(剥前缀后为 [{}])",
                            svc.id, upstream, service_name
                        )));
                    }
                }
            }
        }
        if let Some(bp) = &svc.base_path {
            let bp_trimmed = bp.trim_end_matches('/');
            if !bp_trimmed.is_empty() {
                base_paths.push((svc.id.as_str(), bp_trimmed));
            }
        }
    }

    for (i, (id_i, bp_i)) in base_paths.iter().enumerate() {
        validate_mcp_base_path_against_prefix(id_i, bp_i, prefix)?;
        for (id_j, bp_j) in base_paths.iter().skip(i + 1) {
            validate_mcp_base_path_pair(id_i, bp_i, id_j, bp_j)?;
        }
    }
    Ok(())
}

/// `base_path` 与全局 `path_prefix` 的冲突检测。
///
/// # Errors
/// 当 `base_path` 与 `path_prefix` 相同或互为路径前缀时返回 [`crate::config::ConfigValidationError`]。
pub fn validate_mcp_base_path_against_prefix(
    id: &str,
    base_path: &str,
    prefix: &str,
) -> ConfigValidationResult<()> {
    if base_path == prefix {
        return Err(validation_err(format!(
            "MCP 服务 [{}] 的 base_path [{}] 与全局 path_prefix [{}] 冲突",
            id, base_path, prefix
        )));
    }
    if is_path_prefix_with_slash(base_path, prefix) || is_path_prefix_with_slash(prefix, base_path)
    {
        return Err(validation_err(format!(
            "MCP 服务 [{}] 的 base_path [{}] 与全局 path_prefix [{}] 互为前缀,会遮蔽默认端点",
            id, base_path, prefix
        )));
    }
    Ok(())
}

/// 两个 MCP 服务 `base_path` 之间的冲突检测。
///
/// # Errors
/// 当两个 `base_path` 相等或互为路径前缀时返回 [`crate::config::ConfigValidationError`]。
pub fn validate_mcp_base_path_pair(
    id_i: &str,
    bp_i: &str,
    id_j: &str,
    bp_j: &str,
) -> ConfigValidationResult<()> {
    if bp_i == bp_j {
        return Err(validation_err(format!(
            "MCP 服务 [{}] 与 [{}] 的 base_path [{}] 重复",
            id_i, id_j, bp_i
        )));
    }
    if is_path_prefix_with_slash(bp_i, bp_j) || is_path_prefix_with_slash(bp_j, bp_i) {
        return Err(validation_err(format!(
            "MCP 服务 [{}] 的 base_path [{}] 与 [{}] 的 [{}] 互为前缀,端点识别歧义",
            id_i, bp_i, id_j, bp_j
        )));
    }
    Ok(())
}

fn is_path_prefix_with_slash(a: &str, b: &str) -> bool {
    a.starts_with(b) && a.as_bytes().get(b.len()) == Some(&b'/')
}
