use crate::context::PluginCtx;
use crate::impls::{default_false, default_true};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use http::header::HeaderName;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Deserialize;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Instant;

fn default_trigger_header() -> String {
    "X-Debug".to_string()
}

/// 调试响应头注入插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct DebugHeadersConfig {
    /// 触发调试头注入的请求头名称，默认 "X-Debug"
    #[serde(default = "default_trigger_header")]
    pub trigger_header: String,
    /// 触发所需的 Header 预期值，如为 None 则只要存在该 Header 即可触发（例如 "true" 或内部鉴权Token）
    pub trigger_value: Option<String>,
    /// 是否注入路由 ID (X-Debug-Route-Id)，默认 true
    #[serde(default = "default_true")]
    pub include_route_id: bool,
    /// 是否注入已匹配命中的插件列表 (X-Debug-Plugins)，默认 true
    #[serde(default = "default_true")]
    pub include_plugins: bool,
    /// 是否注入上游后端地址 (X-Debug-Upstream)，默认 true
    #[serde(default = "default_true")]
    pub include_upstream: bool,
    /// 是否注入网关总处理耗时 (X-Debug-Duration-Ms)，默认 true
    #[serde(default = "default_true")]
    pub include_duration: bool,
    /// 是否注入网关实例节点名 (X-Debug-Node)，默认 false
    #[serde(default = "default_false")]
    pub include_node: bool,
    /// 静态节点名称或自定义标识
    pub node_name: Option<String>,
}

/// 调试状态暂存
pub(crate) struct DebugState {
    start_time: Instant,
}

/// 调试响应头注入插件：在收到指定 Debug 请求头（如 X-Debug: true）时，在响应头注入网关路由、耗时、上游等调试诊断元数据。
pub struct DebugHeadersPlugin {
    trigger_header: HeaderName,
    trigger_value: Option<String>,
    include_route_id: bool,
    include_plugins: bool,
    include_upstream: bool,
    include_duration: bool,
    include_node: bool,
    node_name: String,
}

impl DebugHeadersPlugin {
    /// 校验并预编译 `trigger_header` 为 `HeaderName`。
    fn compile_trigger_header(config: &DebugHeadersConfig) -> anyhow::Result<HeaderName> {
        let trimmed = config.trigger_header.trim();
        if trimmed.is_empty() {
            anyhow::bail!("DebugHeaders 插件 trigger_header 不能为空");
        }
        HeaderName::from_str(trimmed)
            .map_err(|e| anyhow::anyhow!("DebugHeaders trigger_header [{}] 非法: {}", trimmed, e))
    }

    pub fn new(config: DebugHeadersConfig) -> anyhow::Result<Self> {
        let trigger_header = Self::compile_trigger_header(&config)?;
        if config.trigger_value.is_none() {
            log::warn!(
                "DebugHeaders 插件未配置 trigger_value 凭证密钥，任何携带 [{}] 请求头的客户端均可获取内部拓扑元数据",
                trigger_header
            );
        }

        let node_name = config.node_name.unwrap_or_else(|| {
            std::env::var("HOSTNAME").unwrap_or_else(|_| "galax-gateway".to_string())
        });

        Ok(Self {
            trigger_header,
            trigger_value: config.trigger_value,
            include_route_id: config.include_route_id,
            include_plugins: config.include_plugins,
            include_upstream: config.include_upstream,
            include_duration: config.include_duration,
            include_node: config.include_node,
            node_name,
        })
    }

    /// 检查请求是否满足触发条件
    fn should_trigger(&self, session: &Session) -> bool {
        let headers = &session.req_header().headers;
        if let Some(val) = headers.get(&self.trigger_header)
            && let Ok(v_str) = val.to_str()
        {
            if let Some(expected) = &self.trigger_value {
                return v_str.trim().eq_ignore_ascii_case(expected.trim());
            }
            return true;
        }
        false
    }
}
impl GatewayPlugin for DebugHeadersPlugin {
    fn name(&self) -> &'static str {
        "DebugHeaders"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::RESPONSE_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready({
            if self.should_trigger(session) {
                ctx.set_state(DebugState {
                    start_time: Instant::now(),
                });
            }
            Ok(PluginAction::Continue)
        })
    }

    fn response_filter(
        &self,
        _session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut PluginCtx,
    ) -> crate::PluginResult<()> {
        let Some(state) = ctx.get_state::<DebugState>() else {
            return Ok(());
        };

        // 1. 注入耗时
        if self.include_duration {
            let duration_ms = state.start_time.elapsed().as_secs_f64() * 1000.0;
            let _ = upstream_response
                .insert_header("X-Debug-Duration-Ms", format!("{:.2}ms", duration_ms));
        }

        // 2. 注入路由 ID
        if self.include_route_id {
            let r_id = ctx.route_id();
            let _ = upstream_response.insert_header("X-Debug-Route-Id", r_id);
        }

        // 3. 注入已匹配插件列表
        if self.include_plugins
            && let Some(ref names) = ctx.plugin_names_header
            && !names.is_empty()
        {
            let _ = upstream_response.insert_header("X-Debug-Plugins", names.as_ref());
        }

        // 4. 注入节点标识
        if self.include_node {
            let _ = upstream_response.insert_header("X-Debug-Node", &self.node_name);
        }

        // 5. 注入上游目标地址
        if self.include_upstream
            && let Some(ref inst) = ctx.target_instance
        {
            let upstream_addr = format!("{}:{}", inst.ip, inst.port);
            let _ = upstream_response.insert_header("X-Debug-Upstream", upstream_addr);
        }

        Ok(())
    }
}

impl GatewayPluginWithConfig for DebugHeadersPlugin {
    type Config = DebugHeadersConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        let _ = Self::compile_trigger_header(&config)?;
        Ok(())
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(
    DebugHeadersPlugin,
    "DebugHeaders",
    "调试响应头注入 (DebugHeaders)",
    "当请求携带指定的调试请求头时，在响应头注入网关路由 ID、命中插件、处理耗时与上游等调试诊断元数据。",
    "traffic"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_debug_headers_config_deserialization() {
        let json = serde_json::json!({
            "trigger_header": "X-Debug",
            "trigger_value": "true",
            "include_route_id": true,
            "include_plugins": true,
            "include_upstream": true,
            "include_duration": true,
            "include_node": true,
            "node_name": "node-worker-01"
        });
        let config: DebugHeadersConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.trigger_header, "X-Debug");
        assert_eq!(config.trigger_value, Some("true".to_string()));
        assert!(config.include_route_id);
        assert!(config.include_duration);
        assert_eq!(config.node_name, Some("node-worker-01".to_string()));

        let plugin = DebugHeadersPlugin::new(config);
        assert!(plugin.is_ok());
    }
}
