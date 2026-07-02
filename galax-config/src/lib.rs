use std::collections::HashMap;
use std::fs::File;
use std::sync::Arc;
use serde::{Deserialize, Serialize};
use galax_discovery::{
    DiscoveryClient, CompositeDiscoveryClient, StaticDiscoveryClient, NacosDiscoveryClient, ServiceInstance,
};
use galax_router::{RouteDefinition, PluginDefinition};

/// 服务发现多源配置枚举。支持 Static 本地发现和 Nacos 动态发现。
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum DiscoveryConfig {
    /// 静态服务实例发现
    Static {
        /// 静态服务注册映射，键为服务名，值为该服务下的物理节点实例列表
        services: HashMap<String, Vec<ServiceInstance>>,
    },
    /// Nacos 服务发现
    Nacos {
        /// Nacos 服务器地址，例如 "http://127.0.0.1:8848"
        server_addr: String,
        /// 命名空间 ID，可选
        namespace_id: Option<String>,
        /// 监听组名称，可选，默认 DEFAULT_GROUP
        group_name: Option<String>,
        /// 认证用户名，可选
        username: Option<String>,
        /// 认证密码，可选
        password: Option<String>,
    },
}

/// 全局服务级配置模型。
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ServiceConfig {
    /// 负载均衡策略名称，例如 "round_robin", "random", "weighted_random", "ip_hash", "rendezvous_hash"
    #[serde(default = "default_lb_policy")]
    pub lb_policy: String,
}

fn default_lb_policy() -> String {
    "round_robin".to_string()
}

/// 网关全局配置模型。
#[derive(Debug, Serialize, Deserialize)]
pub struct GatewayConfig {
    /// 网关监听的本地端口，例如 8000
    pub port: u16,
    /// 路由定义列表，如果在主配置中指定了 routes_file，则可以为空并通过外部文件加载
    #[serde(default)]
    pub routes: Vec<RouteDefinition>,
    /// 全局结构化插件配置，作用于所有路由
    #[serde(default)]
    pub global_plugins: Vec<PluginDefinition>,
    /// 服务配置映射，键为服务名，值为其全局策略配置
    #[serde(default)]
    pub services: HashMap<String, ServiceConfig>,
    /// 服务发现多源配置列表
    #[serde(default)]
    pub discovery: Vec<DiscoveryConfig>,
    /// 是否开启路由动态自发现后台同步，默认为 false
    #[serde(default)]
    pub dynamic_route: bool,
    /// Pingora 原生服务器配置（可选），可以直接序列化并透明赋给 Pingora Server
    pub pingora: Option<pingora::server::configuration::ServerConf>,
}

impl GatewayConfig {
    /// 根据配置的多源发现列表，自动并发地构建出最终合并去重的 CompositeDiscoveryClient。
    /// 该方法完全从 main 入口中剥离了服务发现客户端的手工遍历和 match 逻辑，实现架构收敛。
    pub async fn build_discovery_client(&self) -> anyhow::Result<Arc<CompositeDiscoveryClient>> {
        let mut clients: Vec<Box<dyn DiscoveryClient>> = vec![];

        for disc_cfg in &self.discovery {
            match disc_cfg {
                DiscoveryConfig::Static { services } => {
                    log::info!("正在从配置加载本地静态发现源，已载入静态服务数：{}", services.len());
                    let static_client = Arc::new(StaticDiscoveryClient::new(services.clone()));
                    clients.push(Box::new(static_client) as Box<dyn DiscoveryClient>);
                }
                DiscoveryConfig::Nacos { server_addr, namespace_id, group_name, username, password } => {
                    log::info!("正在初始化 Nacos 动态发现源: 地址={}, 监听组={:?}, 认证={}", server_addr, group_name, username.is_some());
                    let nacos_client = Arc::new(NacosDiscoveryClient::new(
                        server_addr.clone(),
                        namespace_id.clone(),
                        group_name.clone(),
                        username.clone(),
                        password.clone(),
                    ).await?);
                    clients.push(Box::new(nacos_client) as Box<dyn DiscoveryClient>);
                }
            }
        }

        Ok(Arc::new(CompositeDiscoveryClient::new(clients)))
    }

    /// 配合 Pingora 命令行参数 Opt，尝试从其指定的路径加载配置文件。
    /// 如果 Opt 中未指定 conf 路径，则默认加载当前目录下的 "gateway.yaml" 兜底。
    pub fn load_from_opt(opt: &pingora::server::configuration::Opt) -> anyhow::Result<Self> {
        let config_path = opt.conf.as_deref().unwrap_or("gateway.yaml");
        log::info!("正在加载网关配置文件: {}", config_path);
        
        let file = File::open(config_path)
            .map_err(|e| anyhow::anyhow!("打开配置文件 {} 失败: {:?}", config_path, e))?;
        let config: Self = serde_yaml::from_reader(file)
            .map_err(|e| anyhow::anyhow!("解析配置文件 {} 失败: {:?}", config_path, e))?;
            
        Ok(config)
    }
}

/// 从物理路径加载 YAML 配置文件。
pub fn load_config(path: &str) -> anyhow::Result<GatewayConfig> {
    let opt = pingora::server::configuration::Opt {
        conf: Some(path.to_string()),
        ..Default::default()
    };
    GatewayConfig::load_from_opt(&opt)
}
