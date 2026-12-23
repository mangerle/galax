//! 启动配置按类型域拆分的语义校验实现。

mod console;
mod dynamic_config;
mod gateway;

pub use gateway::parse_trusted_proxy_list;

/// 校验 HTTP(S) 服务端点 URL 格式（主机、端口与禁止凭据/查询串/片段）。
///
/// `require_scheme=false` 时允许 Nacos `host:port` 形态并默认按 HTTP 解析；
/// `allow_path=false` 时拒绝端点携带路径。仅接受 `http`/`https` 协议。
pub(crate) fn validate_http_endpoint(
    raw: &str,
    label: &str,
    require_scheme: bool,
    allow_path: bool,
) -> anyhow::Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("{label} 不能为空");
    }
    let has_scheme = trimmed.contains("://");
    if require_scheme && !has_scheme {
        anyhow::bail!("{label} 必须包含 http:// 或 https:// 协议前缀: {raw}");
    }
    let candidate = if has_scheme {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = url::Url::parse(&candidate)
        .map_err(|error| anyhow::anyhow!("{label} 不是合法的 URL [{raw}]: {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        anyhow::bail!("{label} 仅支持 http:// 或 https:// 协议: {raw}");
    }
    if parsed.host_str().is_none() {
        anyhow::bail!("{label} 缺少有效主机名或 IP: {raw}");
    }
    if parsed.port() == Some(0) {
        anyhow::bail!("{label} 端口不能为 0: {raw}");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        anyhow::bail!("{label} 不应包含用户名或密码等 URL 凭据: {raw}");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        anyhow::bail!("{label} 不应包含查询串或 URL 片段: {raw}");
    }
    if !allow_path && parsed.path() != "/" && !parsed.path().is_empty() {
        anyhow::bail!("{label} 不应包含路径部分: {raw}");
    }
    Ok(())
}

/// 节点内部接口与心跳共享令牌的最小长度。
pub(crate) const MIN_NODE_TOKEN_LEN: usize = 16;

/// 校验 TLS 私钥文件权限不存在组/其他用户可读位（Unix）。
///
/// # Errors
/// 私钥文件权限包含组或其他用户位时返回中文错误。
#[cfg(unix)]
pub(crate) fn validate_private_key_permissions(path: &str, label: &str) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)
        .map_err(|error| anyhow::anyhow!("{label} 无法读取文件元数据 [{path}]: {error}"))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        anyhow::bail!(
            "{label} 文件权限过于宽松 [{path}] (当前 {:o})，私钥仅应允许属主读写，请执行 chmod 600 {}",
            mode & 0o777,
            path
        );
    }
    Ok(())
}

/// 非 Unix 平台无 POSIX 权限位语义，保持校验通过。
#[cfg(not(unix))]
pub(crate) fn validate_private_key_permissions(_path: &str, _label: &str) -> anyhow::Result<()> {
    Ok(())
}
