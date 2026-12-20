//! 动态配置源规格校验。

use super::super::models::DynamicConfigSpec;
use super::validate_http_endpoint;

impl DynamicConfigSpec {
    /// 校验动态配置源静态规格。
    ///
    /// # Errors
    /// 配置源类型必填字段缺失、格式非法或轮询参数越界时返回错误。
    pub fn validate(&self) -> anyhow::Result<()> {
        match self {
            DynamicConfigSpec::File { path } => {
                if path.trim().is_empty() {
                    anyhow::bail!("动态配置源 File 的 path 不能为空");
                }
            }
            DynamicConfigSpec::Nacos {
                server_addr,
                data_id,
                ..
            } => {
                if server_addr.trim().is_empty() {
                    anyhow::bail!("动态配置源 Nacos 的 server_addr 不能为空");
                }
                for part in server_addr.split(',') {
                    validate_http_endpoint(part, "动态配置源 Nacos 的 server_addr", false, false)?;
                }
                if data_id.trim().is_empty() {
                    anyhow::bail!("动态配置源 Nacos 的 data_id 不能为空");
                }
            }
            DynamicConfigSpec::Mysql {
                url,
                tls_sni_servername,
                poll,
            } => {
                if url.trim().is_empty() {
                    anyhow::bail!("动态配置源 Mysql 的 url 不能为空");
                }
                if let Some(sni) = tls_sni_servername
                    && sni.trim().is_empty()
                {
                    anyhow::bail!("动态配置源 Mysql 的 tls_sni_servername 不能为空");
                }
                if poll.interval_ms < 100 {
                    anyhow::bail!("动态配置源 Mysql 的 poll.interval_ms 不能小于 100 毫秒");
                }
                if poll.interval_ms > 3_600_000 {
                    anyhow::bail!(
                        "动态配置源 Mysql 的 poll.interval_ms 不能超过 3600000 毫秒(1 小时)"
                    );
                }
                if poll.jitter_ms > poll.interval_ms {
                    anyhow::bail!(
                        "动态配置源 Mysql 的 poll.jitter_ms({}) 不能大于 poll.interval_ms({})",
                        poll.jitter_ms,
                        poll.interval_ms
                    );
                }
            }
            DynamicConfigSpec::Etcd {
                endpoints,
                key,
                username,
                password,
            } => {
                if endpoints.is_empty() {
                    anyhow::bail!("动态配置源 Etcd 的 endpoints 不能为空");
                }
                for (index, endpoint) in endpoints.iter().enumerate() {
                    if endpoint.trim().is_empty() {
                        anyhow::bail!("动态配置源 Etcd 的 endpoints 第 {} 项不能为空", index + 1);
                    }
                    validate_http_endpoint(
                        endpoint,
                        &format!("动态配置源 Etcd 的 endpoints 第 {} 项", index + 1),
                        true,
                        false,
                    )?;
                }
                if key.trim().is_empty() {
                    anyhow::bail!("动态配置源 Etcd 的 key 不能为空");
                }
                match (username, password) {
                    (Some(user), Some(pass)) => {
                        if user.trim().is_empty() {
                            anyhow::bail!("动态配置源 Etcd 的 username 不能为空");
                        }
                        if pass.expose_secret().trim().is_empty() {
                            anyhow::bail!("动态配置源 Etcd 的 password 不能为空");
                        }
                    }
                    (None, None) => {}
                    _ => anyhow::bail!("动态配置源 Etcd 的 username 与 password 必须成对配置"),
                }
            }
            DynamicConfigSpec::Kubernetes {
                namespace,
                gateway_class_name,
                gateway_name,
                api_server,
                ca_cert_path,
                poll,
                ..
            } => {
                if gateway_class_name.trim().is_empty() {
                    anyhow::bail!("动态配置源 Kubernetes 的 gateway_class_name 不能为空");
                }
                if let Some(ns) = namespace
                    && ns.trim().is_empty()
                {
                    anyhow::bail!("动态配置源 Kubernetes 的 namespace 不能为空字符串");
                }
                if let Some(gw) = gateway_name
                    && gw.trim().is_empty()
                {
                    anyhow::bail!("动态配置源 Kubernetes 的 gateway_name 不能为空字符串");
                }
                if let Some(server) = api_server {
                    validate_http_endpoint(
                        server,
                        "动态配置源 Kubernetes 的 api_server",
                        true,
                        false,
                    )?;
                }
                if let Some(ca) = ca_cert_path
                    && ca.trim().is_empty()
                {
                    anyhow::bail!("动态配置源 Kubernetes 的 ca_cert_path 不能为空字符串");
                }
                if poll.interval_ms < 100 {
                    anyhow::bail!("动态配置源 Kubernetes 的 poll.interval_ms 不能小于 100 毫秒");
                }
                if poll.interval_ms > 3_600_000 {
                    anyhow::bail!(
                        "动态配置源 Kubernetes 的 poll.interval_ms 不能超过 3600000 毫秒(1 小时)"
                    );
                }
                if poll.jitter_ms > poll.interval_ms {
                    anyhow::bail!(
                        "动态配置源 Kubernetes 的 poll.jitter_ms({}) 不能大于 poll.interval_ms({})",
                        poll.jitter_ms,
                        poll.interval_ms
                    );
                }
            }
        }
        Ok(())
    }
}
