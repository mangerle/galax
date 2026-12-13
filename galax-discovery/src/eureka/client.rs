use super::model::{FetchAppsResult, InstanceFingerprint, metadata_signature};
use crate::client::{DiscoveryClient, InstanceSnapshot};
use crate::hub::{WatchHub, into_snapshot_map, to_snapshot};
use crate::{DiscoveryError, DiscoveryResult, ServiceInstance};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
pub(crate) use super::fetch::parse_eureka_json;

/// 全局 Eureka HTTP 客户端初始化错误。
#[derive(Debug, Clone, Error)]
#[error("构建全局 Eureka HTTP 客户端失败: {details}")]
struct EurekaHttpClientError {
    details: String,
}

/// Eureka 客户端 HTTP/1 最大响应头数量上限，防范畸形超大响应头攻击。
const MAX_EUREKA_HTTP1_HEADERS: usize = 256;

/// 全局复用的异步 HTTP 客户端，充分利用连接池、Keep-Alive 与本地 DNS 缓存。
fn shared_eureka_client() -> std::result::Result<&'static reqwest::Client, EurekaHttpClientError> {
    static CLIENT: OnceLock<std::result::Result<reqwest::Client, EurekaHttpClientError>> =
        OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .http1_max_headers(MAX_EUREKA_HTTP1_HEADERS)
                .build()
                .map_err(|error| EurekaHttpClientError {
                    details: format!("{error:#}"),
                })
        })
        .as_ref()
        .map_err(EurekaHttpClientError::clone)
}

/// Eureka 服务发现客户端实现（内部直存不可变 `InstanceSnapshot`，消除订阅/发布深拷贝）。
pub struct EurekaDiscoveryClient {
    id: String,
    pub(crate) instances_cache: Arc<ArcSwap<HashMap<String, InstanceSnapshot>>>,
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

/// 构建 Eureka 拉取运行时上下文。
fn build_eureka_runtime(
    id: String,
    service_urls: Vec<String>,
    username: Option<String>,
    password: Option<String>,
) -> DiscoveryResult<EurekaRuntime> {
    let formatted_urls = service_urls
        .iter()
        .map(|url| format!("{}/apps", url.trim_end_matches('/')))
        .collect();
    let client = shared_eureka_client()
        .map_err(|error| DiscoveryError::OperationFailed {
            source_id: id.clone(),
            operation: "初始化 Eureka HTTP 客户端".to_string(),
            details: error.to_string(),
        })?
        .clone();
    Ok(EurekaRuntime {
        id,
        client,
        formatted_urls,
        username,
        password,
        active_url_index: Arc::new(AtomicUsize::new(0)),
    })
}

/// 执行首次拉取，并在成功时安装初始实例快照。
async fn initialize_eureka_cache(
    runtime: &EurekaRuntime,
    cache: &ArcSwap<HashMap<String, InstanceSnapshot>>,
    refresh_interval_secs: u64,
) -> Option<String> {
    match runtime.fetch().await {
        Ok((hashcode, instances)) => {
            log::info!(
                "Eureka 源 [id={}] 初始拉取成功,获取到 {} 个服务,hashcode: {:?}",
                runtime.id,
                instances.len(),
                hashcode
            );
            cache.store(Arc::new(into_snapshot_map(instances)));
            hashcode
        }
        Err(error) => {
            log::warn!(
                "Eureka 源 [id={}] 初始拉取失败: {:?}{}",
                runtime.id,
                error,
                if refresh_interval_secs > 0 {
                    ",后台任务将按间隔重试"
                } else {
                    "(refresh_interval=0 不轮询,实例表保持为空)"
                }
            );
            None
        }
    }
}

impl EurekaRuntime {
    async fn fetch(&self) -> FetchAppsResult {
        EurekaDiscoveryClient::fetch_eureka_apps(
            &self.client,
            &self.formatted_urls,
            &self.username,
            &self.password,
            &self.active_url_index,
        )
        .await
    }
}

fn spawn_polling_task(params: EurekaPollTaskParams) -> JoinHandle<()> {
    tokio::spawn(run_polling_task(params))
}

async fn run_polling_task(params: EurekaPollTaskParams) {
    let EurekaPollTaskParams {
        runtime,
        cache,
        hub,
        shutdown,
        initial_hashcode,
        interval,
    } = params;
    let mut last_hashcode = initial_hashcode;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = shutdown.cancelled() => {
                log::debug!("Eureka 源 [id={}] 收到停机信号，后台轮询退出", runtime.id);
                break;
            }
        }
        let fetch_res = tokio::select! {
            result = runtime.fetch() => result,
            _ = shutdown.cancelled() => {
                log::debug!("Eureka 源 [id={}] 收到停机信号，中断在途拉取", runtime.id);
                break;
            }
        };
        let Ok((new_hashcode, new_map)) = fetch_res else {
            log::warn!("Eureka 源 [id={}] 后台周期拉取失败", runtime.id);
            continue;
        };
        if new_hashcode.is_some() && new_hashcode == last_hashcode {
            continue;
        }
        last_hashcode = new_hashcode;

        let old_map = cache.load_full();
        let active_services = hub.active_services();
        let Some((new_snapshot_map, pending)) =
            refresh_snapshot_map(&old_map, new_map, &active_services)
        else {
            continue;
        };
        cache.store(Arc::new(new_snapshot_map));
        if pending.is_empty() {
            continue;
        }
        log::debug!(
            "Eureka 源 [id={}] 实例刷新完成,旧服务数: {}, 新服务数: {}",
            runtime.id,
            old_map.len(),
            cache.load().len()
        );
        for (service_name, snapshot) in pending {
            hub.publish(&service_name, snapshot);
        }
    }
}

type RefreshedSnapshots = (
    HashMap<String, InstanceSnapshot>,
    Vec<(String, InstanceSnapshot)>,
);

/// 增量重建快照表：仅对实例集合实际发生变化的服务生成新 [`InstanceSnapshot`]，
/// 未变化的服务直接复用旧快照 `Arc`，无全局变更时直接返回 `None` 避免无效写回。
fn refresh_snapshot_map(
    old_map: &HashMap<String, InstanceSnapshot>,
    new_raw: HashMap<String, Vec<ServiceInstance>>,
    active_services: &[String],
) -> Option<RefreshedSnapshots> {
    let mut map_changed = old_map.len() != new_raw.len();
    let mut new_snapshot_map = HashMap::with_capacity(new_raw.len());
    for (svc, raw_instances) in new_raw {
        if let Some(old_snap) = old_map.get(&svc)
            && snapshot_matches_raw(old_snap, &raw_instances)
        {
            new_snapshot_map.insert(svc, old_snap.clone());
        } else {
            map_changed = true;
            new_snapshot_map.insert(svc, to_snapshot(raw_instances));
        }
    }
    if !map_changed {
        return None;
    }

    let mut pending = Vec::new();
    for service_name in active_services {
        let old_instances = old_map
            .get(service_name)
            .map(|s| s.as_ref())
            .unwrap_or_default();
        let new_snapshot = new_snapshot_map.get(service_name);
        let new_instances = new_snapshot.map(|s| s.as_ref()).unwrap_or_default();
        if instances_equivalent(old_instances, new_instances) {
            continue;
        }
        let snapshot = new_snapshot.cloned().unwrap_or_else(|| Arc::from([]));
        pending.push((service_name.clone(), snapshot));
    }
    Some((new_snapshot_map, pending))
}

fn snapshot_matches_raw(old: &[Arc<ServiceInstance>], new_raw: &[ServiceInstance]) -> bool {
    if old.len() != new_raw.len() {
        return false;
    }
    if old.iter().zip(new_raw.iter()).all(|(a, b)| a.as_ref() == b) {
        return true;
    }
    let old_fp: HashSet<InstanceFingerprint<'_>> = old
        .iter()
        .map(|inst| {
            (
                inst.instance_id.as_str(),
                inst.ip.as_str(),
                inst.port,
                inst.weight,
                metadata_signature(&inst.metadata),
            )
        })
        .collect();
    let new_fp: HashSet<InstanceFingerprint<'_>> = new_raw
        .iter()
        .map(|inst| {
            (
                inst.instance_id.as_str(),
                inst.ip.as_str(),
                inst.port,
                inst.weight,
                metadata_signature(&inst.metadata),
            )
        })
        .collect();
    old_fp == new_fp
}

fn instances_equivalent(
    old: &[Arc<ServiceInstance>],
    new_instances: &[Arc<ServiceInstance>],
) -> bool {
    if old.len() != new_instances.len() {
        return false;
    }
    if old.iter().zip(new_instances.iter()).all(|(a, b)| a == b) {
        return true;
    }
    instance_fingerprints(old) == instance_fingerprints(new_instances)
}

fn instance_fingerprints(instances: &[Arc<ServiceInstance>]) -> HashSet<InstanceFingerprint<'_>> {
    instances
        .iter()
        .map(|instance| {
            (
                instance.instance_id.as_str(),
                instance.ip.as_str(),
                instance.port,
                instance.weight,
                metadata_signature(&instance.metadata),
            )
        })
        .collect()
}

struct EurekaRuntime {
    id: String,
    client: reqwest::Client,
    formatted_urls: Vec<String>,
    username: Option<String>,
    password: Option<String>,
    active_url_index: Arc<AtomicUsize>,
}

struct EurekaPollTaskParams {
    runtime: Arc<EurekaRuntime>,
    cache: Arc<ArcSwap<HashMap<String, InstanceSnapshot>>>,
    hub: Arc<WatchHub>,
    shutdown: CancellationToken,
    initial_hashcode: Option<String>,
    interval: Duration,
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
        let runtime = Arc::new(build_eureka_runtime(
            id.clone(),
            service_urls,
            username,
            password,
        )?);

        let initial_hashcode =
            initialize_eureka_cache(runtime.as_ref(), &instances_cache, refresh_interval_secs)
                .await;

        let handle = (refresh_interval_secs > 0).then(|| {
            spawn_polling_task(EurekaPollTaskParams {
                runtime,
                cache: instances_cache.clone(),
                hub: hub.clone(),
                shutdown: shutdown_token.clone(),
                initial_hashcode,
                interval: Duration::from_secs(refresh_interval_secs),
            })
        });

        Ok(Self {
            id,
            instances_cache,
            hub,
            shutdown_token,
            task_handle: Mutex::new(handle),
        })
    }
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
        Ok(cache
            .get(&lower)
            .map(|snap| snap.iter().map(|inst| (**inst).clone()).collect())
            .unwrap_or_default())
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
        let initial = self
            .instances_cache
            .load()
            .get(&lower)
            .cloned()
            .unwrap_or_else(|| Arc::from([]));
        Ok(self.hub.watch(&lower, initial))
    }

    async fn unwatch_service(&self, service_name: &str) -> DiscoveryResult<()> {
        self.hub.unwatch(&service_name.to_lowercase());
        Ok(())
    }
}
