use std::fmt::{Debug, Formatter, Result as FmtResult};

use serde::{Deserialize, Serialize};

/// 脱敏字符串新类型。
///
/// # 设计原理（Why）
/// 凭据字段若继续使用 `String`，任何派生 `Debug` 都可能把明文写入日志。该类型保持
/// 序列化格式透明，但 `Debug` 固定输出 `******`，读取明文必须显式调用
/// [`expose_secret`](Self::expose_secret)，让敏感数据流经点可审计。
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    /// 封装明文。
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// 显式读取明文，仅限鉴权、客户端构造等真正需要凭据的边界调用。
    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    /// 解包为拥有型明文字符串。
    pub fn into_inner(self) -> String {
        self.0
    }

    /// 是否为空字符串。
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 返回明文字符串长度（字节数）。
    pub fn len(&self) -> usize {
        self.0.len()
    }
}

impl Debug for SecretString {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str("******")
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

/// 脱敏 `mysql://user:password@host:port/db` 连接串中的密码字段，防止凭据进入日志。
///
/// 使用纯字符串扫描实现，保持 `galax-model` 不引入额外 URL 解析依赖。
pub fn mask_mysql_url(raw: &str) -> String {
    let Some(scheme_end) = raw.find("://") else {
        return "<invalid mysql url>".to_string();
    };
    let scheme = &raw[..scheme_end];
    if scheme.is_empty() {
        return "<invalid mysql url>".to_string();
    }
    let after_scheme = &raw[scheme_end + 3..];
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let Some(at_pos) = authority.rfind('@') else {
        return raw.to_string();
    };
    let userinfo = &authority[..at_pos];
    let Some(colon_pos) = userinfo.find(':') else {
        return raw.to_string();
    };
    let user = &userinfo[..colon_pos];
    let rest = &after_scheme[at_pos..];
    format!("{scheme}://{user}:******{rest}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_exposes_secret() {
        let secret = SecretString::new("super-secret");
        assert_eq!(format!("{secret:?}"), "******");
        assert_eq!(secret.expose_secret(), "super-secret");
    }

    #[test]
    fn serde_is_transparent() {
        let secret: SecretString = serde_json::from_str("\"value\"").expect("反序列化");
        assert_eq!(secret.expose_secret(), "value");
        assert_eq!(serde_json::to_string(&secret).expect("序列化"), "\"value\"");
    }

    #[test]
    fn mask_mysql_url_hides_password_only() {
        assert_eq!(
            mask_mysql_url("mysql://root:s3cr3t@127.0.0.1:3306/galax"),
            "mysql://root:******@127.0.0.1:3306/galax"
        );
        assert_eq!(
            mask_mysql_url("mysql://root@127.0.0.1:3306/galax"),
            "mysql://root@127.0.0.1:3306/galax"
        );
        assert_eq!(mask_mysql_url("not-a-url"), "<invalid mysql url>");
    }
}
