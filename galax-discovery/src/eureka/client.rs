use super::model::{
    EurekaFetchError, EurekaResponseRoot, FetchAppsResult, InstanceFingerprint, metadata_signature,
};
use crate::client::{DiscoveryClient, InstanceSnapshot};
use crate::hub::WatchHub;
use crate::{DiscoveryError, DiscoveryResult, ServiceInstance};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// 全局 Eureka HTTP 客户端初始化错误。
#[derive(Debug, Clone, Error)]
#[error("构建全局 Eureka HTTP 客户端失败: {details}")]
struct EurekaHttpClientError {
    details: String,
}

/// 全局复用的异步 HTTP 客户端，充分利用连接池、Keep-Alive 与本地 DNS 缓存。
fn shared_eureka_client() -> std::result::Result<&'static reqwest::Client, EurekaHttpClientError> {
    static CLIENT: OnceLock<std::result::Result<reqwest::Client, EurekaHttpClientError>> =
        OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .map_err(|error| EurekaHttpClientError {
                    details: format!("{error:#}"),
                })
        })
        .as_ref()
        .map_err(EurekaHttpClientError::clone)
}

/// Eureka 服务发现客户端实现。
pub struct EurekaDiscoveryClient {
    id: String,
    pub(crate) instances_cache: Arc<ArcSwap<HashMap<String, Vec<ServiceInstance>>>>,
    hub: Arc<WatchHub>,
    shutdown_token: CancellationToken,
    task_handle: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for EurekaDiscoveryClient {
    fn drop(&mut self) {
        self.shutdown_token.cancel();
        if let Some(handle) = self.task_handle.lock().take() {
            handle.abort();
        }
    }
}

/// EurekaDiscoveryClient 构造参数。
pub struct EurekaDiscoveryParams {
    pub id: String,
    pub service_urls: Vec<String>,
    pub refresh_interval_secs: u64,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl EurekaDiscoveryClient {
    pub async fn new(params: EurekaDiscoveryParams) -> DiscoveryResult<Self> {
        let EurekaDiscoveryParams {
            id,
            service_urls,
            refresh_interval_secs,
            username,
            password,
        } = params;
        let instances_cache = Arc::new(ArcSwap::from_pointee(HashMap::new()));
        let hub = Arc::new(WatchHub::new());
        let shutdown_token = CancellationToken::new();
        let active_url_index = Arc::new(AtomicUsize::new(0));

        let formatted_urls: Vec<String> = service_urls
            .iter()
            .map(|u| format!("{}/apps", u.trim_end_matches('/')))
            .collect();

        let client = shared_eureka_client()
            .map_err(|error| DiscoveryError::OperationFailed {
                source_id: id.clone(),
                operation: "初始化 Eureka HTTP 客户端".to_string(),
                details: error.to_string(),
            })?
            .clone();
        let mut initial_hashcode: Option<String> = None;

        if let Ok((hash, map)) = Self::fetch_eureka_apps(
            &client,
            &formatted_urls,
            &username,
            &password,
            &active_url_index,
        )
        .await
        {
            log::info!(
                "Eureka 源 [id={}] 初始拉取成功,获取到 {} 个服务,hashcode: {:?}",
                id,
                map.len(),
                hash
            );
            initial_hashcode = hash;
            instances_cache.store(Arc::new(map));
        } else {
            log::warn!(
                "Eureka 源 [id={}] 初始拉取失败{}",
                id,
                if refresh_interval_secs > 0 {
                    ",后台任务将按间隔重试"
                } else {
                    "(refresh_interval=0 不轮询,实例表保持为空)"
                }
            );
        }

        let handle = if refresh_interval_secs > 0 {
            let task_cache = instances_cache.clone();
            let task_hub = hub.clone();
            let task_urls = formatted_urls.clone();
            let task_user = username.clone();
            let task_pass = password.clone();
            let task_id = id.clone();
            let task_active_index = active_url_index.clone();
            let task_shutdown = shutdown_token.clone();
            let task_client = client.clone();

            let interval = Duration::from_secs(refresh_interval_secs);
            Some(tokio::spawn(async move {
                let mut last_hashcode = initial_hashcode;
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep(interval) => {}
                        _ = task_shutdown.cancelled() => {
                            log::debug!("Eureka 源 [id={}] 收到停机信号，后台轮询退出", task_id);
                            break;
                        }
                    }
                    let fetch_res = tokio::select! {
                        res = Self::fetch_eureka_apps(
                            &task_client,
                            &task_urls,
                            &task_user,
                            &task_pass,
                            &task_active_index,
                        ) => res,
                        _ = task_shutdown.cancelled() => {
                            log::debug!("Eureka 源 [id={}] 收到停机信号，中断在途拉取", task_id);
                            break;
                        }
                    };
                    match fetch_res {
                        Ok((new_hash, new_map)) => {
                            if new_hash.is_some() && new_hash == last_hashcode {
                                continue;
                            }
                            last_hashcode = new_hash;

                            let old_map = task_cache.load_full();
                            let active_services = task_hub.active_services();

                            let mut pending = Vec::new();
                            let mut any_changed = false;
                            for svc_name in active_services {
                                let empty_vec = Vec::new();
                                let old_insts = old_map.get(&svc_name).unwrap_or(&empty_vec);
                                let new_insts = new_map.get(&svc_name).unwrap_or(&empty_vec);

                                let old_fingerprints: HashSet<InstanceFingerprint> = old_insts
                                    .iter()
                                    .map(|i| {
                                        (
                                            i.instance_id.as_str(),
                                            i.ip.as_str(),
                                            i.port,
                                            i.weight,
                                            metadata_signature(&i.metadata),
                                        )
                                    })
                                    .collect();
                                let new_fingerprints: HashSet<InstanceFingerprint> = new_insts
                                    .iter()
                                    .map(|i| {
                                        (
                                            i.instance_id.as_str(),
                                            i.ip.as_str(),
                                            i.port,
                                            i.weight,
                                            metadata_signature(&i.metadata),
                                        )
                                    })
                                    .collect();

                                if old_fingerprints != new_fingerprints {
                                    any_changed = true;
                                    let snapshot: InstanceSnapshot = new_insts
                                        .iter()
                                        .cloned()
                                        .map(Arc::new)
                                        .collect::<Vec<_>>()
                                        .into();
                                    pending.push((svc_name, snapshot));
                                }
                            }
                            let new_services_count = new_map.len();
                            task_cache.store(Arc::new(new_map));

                            if !any_changed {
                                continue;
                            }

                            log::debug!(
                                "Eureka 源 [id={}] 实例刷新完成,旧服务数: {}, 新服务数: {}",
                                task_id,
                                old_map.len(),
                                new_services_count
                            );

                            for (svc_name, snapshot) in pending {
                                task_hub.publish(&svc_name, snapshot);
                            }
                        }
                        Err(e) => {
                            log::warn!("Eureka 源 [id={}] 后台周期拉取失败: {:?}", task_id, e);
                        }
                    }
                }
            }))
        } else {
            None
        };

        Ok(Self {
            id,
            instances_cache,
            hub,
            shutdown_token,
            task_handle: Mutex::new(handle),
        })
    }

    async fn fetch_eureka_apps(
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

#[async_trait]
impl DiscoveryClient for EurekaDiscoveryClient {
    fn client_name(&self) -> &str {
        "Eureka"
    }

    fn client_id(&self) -> &str {
        &self.id
    }

    async fn dispose(&self) -> DiscoveryResult<()> {
        self.shutdown_token.cancel();
        self.hub.clear();
        let mut handle = self.task_handle.lock();
        if let Some(h) = handle.take() {
            h.abort();
        }
        Ok(())
    }

    async fn get_instances(&self, service_name: &str) -> DiscoveryResult<Vec<ServiceInstance>> {
        let cache = self.instances_cache.load();
        let lower = service_name.to_lowercase();
        Ok(cache.get(&lower).cloned().unwrap_or_default())
    }

    async fn get_services(&self) -> DiscoveryResult<Vec<String>> {
        let cache = self.instances_cache.load();
        Ok(cache.keys().cloned().collect())
    }

    async fn watch_service(
        &self,
        service_name: &str,
    ) -> DiscoveryResult<watch::Receiver<InstanceSnapshot>> {
        let lower = service_name.to_lowercase();
        let initial: InstanceSnapshot = self
            .instances_cache
            .load()
            .get(&lower)
            .map(|insts| {
                insts
                    .iter()
                    .cloned()
                    .map(Arc::new)
                    .collect::<Vec<_>>()
                    .into()
            })
            .unwrap_or_default();
        Ok(self.hub.watch(&lower, initial))
    }

    async fn unwatch_service(&self, service_name: &str) -> DiscoveryResult<()> {
        self.hub.unwatch(&service_name.to_lowercase());
        Ok(())
    }
}
