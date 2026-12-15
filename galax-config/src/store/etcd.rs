//! etcd v3 配置仓库后端。
//!
//! # 架构分工
//! - 本模块负责配置存储路径：连接、参数校验、单键读取、原子 CAS 写入与 YAML 编解码；
//! - 子模块 [`watch`] 负责订阅路径：Watch 流、事件处理、断线重连与全量对账状态机。
//!
//! # 设计原理（Why）
//! - **原子写**：写路径使用 etcd 事务（`Txn`）比较 `mod_revision`（键已存在）或
//!   `create_revision == 0`（键不存在）后再 `Put`，把「读-改-校验-写」收敛为跨进程 CAS，
//!   多实例控制台并发写入时只有一个提交成功，其余返回 [`StoreError::Conflict`]。
//! - **变更订阅**：构造时完成一次基线读取，从当前 revision + 1 启动 Watch；
//!   订阅连接、重连与对账细节见 [`watch`] 模块。
//! - **内容指纹**：写成功后和收到外部变更时同步推进最近一次已观测内容的指纹，
//!   用于跳过自身写入回环与重复的对账内容。
//!
//! # 代价与局限
//! - 依赖 etcd v3 官方 API，键值大小受 etcd 默认 1.5MB 请求上限约束；
//!   Galax 的内联 OpenAPI 等超大配置需改用外部引用或调高 etcd 限制。
//! - HTTPS 端点依赖系统信任根校验服务端证书，私有 CA 需先安装到系统证书库。
//! - etcd 本身不提供配置管理 UI、灰度发布与多环境模型，这些能力仍需外部控制台承担。

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use async_trait::async_trait;
use etcd_client::{Client, Compare, CompareOp, ConnectOptions, Txn, TxnOp};
use tokio::sync::{Mutex, broadcast};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::contracts::content_fingerprint;
use crate::dynamic::parse_dynamic_config;
use crate::store::{ConfigModify, ConfigNotification, ConfigStore, ConfigStoreResult, StoreError};
use galax_model::DynamicConfig;

mod watch;

/// 单次 etcd RPC、连接探测或 Watch 创建的超时上限。
pub(super) const ETCD_OP_TIMEOUT: Duration = Duration::from_secs(5);
/// 与 Watch 创建及后台事件共用的长连接保活间隔与超时。
const ETCD_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const ETCD_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);
/// TCP 层保活探测间隔。
const ETCD_TCP_KEEPALIVE: Duration = Duration::from_secs(60);
/// 本地配置事件广播通道容量（有界通道，消订阅端滞后走全量恢复）。
const ETCD_EVENT_CHANNEL_CAPACITY: usize = 64;

/// 最近一次观测到的配置内容指纹（长度 + 轻量哈希）。
pub(super) type ContentFingerprint = (usize, u64);

/// etcd 配置仓库构造参数。
pub struct EtcdConfigParams {
    pub endpoints: Vec<String>,
    pub key: String,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl EtcdConfigParams {
    /// 校验静态配置合法性，避免非法参数传入 etcd 客户端后只剩模糊的连接错误。
    fn validate(&self) -> ConfigStoreResult<()> {
        if self.endpoints.is_empty()
            || self
                .endpoints
                .iter()
                .any(|endpoint| endpoint.trim().is_empty())
        {
            return Err(StoreError::Validation(
                "etcd 的 endpoints 不能为空且每一项必须非空".to_string(),
            ));
        }
        if self.key.trim().is_empty() {
            return Err(StoreError::Validation("etcd 的 key 不能为空".to_string()));
        }
        match (&self.username, &self.password) {
            (Some(user), Some(pass)) => {
                if user.trim().is_empty() || pass.trim().is_empty() {
                    return Err(StoreError::Validation(
                        "etcd 的 username 与 password 不能为空".to_string(),
                    ));
                }
            }
            (None, None) => {}
            _ => {
                return Err(StoreError::Validation(
                    "etcd 的 username 与 password 必须成对配置".to_string(),
                ));
            }
        }
        Ok(())
    }
}

/// 单键读取结果：用 `Option` 显式区分键存在与不存在，避免可表示非法状态。
struct EtcdKeyState {
    value: Option<EtcdKeyValue>,
    /// 响应头携带的集群当前 revision，用于确定 Watch 起始位置。
    header_revision: i64,
}

/// 键存在时的值与冲突检测所需 revision。
struct EtcdKeyValue {
    content: String,
    mod_revision: i64,
}

/// 基于 etcd v3 的动态配置仓库。
pub struct EtcdConfigStore {
    client: Client,
    key: String,
    /// 进程内写操作互斥锁，与 etcd 跨进程 CAS 共同保证读改写顺序执行。
    write_lock: Mutex<()>,
    event_tx: broadcast::Sender<ConfigNotification>,
    /// 最近一次已观测内容指纹；写成功后同步推进以屏蔽自身 Watch 回环。
    last_fingerprint: Arc<parking_lot::Mutex<Option<ContentFingerprint>>>,
    shutdown_token: CancellationToken,
    watch_handle: parking_lot::Mutex<Option<JoinHandle<()>>>,
}

impl EtcdConfigStore {
    /// 异步初始化 etcd 客户端，读取初始 revision 并启动 Watch 监听。
    ///
    /// # Errors
    /// 地址参数非法、etcd 不可达、认证失败或读取初始键失败时返回对应 [`StoreError`]。
    pub async fn new(params: EtcdConfigParams) -> ConfigStoreResult<Self> {
        params.validate()?;
        let EtcdConfigParams {
            endpoints,
            key,
            username,
            password,
        } = params;
        let endpoints = normalize_endpoints(endpoints);
        let key = key.trim().to_string();
        let client = connect_client(&endpoints, username, password).await?;

        let state = fetch_key_state(&client, &key).await?;
        let initial_fingerprint = state
            .value
            .as_ref()
            .map(|value| content_fingerprint(&value.content));
        let start_revision = watch::watch_start_revision(state.header_revision);
        let (event_tx, _rx) = broadcast::channel(ETCD_EVENT_CHANNEL_CAPACITY);
        let shutdown_token = CancellationToken::new();
        let last_fingerprint = Arc::new(parking_lot::Mutex::new(initial_fingerprint));
        let watch_ctx = watch::EtcdWatchContext {
            client: client.clone(),
            key: key.clone(),
            event_tx: event_tx.clone(),
            seq: AtomicU64::new(0),
            last_fingerprint: last_fingerprint.clone(),
            shutdown: shutdown_token.clone(),
        };
        let watch_handle = watch::spawn_watch_task(watch_ctx, start_revision);
        log::info!(
            "etcd 动态配置监听已启动 [key={}, start_revision={}]",
            key,
            start_revision
        );
        Ok(Self {
            client,
            key,
            write_lock: Mutex::new(()),
            event_tx,
            last_fingerprint,
            shutdown_token,
            watch_handle: parking_lot::Mutex::new(Some(watch_handle)),
        })
    }

    fn stop_watch(&self) {
        self.shutdown_token.cancel();
        if let Some(handle) = self.watch_handle.lock().take() {
            handle.abort();
        }
    }

    async fn load_config_inner(&self) -> ConfigStoreResult<DynamicConfig> {
        let state = fetch_key_state(&self.client, &self.key).await?;
        let Some(value) = state.value else {
            log::warn!("etcd 配置键不存在，按空配置处理 [key={}]", self.key);
            return Ok(DynamicConfig::default());
        };
        let fingerprint = content_fingerprint(&value.content);
        let config = parse_content(value.content, &self.key).await?;
        // 仅在尚无基线时写入指纹：启动期若监听任务已先观测到更新内容并推进指纹，
        // 本次较旧的读取结果不得覆盖它。
        let mut guard = self.last_fingerprint.lock();
        if guard.is_none() {
            *guard = Some(fingerprint);
        }
        Ok(config)
    }

    async fn modify_all_snapshot_inner(
        &self,
        modify: ConfigModify<'_>,
    ) -> ConfigStoreResult<Arc<DynamicConfig>> {
        let _guard = self.write_lock.lock().await;
        let state = fetch_key_state(&self.client, &self.key).await?;
        let (mut config, expected_mod_revision) = match state.value {
            Some(value) => (
                parse_content(value.content, &self.key).await?,
                Some(value.mod_revision),
            ),
            None => (DynamicConfig::default(), None),
        };
        modify(&mut config).map_err(|error| StoreError::from_anyhow("修改 etcd 配置", error))?;
        let (config, new_content) = validate_and_serialize(config, &self.key).await?;
        commit_with_cas(&self.client, &self.key, &new_content, expected_mod_revision).await?;
        log::info!("已发布动态配置到 etcd [key={}]", self.key);
        *self.last_fingerprint.lock() = Some(content_fingerprint(&new_content));
        Ok(Arc::new(config))
    }
}

impl Drop for EtcdConfigStore {
    fn drop(&mut self) {
        self.stop_watch();
    }
}

#[async_trait]
impl ConfigStore for EtcdConfigStore {
    async fn load_config(&self) -> ConfigStoreResult<DynamicConfig> {
        self.load_config_inner().await
    }

    async fn modify_all_snapshot(
        &self,
        modify: ConfigModify<'_>,
    ) -> ConfigStoreResult<Arc<DynamicConfig>> {
        self.modify_all_snapshot_inner(modify).await
    }

    async fn subscribe(&self) -> ConfigStoreResult<broadcast::Receiver<ConfigNotification>> {
        Ok(self.event_tx.subscribe())
    }

    fn shutdown(&self) {
        self.stop_watch();
    }

    fn notification_carries_snapshot(&self) -> bool {
        true
    }
}

/// 去除端点首尾空白与末尾斜杠，并按首次出现顺序去重。
fn normalize_endpoints(endpoints: Vec<String>) -> Vec<String> {
    let mut normalized = Vec::with_capacity(endpoints.len());
    for endpoint in endpoints {
        let endpoint = endpoint.trim().trim_end_matches('/').to_string();
        if !normalized.contains(&endpoint) {
            normalized.push(endpoint);
        }
    }
    normalized
}

/// 建立 etcd 客户端：启用短连接超时、HTTP/2 与 TCP 保活，以及鉴权令牌自动刷新。
///
/// 长驻 Watch 连接如果对端静默失联，仅靠 TCP 协议栈可能长时间无法感知；
/// 保活能让 gRPC 及时报错并触发重连。开启令牌自动刷新可避免 etcd 鉴权令牌
/// 过期后后台重连持续失败。
async fn connect_client(
    endpoints: &[String],
    username: Option<String>,
    password: Option<String>,
) -> ConfigStoreResult<Client> {
    let mut options = ConnectOptions::new()
        .with_connect_timeout(ETCD_OP_TIMEOUT)
        .with_timeout(ETCD_OP_TIMEOUT)
        .with_keep_alive(ETCD_KEEPALIVE_INTERVAL, ETCD_KEEPALIVE_TIMEOUT)
        .with_tcp_keepalive(ETCD_TCP_KEEPALIVE)
        .with_auto_token_refresh(true);
    if let (Some(user), Some(pass)) = (username, password) {
        options = options.with_user(user, pass);
    }
    tokio::time::timeout(
        ETCD_OP_TIMEOUT,
        Client::connect(endpoints.to_vec(), Some(options)),
    )
    .await
    .map_err(|_| timeout_error(format!("连接 etcd({})", endpoints.join(","))))?
    .map_err(|error| {
        StoreError::Backend(format!(
            "连接 etcd 集群失败(endpoints={}): {error}",
            endpoints.join(",")
        ))
    })
}

/// 获取 key 当前值与响应头 revision。
async fn fetch_key_state(client: &Client, key: &str) -> ConfigStoreResult<EtcdKeyState> {
    // etcd_client::Client 内部共享 gRPC Channel，clone 成本低；克隆出可变句柄
    // 让并发读取/写入无需共享同一把客户端互斥锁。
    let mut client = client.clone();
    let response = tokio::time::timeout(ETCD_OP_TIMEOUT, client.get(key.to_string(), None))
        .await
        .map_err(|_| timeout_error(format!("etcd get(key={key})")))?
        .map_err(|error| {
            StoreError::Backend(format!("从 etcd 读取配置失败(key={key}): {error}"))
        })?;
    let header_revision = response
        .header()
        .map(|header| header.revision())
        .unwrap_or(0);
    let value = match response.kvs().first() {
        Some(kv) => {
            let content = kv.value_str().map_err(|error| {
                StoreError::Backend(format!("etcd 配置值不是合法 UTF-8(key={key}): {error}"))
            })?;
            Some(EtcdKeyValue {
                content: content.to_string(),
                mod_revision: kv.mod_revision(),
            })
        }
        None => None,
    };
    Ok(EtcdKeyState {
        value,
        header_revision,
    })
}

/// 构造带 CAS 条件的一次性 Put 事务。
fn build_put_txn(key: &str, new_content: &str, expected_mod_revision: Option<i64>) -> Txn {
    let key_bytes = key.as_bytes().to_vec();
    let compare = match expected_mod_revision {
        Some(revision) => Compare::mod_revision(key_bytes.clone(), CompareOp::Equal, revision),
        None => Compare::create_revision(key_bytes.clone(), CompareOp::Equal, 0),
    };
    Txn::new().when(vec![compare]).and_then(vec![TxnOp::put(
        key_bytes,
        new_content.as_bytes().to_vec(),
        None,
    )])
}

/// 提交 CAS 写入；版本被其他写者推进时返回 [`StoreError::Conflict`]。
async fn commit_with_cas(
    client: &Client,
    key: &str,
    new_content: &str,
    expected_mod_revision: Option<i64>,
) -> ConfigStoreResult<()> {
    let txn = build_put_txn(key, new_content, expected_mod_revision);
    let mut client = client.clone();
    let response = tokio::time::timeout(ETCD_OP_TIMEOUT, client.txn(txn))
        .await
        .map_err(|_| timeout_error(format!("etcd txn(key={key})")))?
        .map_err(|error| StoreError::Backend(format!("写入 etcd 配置失败(key={key}): {error}")))?;
    if !response.succeeded() {
        return Err(StoreError::Conflict(format!(
            "etcd 配置在修改期间已被其他节点更新(CAS 冲突, key={key}),请刷新后重试"
        )));
    }
    Ok(())
}

/// 在阻塞线程池解析并校验 YAML 配置，避免大配置解析阻塞异步工作线程。
async fn parse_content(content: String, key: &str) -> ConfigStoreResult<DynamicConfig> {
    let parse_key = key.to_string();
    let join_key = key.to_string();
    tokio::task::spawn_blocking(move || {
        parse_dynamic_config(&content).map_err(|error| {
            StoreError::Backend(format!(
                "解析 etcd 动态配置失败(key={parse_key}): {error:#}"
            ))
        })
    })
    .await
    .map_err(|error| {
        StoreError::Backend(format!(
            "解析 etcd 配置任务异常退出(key={join_key}): {error}"
        ))
    })?
}

/// 在阻塞线程池执行统一语义校验并序列化为 YAML。
async fn validate_and_serialize(
    mut config: DynamicConfig,
    key: &str,
) -> ConfigStoreResult<(DynamicConfig, String)> {
    let serialize_key = key.to_string();
    let join_key = key.to_string();
    tokio::task::spawn_blocking(move || -> ConfigStoreResult<(DynamicConfig, String)> {
        crate::store::validate_dynamic_config(&mut config)?;
        let content = yaml_serde::to_string(&config).map_err(|error| {
            StoreError::Backend(format!(
                "序列化 etcd 动态配置为 YAML 失败(key={serialize_key}): {error}"
            ))
        })?;
        Ok((config, content))
    })
    .await
    .map_err(|error| {
        StoreError::Backend(format!(
            "校验或序列化 etcd 配置任务异常退出(key={join_key}): {error}"
        ))
    })?
}

fn timeout_error(operation: String) -> StoreError {
    StoreError::Timeout {
        operation,
        timeout_ms: ETCD_OP_TIMEOUT.as_millis() as u64,
    }
}

#[cfg(test)]
#[path = "etcd/tests.rs"]
mod tests;
