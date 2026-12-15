use std::sync::Arc;

use tokio::sync::watch;

use super::{ConfigView, StoreError};

/// 运行期配置仓库只读视图共享句柄。
///
/// # 设计原理（Why）
/// 配置仓库在控制面启动阶段才构造完成，而节点运行态与可观测性服务需要在服务启动时等待它。
/// `watch` 通道保存唯一最新值并提供无丢失的变更唤醒，避免 `Notify` 在检查与等待之间
/// 发生唤醒丢失。本句柄对外只暴露 [`ConfigView`]，确保只读消费方无法获得写能力；
/// 控制面自身的写入仍持有完整的 `ConfigRuntime`。
#[derive(Clone)]
pub struct ConfigStoreHandle {
    tx: watch::Sender<Option<Arc<dyn ConfigView>>>,
}

impl Default for ConfigStoreHandle {
    fn default() -> Self {
        let (tx, _) = watch::channel(None);
        Self { tx }
    }
}

impl ConfigStoreHandle {
    /// 发布唯一的配置仓库只读视图。
    ///
    /// # Errors
    /// 已发布过配置仓库视图时返回冲突错误，防止多个控制面循环误覆盖共享句柄。
    pub fn install(&self, store: Arc<dyn ConfigView>) -> Result<(), StoreError> {
        let installed = self.tx.send_if_modified(|slot| {
            if slot.is_some() {
                false
            } else {
                *slot = Some(store);
                true
            }
        });
        if installed {
            Ok(())
        } else {
            Err(StoreError::Conflict(
                "配置仓库句柄已发布，拒绝重复安装".to_string(),
            ))
        }
    }

    /// 返回当前已发布的配置仓库只读视图。
    pub fn current(&self) -> Option<Arc<dyn ConfigView>> {
        self.tx.borrow().clone()
    }

    /// 等待控制面发布配置仓库只读视图。
    ///
    /// 调用方应使用 `tokio::select!` 同时监听停机令牌，避免配置初始化失败后永久等待。
    pub async fn wait(&self) -> Arc<dyn ConfigView> {
        let mut rx = self.tx.subscribe();
        loop {
            if let Some(store) = rx.borrow().clone() {
                return store;
            }
            if rx.changed().await.is_err() {
                // 句柄自身仍持有 Sender；正常生命周期内不会关闭。保持循环可避免调用方
                // 在这里产生伪成功返回值，实际关闭只发生在进程退出阶段。
                continue;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;

    use super::*;
    use crate::store::change::{ChangeEmitter, ChangeSubscription, ConfigChangeSource};
    use crate::store::{
        CachedConfigStore, ConfigBackend, ConfigStoreResult, ConfigView, VersionedConfig,
    };
    use galax_model::DynamicConfig;
    use tokio_util::sync::CancellationToken;

    struct TestConfigStore;

    #[async_trait]
    impl ConfigBackend for TestConfigStore {
        async fn load_config(&self) -> ConfigStoreResult<VersionedConfig> {
            Ok(VersionedConfig::new(DynamicConfig::default(), 0))
        }

        async fn modify_all(
            &self,
            modify: crate::store::ConfigModify<'_>,
        ) -> ConfigStoreResult<VersionedConfig> {
            let mut config = DynamicConfig::default();
            modify(&mut config).map_err(|error| StoreError::from_anyhow("测试修改", error))?;
            Ok(VersionedConfig::new(config, 1))
        }
    }

    struct TestChangeSource;

    #[async_trait]
    impl ConfigChangeSource for TestChangeSource {
        async fn start(&self, _emitter: ChangeEmitter) -> ConfigStoreResult<ChangeSubscription> {
            Ok(ChangeSubscription::new(
                "测试配置变更源",
                CancellationToken::new(),
                tokio::spawn(async {}),
            ))
        }
    }

    #[tokio::test]
    async fn config_store_handle_publishes_once_and_wakes_waiters() {
        let handle = ConfigStoreHandle::default();
        let waiter = handle.clone();
        let waiting = tokio::spawn(async move { waiter.wait().await });

        let store: Arc<dyn ConfigView> =
            CachedConfigStore::new(Arc::new(TestConfigStore), Arc::new(TestChangeSource))
                .await
                .expect("构造测试运行时配置仓库应成功");
        handle.install(store.clone()).expect("首次发布应成功");
        let published = waiting.await.expect("等待任务不应 panic");
        assert!(Arc::ptr_eq(&store, &published));

        let duplicate: Arc<dyn ConfigView> =
            CachedConfigStore::new(Arc::new(TestConfigStore), Arc::new(TestChangeSource))
                .await
                .expect("构造重复测试配置仓库应成功");
        assert!(matches!(
            handle.install(duplicate),
            Err(StoreError::Conflict(_))
        ));
    }
}
