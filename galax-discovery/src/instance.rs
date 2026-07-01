use serde::{Deserialize, Serialize};

/// 服务实例信息定义。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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
    #[serde(default = "default_weight")]
    pub weight: u32,
}

fn default_weight() -> u32 {
    100
}
