use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use nacos_sdk::api::config::{
    ConfigChangeListener, ConfigResponse, ConfigService, ConfigServiceBuilder,
};
use nacos_sdk::api::error::Error as NacosError;
use nacos_sdk::api::props::ClientProps;
use tokio::sync::mpsc::{self, Receiver};

use crate::config::DynamicConfig;
use crate::traits::ConfigSource;
use super::CONFIG_CHANNEL_CAPACITY;

/// 基于 Nacos 配置中心的动态配置源。
///
/// 一个 `dataId` 对应一份完整的 [`DynamicConfig`] YAML 字符串。
/// 启动时通过 [`ConfigService::get_config`] 拉取初始内容,
/// 随后通过 [`ConfigService::add_listener`] 注册监听;Nacos 服务端经长连接
/// 推送变更时回调 [`ConfigChangeListener::notify`],在其中重新解析并推送。
///
/// **客户端生命周期**:内部持有的 [`ConfigService`] 维护与服务端的长连接,
/// 必须长期存活直至应用停止。本结构由上层 `Arc<dyn ConfigSource>` 持有,
/// 与网关生命周期一致,符合官方「一个应用仅一个 Config 客户端且长期持有」的建议。
pub struct NacosConfigSource {
    config_service: ConfigService,
    data_id: String,
    group: String,
}

impl NacosConfigSource {
    /// 异步初始化 Nacos 配置中心客户端。
    ///
    /// 参数语义与 [`galax_discovery::NacosDiscoveryClient::new`] 保持一致,
    /// 额外接受 `data_id` 指定要监听的配置项。
    pub async fn new(
        server_addr: String,
        namespace_id: Option<String>,
        group: Option<String>,
        data_id: String,
        username: Option<String>,
        password: Option<String>,
    ) -> Result<Self> {
        let clean_addr = server_addr.trim_end_matches('/').to_string();
        let mut props = ClientProps::new().server_addr(clean_addr);
        if let Some(ns) = namespace_id {
            // Nacos 命名空间,"" 代表 public,SDK 底层已自动兼容
            props = props.namespace(ns);
        }
        let has_auth = username.is_some() || password.is_some();
        if let Some(user) = username {
            props = props.auth_username(user);
        }
        if let Some(pass) = password {
            props = props.auth_password(pass);
        }
        let mut builder = ConfigServiceBuilder::new(props);
        if has_auth {
            // 启用 Nacos HTTP 认证插件(官方 SDK 要求显式开启,否则用户名密码不生效)
            builder = builder.enable_auth_plugin_http();
        }
        let config_service = builder
            .build()
            .await
            .map_err(|e| anyhow::anyhow!("初始化 Nacos 配置中心客户端失败: {:?}", e))?;

        Ok(Self {
            config_service,
            group: group.unwrap_or_else(|| "DEFAULT_GROUP".to_string()),
            data_id,
        })
    }

    /// 将配置内容字符串解析为 [`DynamicConfig`] 并做语义校验。
    /// 初始加载与变更回调共用,保证两条路径的解析/校验完全一致。
    fn parse(content: &str) -> Result<DynamicConfig> {
        let config: DynamicConfig = serde_yaml::from_str(content)
            .with_context(|| "解析 Nacos 动态配置内容失败")?;
        config
            .validate()
            .with_context(|| "Nacos 动态配置语义校验失败")?;
        Ok(config)
    }
}

#[async_trait]
impl ConfigSource for NacosConfigSource {
    async fn load_config(&self) -> Result<DynamicConfig> {
        let resp = self
            .config_service
            .get_config(self.data_id.clone(), self.group.clone())
            .await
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
            "已从 Nacos 加载动态配置:data_id={}, group={}, 内容长度={}",
            self.data_id,
            self.group,
            resp.content().len()
        );
        Self::parse(resp.content())
    }

    async fn watch(&self) -> Result<Receiver<DynamicConfig>> {
        // 通道:SDK 变更回调(同步上下文)→ ConfigWatchService(异步上下文)
        // 使用有界通道,满时丢弃本次更新,语义与 FileConfigSource 一致
        let (tx, rx) = mpsc::channel::<DynamicConfig>(CONFIG_CHANNEL_CAPACITY);
        let listener = Arc::new(NacosConfigListener { tx });

        // add_listener 失败直接返回 Err,兑现 trait 契约「启动失败必须显式报错」
        self.config_service
            .add_listener(self.data_id.clone(), self.group.clone(), listener)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "注册 Nacos 配置监听失败(data_id={}, group={}): {:?}",
                    self.data_id,
                    self.group,
                    e
                )
            })?;

        log::info!(
            "Nacos 动态配置监听已启动:data_id={}, group={}",
            self.data_id,
            self.group
        );
        Ok(rx)
    }
}

/// Nacos 配置变更监听器。
///
/// SDK 在长连接收到变更时回调 [`ConfigChangeListener::notify`],
/// 将 [`ConfigResponse`] 内容重新解析+校验后推送到通道。
/// 解析失败或通道满时仅记录日志并丢弃(回调签名不返回 Result,无法向上传播)。
struct NacosConfigListener {
    tx: mpsc::Sender<DynamicConfig>,
}

impl ConfigChangeListener for NacosConfigListener {
    fn notify(&self, config_resp: ConfigResponse) {
        log::info!(
            "收到 Nacos 配置变更推送:data_id={}, group={}, md5={}",
            config_resp.data_id(),
            config_resp.group(),
            config_resp.md5()
        );
        match NacosConfigSource::parse(config_resp.content()) {
            Ok(config) => match self.tx.try_send(config) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    log::warn!(
                        "Nacos 动态配置推送通道已满({}),丢弃本次更新,等待消费者跟上",
                        CONFIG_CHANNEL_CAPACITY
                    );
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    log::info!("Nacos 动态配置接收端已关闭,监听回调不再推送");
                }
            },
            Err(e) => log::error!("Nacos 动态配置热重载解析失败: {:?}", e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_valid_yaml() {
        let content = r#"
routes:
  - id: user-api
    uri: "lb://user-service"
    predicates:
      - type: Path
        args: "/user/**"
global_plugins: []
services: {}
"#;
        let cfg = NacosConfigSource::parse(content).expect("合法 YAML 应解析成功");
        assert_eq!(cfg.routes.len(), 1);
        assert_eq!(cfg.routes[0].id, "user-api");
    }

    #[test]
    fn test_parse_rejects_invalid_yaml() {
        let content = "routes: \"not-a-list\"\n";
        assert!(
            NacosConfigSource::parse(content).is_err(),
            "非法 YAML 应解析失败"
        );
    }

    #[test]
    fn test_parse_rejects_duplicate_route_id() {
        let content = r#"
routes:
  - id: dup
    uri: "lb://a"
    predicates: []
  - id: dup
    uri: "lb://b"
    predicates: []
global_plugins: []
services: {}
"#;
        let err = NacosConfigSource::parse(content).expect_err("重复 id 应校验失败");
        assert!(
            format!("{:?}", err).contains("重复"),
            "错误信息应提示重复,实际:{}",
            err
        );
    }
}
