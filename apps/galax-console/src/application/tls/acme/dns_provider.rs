//! DNS-01 挑战记录提供商抽象与通用 Webhook 实现。

use async_trait::async_trait;
use serde_json::json;

use super::protocol::{ACME_HTTP_TIMEOUT, shared_acme_http_client};

/// DNS-01 挑战记录提供商抽象（可按需扩展阿里云/Cloudflare/Route53 等原生实现）。
#[async_trait]
pub trait DnsChallengeProvider: Send + Sync {
    /// 写入 `_acme-challenge.{domain}` TXT 记录。
    async fn present_txt(&self, domain: &str, txt_value: &str) -> anyhow::Result<()>;
    /// 清理 `_acme-challenge.{domain}` TXT 记录。
    async fn cleanup_txt(&self, domain: &str, txt_value: &str) -> anyhow::Result<()>;
}

/// 通用 Webhook DNS-01 提供商。
pub struct WebhookDnsProvider {
    webhook_url: String,
    auth_token: Option<String>,
}

impl WebhookDnsProvider {
    pub fn new(webhook_url: String, auth_token: Option<String>) -> Self {
        Self {
            webhook_url,
            auth_token,
        }
    }
}

#[async_trait]
impl DnsChallengeProvider for WebhookDnsProvider {
    async fn present_txt(&self, domain: &str, txt_value: &str) -> anyhow::Result<()> {
        let client = shared_acme_http_client()?;
        let record_name = format!("_acme-challenge.{}", domain.trim_start_matches("*."));
        let mut req = client.post(&self.webhook_url).json(&json!({
            "action": "present",
            "domain": domain,
            "recordName": record_name,
            "recordType": "TXT",
            "value": txt_value,
        }));
        if let Some(tok) = self.auth_token.as_deref().filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        let resp = tokio::time::timeout(ACME_HTTP_TIMEOUT, req.send())
            .await
            .map_err(|_| anyhow::anyhow!("调用 DNS-01 Webhook 写入记录超时"))?
            .map_err(|err| anyhow::anyhow!("调用 DNS-01 Webhook 写入记录失败: {err}"))?;
        if !resp.status().is_success() {
            anyhow::bail!(
                "DNS-01 Webhook 写入 TXT 记录返回异常状态码 {}",
                resp.status()
            );
        }
        Ok(())
    }

    async fn cleanup_txt(&self, domain: &str, txt_value: &str) -> anyhow::Result<()> {
        let client = shared_acme_http_client()?;
        let record_name = format!("_acme-challenge.{}", domain.trim_start_matches("*."));
        let mut req = client.delete(&self.webhook_url).json(&json!({
            "action": "cleanup",
            "domain": domain,
            "recordName": record_name,
            "recordType": "TXT",
            "value": txt_value,
        }));
        if let Some(tok) = self.auth_token.as_deref().filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        match tokio::time::timeout(ACME_HTTP_TIMEOUT, req.send()).await {
            Ok(Ok(resp)) if !resp.status().is_success() => {
                log::warn!(
                    "DNS-01 Webhook 清理 TXT 记录返回异常状态码 {} [domain={domain}]",
                    resp.status()
                );
            }
            Ok(Err(err)) => {
                log::warn!("DNS-01 Webhook 清理 TXT 记录失败 [domain={domain}]: {err}");
            }
            Err(_) => {
                log::warn!("DNS-01 Webhook 清理 TXT 记录超时 [domain={domain}]");
            }
            Ok(Ok(_)) => {}
        }
        Ok(())
    }
}
