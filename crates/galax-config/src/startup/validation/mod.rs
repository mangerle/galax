//! 启动配置按类型域拆分的语义校验实现。

mod console;
mod dynamic_config;
mod gateway;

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
