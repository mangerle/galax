use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use nacos_sdk::api::config::{
    ConfigChangeListener, ConfigResponse, ConfigService, ConfigServiceBuilder,
};
use nacos_sdk::api::error::Error as NacosError;
use nacos_sdk::api::props::ClientProps;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::parse_dynamic_config;

use super::change::{ChangeEmitter, ChangeSubscription, ConfigChangeSource, RevisionClock};
use super::contracts::{
    ConfigBackend, ConfigModify, ConfigRevision, ConfigStoreResult, StoreError, VersionedConfig,
    deserialize_dynamic_config_blocking, parse_dynamic_config_blocking,
    validate_and_serialize_yaml_blocking, with_timeout,
};

/// 构造 Nacos 配置中心客户端公共属性（`ClientProps`）并返回是否启用认证插件。
fn build_nacos_client_props(spec: &galax_model::NacosClientSpec<'_>) -> (ClientProps, bool) {
    let mut props = ClientProps::new().server_addr(spec.cleaned_server_addr());
    if let Some(ns) = spec.namespace {
        props = props.namespace(ns.to_string());
    }
    if let Some(user) = spec.username {
        props = props.auth_username(user.to_string());
    }
    if let Some(pass) = spec.password {
        props = props.auth_password(pass.to_string());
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
    config_service: ConfigService,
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
        // Nacos 服务端不可达时,SDK 内部连接重试(指数退避、无超时上限)会使 build()
        // 长时间挂起,阻塞启动流程 fail-fast。此处加 5s 超时,超时即视为不可达返回 Err,
        // 与 galax-discovery 侧 Naming 客户端防护一致。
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
        Ok(Self {
            config_service,
            data_id,
            group,
            write_lock: Mutex::new(()),
            revision_clock: RevisionClock::new(),
        })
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
            config_service: self.config_service.clone(),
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
        let data_id = self.data_id.clone();
        let group = self.group.clone();
        let fetched = with_timeout(
            format!("Nacos get_config(data_id={data_id}, group={group})"),
            NACOS_OP_TIMEOUT,
            async {
                match self
                    .config_service
                    .get_config(data_id.clone(), group.clone())
                    .await
                {
                    Ok(resp) => Ok(Some((resp.content().to_string(), resp.md5().to_string()))),
                    Err(NacosError::ConfigNotFound(_)) => Ok(None),
                    Err(error) => Err(anyhow::anyhow!(
                        "从 Nacos 拉取配置失败(data_id={data_id}, group={group}): {error:?}"
                    )),
                }
            },
        )
        .await?;
        let Some((content, md5)) = fetched else {
            return Err(StoreError::NotFound(format!(
                "Nacos 配置不存在(data_id={}, group={}),请先在 Nacos 控制台发布该配置",
                self.data_id, self.group
            )));
        };
        log::info!(
            "已从 Nacos 加载动态配置 [data_id={}, group={}, len={}, md5={}]",
            self.data_id,
            self.group,
            content.len(),
            md5
        );
        Ok((content, md5))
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

    async fn modify_all_inner(
        &self,
        modify: ConfigModify<'_>,
    ) -> ConfigStoreResult<VersionedConfig> {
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

        let data_id = self.data_id.clone();
        let group = self.group.clone();
        let publish_data_id = data_id.clone();
        let publish_group = group.clone();
        let success = with_timeout(
            format!("Nacos publish_config_cas(data_id={data_id}, group={group})"),
            NACOS_OP_TIMEOUT,
            async move {
                self.config_service
                    .publish_config_cas(
                        data_id,
                        group,
                        new_content,
                        Some("yaml".to_string()),
                        cas_md5,
                    )
                    .await
                    .map_err(|error| {
                        anyhow::anyhow!(
                            "发布配置到 Nacos 失败(data_id={publish_data_id}, group={publish_group}): {error:?}"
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

    async fn modify_all(&self, modify: ConfigModify<'_>) -> ConfigStoreResult<VersionedConfig> {
        self.modify_all_inner(modify).await
    }
}

/// Nacos 配置中心推送监听源。
pub struct NacosChangeSource {
    config_service: ConfigService,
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
        tokio::time::timeout(
            NACOS_OP_TIMEOUT,
            self.config_service.add_listener(
                self.data_id.clone(),
                self.group.clone(),
                listener.clone(),
            ),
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
                "注册 Nacos 配置监听失败(data_id={}, group={}): {:?}",
                self.data_id, self.group, error
            ))
        })?;

        let shutdown = CancellationToken::new();
        let task = spawn_nacos_consumer(
            listener.pending.clone(),
            listener.wake.clone(),
            emitter,
            shutdown.clone(),
        );
        log::info!(
            "Nacos 动态配置监听已启动 [data_id={}, group={}]",
            self.data_id,
            self.group
        );
        Ok(ChangeSubscription::new("Nacos 配置监听", shutdown, task))
    }
}

/// 启动 Nacos 推送消费任务：串行消费合并邮箱，去重、解析并广播带修订号快照。
fn spawn_nacos_consumer(
    pending: Arc<parking_lot::Mutex<Option<PendingConfigPush>>>,
    wake: Arc<tokio::sync::Notify>,
    emitter: ChangeEmitter,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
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
                if emitter_ref.is_content_known(&content) {
                    return;
                }
                match parse_dynamic_config(&content) {
                    Ok(new_config) => {
                        emitter_ref.emit_content(&content, new_config, revision);
                    }
                    Err(error) => {
                        emitter_ref.mark_content_seen(&content);
                        log::error!("Nacos 动态配置热重载解析失败: {:?}", error);
                    }
                }
            })
            .await
            {
                log::error!("Nacos 配置解析任务执行失败: {error}");
            }
        }
    })
}

/// Nacos 配置变更监听器。
///
/// SDK 在长连接收到变更时回调 [`ConfigChangeListener::notify`](同步上下文)：
/// 回调运行在 SDK 同步线程，仅覆盖合并邮箱并唤醒消费任务，不做任何解析。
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

impl ConfigChangeListener for NacosConfigListener {
    fn notify(&self, config_resp: ConfigResponse) {
        log::info!(
            "收到 Nacos 配置变更推送 [data_id={}, group={}, md5={}]",
            config_resp.data_id(),
            config_resp.group(),
            config_resp.md5()
        );
        let pending_push = PendingConfigPush {
            content: config_resp.content().to_string(),
            revision: self.revision_clock.next_revision(),
        };
        *self.pending.lock() = Some(pending_push);
        self.wake.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::parse_dynamic_config;
    use crate::store::contracts::ConfigChange;
    use galax_model::{DynamicConfig, Predicates, RouteDefinition, RuntimeConfig};

    const VALID_DYNAMIC_YAML: &str = "routes: []\nglobal_plugins: []\nservices: {}\n";

    #[tokio::test]
    async fn consumer_deduplicates_updates_and_stops_gracefully() {
        let emitter = ChangeEmitter::new();
        let mut rx = emitter.subscribe();
        let pending = Arc::new(parking_lot::Mutex::new(None));
        let wake = Arc::new(tokio::sync::Notify::new());
        let shutdown = CancellationToken::new();
        let task = spawn_nacos_consumer(
            pending.clone(),
            wake.clone(),
            emitter.clone(),
            shutdown.clone(),
        );

        *pending.lock() = Some(PendingConfigPush {
            content: VALID_DYNAMIC_YAML.to_string(),
            revision: 1,
        });
        wake.notify_one();
        let change = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("首次推送应触发广播")
            .expect("广播通道应保持打开");
        match change {
            ConfigChange::Snapshot { revision, .. } => assert_eq!(revision, 1),
            ConfigChange::Invalidated => panic!("Nacos 推送不应广播失效事件"),
        }

        *pending.lock() = Some(PendingConfigPush {
            content: VALID_DYNAMIC_YAML.to_string(),
            revision: 2,
        });
        wake.notify_one();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), rx.recv())
                .await
                .is_err(),
            "相同推送内容应被指纹去重"
        );

        let invalid = "routes: \"not-a-list\"\n".to_string();
        *pending.lock() = Some(PendingConfigPush {
            content: invalid.clone(),
            revision: 3,
        });
        wake.notify_one();
        tokio::time::timeout(Duration::from_secs(1), async {
            while !emitter.is_content_known(&invalid) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("非法推送应被记录为已观测内容，避免重复解析");
        assert!(rx.try_recv().is_err(), "非法推送不得广播事件");

        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("消费任务应响应停机信号退出")
            .expect("消费任务不应 panic");
    }

    #[test]
    fn listener_merges_latest_push_and_assigns_monotonic_revision() {
        let listener = NacosConfigListener {
            pending: Arc::new(parking_lot::Mutex::new(None)),
            wake: Arc::new(tokio::sync::Notify::new()),
            revision_clock: RevisionClock::new(),
        };
        let response = |content: &str| {
            ConfigResponse::new(
                "data-id".to_string(),
                "DEFAULT_GROUP".to_string(),
                "public".to_string(),
                content.to_string(),
                "yaml".to_string(),
                "md5".to_string(),
            )
        };
        ConfigChangeListener::notify(&listener, response("first"));
        assert_eq!(
            listener
                .pending
                .lock()
                .as_ref()
                .expect("首次推送应写入邮箱")
                .revision,
            1
        );
        ConfigChangeListener::notify(&listener, response("second"));
        let pending = listener.pending.lock();
        let pending = pending.as_ref().expect("第二次推送应写入邮箱");
        assert_eq!(pending.content, "second");
        assert_eq!(
            pending.revision, 2,
            "推送合并邮箱应保留最新内容与更大修订号"
        );
    }

    /// 纯单元测试(不连网):模拟 modify_all 的序列化路径
    /// (闭包修改 → validate → yaml_serde::to_string → parse_dynamic_config),
    /// 与 file.rs 的序列化路径对齐,验证序列化产物能被无损还原。
    #[test]
    fn test_modify_all_serialize_roundtrip() {
        let mut config = DynamicConfig::from_runtime(RuntimeConfig {
            routes: vec![RouteDefinition::new("user-api", "lb://user-service")],
            ..Default::default()
        });
        // 模拟 modify_all 的修改闭包
        config
            .routes
            .push(RouteDefinition::new("order-api", "lb://order-service"));
        config.validate().expect("修改后配置应通过语义校验");

        let content = yaml_serde::to_string(&config).expect("序列化配置内容为 YAML 应成功");
        let restored = parse_dynamic_config(&content).expect("解析回读应成功");
        // DynamicConfig 未实现 PartialEq,用 Debug 全量对比(BTreeMap 按键序迭代,
        // 输出确定):任何字段的序列化/反序列化偏差都会在此暴露
        assert_eq!(
            format!("{restored:?}"),
            format!("{config:?}"),
            "序列化往返必须无损还原"
        );
    }

    /// 直接构造 DynamicConfig → 序列化 → 解析的纯单元测试(不连网)。
    #[test]
    fn test_construct_serialize_parse_roundtrip() {
        let config = DynamicConfig::from_runtime(RuntimeConfig {
            routes: vec![RouteDefinition {
                id: "user-api".to_string(),
                uri: "lb://user-service".to_string(),
                order: 0,
                predicates: Predicates {
                    path: Some(vec!["/user/**".to_string()]),
                    host: Some(vec!["api.example.com".to_string()]),
                    ..Default::default()
                },
                plugins: vec![],
                strip_prefix: None,
                strip_index: None,
                timeout: None,
            }],
            ..Default::default()
        });
        let yaml = yaml_serde::to_string(&config).expect("序列化应成功");
        let restored = parse_dynamic_config(&yaml).expect("解析应成功");
        // 同上:DynamicConfig 未实现 PartialEq,用 Debug 全量对比
        assert_eq!(
            format!("{restored:?}"),
            format!("{config:?}"),
            "构造 → 序列化 → 解析 往返必须无损"
        );
    }

    #[test]
    fn test_parse_dynamic_config_valid() {
        let content = r#"
routes:
  - id: user-api
    uri: "lb://user-service"
    predicates:
      path:
        - "/user/**"
global_plugins: []
services: {}
"#;
        let cfg = parse_dynamic_config(content).expect("合法 YAML 应解析成功");
        assert_eq!(cfg.routes.len(), 1);
        assert_eq!(cfg.routes[0].id, "user-api");
    }

    #[test]
    fn test_parse_dynamic_config_rejects_invalid() {
        let content = "routes: \"not-a-list\"\n";
        assert!(
            parse_dynamic_config(content).is_err(),
            "非法 YAML 应解析失败"
        );
    }
}
