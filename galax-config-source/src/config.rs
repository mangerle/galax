use std::collections::{HashMap, HashSet};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use galax_router::{PluginDefinition, RouteDefinition};

use crate::models::ServiceConfig;

/// 动态配置内容。
///
/// 聚合所有可热更新的资源,作为网关运行期动态配置的「一份完整视图」。
/// 一个 [`ConfigSource`](crate::ConfigSource) 实现每次变更都会推送一份新的
/// [`DynamicConfig`],由上层原子替换,从而保证任意瞬间网关看到的都是完整、
/// 内部一致的配置内容。
///
/// 关于命名 `DynamicConfig` vs `DynamicSnapshot`,参见 crate 根 doc 的「命名说明」。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DynamicConfig {
    /// 路由定义列表,来源于动态配置 YAML 的 `routes` 字段
    #[serde(default)]
    pub routes: Vec<RouteDefinition>,

    /// 全局插件列表,作用于所有路由;来源于 YAML 的 `global_plugins` 字段
    #[serde(default)]
    pub global_plugins: Vec<PluginDefinition>,

    /// 服务级配置映射,键为服务名,来源于 YAML 的 `services` 字段
    /// (以服务名为键的对象)
    #[serde(default)]
    pub services: HashMap<String, ServiceConfig>,
}

impl DynamicConfig {
    /// 校验配置语义,在反序列化后调用,实现"启动即暴露问题"。
    ///
    /// 当前校验项:
    /// - 路由 id 非空且唯一(运行时 `RouteRegistry::new` 也会校验,
    ///   但在加载阶段提前校验能避免热重载时静默 rebuild 失败);
    /// - 路由 uri 非空。
    ///
    /// 注:`lb_policy` 的合法性校验由 galax-lb 侧负责(合法值是其领域知识),
    /// 此处不做,避免跨 crate 硬编码漂移。
    pub fn validate(&self) -> Result<()> {
        let mut seen = HashSet::with_capacity(self.routes.len());
        for r in &self.routes {
            if r.id.is_empty() {
                bail!("存在空路由 id,路由 id 必须非空");
            }
            if r.uri.is_empty() {
                bail!("路由 [{}] 的 uri 为空", r.id);
            }
            if !seen.insert(&r.id) {
                bail!("路由 id 重复: {}", r.id);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(id: &str, uri: &str) -> RouteDefinition {
        RouteDefinition {
            id: id.to_string(),
            uri: uri.to_string(),
            predicates: vec![],
            plugins: vec![],
            strip_prefix: None,
            strip_index: None,
        }
    }

    #[test]
    fn test_validate_accepts_valid_config() {
        let cfg = DynamicConfig {
            routes: vec![route("a", "lb://svc-a"), route("b", "http://x")],
            global_plugins: vec![],
            services: HashMap::new(),
        };
        assert!(cfg.validate().is_ok(), "合法配置应通过校验");
    }

    #[test]
    fn test_validate_rejects_duplicate_route_id() {
        let cfg = DynamicConfig {
            routes: vec![route("dup", "lb://a"), route("dup", "lb://b")],
            global_plugins: vec![],
            services: HashMap::new(),
        };
        let err = cfg.validate().expect_err("重复 id 应校验失败");
        assert!(
            format!("{:?}", err).contains("重复"),
            "错误信息应提示重复,实际:{}",
            err
        );
    }

    #[test]
    fn test_validate_rejects_empty_route_id() {
        let cfg = DynamicConfig {
            routes: vec![route("", "lb://a")],
            global_plugins: vec![],
            services: HashMap::new(),
        };
        let err = cfg.validate().expect_err("空 id 应校验失败");
        assert!(
            format!("{:?}", err).contains("空路由 id"),
            "错误信息应提示空 id,实际:{}",
            err
        );
    }

    #[test]
    fn test_validate_rejects_empty_uri() {
        let cfg = DynamicConfig {
            routes: vec![route("ok-id", "")],
            global_plugins: vec![],
            services: HashMap::new(),
        };
        let err = cfg.validate().expect_err("空 uri 应校验失败");
        assert!(
            format!("{:?}", err).contains("uri 为空"),
            "错误信息应提示空 uri,实际:{}",
            err
        );
    }
}
