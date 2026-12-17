use std::io::Write;
use std::sync::Arc;
use std::time::Instant;

use http::HeaderValue;
use http::header::HeaderName;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;

use crate::context::{PluginCtx, RequestInfo, UpstreamInfo};
use crate::headers::{
    X_DEBUG_DURATION_MS, X_DEBUG_NODE, X_DEBUG_PLUGINS, X_DEBUG_ROUTE_ID, X_DEBUG_UPSTREAM,
};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};

pub use galax_plugin_schema::debug_headers::*;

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
    node_name: Option<HeaderValue>,
}

impl DebugHeadersPlugin {
    pub fn new(config: DebugHeadersConfig) -> anyhow::Result<Self> {
        let trigger_header = galax_plugin_schema::debug_headers::compile_trigger_header(&config)?;
        if config.trigger_value.is_none() {
            log::warn!(
                "DebugHeaders 插件未配置 trigger_value 凭证密钥，任何携带 [{}] 请求头的客户端均可获取内部拓扑元数据",
                trigger_header
            );
        }

        let raw_node_name = config.node_name.unwrap_or_else(|| {
            std::env::var("HOSTNAME").unwrap_or_else(|_| "galax-gateway".to_string())
        });
        let node_name = HeaderValue::from_str(&raw_node_name).ok();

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
        META.name
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::RESPONSE_FILTER
    }

    fn supports_local_response_filter(&self) -> bool {
        true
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

        // 1. 注入耗时（栈缓冲格式化，避免每请求 String 堆分配与动态头名解析）
        if self.include_duration {
            let duration_ms = state.start_time.elapsed().as_secs_f64() * 1000.0;
            let mut buf = [0u8; 32];
            let mut cursor = std::io::Cursor::new(&mut buf[..]);
            if write!(cursor, "{duration_ms:.2}ms").is_ok() {
                let len = cursor.position() as usize;
                if let Ok(hv) = HeaderValue::from_bytes(&buf[..len]) {
                    let _ = upstream_response.insert_header(X_DEBUG_DURATION_MS, hv);
                }
            }
        }

        // 2. 注入路由 ID
        if self.include_route_id {
            let r_id = ctx.route_id();
            let _ = upstream_response.insert_header(X_DEBUG_ROUTE_ID, r_id);
        }

        // 3. 注入已匹配插件列表
        if self.include_plugins
            && let Some(names) = ctx.plugin_names_header()
            && !names.is_empty()
        {
            let _ = upstream_response.insert_header(X_DEBUG_PLUGINS, names);
        }

        // 4. 注入节点标识（复用启动期预编译 HeaderValue）
        if self.include_node
            && let Some(ref node_hv) = self.node_name
        {
            let _ = upstream_response.insert_header(X_DEBUG_NODE, node_hv.clone());
        }

        // 5. 注入上游目标地址（栈缓冲拼接 ip:port，避免每请求 format! 分配）
        if self.include_upstream
            && let Some(inst) = ctx.target_instance()
        {
            let mut buf = [0u8; 64];
            let mut cursor = std::io::Cursor::new(&mut buf[..]);
            if write!(cursor, "{}:{}", inst.ip, inst.port).is_ok() {
                let len = cursor.position() as usize;
                if let Ok(hv) = HeaderValue::from_bytes(&buf[..len]) {
                    let _ = upstream_response.insert_header(X_DEBUG_UPSTREAM, hv);
                }
            }
        }

        Ok(())
    }
}

impl GatewayPluginWithConfig for DebugHeadersPlugin {
    type Config = DebugHeadersConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config).map_err(|error| {
            crate::PluginError::construction(META.name, error)
        })?))
    }
}

crate::register_plugin!(DebugHeadersPlugin, galax_plugin_schema::debug_headers::META);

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
