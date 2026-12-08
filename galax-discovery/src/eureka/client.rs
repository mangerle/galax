use super::model::{EurekaResponseRoot, FetchAppsResult, InstanceFingerprint, metadata_signature};
use crate::ServiceInstance;
use crate::client::{DiscoveryClient, SubscriptionToken};
use anyhow::Result;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use base64::Engine;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::task::JoinHandle;

type DiscoveryCallback = Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>;
type SubscriberList = Vec<(SubscriptionToken, DiscoveryCallback)>;

/// Eureka 服务发现客户端实现。
pub struct EurekaDiscoveryClient {
    id: String,
    pub(crate) instances_cache: Arc<ArcSwap<HashMap<String, Vec<ServiceInstance>>>>,
    subscribers: Arc<Mutex<HashMap<String, SubscriberList>>>,
    task_handle: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for EurekaDiscoveryClient {
    fn drop(&mut self) {
        if let Some(handle) = self.task_handle.lock().take() {
            handle.abort();
        }
    }
}

impl EurekaDiscoveryClient {
    pub async fn new(
        id: String,
        service_urls: Vec<String>,
        refresh_interval_secs: u64,
        username: Option<String>,
        password: Option<String>,
    ) -> Self {
        let instances_cache = Arc::new(ArcSwap::from_pointee(HashMap::new()));
        let subscribers = Arc::new(Mutex::new(HashMap::<String, SubscriberList>::new()));
        let active_url_index = Arc::new(AtomicUsize::new(0));

        let formatted_urls: Vec<String> = service_urls
            .iter()
            .map(|u| format!("{}/apps", u.trim_end_matches('/')))
            .collect();

        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .build()
            .into();

        if let Ok((hash, map)) = Self::fetch_eureka_apps(
            &agent,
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
            let task_subscribers = subscribers.clone();
            let task_urls = formatted_urls.clone();
            let task_user = username.clone();
            let task_pass = password.clone();
            let task_id = id.clone();
            let task_active_index = active_url_index.clone();
            let task_agent = agent.clone();

            let interval = Duration::from_secs(refresh_interval_secs);
            Some(tokio::spawn(async move {
                loop {
                    tokio::time::sleep(interval).await;
                    match Self::fetch_eureka_apps(
                        &task_agent,
                        &task_urls,
                        &task_user,
                        &task_pass,
                        &task_active_index,
                    )
                    .await
                    {
                        Ok((_new_hash, new_map)) => {
                            let old_map = task_cache.load_full();
                            // 1. 先轻量持锁获取订阅者回调快照，随后立即释放锁，避免在锁内执行昂贵的大表指纹计算
                            let subs_snapshot: Vec<(String, Vec<DiscoveryCallback>)> = {
                                let subs = task_subscribers.lock();
                                subs.iter()
                                    .map(|(svc, list)| {
                                        (
                                            svc.clone(),
                                            list.iter().map(|(_, cb)| cb.clone()).collect(),
                                        )
                                    })
                                    .collect()
                            };

                            // 2. 在无锁状态下进行全量实例指纹计算与变更 Diff
                            let mut pending = Vec::new();
                            let mut any_changed = false;
                            for (svc_name, callbacks) in subs_snapshot {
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
                                    let insts_to_notify: Vec<ServiceInstance> = new_insts.clone();
                                    for cb in callbacks {
                                        pending.push((cb, insts_to_notify.clone()));
                                    }
                                }
                            }
                            let notifications = pending;
                            let changed = any_changed;

                            let new_services_count = new_map.len();
                            task_cache.store(Arc::new(new_map));

                            if !changed {
                                continue;
                            }

                            log::debug!(
                                "Eureka 源 [id={}] 实例刷新完成,旧服务数: {}, 新服务数: {}",
                                task_id,
                                old_map.len(),
                                new_services_count
                            );

                            for (cb, insts) in notifications {
                                cb(insts);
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

        Self {
            id,
            instances_cache,
            subscribers,
            task_handle: Mutex::new(handle),
        }
    }

    async fn fetch_eureka_apps(
        agent: &ureq::Agent,
        formatted_urls: &[String],
        username: &Option<String>,
        password: &Option<String>,
        active_url_index: &Arc<AtomicUsize>,
    ) -> FetchAppsResult {
        let total = formatted_urls.len();
        if total == 0 {
            return Err(anyhow::anyhow!("未配置任何 Eureka URL"));
        }
        let start_idx = active_url_index.load(Ordering::Relaxed);
        let mut last_err = anyhow::anyhow!("所有 Eureka URL 均不可达");

        for offset in 0..total {
            let idx = (start_idx + offset) % total;
            let url = &formatted_urls[idx];
            let mut req = agent.get(url).header("Accept", "application/json");
            if let (Some(u), Some(p)) = (username, password) {
                let credentials = format!("{}:{}", u, p);
                let auth_header = format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(credentials)
                );
                req = req.header("Authorization", &auth_header);
            }

            type EurekaAppsResult = (Option<String>, HashMap<String, Vec<ServiceInstance>>);
            let res = tokio::task::spawn_blocking(move || -> Result<EurekaAppsResult> {
                const MAX_EUREKA_BODY_BYTES: usize = 10 * 1024 * 1024;
                let resp = req
                    .call()
                    .map_err(|e| anyhow::anyhow!("HTTP 请求失败: {:?}", e))?;
                let mut reader = resp
                    .into_body()
                    .into_reader()
                    .take(MAX_EUREKA_BODY_BYTES as u64 + 1);
                let mut bytes = Vec::new();
                reader
                    .read_to_end(&mut bytes)
                    .map_err(|e| anyhow::anyhow!("读取 Eureka 响应失败: {:?}", e))?;
                if bytes.len() > MAX_EUREKA_BODY_BYTES {
                    anyhow::bail!(
                        "Eureka 响应体超过 {} 字节上限,已拒绝解析",
                        MAX_EUREKA_BODY_BYTES
                    );
                }
                let text = std::str::from_utf8(&bytes)
                    .map_err(|e| anyhow::anyhow!("Eureka 响应非合法 UTF-8: {e}"))?;
                parse_eureka_json(text)
            })
            .await;

            match res {
                Ok(Ok((hash, map))) => {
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
                Ok(Err(e)) => {
                    last_err = anyhow::anyhow!("请求或解析 Eureka URL [{}] 失败: {:?}", url, e);
                }
                Err(e) => {
                    last_err = anyhow::anyhow!("执行 Eureka HTTP 任务异常: {:?}", e);
                }
            }
        }
        Err(last_err)
    }
}

/// 解析 Eureka 官方 JSON 文本并转化为标准的 ServiceInstance 字典
pub(crate) fn parse_eureka_json(json_text: &str) -> FetchAppsResult {
    let root: EurekaResponseRoot = serde_json::from_str(json_text)?;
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
                active_conns: Default::default(),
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

    async fn dispose(&self) -> Result<()> {
        let mut handle = self.task_handle.lock();
        if let Some(h) = handle.take() {
            h.abort();
        }
        Ok(())
    }

    async fn get_instances(&self, service_name: &str) -> Result<Vec<ServiceInstance>> {
        let cache = self.instances_cache.load();
        let lower = service_name.to_lowercase();
        Ok(cache.get(&lower).cloned().unwrap_or_default())
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        let cache = self.instances_cache.load();
        Ok(cache.keys().cloned().collect())
    }

    async fn subscribe(
        &self,
        service_name: &str,
        callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
    ) -> Result<SubscriptionToken> {
        let token = SubscriptionToken::new();
        let lower = service_name.to_lowercase();

        let initial_insts = {
            let cache = self.instances_cache.load();
            cache.get(&lower).cloned()
        };

        {
            let mut subs = self.subscribers.lock();
            subs.entry(lower)
                .or_default()
                .push((token, callback.clone()));
        }

        if let Some(insts) = initial_insts {
            callback(insts);
        }

        Ok(token)
    }

    async fn unsubscribe(&self, service_name: &str, token: &SubscriptionToken) -> Result<()> {
        let mut subs = self.subscribers.lock();
        let lower = service_name.to_lowercase();
        if let Some(list) = subs.get_mut(&lower) {
            list.retain(|(t, _)| t != token);
            if list.is_empty() {
                subs.remove(&lower);
            }
        }
        Ok(())
    }
}
