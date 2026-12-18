//! 独立管理端启动配置校验。

use std::path::Path;

use base64::Engine;

use super::super::models::{ConsoleAdminConfig, ConsoleServerConfig};
use super::{MIN_NODE_TOKEN_LEN, validate_private_key_permissions};

impl ConsoleServerConfig {
    /// 校验独立管理端启动配置语义。
    ///
    /// # Errors
    /// 动态配置源非法、管理端监听/数据库/JWT/TLS 配置不完整时返回错误。
    pub fn validate(&self) -> anyhow::Result<()> {
        self.dynamic_config.validate()?;
        self.console.validate()?;
        Ok(())
    }

    /// 收集启动配置中的高危安全告警信息（供日志初始化后统一打印）。
    pub fn collect_security_warnings(&self) -> Vec<String> {
        const SHIPPED_DEFAULT_SECRET: &str = "7KTYe9kTSMg0ck/fSuE7N42S7IAxadxZkWLGGXeVZHY=";
        let mut warnings = Vec::new();
        if self.console.jwt_secret.expose_secret().trim() == SHIPPED_DEFAULT_SECRET {
            warnings.push(
                "console.jwt_secret 使用的是仓库内置默认密钥,该值公开可知,任何看过仓库的人 \
                 都能伪造管理员令牌。生产环境必须更换:`openssl rand -base64 32` 生成随机密钥"
                    .to_string(),
            );
        }
        if self.console.token.expose_secret().contains("change_me") {
            warnings.push(
                "console.token 仍是示例占位值，任何知道默认值的节点都可上报心跳并暴露 SSRF 风险，\
                 请使用 `openssl rand -hex 32` 更换并与网关 console.token 保持一致"
                    .to_string(),
            );
        }
        warnings
    }
}

impl ConsoleAdminConfig {
    fn validate(&self) -> anyhow::Result<()> {
        if self.port == 0 {
            anyhow::bail!("console.port 不能为 0");
        }
        let jwt_secret = self.jwt_secret.expose_secret().trim();
        if jwt_secret.is_empty() {
            anyhow::bail!("console.jwt_secret 不能为空,请配置一个 base64 编码的 ≥32 字节随机密钥");
        }
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(jwt_secret)
            .map_err(|e| anyhow::anyhow!("console.jwt_secret 不是合法的 base64: {e}"))?;
        if decoded.len() < 32 {
            anyhow::bail!(
                "console.jwt_secret 解码后长度不足:须 ≥32 字节(当前 {}),请配置一个更长的随机密钥",
                decoded.len()
            );
        }
        // 安全告警由 collect_security_warnings() 收集并在日志系统就绪后输出，避免 validate() 早于 init_logger 执行被静默吞掉。
        match (&self.tls_cert, &self.tls_key) {
            (Some(c), Some(k)) => {
                if !Path::new(c).is_file() {
                    anyhow::bail!("console.tls_cert 文件不存在: {c}");
                }
                if !Path::new(k).is_file() {
                    anyhow::bail!("console.tls_key 文件不存在: {k}");
                }
                validate_private_key_permissions(k, "console.tls_key")?;
            }
            (None, None) => {}
            (Some(_), None) => anyhow::bail!("console.tls_cert 已配置但 tls_key 缺失,须成对配置"),
            (None, Some(_)) => anyhow::bail!("console.tls_key 已配置但 tls_cert 缺失,须成对配置"),
        }
        let Some(database) = self.database.as_ref() else {
            anyhow::bail!("管理端必须配置 console.database（管理端独立 MySQL 数据库）");
        };
        if database.url.trim().is_empty() {
            anyhow::bail!("console.database.url 不能为空");
        }
        if let Some(sni) = database.tls_sni_servername.as_deref()
            && sni.trim().is_empty()
        {
            anyhow::bail!("console.database.tls_sni_servername 不能为空");
        }
        if self.token.is_empty() {
            anyhow::bail!("管理端必须配置 console.token（节点内部接口与心跳鉴权令牌）");
        }
        if self.token.expose_secret().trim().len() < MIN_NODE_TOKEN_LEN {
            anyhow::bail!(
                "console.token 长度不足: 至少 {MIN_NODE_TOKEN_LEN} 个字符，请使用 `openssl rand -hex 32` 生成"
            );
        }
        Ok(())
    }
}
