use std::collections::BTreeMap;

use anyhow::Result;

use super::validation_err;
use crate::service::{HealthCheckType, ServiceConfig};

/// 校验单个服务配置实体。
///
/// 负载均衡策略与健康检查协议类型已在反序列化阶段通过 [`crate::LbPolicy`] 与
/// [`HealthCheckType`] 强类型保证，此处聚焦服务名格式、健康检查数值边界与超时参数。
///
/// # Errors
/// 当服务名非法、健康检查周期/超时/阈值不为正数或 HTTP 路径非法时返回 [`crate::config::ConfigValidationError`]。
pub fn validate_service_entity(name: &str, service: &ServiceConfig) -> Result<()> {
    if name.trim().is_empty() {
        return Err(validation_err("服务名不能为空"));
    }
    if name.len() > 128 {
        return Err(validation_err(format!(
            "服务名 [{}] 长度超出 128 字符限制",
            name
        )));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        return Err(validation_err(format!(
            "服务名 [{}] 包含非法字符，仅支持字母、数字、下划线、中划线和点",
            name
        )));
    }

    if let Some(ref hc) = service.health_check {
        if hc.interval_secs == 0 {
            return Err(validation_err(format!(
                "服务 [{}] 的健康检查 interval_secs 必须大于 0",
                name
            )));
        }
        if hc.timeout_ms == 0 {
            return Err(validation_err(format!(
                "服务 [{}] 的健康检查 timeout_ms 必须大于 0",
                name
            )));
        }
        if hc.consecutive_success == 0 {
            return Err(validation_err(format!(
                "服务 [{}] 的健康检查 consecutive_success 必须大于 0",
                name
            )));
        }
        if hc.consecutive_failure == 0 {
            return Err(validation_err(format!(
                "服务 [{}] 的健康检查 consecutive_failure 必须大于 0",
                name
            )));
        }
        if matches!(
            hc.check_type,
            HealthCheckType::Http | HealthCheckType::Https
        ) {
            if hc.path.trim().is_empty() {
                return Err(validation_err(format!(
                    "服务 [{}] 的 HTTP/HTTPS 健康检查 path 不能为空",
                    name
                )));
            }
            if !hc.path.starts_with('/') {
                return Err(validation_err(format!(
                    "服务 [{}] 的 HTTP/HTTPS 健康检查 path [{}] 必须以 / 开头",
                    name, hc.path
                )));
            }
        }
    }

    if let Some(ref to) = service.timeout
        && let Some(ref tk) = to.tcp_keepalive
        && tk.count == Some(0)
    {
        return Err(validation_err(format!(
            "服务 [{}] 的 tcp_keepalive.count 必须大于 0",
            name
        )));
    }

    Ok(())
}

/// 跨实体校验服务配置集合。
///
/// # Errors
/// 任意服务配置校验失败时返回 [`crate::config::ConfigValidationError`]。
pub fn validate_services(services: &BTreeMap<String, ServiceConfig>) -> Result<()> {
    for (name, svc) in services {
        validate_service_entity(name, svc)?;
    }
    Ok(())
}
