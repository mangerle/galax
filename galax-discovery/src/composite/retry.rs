use super::subscription::ServiceSubscription;
use crate::client::{DiscoveryClient, InstanceSnapshot};
use arc_swap::ArcSwap;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// 单源实例拉取超时:防止慢/挂死的子客户端阻塞 `get_instances` 与 `subscribe` 初始拉取。
pub(crate) const INSTANCE_FETCH_TIMEOUT: Duration = Duration::from_secs(1);

/// 首拉失败/超时后的后台重试上限:任务至多存活数秒,不随源持续不可用而无限重试。
pub(crate) const INITIAL_FETCH_MAX_RETRIES: usize = 4;

/// 首次拉取失败/超时的源:在 `JoinSet` 中受控有界重试,直到成功、达到上限或收到停机信号。
pub(crate) struct InitialFetchRetryParams {
    pub(crate) client: Arc<dyn DiscoveryClient>,
    pub(crate) clients_ref: Arc<ArcSwap<Vec<Arc<dyn DiscoveryClient>>>>,
    pub(crate) service_name: String,
    pub(crate) sub: Arc<ServiceSubscription>,
    pub(crate) cancelled: Arc<AtomicBool>,
    pub(crate) shutdown_token: CancellationToken,
}

pub(crate) fn spawn_initial_fetch_retry(
    retry_tasks: &Mutex<JoinSet<()>>,
    params: InitialFetchRetryParams,
) {
    let InitialFetchRetryParams {
        client,
        clients_ref,
        service_name,
        sub,
        cancelled,
        shutdown_token,
    } = params;

    let mut set = retry_tasks.lock();
    while set.try_join_next().is_some() {}
    set.spawn(async move {
        let cid = client.client_id().to_string();
        let mut delay = Duration::from_millis(500);
        for attempt in 1..=INITIAL_FETCH_MAX_RETRIES {
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = shutdown_token.cancelled() => return,
            }
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            match tokio::time::timeout(INSTANCE_FETCH_TIMEOUT, client.get_instances(&service_name))
                .await
            {
                Ok(Ok(insts)) => {
                    let snapshot: InstanceSnapshot = insts
                        .into_iter()
                        .map(Arc::new)
                        .collect::<Vec<_>>()
                        .into();
                    {
                        let mut cache = sub.cache.lock();
                        let order = sub.order.lock();
                        if !order.contains(&cid) {
                            return;
                        }
                        let still_current = clients_ref
                            .load_full()
                            .iter()
                            .any(|c| c.client_id() == cid && Arc::ptr_eq(c, &client));
                        if !still_current {
                            return;
                        }
                        cache.insert(cid.clone(), snapshot);
                    }
                    log::info!(
                        "服务发现客户端 [id={}] 首次拉取重试成功(第 {} 次),服务 [{}] 实例已补齐",
                        cid,
                        attempt,
                        service_name
                    );
                    (sub.callback)(sub.merge_cache());
                    return;
                }
                _ => {
                    log::warn!(
                        "服务发现客户端 [id={}] 首次拉取第 {} 次重试仍失败,{:?} 后再次重试",
                        cid,
                        attempt,
                        delay
                    );
                    delay = (delay * 2).min(Duration::from_secs(5));
                }
            }
        }
        log::error!(
            "服务发现客户端 [id={}] 首次拉取重试 {} 次全部失败,已放弃补齐;该源实例在合并结果中缺席,等待实例变更推送",
            cid,
            INITIAL_FETCH_MAX_RETRIES
        );
    });
}
