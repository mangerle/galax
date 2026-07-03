use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;
use nacos_sdk::api::naming::{NamingService, NamingServiceBuilder, NamingChangeEvent, NamingEventListener};
use nacos_sdk::api::props::ClientProps;
use crate::client::DiscoveryClient;
use crate::instance::ServiceInstance;

/// 构造 Nacos 客户端公共属性(`ClientProps`)并返回是否需要启用 HTTP 认证插件。
///
/// NamingService(服务发现)与 ConfigService(配置中心)共用此逻辑,
/// 避免地址清洗、命名空间、认证参数处理在两处实现间漂移。
/// 返回 `has_auth=true` 时,调用方需自行 `builder.enable_auth_plugin_http()`
/// (官方 SDK 要求显式开启,否则用户名密码不生效)。
pub fn build_nacos_client_props(
    server_addr: String,
    namespace_id: Option<String>,
    username: Option<String>,
    password: Option<String>,
) -> (ClientProps, bool) {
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
    (props, has_auth)
}

/// Nacos 服务发现客户端。
pub struct NacosDiscoveryClient {
    naming_service: NamingService,
    group_name: String,
}

impl NacosDiscoveryClient {
    /// 异步初始化官方 Nacos Naming 客户端，支持用户名密码认证
    pub async fn new(
        server_addr: String,
        namespace_id: Option<String>,
        group_name: Option<String>,
        username: Option<String>,
        password: Option<String>,
    ) -> Result<Self> {
        let (props, has_auth) =
            build_nacos_client_props(server_addr, namespace_id, username, password);
        let mut builder = NamingServiceBuilder::new(props);
        if has_auth {
            // 启用 Nacos HTTP 认证插件(官方 SDK 要求显式开启,否则用户名密码不生效)
            builder = builder.enable_auth_plugin_http();
        }
        let naming_service = builder
            .build()
            .await
            .map_err(|e| anyhow::anyhow!("初始化 Nacos 失败: {:?}", e))?;
        Ok(Self {
            naming_service,
            group_name: group_name.unwrap_or_else(|| "DEFAULT_GROUP".to_string()),
        })
    }
}

#[async_trait]
impl DiscoveryClient for NacosDiscoveryClient {
    fn client_name(&self) -> &str {
        "Nacos"
    }

    async fn get_instances(&self, service_name: &str) -> Result<Vec<ServiceInstance>> {
        // 调用官方 SDK 的 select_instances 查询 healthy_only = true 的节点
        let instances = self.naming_service
            .select_instances(
                service_name.to_string(),
                Some(self.group_name.clone()),
                Vec::new(),
                true,
                true,
            )
            .await
            .map_err(|e| anyhow::anyhow!("Nacos 拉取实例失败: {:?}", e))?;

        let res = instances
            .into_iter()
            .filter(|inst| inst.enabled)
            .map(|inst| {
                let mut tags = Vec::new();
                if let Some(version) = inst.metadata.get("version") {
                    tags.push(version.clone());
                }
                if let Some(tag) = inst.metadata.get("tag") {
                    tags.push(tag.clone());
                }
                let port = inst.port as u16;
                let instance_id = inst.instance_id.clone().unwrap_or_else(|| {
                    format!("{}#{:?}#{}", inst.ip, port, service_name)
                });
                
                ServiceInstance {
                    instance_id,
                    service_name: service_name.to_string(),
                    ip: inst.ip.clone(),
                    port,
                    tags,
                    weight: (inst.weight * 100.0) as u32,
                    active_conns: Default::default(),
                }
            })
            .collect();

        Ok(res)
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        // 调用官方 SDK 的 get_service_list 拉取当前组的所有微服务列表
        let list = self.naming_service
            .get_service_list(
                1,
                1000,
                Some(self.group_name.clone()),
            )
            .await
            .map_err(|e| anyhow::anyhow!("Nacos 拉取服务列表失败: {:?}", e))?;
        
        Ok(list.0)
    }

    async fn subscribe(
        &self,
        service_name: &str,
        callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
    ) -> Result<()> {
        let listener = Arc::new(NacosListener {
            service_name: service_name.to_string(),
            callback,
        });

        self.naming_service
            .subscribe(
                service_name.to_string(),
                Some(self.group_name.clone()),
                Vec::new(),
                listener,
            )
            .await
            .map_err(|e| anyhow::anyhow!("Nacos 订阅服务变动失败: {:?}", e))?;

        Ok(())
    }
}

struct NacosListener {
    service_name: String,
    callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
}

impl NamingEventListener for NacosListener {
    fn event(&self, event: Arc<NamingChangeEvent>) {
        log::info!("接收到 Nacos 实例变更 Push 事件，服务: {:?}", event.service_name);
        
        let nacos_insts = event.instances.clone().unwrap_or_default();
        let instances: Vec<ServiceInstance> = nacos_insts
            .into_iter()
            .filter(|inst| inst.enabled && inst.healthy)
            .map(|inst| {
                let mut tags = Vec::new();
                if let Some(version) = inst.metadata.get("version") {
                    tags.push(version.clone());
                }
                if let Some(tag) = inst.metadata.get("tag") {
                    tags.push(tag.clone());
                }
                let port = inst.port as u16;
                let instance_id = inst.instance_id.clone().unwrap_or_else(|| {
                    format!("{}#{:?}#{}", inst.ip, port, self.service_name)
                });
                
                ServiceInstance {
                    instance_id,
                    service_name: self.service_name.clone(),
                    ip: inst.ip.clone(),
                    port,
                    tags,
                    weight: (inst.weight * 100.0) as u32,
                    active_conns: Default::default(),
                }
            })
            .collect();
            
        (self.callback)(instances);
    }
}
