use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use nacos_sdk::api::config::{
    ConfigChangeListener, ConfigResponse, ConfigService, ConfigServiceBuilder,
};
use nacos_sdk::api::error::Error as NacosError;
use tokio::sync::{Mutex, broadcast};

use galax_common::store::{ConfigEvent, ConfigModify, ConfigStore, diff_configs};

use crate::dynamic::DynamicConfig;
use crate::dynamic::DynamicConfigExt;
use galax_common::nacos::build_nacos_client_props;

/// Nacos 网络操作超时。modify_all 持锁横跨网络(get + publish),
/// 服务端响应慢会阻塞并发写入,统一加 5s 超时(设计文档 §10)。
const NACOS_OP_TIMEOUT: Duration = Duration::from_secs(5);

/// 基于 Nacos 配置中心的动态配置仓库。
///
/// 一个 `dataId` 对应一份完整的 [`DynamicConfig`] YAML 字符串。
/// 构造时通过 [`ConfigService::add_listener`] 注册监听(随 store 生命周期存活);
/// Nacos 服务端经长连接推送变更(含本仓库 publish 后的回推)时,
/// 监听回调 diff 新旧配置,向 [`broadcast`](broadcast) 通道广播细粒度 [`ConfigEvent`]。
///
/// 写操作经 [`ConfigStore::modify_all`]:本地写锁保护下
/// 「get_config → 闭包 → validate → publish_config」全程原子(进程内串行化)。
/// 注意本地锁不能阻止外部写者(另一进程/人工在 Nacos 控制台直发同一 data_id),
/// 部署要求上约定单写者(设计文档 §10)。
///
/// **客户端生命周期**:内部持有的 [`ConfigService`] 维护与服务端的长连接,
/// 必须长期存活直至应用停止。本结构由上层 `Arc<dyn ConfigStore>` 持有,
/// 与网关生命周期一致,符合官方「一个应用仅一个 Config 客户端且长期持有」的建议。
pub struct NacosConfigStore {
    config_service: ConfigService,
    data_id: String,
    group: String,
    /// 写操作互斥锁,保证 read-modify-publish 原子性(进程内串行化)
    write_lock: Mutex<()>,
    /// 事件广播通道(构造时创建一次,subscribe 复用)
    event_tx: broadcast::Sender<Vec<ConfigEvent>>,
}

impl NacosConfigStore {
    /// 异步初始化 Nacos 配置中心客户端并注册变更监听。
    ///
    /// 参数语义与 [`galax_discovery::NacosDiscoveryClient::new`] 保持一致,
    /// 额外接受 `data_id` 指定要监听的配置项。
    /// 客户端属性构造复用 [`build_nacos_client_props`],与服务发现侧统一,避免漂移。
    pub async fn new(
        server_addr: String,
        namespace: Option<String>,
        group: Option<String>,
        data_id: String,
        username: Option<String>,
        password: Option<String>,
    ) -> Result<Self> {
        let (props, has_auth) =
            build_nacos_client_props(server_addr, namespace, username, password);
        let mut builder = ConfigServiceBuilder::new(props);
        if has_auth {
            // 启用 Nacos HTTP 认证插件(官方 SDK 要求显式开启,否则用户名密码不生效)
            builder = builder.enable_auth_plugin_http();
        }
        let config_service = builder
            .build()
            .await
            .map_err(|e| anyhow::anyhow!("初始化 Nacos 配置中心客户端失败: {:?}", e))?;

        let group = group.unwrap_or_else(|| "DEFAULT_GROUP".to_string());
        let (event_tx, _rx) = broadcast::channel(64);

        // 监听器随 store 生命周期注册(设计文档 §4.4 契约变更:不再随接收端 drop 注销)
        let listener = Arc::new(NacosConfigListener {
            event_tx: event_tx.clone(),
            prev: Arc::new(std::sync::Mutex::new(None)),
        });
        config_service
            .add_listener(data_id.clone(), group.clone(), listener)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "注册 Nacos 配置监听失败(data_id={}, group={}): {:?}",
                    data_id,
                    group,
                    e
                )
            })?;

        log::info!(
            "Nacos 动态配置监听已启动 [data_id={}, group={}]",
            data_id,
            group
        );

        Ok(Self {
            config_service,
            data_id,
            group,
            write_lock: Mutex::new(()),
            event_tx,
        })
    }

    /// 拉取配置原始内容(带超时与友好错误映射)。
    async fn fetch_content(&self) -> Result<String> {
        let resp = tokio::time::timeout(
            NACOS_OP_TIMEOUT,
            self.config_service
                .get_config(self.data_id.clone(), self.group.clone()),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "从 Nacos 拉取配置超时({:?},data_id={}, group={})",
                NACOS_OP_TIMEOUT,
                self.data_id,
                self.group
            )
        })?
        .map_err(|e| match &e {
            NacosError::ConfigNotFound(_) => anyhow::anyhow!(
                "Nacos 配置不存在(data_id={}, group={}),请先在 Nacos 控制台发布该配置",
                self.data_id,
                self.group
            ),
            _ => anyhow::anyhow!(
                "从 Nacos 拉取配置失败(data_id={}, group={}): {:?}",
                self.data_id,
                self.group,
                e
            ),
        })?;
        log::info!(
            "已从 Nacos 加载动态配置 [data_id={}, group={}, len={}]",
            self.data_id,
            self.group,
            resp.content().len()
        );
        Ok(resp.content().to_string())
    }
}

#[async_trait]
impl ConfigStore for NacosConfigStore {
    async fn load_config(&self) -> Result<DynamicConfig> {
        let content = self.fetch_content().await?;
        DynamicConfig::parse_yaml(&content).with_context(|| {
            format!(
                "从 Nacos 加载配置失败(data_id={}, group={})",
                self.data_id, self.group
            )
        })
    }

    async fn modify_all(&self, modify: ConfigModify<'_>) -> Result<()> {
        // 本地写锁:串行化进程内的 read-modify-publish
        let _guard = self.write_lock.lock().await;
        let content = self.fetch_content().await?;
        let mut config = DynamicConfig::parse_yaml(&content).with_context(|| {
            format!(
                "从 Nacos 加载配置失败(data_id={}, group={})",
                self.data_id, self.group
            )
        })?;
        modify(&mut config).context("修改配置失败")?;
        config.validate().context("修改后配置语义校验失败")?;
        let new_content = serde_yaml::to_string(&config).context("序列化配置内容为 YAML 失败")?;

        let success = tokio::time::timeout(
            NACOS_OP_TIMEOUT,
            self.config_service.publish_config(
                self.data_id.clone(),
                self.group.clone(),
                new_content,
                Some("yaml".to_string()),
            ),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "发布配置到 Nacos 超时({:?},data_id={}, group={})",
                NACOS_OP_TIMEOUT,
                self.data_id,
                self.group
            )
        })?
        .map_err(|e| {
            anyhow::anyhow!(
                "发布配置到 Nacos 失败(data_id={}, group={}): {:?}",
                self.data_id,
                self.group,
                e
            )
        })?;
        if !success {
            anyhow::bail!(
                "发布配置到 Nacos 失败:服务端返回 false(data_id={}, group={})",
                self.data_id,
                self.group
            );
        }
        log::info!(
            "已发布动态配置到 Nacos [data_id={}, group={}]",
            self.data_id,
            self.group
        );
        // 不直接广播事件:Nacos 会把发布内容回推给 listener,
        // 由 listener diff 新旧配置产出细粒度事件,保证事件与「实际生效的配置」一致。
        Ok(())
    }

    async fn subscribe(&self) -> Result<broadcast::Receiver<Vec<ConfigEvent>>> {
        Ok(self.event_tx.subscribe())
    }

    // CRUD 方法无需覆盖:默认实现全部委托 modify_all,
    // 在本地写锁保护下天然具备 read-modify-publish 原子性。
}

/// Nacos 配置变更监听器。
///
/// SDK 在长连接收到变更时回调 [`ConfigChangeListener::notify`](同步上下文):
/// 重新解析 + 校验后,与缓存的上一份配置 diff,产出细粒度事件批次广播。
/// 解析失败时仅记录日志(回调签名不返回 Result,无法向上传播),基线不更新,
/// 下次成功推送时 diff 的是累积变更,事件仍正确。
struct NacosConfigListener {
    event_tx: broadcast::Sender<Vec<ConfigEvent>>,
    /// 上一份成功处理的配置(diff 基线)。None 表示基线未建立,
    /// 首次推送退化为 FullReload,避免把整份配置误报为「全部新增」。
    /// SDK 回调为同步上下文,用 std Mutex(临界区内无 await,仅内存 diff)。
    prev: Arc<std::sync::Mutex<Option<DynamicConfig>>>,
}

impl ConfigChangeListener for NacosConfigListener {
    fn notify(&self, config_resp: ConfigResponse) {
        log::info!(
            "收到 Nacos 配置变更推送 [data_id={}, group={}, md5={}]",
            config_resp.data_id(),
            config_resp.group(),
            config_resp.md5()
        );
        match DynamicConfig::parse_yaml(config_resp.content()) {
            Ok(new) => {
                let mut guard = self.prev.lock().unwrap_or_else(|e| e.into_inner());
                let events = match guard.as_ref() {
                    Some(prev) => diff_configs(prev, &new),
                    None => vec![ConfigEvent::FullReload(new.clone())],
                };
                *guard = Some(new);
                if !events.is_empty() {
                    // send 返回 Err 仅表示当前没有接收方,丢弃本批即可
                    // (消费方 subscribe 后会 load_config 全量恢复)
                    let _ = self.event_tx.send(events);
                }
            }
            Err(e) => log::error!("Nacos 动态配置热重载解析失败: {:?}", e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_yaml_valid() {
        let content = r#"
routes:
  - id: user-api
    uri: "lb://user-service"
    predicates:
      Path:
        - "/user/**"
global_plugins: []
services: {}
"#;
        let cfg = DynamicConfig::parse_yaml(content).expect("合法 YAML 应解析成功");
        assert_eq!(cfg.routes.len(), 1);
        assert_eq!(cfg.routes[0].id, "user-api");
    }

    #[test]
    fn test_parse_yaml_rejects_invalid() {
        let content = "routes: \"not-a-list\"\n";
        assert!(
            DynamicConfig::parse_yaml(content).is_err(),
            "非法 YAML 应解析失败"
        );
    }
}
