//! 通用配置轮询驱动。
//!
//! 轮询型后端只需实现 [`RevisionedBackend::poll_revision`] 提供低成本版本探测，
//! 调度周期、抖动、失败退避、取消与快照广播全部收敛在 [`PollingSource`]。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::startup::PollPolicyConfig;
use crate::store::contracts::{ConfigBackend, ConfigStoreResult, Jitter, RetryBackoff};

use super::{ChangeEmitter, ChangeSubscription, ConfigChangeSource};

/// 支持低成本版本探测的配置后端能力。
#[async_trait]
pub trait RevisionedBackend: ConfigBackend {
    /// 返回当前配置修订号；`None` 表示版本未知，需要每轮重新加载配置。
    async fn poll_revision(&self) -> ConfigStoreResult<Option<u64>>;
}

/// 轮询调度策略。
#[derive(Debug, Clone, Copy)]
pub struct PollPolicy {
    /// 正常轮询间隔。
    pub interval: Duration,
    /// 随机抖动上限（毫秒），用于错开多实例同时轮询。
    pub jitter_max_ms: u64,
}

impl Default for PollPolicy {
    fn default() -> Self {
        Self {
            interval: Duration::from_millis(1000),
            jitter_max_ms: 200,
        }
    }
}

impl From<&PollPolicyConfig> for PollPolicy {
    fn from(config: &PollPolicyConfig) -> Self {
        Self {
            interval: Duration::from_millis(config.interval_ms),
            jitter_max_ms: config.jitter_ms,
        }
    }
}

/// 通用轮询变更源。
pub struct PollingSource<B: RevisionedBackend> {
    backend: Arc<B>,
    policy: PollPolicy,
}

impl<B: RevisionedBackend + 'static> PollingSource<B> {
    /// 构造轮询源。
    pub fn new(backend: Arc<B>, policy: PollPolicy) -> Self {
        Self { backend, policy }
    }
}

#[async_trait]
impl<B: RevisionedBackend + 'static> ConfigChangeSource for PollingSource<B> {
    async fn start(&self, emitter: ChangeEmitter) -> ConfigStoreResult<ChangeSubscription> {
        // 在 CachedConfigStore 首次加载之前建立基线，避免启动窗口漏变更。
        let initial_revision = match self.backend.poll_revision().await {
            Ok(revision) => revision,
            Err(error) => {
                log::warn!("配置轮询初始基线探测失败，首轮将重新建立基线并拉取配置: {error}");
                None
            }
        };
        let backend = Arc::clone(&self.backend);
        let policy = self.policy;
        let shutdown = CancellationToken::new();
        let task_shutdown = shutdown.clone();
        let task = tokio::spawn(async move {
            let mut last_revision = initial_revision;
            let mut jitter = Jitter::from_entropy();
            let retry_min = policy.interval.max(Duration::from_secs(1));
            let retry_max = Duration::from_secs(30).max(retry_min);
            let mut backoff = RetryBackoff::new(retry_min, retry_max, 0);
            let mut use_backoff = false;

            loop {
                let delay = if use_backoff {
                    backoff.next_delay()
                } else {
                    policy.interval + Duration::from_millis(jitter.next_ms(policy.jitter_max_ms))
                };
                if !sleep_or_shutdown(&task_shutdown, delay).await {
                    log::info!("配置轮询任务收到停机信号，退出");
                    break;
                }
                let revision = match backend.poll_revision().await {
                    Ok(revision) => revision,
                    Err(error) => {
                        log::warn!("配置轮询探测版本失败，保留旧基线并退避重试: {error}");
                        use_backoff = true;
                        continue;
                    }
                };
                let changed = match revision {
                    Some(revision) => last_revision != Some(revision),
                    None => true,
                };
                if !changed {
                    use_backoff = false;
                    backoff.reset();
                    continue;
                }
                let snapshot = match backend.load_config().await {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        log::warn!(
                            "配置轮询发现变更但拉取最新配置失败，保留旧基线并退避重试: {error}"
                        );
                        use_backoff = true;
                        continue;
                    }
                };
                // 以实际加载快照携带的后端修订号作为下一次比对基线，避免并发写入时
                // 用旧探测版本号跳过尚未拉取到的新内容。
                last_revision = match revision {
                    Some(_) => Some(snapshot.revision),
                    None => None,
                };
                use_backoff = false;
                backoff.reset();
                emitter.emit_versioned(snapshot);
            }
        });
        Ok(ChangeSubscription::new("配置轮询", shutdown, task))
    }
}

async fn sleep_or_shutdown(token: &CancellationToken, duration: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => true,
        _ = token.cancelled() => false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::store::contracts::{
        ConfigChange, ConfigModify, ConfigRevision, ConfigStoreResult, VersionedConfig,
    };
    use galax_model::DynamicConfig;

    #[derive(Default)]
    struct FakeBackend {
        revision: AtomicU64,
        loads: AtomicU64,
        fail_polls_remaining: AtomicU64,
        fail_loads_remaining: AtomicU64,
    }

    impl FakeBackend {
        fn fail_next_poll(&self) {
            self.fail_polls_remaining.store(1, Ordering::Release);
        }

        fn fail_next_load(&self) {
            self.fail_loads_remaining.store(1, Ordering::Release);
        }

        fn consume_failure(counter: &AtomicU64) -> bool {
            counter
                .try_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
        }
    }

    #[async_trait]
    impl ConfigBackend for FakeBackend {
        async fn load_config(&self) -> ConfigStoreResult<VersionedConfig> {
            if Self::consume_failure(&self.fail_loads_remaining) {
                return Err(crate::StoreError::Backend(
                    "测试注入的轮询配置加载失败".to_string(),
                ));
            }
            self.loads.fetch_add(1, Ordering::SeqCst);
            let revision = self.revision.load(Ordering::Acquire);
            Ok(VersionedConfig::new(DynamicConfig::default(), revision))
        }

        async fn modify_all(
            &self,
            _modify: ConfigModify<'_>,
        ) -> ConfigStoreResult<VersionedConfig> {
            let revision = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
            Ok(VersionedConfig::new(DynamicConfig::default(), revision))
        }
    }

    #[async_trait]
    impl RevisionedBackend for FakeBackend {
        async fn poll_revision(&self) -> ConfigStoreResult<Option<ConfigRevision>> {
            if Self::consume_failure(&self.fail_polls_remaining) {
                return Err(crate::StoreError::Backend(
                    "测试注入的版本探测失败".to_string(),
                ));
            }
            Ok(Some(self.revision.load(Ordering::Acquire)))
        }
    }

    #[test]
    fn poll_policy_from_config_uses_configured_interval_and_jitter() {
        let config = PollPolicyConfig {
            interval_ms: 2500,
            jitter_ms: 50,
        };
        let policy = PollPolicy::from(&config);
        assert_eq!(policy.interval, Duration::from_millis(2500));
        assert_eq!(policy.jitter_max_ms, 50);
    }

    async fn settle_poll_task() {
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn polling_source_emits_only_on_revision_change_and_stops_on_shutdown() {
        let backend = Arc::new(FakeBackend::default());
        let source = PollingSource::new(
            backend.clone(),
            PollPolicy {
                interval: Duration::from_millis(10),
                jitter_max_ms: 0,
            },
        );
        let emitter = ChangeEmitter::new();
        let mut rx = emitter.subscribe();
        let subscription = source.start(emitter).await.expect("启动轮询源应成功");
        settle_poll_task().await;
        assert!(rx.try_recv().is_err(), "版本未变化时不应广播初始事件");

        backend.revision.store(1, Ordering::Release);
        tokio::time::advance(Duration::from_millis(9)).await;
        settle_poll_task().await;
        assert!(rx.try_recv().is_err(), "未到轮询间隔不应拉取配置并广播");
        assert_eq!(backend.loads.load(Ordering::SeqCst), 0);

        tokio::time::advance(Duration::from_millis(1)).await;
        settle_poll_task().await;
        let change = rx.try_recv().expect("到达轮询间隔后应收到变更事件");
        match change {
            ConfigChange::Snapshot { revision, .. } => {
                assert_eq!(revision, 1, "广播快照应携带实际加载到的后端修订号");
            }
            ConfigChange::Invalidated => panic!("轮询源不应广播失效事件"),
        }
        assert_eq!(backend.loads.load(Ordering::SeqCst), 1);

        tokio::time::advance(Duration::from_millis(10)).await;
        settle_poll_task().await;
        assert!(rx.try_recv().is_err(), "同一版本不应重复拉取配置并广播");
        assert_eq!(backend.loads.load(Ordering::SeqCst), 1);

        subscription.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn polling_source_backs_off_then_recovers_from_probe_and_load_failures() {
        let backend = Arc::new(FakeBackend::default());
        let source = PollingSource::new(
            backend.clone(),
            PollPolicy {
                interval: Duration::from_millis(10),
                jitter_max_ms: 0,
            },
        );
        let emitter = ChangeEmitter::new();
        let mut rx = emitter.subscribe();
        let subscription = source.start(emitter).await.expect("启动轮询源应成功");
        settle_poll_task().await;

        // 版本探测失败应进入退避，不提前拉取或广播配置。
        backend.fail_next_poll();
        backend.revision.store(1, Ordering::Release);
        tokio::time::advance(Duration::from_millis(10)).await;
        settle_poll_task().await;
        assert!(rx.try_recv().is_err());
        assert_eq!(backend.loads.load(Ordering::SeqCst), 0);

        // 退避 1s 后重新探测成功并拉取快照。
        tokio::time::advance(Duration::from_secs(1)).await;
        settle_poll_task().await;
        let change = rx.try_recv().expect("退避结束后应拉取并广播快照");
        match change {
            ConfigChange::Snapshot { revision, .. } => assert_eq!(revision, 1),
            ConfigChange::Invalidated => panic!("轮询源不应广播失效事件"),
        }

        // 发现新版本但加载失败应保留旧基线并退避重试。
        backend.fail_next_load();
        backend.revision.store(2, Ordering::Release);
        tokio::time::advance(Duration::from_millis(10)).await;
        settle_poll_task().await;
        assert!(rx.try_recv().is_err(), "加载失败时不得广播快照");
        assert_eq!(backend.loads.load(Ordering::SeqCst), 1);

        tokio::time::advance(Duration::from_secs(1)).await;
        settle_poll_task().await;
        let change = rx.try_recv().expect("退避结束后应重新拉取并广播快照");
        match change {
            ConfigChange::Snapshot { revision, .. } => assert_eq!(revision, 2),
            ConfigChange::Invalidated => panic!("轮询源不应广播失效事件"),
        }
        assert_eq!(backend.loads.load(Ordering::SeqCst), 2);

        subscription.shutdown().await;
    }
}
