use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use nacos_sdk::api::config::ConfigServiceBuilder;
use nacos_sdk::api::props::{CacheKind, ClientProps};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::parse_dynamic_config;

mod client;

use client::{NacosConfigClient, NacosConfigPushListener, NacosSdkClient};

use super::change::{ChangeEmitter, ChangeSubscription, ConfigChangeSource, RevisionClock};
use super::contracts::{
    ConfigBackend, ConfigModify, ConfigRevision, ConfigStoreResult, StoreError, VersionedConfig,
    deserialize_dynamic_config_blocking, parse_dynamic_config_blocking,
    validate_and_serialize_yaml_blocking, with_timeout,
};

/// 构造 Nacos 配置中心客户端公共属性（`ClientProps`）并返回是否启用认证插件。
///
/// 关闭 SDK 磁盘缓存（`CacheKind::None`）：
/// - 网关每次启动都会从 Nacos 拉取权威配置，默认不启用 `config_load_cache_at_start`，
///   磁盘缓存不会参与启动恢复；
/// - 该缓存只会在每次配置推送/写入时把整份配置内容额外序列化并写盘，大配置高频
///   热更新场景会放大 CPU 与磁盘 IO；仅保留内存缓存即可满足监听与读取语义。
fn build_nacos_client_props(spec: &galax_model::NacosClientSpec<'_>) -> (ClientProps, bool) {
    let mut props = ClientProps::new()
        .server_addr(spec.cleaned_server_addr())
        .cache_kind(CacheKind::None);
    if let Some(ns) = spec.namespace {
        props = props.namespace(ns);
    }
    if let Some(user) = spec.username {
        props = props.auth_username(user);
    }
    if let Some(pass) = spec.password {
        props = props.auth_password(pass);
    }
    (props, spec.has_auth())
}

/// Nacos 网络操作超时。modify_all 持锁横跨网络(get + publish),
/// 服务端响应慢会阻塞并发写入,统一加 5s 超时(设计文档 §10)。
const NACOS_OP_TIMEOUT: Duration = Duration::from_secs(5);

/// NacosConfigStore 构造参数。
pub struct NacosConfigParams {
    pub server_addr: String,
    pub namespace: Option<String>,
    pub group: Option<String>,
    pub data_id: String,
    pub username: Option<String>,
    pub password: Option<String>,
}

/// 基于 Nacos 配置中心的动态配置持久化后端。
///
/// 一个 `dataId` 对应一份完整的 [`DynamicConfig`] YAML 字符串。
/// 本类型只负责持久化读写；Nacos 推送监听由对等的 [`NacosChangeSource`] 承担，
/// 后者通过 [`ConfigChangeSource`] 接入 `CachedConfigStore`。
///
/// 写操作经 [`ConfigBackend::modify_all`]:本地写锁保护下
/// 「get_config → 闭包 → validate → publish_config」全程原子(进程内串行化)。
/// 注意本地锁不能阻止外部写者(另一进程/人工在 Nacos 控制台直发同一 data_id);
/// 所有写入都必须基于读取到的配置 MD5 执行 CAS 发布，CAS 冲突返回
/// [`StoreError::Conflict`]。Nacos 公开 SDK 不提供条件创建能力，因此 `data_id`
/// 必须预先在 Nacos 中发布，缺失时读取返回 [`StoreError::NotFound`]。
pub struct NacosConfigStore {
    client: Arc<dyn NacosConfigClient>,
    data_id: String,
    group: String,
    /// 写操作互斥锁,保证 read-modify-publish 原子性(进程内串行化)
    write_lock: Mutex<()>,
    /// 与同源 Nacos 推送监听共享的进程内单调修订号时钟
    revision_clock: RevisionClock,
}

impl NacosConfigStore {
    /// 异步初始化 Nacos 配置中心客户端（不启动变更监听）。
    ///
    /// 参数语义与服务发现侧保持一致，额外接受 `data_id` 指定配置项。
    pub async fn new(params: NacosConfigParams) -> ConfigStoreResult<Self> {
        Self::try_new(params)
            .await
            .map_err(|error| StoreError::from_anyhow("构造 Nacos 配置仓库", error))
    }

    async fn try_new(params: NacosConfigParams) -> Result<Self> {
        let NacosConfigParams {
            server_addr,
            namespace,
            group,
            data_id,
            username,
            password,
        } = params;
        let spec = galax_model::NacosClientSpec {
            server_addr: &server_addr,
            namespace: namespace.as_deref(),
            group: group.as_deref(),
            username: username.as_deref(),
            password: password.as_deref(),
        };
        let (props, has_auth) = build_nacos_client_props(&spec);
        let mut builder = ConfigServiceBuilder::new(props);
        if has_auth {
            // 启用 Nacos HTTP 认证插件(官方 SDK 要求显式开启,否则用户名密码不生效)
            builder = builder.enable_auth_plugin_http();
        }
        // SDK 0.9+ 的普通 build() 最多尝试 3 次并带有默认 10s 预算，此处仍保留 5s 外层超时，
        // 作为启动流程更紧的 fail-fast 上界，与 galax-discovery 侧 Naming 客户端口径一致。
        let config_service = tokio::time::timeout(NACOS_OP_TIMEOUT, builder.build())
            .await
            .map_err(|_| {
                anyhow::anyhow!("初始化 Nacos 配置中心客户端超时(5s),服务端不可达,请检查地址与网络")
            })?
            .map_err(|e| anyhow::anyhow!("初始化 Nacos 配置中心客户端失败: {:?}", e))?;

        let group = spec.effective_group();
        log::info!(
            "Nacos 动态配置客户端已初始化 [data_id={}, group={}]",
            data_id,
            group
        );
        Ok(Self::with_client(
            Arc::new(NacosSdkClient::new(config_service)),
            data_id,
            group,
        ))
    }

    /// 使用自定义客户端实现构造配置仓库（供测试注入模拟客户端）。
    fn with_client(client: Arc<dyn NacosConfigClient>, data_id: String, group: String) -> Self {
        Self {
            client,
            data_id,
            group,
            write_lock: Mutex::new(()),
            revision_clock: RevisionClock::new(),
        }
    }

    /// 构造共享同一客户端、配置坐标与修订号时钟的 Nacos 推送监听源。
    ///
    /// # 设计原理（Why）
    /// Nacos 公开 SDK 不暴露服务端单调版本号，因此存储读写与推送监听共享进程内
    /// [`RevisionClock`]，写前与读前预留修订号，使本地写入、首次加载与推送事件在
    /// 同一实例内可比较，避免晚到的旧推送覆盖已提交的新快照。
    /// # 代价与局限
    /// 修订号仅保证单进程内的观测顺序；多实例共享同一 `dataId` 时依赖 Nacos CAS 与
    /// 单写者约定避免并发写入。
    pub fn change_source(&self) -> NacosChangeSource {
        NacosChangeSource {
            client: self.client.clone(),
            data_id: self.data_id.clone(),
            group: self.group.clone(),
            revision_clock: self.revision_clock.clone(),
        }
    }

    /// 拉取配置原始内容（统一超时与友好错误映射）。
    ///
    /// 配置不存在时返回 [`StoreError::NotFound`]，明确要求调用方先在 Nacos 控制台发布
    /// `data_id`，与 SDK 不提供条件创建能力的约束保持一致。
    async fn fetch_content_with_md5(&self) -> ConfigStoreResult<(String, String)> {
        let client = self.client.clone();
        let data_id = self.data_id.clone();
        let group = self.group.clone();
        let fetched = with_timeout(
            format!("Nacos get_config(data_id={data_id}, group={group})"),
            NACOS_OP_TIMEOUT,
            async move {
                client
                    .get_config(&data_id, &group)
                    .await
                    .map_err(anyhow::Error::msg)
            },
        )
        .await?;
        let Some(stored) = fetched else {
            return Err(StoreError::NotFound(format!(
                "Nacos 配置不存在(data_id={}, group={}),请先在 Nacos 控制台发布该配置",
                self.data_id, self.group
            )));
        };
        log::info!(
            "已从 Nacos 加载动态配置 [data_id={}, group={}, len={}, md5={}]",
            self.data_id,
            self.group,
            stored.content.len(),
            stored.md5
        );
        Ok((stored.content, stored.md5))
    }

    async fn load_config_inner(&self) -> ConfigStoreResult<VersionedConfig> {
        // 在发起网络读取前预留修订号，使并发拉取的返回顺序与观测时序一致。
        let revision = self.revision_clock.next_revision();
        let (content, _) = self.fetch_content_with_md5().await?;
        let operation = format!(
            "从 Nacos 加载配置(data_id={}, group={})",
            self.data_id, self.group
        );
        let config = parse_dynamic_config_blocking(content, &operation).await?;
        Ok(VersionedConfig::new(config, revision))
    }

    async fn modify_all_inner(&self, modify: ConfigModify) -> ConfigStoreResult<VersionedConfig> {
        let _guard = self.write_lock.lock().await;
        let (content, cas_md5) = self.fetch_content_with_md5().await?;
        let operation = format!(
            "从 Nacos 加载配置(data_id={}, group={})",
            self.data_id, self.group
        );
        let mut config = deserialize_dynamic_config_blocking(content, &operation).await?;
        modify(&mut config).map_err(|error| StoreError::from_anyhow("修改 Nacos 配置", error))?;
        let (config, new_content) =
            validate_and_serialize_yaml_blocking(config, "校验并序列化 Nacos 配置").await?;
        if cas_md5.trim().is_empty() {
            return Err(StoreError::Backend(format!(
                "Nacos 配置缺少 MD5，拒绝执行无 CAS 发布(data_id={}, group={})",
                self.data_id, self.group
            )));
        }
        // 在发布前预留修订号：发布成功后的配置版本必然排在更早的观测事件之后。
        let revision = self.revision_clock.next_revision();

        let client = self.client.clone();
        let data_id = self.data_id.clone();
        let group = self.group.clone();
        let publish_data_id = data_id.clone();
        let publish_group = group.clone();
        let success = with_timeout(
            format!("Nacos publish_config_cas(data_id={data_id}, group={group})"),
            NACOS_OP_TIMEOUT,
            async move {
                client
                    .publish_config_cas(&data_id, &group, new_content, cas_md5)
                    .await
                    .map_err(|error| {
                        anyhow::anyhow!(
                            "发布配置到 Nacos 失败(data_id={publish_data_id}, group={publish_group}): {error}"
                        )
                    })
            },
        )
        .await?;
        if !success {
            return Err(StoreError::Conflict(format!(
                "Nacos 配置在修改期间已被其他节点更新(CAS MD5 校验冲突, data_id={}, group={}),请刷新后重试",
                self.data_id, self.group
            )));
        }
        log::info!(
            "已发布动态配置到 Nacos [data_id={}, group={}]",
            self.data_id,
            self.group
        );
        Ok(VersionedConfig::new(config, revision))
    }
}

#[async_trait]
impl ConfigBackend for NacosConfigStore {
    async fn load_config(&self) -> ConfigStoreResult<VersionedConfig> {
        self.load_config_inner().await
    }

    async fn modify_all(&self, modify: ConfigModify) -> ConfigStoreResult<VersionedConfig> {
        self.modify_all_inner(modify).await
    }
}

/// Nacos 配置中心推送监听源。
pub struct NacosChangeSource {
    client: Arc<dyn NacosConfigClient>,
    data_id: String,
    group: String,
    revision_clock: RevisionClock,
}

#[async_trait]
impl ConfigChangeSource for NacosChangeSource {
    async fn start(&self, emitter: ChangeEmitter) -> ConfigStoreResult<ChangeSubscription> {
        // 事件串行化：notify 只写入合并邮箱，唯一消费任务串行解析并广播，
        // 避免乱序消费导致旧配置覆盖新配置。
        let listener = Arc::new(NacosConfigListener {
            pending: Arc::new(parking_lot::Mutex::new(None)),
            wake: Arc::new(tokio::sync::Notify::new()),
            revision_clock: self.revision_clock.clone(),
        });
        let pending = listener.pending.clone();
        let wake = listener.wake.clone();
        let push_listener: Arc<dyn NacosConfigPushListener> = listener;
        let listener_id = tokio::time::timeout(
            NACOS_OP_TIMEOUT,
            self.client
                .add_listener(&self.data_id, &self.group, push_listener),
        )
        .await
        .map_err(|_| {
            StoreError::Backend(format!(
                "注册 Nacos 配置监听超时(5s,data_id={}, group={}),服务端不可达",
                self.data_id, self.group
            ))
        })?
        .map_err(|error| {
            StoreError::Backend(format!(
                "注册 Nacos 配置监听失败(data_id={}, group={}): {error}",
                self.data_id, self.group
            ))
        })?;

        let shutdown = CancellationToken::new();
        let cleanup = Some(NacosListenerCleanup {
            client: self.client.clone(),
            data_id: self.data_id.clone(),
            group: self.group.clone(),
            listener_id,
        });
        let task = spawn_nacos_consumer(pending, wake, emitter, shutdown.clone(), cleanup);
        log::info!(
            "Nacos 动态配置监听已启动 [data_id={}, group={}]",
            self.data_id,
            self.group
        );
        Ok(ChangeSubscription::new("Nacos 配置监听", shutdown, task))
    }
}

/// Nacos 监听器停机退订上下文。
#[derive(Clone)]
struct NacosListenerCleanup {
    client: Arc<dyn NacosConfigClient>,
    data_id: String,
    group: String,
    listener_id: u64,
}

impl NacosListenerCleanup {
    async fn remove_once(&self) -> Result<(), String> {
        tokio::time::timeout(
            NACOS_OP_TIMEOUT,
            self.client
                .remove_listener(&self.data_id, &self.group, self.listener_id),
        )
        .await
        .map_err(|_| format!("注销 Nacos 配置监听器超时({:?})", NACOS_OP_TIMEOUT))?
    }
}

/// 消费任务退订守卫：正常退出时显式等待清理；任务被取消或 abort 时由 Drop 派发后台补删，
/// 防止退出尾部清理被跳过导致 SDK 监听器泄漏。
struct NacosCleanupGuard {
    cleanup: Arc<parking_lot::Mutex<Option<NacosListenerCleanup>>>,
}

impl NacosCleanupGuard {
    fn new(cleanup: Option<NacosListenerCleanup>) -> Self {
        Self {
            cleanup: Arc::new(parking_lot::Mutex::new(cleanup)),
        }
    }

    async fn finish(&self) {
        let Some(cleanup) = self.cleanup.lock().take() else {
            return;
        };
        match cleanup.remove_once().await {
            Ok(()) => {
                log::debug!(
                    "已注销 Nacos 配置监听器 [data_id={}, group={}, listener_id={}]",
                    cleanup.data_id,
                    cleanup.group,
                    cleanup.listener_id
                );
            }
            Err(error) => log::warn!(
                "注销 Nacos 配置监听器失败 [data_id={}, group={}, listener_id={}]: {error}",
                cleanup.data_id,
                cleanup.group,
                cleanup.listener_id
            ),
        }
    }
}

impl Drop for NacosCleanupGuard {
    fn drop(&mut self) {
        let Some(cleanup) = self.cleanup.lock().take() else {
            return;
        };
        // 仅在异常提前析构（未经过 finish()）时记录告警并尝试后台补删一次，杜绝 finish 失败后重复派发。
        log::debug!(
            "NacosCleanupGuard 析构检测到未注销监听器，尝试后台清理 [data_id={}, group={}]",
            cleanup.data_id,
            cleanup.group
        );
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Err(error) = cleanup.remove_once().await {
                    log::warn!(
                        "后台补删 Nacos 配置监听器失败 [data_id={}, group={}]: {error}",
                        cleanup.data_id,
                        cleanup.group
                    );
                }
            });
        }
    }
}

/// 启动 Nacos 推送消费任务：串行消费合并邮箱，去重、解析并广播带修订号快照；
/// 收到停机信号退出前主动注销 SDK 监听器，避免长期运行或重建导致监听器泄漏。
fn spawn_nacos_consumer(
    pending: Arc<parking_lot::Mutex<Option<PendingConfigPush>>>,
    wake: Arc<tokio::sync::Notify>,
    emitter: ChangeEmitter,
    shutdown: CancellationToken,
    cleanup: Option<NacosListenerCleanup>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let cleanup_guard = NacosCleanupGuard::new(cleanup);
        loop {
            let notified = wake.notified();
            let pending_push = pending.lock().take();
            let pending_push = match pending_push {
                Some(pending_push) => pending_push,
                None => {
                    tokio::select! {
                        _ = notified => continue,
                        _ = shutdown.cancelled() => {
                            log::info!("Nacos 配置监听消费任务收到停机信号，退出");
                            break;
                        }
                    }
                }
            };
            let emitter_ref = emitter.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || {
                let PendingConfigPush { content, revision } = pending_push;
                // 一次计算内容指纹并在去重、发射与失败标记间复用，避免大配置重复扫描。
                let fingerprint = ChangeEmitter::fingerprint(&content);
                if emitter_ref.is_fingerprint_known(fingerprint) {
                    return;
                }
                match parse_dynamic_config(&content) {
                    Ok(new_config) => {
                        emitter_ref.emit_parsed_content(fingerprint, new_config, revision);
                    }
                    Err(error) => {
                        emitter_ref.mark_fingerprint_seen(fingerprint);
                        log::error!("Nacos 动态配置热重载解析失败: {error}");
                    }
                }
            })
            .await
            {
                log::error!("Nacos 配置解析任务执行失败: {error}");
            }
        }
        cleanup_guard.finish().await;
    })
}

/// Nacos 配置变更监听器。
///
/// 客户端适配器在 SDK 同步回调线程调用 [`NacosConfigPushListener::on_push`]：
/// 仅覆盖合并邮箱并唤醒消费任务，不做任何解析。
struct NacosConfigListener {
    /// 合并邮箱：未消费的最新推送（整份配置语义，最新内容即最终状态）。
    pending: Arc<parking_lot::Mutex<Option<PendingConfigPush>>>,
    /// 唤醒消费任务（notify_one 带 permit 语义，与邮箱配套防漏唤醒）。
    wake: Arc<tokio::sync::Notify>,
    /// 与存储后端共享的修订号时钟，在推送回调入口处按到达顺序预留修订号。
    revision_clock: RevisionClock,
}

/// 推送回调写入合并邮箱的待解析内容及其预留修订号。
struct PendingConfigPush {
    content: String,
    revision: ConfigRevision,
}

impl NacosConfigPushListener for NacosConfigListener {
    fn on_push(&self, content: String, _md5: String) {
        let pending_push = PendingConfigPush {
            content,
            revision: self.revision_clock.next_revision(),
        };
        *self.pending.lock() = Some(pending_push);
        self.wake.notify_one();
    }
}

#[cfg(test)]
mod tests;
