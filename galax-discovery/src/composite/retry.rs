use super::spawn_watch_forwarder_task;
use super::subscription::ServiceWatchEntry;
use crate::client::DiscoveryClient;
use crate::metrics::DiscoveryMetrics;
use arc_swap::ArcSwap;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// 单次向子发现源拉取实例/服务列表的超时时间。
pub(crate) const INSTANCE_FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const INITIAL_RETRY_BASE_DELAY: Duration = Duration::from_millis(500);
const INITIAL_RETRY_MAX_DELAY: Duration = Duration::from_secs(30);
const INITIAL_RETRY_MAX_ATTEMPTS: usize = 60;

/// 首拉重试任务上下文参数。
pub(crate) struct InitialFetchRetryParams {
    pub metrics: Arc<DiscoveryMetrics>,
    pub client: Arc<dyn DiscoveryClient>,
    pub clients_ref: Arc<ArcSwap<Vec<Arc<dyn DiscoveryClient>>>>,
    pub service_name: String,
    pub entry: Arc<ServiceWatchEntry>,
    pub cancelled: Arc<AtomicBool>,
    pub shutdown_token: CancellationToken,
}

/// 校验子发现源实例是否仍在复合客户端的当前活跃列表中（按 client_id + Arc 指针身份判定）。
pub(crate) fn is_client_current(
    clients_ref: &ArcSwap<Vec<Arc<dyn DiscoveryClient>>>,
    client: &Arc<dyn DiscoveryClient>,
) -> bool {
    let cid = client.client_id();
    clients_ref
        .load()
        .iter()
        .any(|c| c.client_id() == cid && Arc::ptr_eq(c, client))
}

/// 在订阅初始拉取失败时于后台执行指数退避补拉，并将结果并入对应服务的聚合 watch。
pub(crate) fn spawn_initial_fetch_retry(
    retry_tasks: &Mutex<JoinSet<()>>,
    params: InitialFetchRetryParams,
) {
    let InitialFetchRetryParams {
        metrics,
        client,
        clients_ref,
        service_name,
        entry,
        cancelled,
        shutdown_token,
    } = params;
    let client_id = client.client_id().to_string();
    let client_name = client.client_name().to_string();

    let mut tasks = retry_tasks.lock();
    while tasks.try_join_next().is_some() {}
    tasks.spawn(async move {
        let mut delay = INITIAL_RETRY_BASE_DELAY;
        for attempt in 1..=INITIAL_RETRY_MAX_ATTEMPTS {
            if cancelled.load(Ordering::Acquire) || shutdown_token.is_cancelled() {
                return;
            }
            tokio::select! {
                _ = shutdown_token.cancelled() => return,
                _ = tokio::time::sleep(delay) => {}
            }
            if cancelled.load(Ordering::Acquire) || !is_client_current(&clients_ref, &client) {
                log::debug!(
                    "复合服务发现首拉重试中止: 源 [id={}] 服务 [{}] 已被移除或替换",
                    client_id,
                    service_name
                );
                return;
            }
            match tokio::time::timeout(INSTANCE_FETCH_TIMEOUT, client.watch_service(&service_name))
                .await
            {
                Ok(Ok(mut rx)) => {
                    if cancelled.load(Ordering::Acquire)
                        || !is_client_current(&clients_ref, &client)
                    {
                        return;
                    }
                    let snapshot = rx.borrow_and_update().clone();
                    let len = snapshot.len();
                    entry.cache.lock().insert(client_id.clone(), snapshot);
                    entry.publish();
                    let handle = spawn_watch_forwarder_task(
                        client.clone(),
                        clients_ref.clone(),
                        shutdown_token.clone(),
                        &service_name,
                        entry.clone(),
                        rx,
                        metrics.clone(),
                    );
                    entry.forwarders.lock().push((client_id.clone(), handle));
                    log::info!(
                        "复合服务发现首拉重试成功并已恢复 watch 订阅: 源 {} [id={}] 服务 [{}] 实例数={} (第 {} 次尝试)",
                        client_name,
                        client_id,
                        service_name,
                        len,
                        attempt
                    );
                    return;
                }
                Ok(Err(e)) => {
                    log::debug!(
                        "复合服务发现首拉重试失败: 源 {} [id={}] 服务 [{}] 第 {} 次尝试: {:?}",
                        client_name,
                        client_id,
                        service_name,
                        attempt,
                        e
                    );
                }
                Err(_) => {
                    log::debug!(
                        "复合服务发现首拉重试超时: 源 {} [id={}] 服务 [{}] 第 {} 次尝试",
                        client_name,
                        client_id,
                        service_name,
                        attempt
                    );
                }
            }
            delay = (delay * 2).min(INITIAL_RETRY_MAX_DELAY);
        }
        log::warn!(
            "复合服务发现首拉重试耗尽 ({} 次), 放弃源 {} [id={}] 服务 [{}]",
            INITIAL_RETRY_MAX_ATTEMPTS,
            client_name,
            client_id,
            service_name
        );
    });
}
