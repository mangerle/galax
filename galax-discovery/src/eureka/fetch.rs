use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::client::EurekaDiscoveryClient;
use super::model::{EurekaFetchError, EurekaResponseRoot, FetchAppsResult};
use crate::ServiceInstance;

impl EurekaDiscoveryClient {
    pub(super) async fn fetch_eureka_apps(
        client: &reqwest::Client,
        formatted_urls: &[String],
        username: &Option<String>,
        password: &Option<String>,
        active_url_index: &Arc<AtomicUsize>,
    ) -> FetchAppsResult {
        const MAX_EUREKA_BODY_BYTES: usize = 10 * 1024 * 1024;
        let total = formatted_urls.len();
        if total == 0 {
            return Err(EurekaFetchError::NoUrls);
        }
        let start_idx = active_url_index.load(Ordering::Relaxed);
        let mut last_err = EurekaFetchError::AllUnavailable {
            details: "尚未尝试任何 URL".to_string(),
        };

        for offset in 0..total {
            let idx = (start_idx + offset) % total;
            let url = &formatted_urls[idx];
            let mut req = client.get(url).header("Accept", "application/json");
            if let (Some(u), Some(p)) = (username, password) {
                req = req.basic_auth(u, Some(p));
            }

            let res: FetchAppsResult = async {
                let response = req
                    .send()
                    .await
                    .map_err(|error| EurekaFetchError::Request {
                        url: url.clone(),
                        details: format!("HTTP 请求失败: {error:?}"),
                    })?;
                let status = response.status();
                let mut resp =
                    response
                        .error_for_status()
                        .map_err(|_| EurekaFetchError::Status {
                            url: url.clone(),
                            status: status.as_u16(),
                        })?;

                let mut bytes = Vec::new();
                while let Some(chunk) =
                    resp.chunk()
                        .await
                        .map_err(|error| EurekaFetchError::Request {
                            url: url.clone(),
                            details: format!("读取响应失败: {error:?}"),
                        })?
                {
                    if bytes.len().saturating_add(chunk.len()) > MAX_EUREKA_BODY_BYTES {
                        return Err(EurekaFetchError::BodyTooLarge {
                            limit: MAX_EUREKA_BODY_BYTES,
                        });
                    }
                    bytes.extend_from_slice(&chunk);
                }
                let text =
                    std::str::from_utf8(&bytes).map_err(|error| EurekaFetchError::InvalidUtf8 {
                        details: error.to_string(),
                    })?;
                parse_eureka_json(text)
            }
            .await;

            match res {
                Ok((hash, map)) => {
                    if offset > 0 {
                        active_url_index.store(idx, Ordering::Relaxed);
                        log::info!(
                            "Eureka 游标成功由故障节点漂移至健康节点 [{}] (index: {})",
                            url,
                            idx
                        );
                    }
                    return Ok((hash, map));
                }
                Err(error) => {
                    last_err = EurekaFetchError::AllUnavailable {
                        details: format!("请求或解析 Eureka URL [{url}] 失败: {error}"),
                    };
                }
            }
        }
        Err(last_err)
    }
}

/// 解析 Eureka 官方 JSON 文本并转化为标准的 ServiceInstance 字典
pub(crate) fn parse_eureka_json(json_text: &str) -> FetchAppsResult {
    let root: EurekaResponseRoot =
        serde_json::from_str(json_text).map_err(|error| EurekaFetchError::Decode {
            details: error.to_string(),
        })?;
    let hashcode = root.applications.apps_hashcode;
    let mut map: HashMap<String, Vec<ServiceInstance>> = HashMap::new();

    for app in root.applications.application {
        let service_name = app.name.to_lowercase();
        let mut instances = Vec::new();
        for inst in app.instance {
            if !inst
                .status
                .as_deref()
                .unwrap_or_default()
                .eq_ignore_ascii_case("UP")
            {
                continue;
            }

            let port_opt = inst.port.as_ref();
            let is_port_enabled = port_opt.and_then(|p| p.enabled).unwrap_or(true);
            let is_secure_enabled = inst
                .secure_port
                .as_ref()
                .and_then(|s| s.enabled)
                .unwrap_or(false);

            let port = if let (true, Some(p)) = (is_port_enabled, port_opt) {
                p.value
            } else if let (true, Some(s)) = (is_secure_enabled, inst.secure_port.as_ref()) {
                s.value
            } else {
                continue;
            };

            let Some(ip) = inst
                .ip_addr
                .filter(|s| !s.is_empty())
                .or_else(|| inst.host_name.filter(|s| !s.is_empty()))
            else {
                log::warn!(
                    "Eureka 源: 实例 [service={} instance_id={:?}] 缺少 ipAddr/hostName,已跳过",
                    service_name,
                    inst.instance_id
                );
                continue;
            };
            let instance_id = inst
                .instance_id
                .unwrap_or_else(|| format!("{}#{}#{}", ip, port, service_name));

            let weight = inst
                .metadata
                .get("weight")
                .and_then(|w| w.parse::<u32>().ok())
                .unwrap_or(100);

            instances.push(ServiceInstance {
                instance_id,
                service_name: service_name.clone(),
                ip,
                port,
                metadata: inst.metadata,
                weight,
                sni_host: None,
            });
        }
        if !instances.is_empty() {
            map.entry(service_name).or_default().extend(instances);
        }
    }

    Ok((hashcode, map))
}
