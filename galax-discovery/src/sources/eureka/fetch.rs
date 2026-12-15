use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::client::EurekaDiscoveryClient;
use super::error::{EurekaFetchError, FetchAppsResult};
use super::model::EurekaResponseRoot;
use crate::ServiceInstance;

/// 对 reqwest 底层错误进行细粒度归类，优先识别 DNS 解析异常以便故障定位。
fn classify_eureka_request_error(phase: &str, error: &reqwest::Error) -> String {
    if error.is_dns() {
        format!("{phase}失败（DNS 解析异常）: {error:?}")
    } else if error.is_timeout() {
        format!("{phase}超时: {error:?}")
    } else if error.is_connect() {
        format!("{phase}失败（TCP 连接异常）: {error:?}")
    } else {
        format!("{phase}失败: {error:?}")
    }
}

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
                        details: classify_eureka_request_error("HTTP 请求", &error),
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
                            details: classify_eureka_request_error("读取响应", &error),
                        })?
                {
                    if bytes.len().saturating_add(chunk.len()) > MAX_EUREKA_BODY_BYTES {
                        return Err(EurekaFetchError::BodyTooLarge {
                            limit: MAX_EUREKA_BODY_BYTES,
                        });
                    }
                    bytes.extend_from_slice(&chunk);
                }
                tokio::task::spawn_blocking(move || {
                    let text = std::str::from_utf8(&bytes).map_err(|error| {
                        EurekaFetchError::InvalidUtf8 {
                            details: error.to_string(),
                        }
                    })?;
                    parse_eureka_json(text)
                })
                .await
                .map_err(|error| EurekaFetchError::Decode {
                    details: format!("Eureka JSON 解析任务异常退出: {error}"),
                })?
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
                .unwrap_or_else(|| ServiceInstance::default_instance_id(&ip, port, &service_name));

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

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::dns::{Addrs, Name, Resolve, Resolving};
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    struct FailingResolver;

    impl Resolve for FailingResolver {
        fn resolve(&self, name: Name) -> Resolving {
            let host = name.as_str().to_string();
            Box::pin(async move {
                let err = std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("模拟 DNS 解析失败: {host}"),
                );
                Err(Box::new(err) as Box<dyn std::error::Error + Send + Sync>) as Result<Addrs, _>
            })
        }
    }

    #[tokio::test]
    async fn test_fetch_eureka_apps_classifies_dns_failure() {
        let client = reqwest::Client::builder()
            .dns_resolver(Arc::new(FailingResolver))
            .build()
            .unwrap();
        let urls = vec!["http://eureka.invalid:8761/eureka/apps".to_string()];
        let cursor = Arc::new(AtomicUsize::new(0));

        let err = EurekaDiscoveryClient::fetch_eureka_apps(&client, &urls, &None, &None, &cursor)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("DNS 解析异常"),
            "DNS 故障应被 Error::is_dns() 精准识别: {msg}"
        );
    }

    #[tokio::test]
    async fn test_eureka_client_rejects_excessive_http1_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut raw = String::from("HTTP/1.1 200 OK\r\n");
                for i in 0..300 {
                    raw.push_str(&format!("X-Extra-{i}: value\r\n"));
                }
                raw.push_str("Content-Length: 2\r\n\r\n{}");
                let _ = socket.write_all(raw.as_bytes()).await;
            }
        });

        let client = reqwest::Client::builder()
            .http1_max_headers(256)
            .build()
            .unwrap();
        let url = format!("http://{addr}/eureka/apps");
        let res = client.get(&url).send().await;
        assert!(res.is_err(), "超出 http1_max_headers 上限的响应必须被拒绝");
    }
}
