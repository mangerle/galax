//! 安全密码哈希、账密格式校验与系统时间原语。
//!
//! 下沉至应用服务层，消除 `application::user` 对 HTTP handler 层的反向依赖，
//! 认证 handler 与用户管理应用服务共用本模块。

use std::time::SystemTime;

use anyhow::bail;
use argon2::{
    Argon2,
    password_hash::{PasswordHasher, PasswordVerifier, phc::PasswordHash},
};

/// 当前 Unix 秒时间戳（无符号秒，供 JWT exp/iat 使用）。
pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// 当前 Unix 秒时间戳（有符号秒，供存储与数据库时间窗使用）。
pub(crate) fn now_secs_i64() -> i64 {
    now_secs() as i64
}

/// 用 argon2id 哈希密码,返回 PHC 编码字符串(含 per-user salt)。
///
/// argon2 为 CPU/内存密集操作，卸载到阻塞线程池执行以避免卡死 Tokio worker。
pub(crate) async fn hash_password(password: String) -> anyhow::Result<String> {
    tokio::task::spawn_blocking(move || {
        let hash = Argon2::default()
            .hash_password(password.as_bytes())
            .map_err(|e| anyhow::anyhow!("密码哈希失败: {e:?}"))?;
        Ok(hash.to_string())
    })
    .await
    .map_err(|e| anyhow::anyhow!("密码哈希任务异常退出: {e:?}"))?
}

/// 用 argon2id 验证密码与 PHC 哈希是否匹配(在阻塞线程池执行)。
pub(crate) async fn verify_password(password: String, phc: String) -> bool {
    tokio::task::spawn_blocking(move || {
        let parsed = match PasswordHash::new(&phc) {
            Ok(h) => h,
            Err(_) => return false,
        };
        Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok()
    })
    .await
    .unwrap_or(false)
}

/// 不存在用户时执行固定盐 dummy argon2 验证，抹平与真实用户的响应时延差，防止用户名时序枚举。
pub(crate) async fn dummy_argon2_verify(password: String) -> bool {
    let dummy_phc = "$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHRzYWx0c2FsdA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    verify_password(password, dummy_phc.to_string()).await
}

/// 密码强度校验:8-72 位且同时含字母与数字。
pub(crate) fn validate_password_strength(password: &str) -> anyhow::Result<()> {
    if password.len() > 72 {
        bail!("密码长度不能超过 72 字节");
    }
    if password.len() < 8 {
        bail!("密码长度至少 8 位");
    }
    if !password.chars().any(|c| c.is_alphabetic()) || !password.chars().any(|c| c.is_numeric()) {
        bail!("密码必须同时包含字母和数字");
    }
    Ok(())
}

/// 用户名格式校验：3-32 位，仅允许字母、数字、下划线与中划线。
pub(crate) fn validate_username_format(username: &str) -> anyhow::Result<()> {
    let len = username.len();
    let valid = (3..=32).contains(&len)
        && username
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !valid {
        bail!("用户名须为 3-32 位，且只能包含字母、数字、下划线和中划线");
    }
    Ok(())
}
