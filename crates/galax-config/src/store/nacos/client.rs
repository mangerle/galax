//! Nacos 配置中心客户端领域端口与 SDK 适配实现。
//!
//! # 设计原理（Why）
//! 将 Nacos SDK 的 `ConfigService`、`ConfigResponse` 与回调机制隔离在适配器内，
//! 存储与变更源仅依赖最小领域端口，使配置缺失、CAS 冲突、监听注册失败/超时等
//! 错误分支可以通过模拟客户端在无网络环境中确定性验证，而不把 SDK 类型泄漏到核心逻辑。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use nacos_sdk::api::config::{ConfigChangeListener, ConfigResponse, ConfigService};
use nacos_sdk::api::error::Error as NacosError;
use parking_lot::Mutex;

/// Nacos 配置读取结果（已从 SDK 响应类型解耦）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct NacosStoredConfig {
    pub(super) content: String,
    pub(super) md5: String,
}

/// Nacos 推送监听回调的领域接口。
pub(super) trait NacosConfigPushListener: Send + Sync {
    /// 收到一份最新配置推送：内容与用于审计的 md5。
    fn on_push(&self, content: String, md5: String);
}

/// Nacos 客户端最小领域端口，用于隔离 SDK 并支持无网络模拟错误分支。
#[async_trait]
pub(super) trait NacosConfigClient: Send + Sync {
    /// 读取当前配置；配置不存在时返回 `Ok(None)`，其他失败返回错误详情。
    async fn get_config(
        &self,
        data_id: &str,
        group: &str,
    ) -> std::result::Result<Option<NacosStoredConfig>, String>;

    /// 基于旧配置 MD5 执行 CAS 发布，返回值表示服务端是否接受本次发布。
    async fn publish_config_cas(
        &self,
        data_id: &str,
        group: &str,
        content: String,
        cas_md5: String,
    ) -> std::result::Result<bool, String>;

    /// 注册配置变更推送监听器，返回唯一监听句柄 ID 供停机时精确退订。
    async fn add_listener(
        &self,
        data_id: &str,
        group: &str,
        listener: Arc<dyn NacosConfigPushListener>,
    ) -> std::result::Result<u64, String>;

    /// 注销已注册的配置变更推送监听器，防止停机或重建时 SDK 监听器泄漏。
    async fn remove_listener(
        &self,
        data_id: &str,
        group: &str,
        listener_id: u64,
    ) -> std::result::Result<(), String>;
}

/// 生产 Nacos SDK 客户端适配器。
pub(super) struct NacosSdkClient {
    config_service: ConfigService,
    next_listener_id: AtomicU64,
    listeners: Mutex<HashMap<u64, Arc<dyn ConfigChangeListener>>>,
}

impl NacosSdkClient {
    pub(super) fn new(config_service: ConfigService) -> Self {
        Self {
            config_service,
            next_listener_id: AtomicU64::new(1),
            listeners: Mutex::new(HashMap::new()),
        }
    }
}

/// 将 SDK 回调适配为内部推送监听接口。
struct NacosPushListenerAdapter {
    data_id: String,
    group: String,
    inner: Arc<dyn NacosConfigPushListener>,
}

impl ConfigChangeListener for NacosPushListenerAdapter {
    fn notify(&self, config_resp: ConfigResponse) {
        log::info!(
            "收到 Nacos 配置变更推送 [data_id={}, group={}, md5={}]",
            self.data_id,
            self.group,
            config_resp.md5()
        );
        self.inner.on_push(
            config_resp.content().to_string(),
            config_resp.md5().to_string(),
        );
    }
}

#[async_trait]
impl NacosConfigClient for NacosSdkClient {
    async fn get_config(
        &self,
        data_id: &str,
        group: &str,
    ) -> std::result::Result<Option<NacosStoredConfig>, String> {
        match self
            .config_service
            .get_config(data_id.to_string(), group.to_string())
            .await
        {
            Ok(resp) => Ok(Some(NacosStoredConfig {
                content: resp.content().to_string(),
                md5: resp.md5().to_string(),
            })),
            Err(NacosError::ConfigNotFound(_)) => Ok(None),
            Err(error) => Err(format!("{error:?}")),
        }
    }

    async fn publish_config_cas(
        &self,
        data_id: &str,
        group: &str,
        content: String,
        cas_md5: String,
    ) -> std::result::Result<bool, String> {
        self.config_service
            .publish_config_cas(
                data_id.to_string(),
                group.to_string(),
                content,
                Some("yaml".to_string()),
                cas_md5,
            )
            .await
            .map_err(|error| format!("{error:?}"))
    }

    async fn add_listener(
        &self,
        data_id: &str,
        group: &str,
        listener: Arc<dyn NacosConfigPushListener>,
    ) -> std::result::Result<u64, String> {
        let adapter: Arc<dyn ConfigChangeListener> = Arc::new(NacosPushListenerAdapter {
            data_id: data_id.to_string(),
            group: group.to_string(),
            inner: listener,
        });
        self.config_service
            .add_listener(data_id.to_string(), group.to_string(), adapter.clone())
            .await
            .map_err(|error| format!("{error:?}"))?;
        let listener_id = self.next_listener_id.fetch_add(1, Ordering::Relaxed);
        self.listeners.lock().insert(listener_id, adapter);
        Ok(listener_id)
    }

    async fn remove_listener(
        &self,
        data_id: &str,
        group: &str,
        listener_id: u64,
    ) -> std::result::Result<(), String> {
        // 先克隆适配器引用并调用 SDK，仅在 SDK 注销成功后才从本地表移除；
        // 失败或超时时保留句柄以支持后续重试，避免本地记录丢失导致 SDK 监听器无法再注销。
        let Some(adapter) = self.listeners.lock().get(&listener_id).cloned() else {
            return Ok(());
        };
        self.config_service
            .remove_listener(data_id.to_string(), group.to_string(), adapter)
            .await
            .map_err(|error| format!("{error:?}"))?;
        self.listeners.lock().remove(&listener_id);
        Ok(())
    }
}
