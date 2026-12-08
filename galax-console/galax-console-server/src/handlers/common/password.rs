//! 密码哈希与账密格式校验工具。
//!
//! 供 `auth.rs`（登录/初始化）与 `users.rs`（用户 CRUD）共用，
//! 集中在此避免 argon2 逻辑分散。

use anyhow::bail;
use argon2::{
    Argon2,
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString, rand_core::OsRng},
};

/// 用 argon2id 哈希密码,返回 PHC 编码字符串(含 per-user salt)。
///
/// argon2 为 CPU/内存密集操作(约 19MB 内存 + 数十毫秒),移入 spawn_blocking
/// 在阻塞线程池执行:直接在 tokio worker 上同步跑会被多 IP 登录洪水占满 worker,
/// 卡死整个控制台(所有 API 请求共用同一批 worker)。
pub(crate) async fn hash_password(password: String) -> anyhow::Result<String> {
    tokio::task::spawn_blocking(move || {
        let salt = SaltString::generate(&mut OsRng);
        let hash = Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map_err(|e| anyhow::anyhow!("密码哈希失败: {e:?}"))?;
        Ok(hash.to_string())
    })
    .await
    .map_err(|e| anyhow::anyhow!("密码哈希任务异常退出: {e:?}"))?
}

/// 用 argon2id 验证密码与 PHC 哈希是否匹配(同样在 spawn_blocking 中执行,
/// 避免验签的数十毫秒 CPU 开销阻塞 tokio worker)。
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

/// 不存在用户时执行一次固定盐 argon2 验证(结果必为 false),与真实用户的验证
/// 等开销,抹平"已存在用户慢 / 不存在用户快"的响应时延差,防用户名时序枚举。
/// 固定盐 PHC 仅作开销占位,不参与任何校验逻辑;经 verify_password 同样在
/// spawn_blocking 中执行,调用点不阻塞 worker。
pub(crate) async fn dummy_argon2_verify(password: String) -> bool {
    let dummy_phc = "$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHRzYWx0c2FsdA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    verify_password(password, dummy_phc.to_string()).await
}

/// 密码强度校验:8-72 位且同时含字母与数字。
///
/// 72 字节为 argon2 输入长度上限(超长直接报错),提前拒绝可在哈希前
/// 拦截超长输入,避免为攻击者构造的超大 payload 白白消耗哈希开销。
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

/// 用户名格式校验:3-32 位,仅含 a-zA-Z0-9_-。
pub(crate) fn validate_username_format(username: &str) -> anyhow::Result<()> {
    if !(3..=32).contains(&username.len()) {
        bail!("用户名长度须为 3-32 位");
    }
    if !username
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        bail!("用户名只能包含字母、数字、下划线和中划线");
    }
    Ok(())
}
