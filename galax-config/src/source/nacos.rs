use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use nacos_sdk::api::config::{
    ConfigChangeListener, ConfigResponse, ConfigService, ConfigServiceBuilder,
};
use nacos_sdk::api::error::Error as NacosError;
use nacos_sdk::api::props::ClientProps;
use tokio::sync::watch;

use super::ConfigSource;
use crate::dynamic::DynamicConfig;
use crate::dynamic::DynamicConfigExt;

/// 构建 Nacos 客户端属性的辅助函数
pub fn build_nacos_client_props(
    server_addr: String,
    namespace: Option<String>,
    username: Option<String>,
    password: Option<String>,
) -> (ClientProps, bool) {
    let clean_addr = server_addr.trim_end_matches('/').to_string();
    let mut props = ClientProps::new().server_addr(clean_addr);
    if let Some(ns) = namespace {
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
    (props, has_auth)
}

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

        Ok(Self {
            config_service,
            group: group.unwrap_or_else(|| "DEFAULT_GROUP".to_string()),
            data_id,
        })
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
        DynamicConfig::parse_yaml(resp.content()).with_context(|| {
            format!(
                "从 Nacos 加载配置失败(data_id={}, group={})",
                self.data_id, self.group
            )
        })
    }

    async fn watch(&self) -> Result<watch::Receiver<DynamicConfig>> {
        // watch channel:SDK 变更回调(同步上下文)→ ConfigSourceService(异步上下文)。
        // watch 天然只保留最新一份配置,慢消费者跳过中间值;初始值 default 仅占位,
        // 调用方已先经 load_config apply 真实初始,首次 changed() 阻塞到第一次 send。
        let (tx, rx) = watch::channel(DynamicConfig::default());
        let listener = Arc::new(NacosConfigListener { tx: tx.clone() });

        // add_listener 失败直接返回 Err,兑现 trait 契约「启动失败必须显式报错」
        self.config_service
            .add_listener(self.data_id.clone(), self.group.clone(), listener.clone())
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

        // 接收端全部 drop 后,主动注销 listener 并释放,兑现 trait 契约
        // 「接收端 drop 后实现应主动退出后台监听并清理底层资源」。
        // ConfigService 是 Clone 的(内部 Arc),可安全移入清理任务;
        // remove_listener 按 Arc::ptr_eq 匹配,此处传入的 listener 与 add_listener
        // 时注册的 clone 共享同一内部 Arc,能被正确移除。
        let config_service = self.config_service.clone();
        let data_id = self.data_id.clone();
        let group = self.group.clone();
        tokio::spawn(async move {
            tx.closed().await; // 所有 receiver drop 时完成
            log::info!(
                "Nacos 动态配置接收端已关闭,注销监听:data_id={}, group={}",
                data_id,
                group
            );
            if let Err(e) = config_service
                .remove_listener(data_id, group, listener)
                .await
            {
                log::warn!("注销 Nacos 配置监听失败: {:?}", e);
            }
        });

        Ok(rx)
    }

    async fn save_config(&self, config: &DynamicConfig) -> Result<()> {
        config.validate().context("保存配置前进行语义校验失败")?;
        let content = serde_yaml::to_string(config).context("序列化配置内容为 YAML 失败")?;
        let success = self
            .config_service
            .publish_config(
                self.data_id.clone(),
                self.group.clone(),
                content,
                Some("yaml".to_string()),
            )
            .await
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
            "已发布动态配置到 Nacos:data_id={}, group={}",
            self.data_id,
            self.group
        );
        Ok(())
    }
}

/// Nacos 配置变更监听器。
///
/// SDK 在长连接收到变更时回调 [`ConfigChangeListener::notify`],
/// 将 [`ConfigResponse`] 内容重新解析+校验后通过 watch 通道推送。
/// 解析失败或接收端已关闭时仅记录日志(回调签名不返回 Result,无法向上传播)。
struct NacosConfigListener {
    tx: watch::Sender<DynamicConfig>,
}

impl ConfigChangeListener for NacosConfigListener {
    fn notify(&self, config_resp: ConfigResponse) {
        log::info!(
            "收到 Nacos 配置变更推送:data_id={}, group={}, md5={}",
            config_resp.data_id(),
            config_resp.group(),
            config_resp.md5()
        );
        match DynamicConfig::parse_yaml(config_resp.content()) {
            Ok(config) => {
                // 接收端全部 drop 时 send 返回 Err,此时不再推送
                // (清理任务会随后通过 remove_listener 注销本监听器)
                if self.tx.send(config).is_err() {
                    log::info!("Nacos 动态配置接收端已关闭,本次推送被丢弃");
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
