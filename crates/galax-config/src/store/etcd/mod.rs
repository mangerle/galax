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
use std::time::Duration;

use async_trait::async_trait;
use etcd_client::{Client, Compare, CompareOp, ConnectOptions, Txn, TxnOp};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::change::{ChangeEmitter, ChangeSubscription, ConfigChangeSource};
use super::contracts::{
    ConfigBackend, ConfigModify, ConfigRevision, ConfigStoreResult, StoreError, VersionedConfig,
    deserialize_dynamic_config_blocking, parse_dynamic_config_blocking,
    validate_and_serialize_yaml_blocking, with_timeout,
};
use galax_model::DynamicConfig;

mod watch;

/// 单次 etcd RPC、连接探测或 Watch 创建的超时上限。
pub(super) const ETCD_OP_TIMEOUT: Duration = Duration::from_secs(5);
/// 与 Watch 创建及后台事件共用的长连接保活间隔与超时。
const ETCD_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const ETCD_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);
/// TCP 层保活探测间隔。
const ETCD_TCP_KEEPALIVE: Duration = Duration::from_secs(60);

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

/// 基于 etcd v3 的动态配置仓库（持久化后端）。
///
/// 本类型只负责单键读取与 CAS 写入；Watch 订阅与重连对账由
/// [`EtcdChangeSource`] 承担，并通过 [`ConfigChangeSource`] 接入 `CachedConfigStore`。
pub struct EtcdConfigStore {
    client: Client,
    key: String,
    /// 进程内写操作互斥锁，与 etcd 跨进程 CAS 共同保证读改写顺序执行。
    write_lock: Mutex<()>,
    /// 与 [`EtcdChangeSource`] 共享的活跃发射器引用，写成功后推进内容指纹以跳过自写回环重解析。
    active_emitter: Arc<parking_lot::Mutex<Option<ChangeEmitter>>>,
}

impl EtcdConfigStore {
    /// 异步初始化 etcd 客户端；地址参数非法、etcd 不可达或认证失败时返回错误。
    ///
    /// # Errors
    /// 参数非法、连接超时、认证失败等返回对应 [`StoreError`]。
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
        Ok(Self {
            client,
            key,
            write_lock: Mutex::new(()),
            active_emitter: Arc::new(parking_lot::Mutex::new(None)),
        })
    }

    /// 构造共享同一 etcd 客户端与键路径的 Watch 变更源。
    pub fn change_source(&self) -> EtcdChangeSource {
        EtcdChangeSource {
            client: self.client.clone(),
            key: self.key.clone(),
            active_emitter: self.active_emitter.clone(),
        }
    }

    async fn load_config_inner(&self) -> ConfigStoreResult<VersionedConfig> {
        let state = fetch_key_state(&self.client, &self.key).await?;
        let Some(value) = state.value else {
            log::warn!("etcd 配置键不存在，按空配置处理 [key={}]", self.key);
            return Ok(VersionedConfig::new(DynamicConfig::default(), 0));
        };
        let revision = revision_from_i64(value.mod_revision);
        let operation = format!("解析 etcd 动态配置(key={})", self.key);
        let config = parse_dynamic_config_blocking(value.content, &operation).await?;
        Ok(VersionedConfig::new(config, revision))
    }

    async fn modify_all_snapshot_inner(
        &self,
        modify: ConfigModify,
    ) -> ConfigStoreResult<VersionedConfig> {
        let _guard = self.write_lock.lock().await;
        let state = fetch_key_state(&self.client, &self.key).await?;
        let operation = format!("解析 etcd 动态配置(key={})", self.key);
        let (mut config, expected_mod_revision) = match state.value {
            Some(value) => (
                deserialize_dynamic_config_blocking(value.content, &operation).await?,
                Some(value.mod_revision),
            ),
            None => (DynamicConfig::default(), None),
        };
        modify(&mut config).map_err(|error| StoreError::from_anyhow("修改 etcd 配置", error))?;
        let serialize_operation = format!("校验并序列化 etcd 动态配置(key={})", self.key);
        let (config, new_content) =
            validate_and_serialize_yaml_blocking(config, &serialize_operation).await?;
        let revision =
            commit_with_cas(&self.client, &self.key, &new_content, expected_mod_revision).await?;
        if let Some(emitter) = self.active_emitter.lock().as_ref() {
            emitter.mark_content_seen(&new_content);
        }
        log::info!(
            "已发布动态配置到 etcd [key={}, revision={}]",
            self.key,
            revision
        );
        Ok(VersionedConfig::new(config, revision))
    }
}

#[async_trait]
impl ConfigBackend for EtcdConfigStore {
    async fn load_config(&self) -> ConfigStoreResult<VersionedConfig> {
        self.load_config_inner().await
    }

    async fn modify_all(&self, modify: ConfigModify) -> ConfigStoreResult<VersionedConfig> {
        self.modify_all_snapshot_inner(modify).await
    }
}

/// 将 etcd 的 i64 revision 防御性转换为无符号修订号，负值按 0 处理。
pub(super) fn revision_from_i64(revision: i64) -> ConfigRevision {
    revision.max(0) as ConfigRevision
}

/// etcd Watch 推送变更源。
pub struct EtcdChangeSource {
    client: Client,
    key: String,
    active_emitter: Arc<parking_lot::Mutex<Option<ChangeEmitter>>>,
}

#[async_trait]
impl ConfigChangeSource for EtcdChangeSource {
    async fn start(&self, emitter: ChangeEmitter) -> ConfigStoreResult<ChangeSubscription> {
        *self.active_emitter.lock() = Some(emitter.clone());
        let state = fetch_key_state(&self.client, &self.key).await?;
        if let Some(value) = state.value {
            // 记录初始观测内容，避免 Watch 首个事件或重连对账重复广播未变化内容。
            emitter.mark_content_seen(&value.content);
        }
        let start_revision = watch::watch_start_revision(state.header_revision);
        let shutdown = CancellationToken::new();
        let ctx = watch::EtcdWatchContext {
            transport: Arc::new(self.client.clone()),
            key: self.key.clone(),
            emitter,
            shutdown: shutdown.clone(),
        };
        let task = watch::spawn_watch_task(ctx, start_revision);
        log::info!(
            "etcd 动态配置监听已启动 [key={}, start_revision={}]",
            self.key,
            start_revision
        );
        Ok(ChangeSubscription::new("etcd 配置监听", shutdown, task))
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
    let joined = endpoints.join(",");
    with_timeout(format!("连接 etcd({joined})"), ETCD_OP_TIMEOUT, async {
        Client::connect(endpoints.to_vec(), Some(options))
            .await
            .map_err(|error| anyhow::anyhow!("连接 etcd 集群失败(endpoints={joined}): {error}"))
    })
    .await
}

/// 获取 key 当前值与响应头 revision。
async fn fetch_key_state(client: &Client, key: &str) -> ConfigStoreResult<EtcdKeyState> {
    // etcd_client::Client 内部共享 gRPC Channel，clone 成本低；克隆出可变句柄
    // 让并发读取/写入无需共享同一把客户端互斥锁。
    let mut client = client.clone();
    let response = with_timeout(format!("etcd get(key={key})"), ETCD_OP_TIMEOUT, async {
        client
            .get(key.to_string(), None)
            .await
            .map_err(|error| anyhow::anyhow!("从 etcd 读取配置失败(key={key}): {error}"))
    })
    .await?;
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

/// 提交 CAS 写入并返回事务落盘后的集群修改修订号；版本被其他写者推进时返回 [`StoreError::Conflict`]。
async fn commit_with_cas(
    client: &Client,
    key: &str,
    new_content: &str,
    expected_mod_revision: Option<i64>,
) -> ConfigStoreResult<ConfigRevision> {
    let txn = build_put_txn(key, new_content, expected_mod_revision);
    let mut client = client.clone();
    let response = with_timeout(format!("etcd txn(key={key})"), ETCD_OP_TIMEOUT, async {
        client
            .txn(txn)
            .await
            .map_err(|error| anyhow::anyhow!("写入 etcd 配置失败(key={key}): {error}"))
    })
    .await?;
    if !response.succeeded() {
        return Err(StoreError::Conflict(format!(
            "etcd 配置在修改期间已被其他节点更新(CAS 冲突, key={key}),请刷新后重试"
        )));
    }
    let revision = response
        .header()
        .map(|header| header.revision())
        .filter(|revision| *revision > 0)
        .ok_or_else(|| {
            StoreError::Backend(format!("etcd 事务响应缺少有效集群修订号(key={key})"))
        })?;
    Ok(revision_from_i64(revision))
}

#[cfg(test)]
mod tests;
