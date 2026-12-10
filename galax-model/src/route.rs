use crate::plugin::PluginDefinition;
use crate::predicates::Predicates;
use crate::timeout::TimeoutConfig;
use serde::{Deserialize, Serialize};

/// 路由定义，对应配置文件中的静态或动态路由配置结构。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteDefinition {
    /// 路由唯一标识
    pub id: String,
    /// 路由目标 URI，例如 "lb://user-service" 或 "https://api.example.com"
    pub uri: String,
    /// 路由匹配优先级，数值越小越优先，默认为 0
    #[serde(default)]
    pub order: i32,
    /// 路由断言集合(路径/方法/请求头),各维度按各自语义匹配,详见 [`Predicates`]。
    /// 省略时表示不约束任何维度。
    #[serde(default)]
    pub predicates: Predicates,
    /// 结构化插件配置列表
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<PluginDefinition>,
    /// 裁剪前 N 个路径前缀分段
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strip_prefix: Option<usize>,
    /// 精确裁剪第 N 个路径前缀分段 (1-indexed)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strip_index: Option<usize>,
    /// 路由级连接与超时细粒度配置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<TimeoutConfig>,
}

impl RouteDefinition {
    /// 创建一个新的便捷路由定义，默认断言路径为 "/**"，插件列表为空，超时与前缀裁剪配置为空。
    pub fn new(id: impl Into<String>, uri: impl Into<String>) -> Self {
        let predicates = Predicates {
            path: Some(vec!["/**".to_string()]),
            ..Default::default()
        };
        Self {
            id: id.into(),
            uri: uri.into(),
            order: 0,
            predicates,
            plugins: vec![],
            strip_prefix: None,
            strip_index: None,
            timeout: None,
        }
    }
}
