use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

/// 服务实例信息定义。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceInstance {
    /// 实例唯一标识，用于多源去重
    pub instance_id: String,
    /// 所属微服务名称
    pub service_name: String,
    /// 物理 IP 地址
    pub ip: String,
    /// 物理端口
    pub port: u16,
    /// 标签列表，用于灰度路由等场景
    #[serde(default)]
    pub tags: Vec<String>,
    /// 权重，默认值为 100
    #[serde(default = "ServiceInstance::default_weight")]
    pub weight: u32,
    /// 实例当前的活跃连接数
    #[serde(skip, default = "ServiceInstance::default_active_conns")]
    pub active_conns: Arc<AtomicUsize>,
}

impl ServiceInstance {
    fn default_weight() -> u32 {
        100
    }
    fn default_active_conns() -> Arc<AtomicUsize> {
        Arc::new(AtomicUsize::new(0))
    }
}

// 手动实现 PartialEq:排除 active_conns(Arc<AtomicUsize> 运行时状态)。
// 实例判等只基于身份与配置字段;反序列化来的实例各自持有独立计数器,不应参与相等性比较。
impl PartialEq for ServiceInstance {
    fn eq(&self, other: &Self) -> bool {
        self.instance_id == other.instance_id
            && self.service_name == other.service_name
            && self.ip == other.ip
            && self.port == other.port
            && self.tags == other.tags
            && self.weight == other.weight
    }
}

impl Eq for ServiceInstance {}

/// 服务发现多源配置枚举。支持 Static 本地发现和 Nacos 动态发现。
///
/// 此处的「服务发现」指从注册中心拉取「某个服务名下的物理实例列表」,
/// 与动态配置源(路由/插件/服务策略)是两回事,二者可独立配置、分别对接不同后端。
///
/// 每个源携带稳定 `id`,作为 ConfigStore CRUD 定位键与运行期增删子客户端的标识;
/// 配置未显式提供时为空串,由消费方(启动构建/数据面事件处理)兜底生成。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum DiscoveryConfig {
    /// 静态服务实例发现
    Static {
        /// 源唯一标识,用于 ConfigStore CRUD 与运行期增删定位
        #[serde(default)]
        id: String,
        /// 静态服务注册映射,键为服务名,值为该服务下的物理节点实例列表
        services: std::collections::HashMap<String, Vec<ServiceInstance>>,
    },
    /// Nacos 服务发现
    Nacos {
        /// 源唯一标识,用于 ConfigStore CRUD 与运行期增删定位
        #[serde(default)]
        id: String,
        /// Nacos 服务器地址,例如 "http://127.0.0.1:8848"
        server_addr: String,
        /// 命名空间 ID,可选
        namespace: Option<String>,
        /// 监听组名称,可选,默认 DEFAULT_GROUP
        group: Option<String>,
        /// 认证用户名,可选
        username: Option<String>,
        /// 认证密码,可选
        password: Option<String>,
    },
}

impl DiscoveryConfig {
    /// 返回源唯一标识(可能为空串,由消费方兜底)。
    pub fn id(&self) -> &str {
        match self {
            DiscoveryConfig::Static { id, .. } => id,
            DiscoveryConfig::Nacos { id, .. } => id,
        }
    }

    /// 返回源类型名称("Static" / "Nacos"),供控制台展示与日志。
    pub fn type_name(&self) -> &'static str {
        match self {
            DiscoveryConfig::Static { .. } => "Static",
            DiscoveryConfig::Nacos { .. } => "Nacos",
        }
    }

    /// 若 id 为空,按类型兜底生成(Static 用服务名、Nacos 用 server_addr),
    /// 保证 ConfigStore 持久化与运行期增删可定位。生产环境建议显式提供 id。
    pub fn ensure_id(&mut self) {
        match self {
            DiscoveryConfig::Static { id, services } => {
                if id.is_empty() {
                    let mut names: Vec<&str> = services.keys().map(|s| s.as_str()).collect();
                    names.sort();
                    *id = format!("static-{}", names.join(","));
                }
            }
            DiscoveryConfig::Nacos { id, server_addr, .. } => {
                if id.is_empty() {
                    *id = format!("nacos-{}", server_addr);
                }
            }
        }
    }
}
