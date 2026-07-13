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
