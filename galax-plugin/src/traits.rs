use async_trait::async_trait;
use bytes::Bytes;
use galax_discovery::ServiceInstance;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

use crate::context::GatewayCtx;

/// 插件在 request_filter 阶段的执行决策流。
#[derive(Debug, Clone)]
pub enum PluginAction {
    /// 允许请求继续向下传递。
    Continue,
    /// 主动短路拦截请求，并声明需要的状态码、响应体和可选的自定义响应头。
    ShortCircuit {
        status: u16,
        body: String,
        headers: Option<HashMap<String, String>>,
    },
}

impl PluginAction {
    /// 统一生成标准格式的短路 JSON 响应体。
    pub fn reject(status: u16, error: &str, message: &str) -> Self {
        Self::ShortCircuit {
            status,
            body: serde_json::json!({
                "error": error,
                "message": message
            })
            .to_string(),
            headers: None,
        }
    }
}

/// 统一的网关插件特征，提供和 Pingora 的代理执行阶段（Phases）相匹配的回调接口，共 7 个切面。
///
/// 所有回调均接收 [`GatewayCtx`] 的可变引用,使插件能在阶段间共享请求级状态
/// (如请求起始时刻、上游响应码),无需借助请求头等带外通道传递。
#[async_trait]
pub trait GatewayPlugin: Send + Sync {
    /// 插件的唯一名称，例如 "StripPrefix"
    fn name(&self) -> &str;

    /// 1. 对应 Pingora 的 request_filter 阶段。在请求被转发给上游服务之前调用。
    /// 返回 `Ok(PluginAction::Continue)` 表示请求允许继续；
    /// 返回 `Ok(PluginAction::ShortCircuit { .. })` 表示该插件要求拦截并执行短路。
    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let _ = session;
        let _ = ctx;
        Ok(PluginAction::Continue)
    }

    /// 2. 对应 Pingora 的 upstream_peer 阶段。允许插件动态调整从注册中心获取到的全量可用健康实例。
    async fn upstream_peer_filter(
        &self,
        session: &mut Session,
        instances: &mut Vec<Arc<ServiceInstance>>,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<()> {
        let _ = session;
        let _ = instances;
        let _ = ctx;
        Ok(())
    }

    /// 是否实现了 [`upstream_peer_filter`]。
    ///
    /// 默认 `false`;实现该切面的插件必须覆写为 `true`。数据面据此决定是否
    /// 复制实例列表调用过滤链——链上没有任何实例过滤插件时走零克隆直选路径,
    /// 避免纯转发插件链每请求做一次 O(N) 整表克隆。
    fn has_upstream_peer_filter(&self) -> bool {
        false
    }

    /// 3. 对应 Pingora 的 response_filter 阶段。在上游返回响应、准备写回给客户端之前调用。
    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<()> {
        let _ = session;
        let _ = upstream_response;
        let _ = ctx;
        Ok(())
    }

    /// 4. 对应 Pingora 的 logging 阶段。在请求彻底完成并记录 Access Log / 打点监控时调用。
    async fn logging(&self, session: &mut Session, ctx: &mut GatewayCtx) {
        let _ = session;
        let _ = ctx;
    }

    /// 5. 请求体过滤:对应 Pingora request_body_filter,逐块处理下游请求体。
    /// 默认空实现(透传)。插件可累计 `ctx.request_body_bytes` 实现流式大小限制。
    /// 返回 [`PluginAction::ShortCircuit`] 表示超限:网关丢弃后续块并终止请求。
    async fn request_body_filter(
        &self,
        _session: &mut Session,
        _body: &mut Option<Bytes>,
        _end_of_stream: bool,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        Ok(PluginAction::Continue)
    }

    /// 6. 响应体过滤:对应 Pingora response_body_filter,逐块处理上游响应体。
    /// 同步方法(字节计数无 await)。默认空实现(透传)。
    /// 返回 [`PluginAction::ShortCircuit`] 表示超限:网关截断后续块并终止响应。
    fn response_body_filter(
        &self,
        _session: &mut Session,
        _body: &mut Option<Bytes>,
        _end_of_stream: bool,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        Ok(PluginAction::Continue)
    }
}

/// 插件创建器特征，用于在工厂和注册表（PluginRegistry）中统一实例化特定的插件对象。
pub trait PluginCreator: Send + Sync {
    /// 该创建器能生产的插件的名称（如 "StripPrefix"）
    fn plugin_name(&self) -> &'static str;

    /// 根据配置的参数，动态实例化对应的 GatewayPlugin 对象
    fn create(&self, args: Option<&serde_json::Value>) -> anyhow::Result<Arc<dyn GatewayPlugin>>;
}

/// 具有强类型配置的插件特有特征
pub trait GatewayPluginWithConfig: GatewayPlugin {
    /// 插件对应的配置结构体，必须支持反序列化
    type Config: serde::de::DeserializeOwned + Send + Sync;

    /// 基于强类型配置创建插件实例
    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>>
    where
        Self: Sized;
}

/// 自动根据 Value 配置反序列化并构造插件的通用创建器
pub struct AutoPluginCreator<F> {
    name: &'static str,
    _marker: std::marker::PhantomData<F>,
}

impl<F> AutoPluginCreator<F> {
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            _marker: std::marker::PhantomData,
        }
    }
}

impl<F> PluginCreator for AutoPluginCreator<F>
where
    F: GatewayPluginWithConfig + 'static,
{
    fn plugin_name(&self) -> &'static str {
        self.name
    }

    fn create(&self, args: Option<&serde_json::Value>) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        let config: F::Config = match args {
            Some(val) => serde_json::from_value(val.clone())
                .map_err(|e| anyhow::anyhow!("插件 [{}] 的配置解析失败: {:?}", self.name, e))?,
            None => serde_json::from_value(serde_json::Value::Null)
                .map_err(|e| anyhow::anyhow!("插件 [{}] 缺少配置参数: {:?}", self.name, e))?,
        };
        F::create_with_config(config)
    }
}

// 声明收集器，用于在编译期自动汇聚所有通过 inventory::submit! 注册 PluginCreator
inventory::collect!(&'static dyn PluginCreator);

/// 辅助方法：将字符串类型的 HashMap 批量解析为强类型的 HeaderName 和 HeaderValue。
pub fn parse_header_map(
    headers_map: HashMap<String, String>,
) -> anyhow::Result<Vec<(http::header::HeaderName, http::header::HeaderValue)>> {
    let mut headers = Vec::with_capacity(headers_map.len());
    for (k, v) in headers_map {
        let header_name = http::header::HeaderName::from_str(&k)
            .map_err(|e| anyhow::anyhow!("无效的 Header 键 [{}]: {}", k, e))?;
        let header_value = http::header::HeaderValue::from_str(&v)
            .map_err(|e| anyhow::anyhow!("无效的 Header 值 [{}]: {}", v, e))?;
        headers.push((header_name, header_value));
    }
    Ok(headers)
}

/// 辅助方法：将字符串类型的键列表批量解析为强类型的 HeaderName。
pub fn parse_header_keys(keys: &[String]) -> anyhow::Result<Vec<http::header::HeaderName>> {
    let mut headers = Vec::with_capacity(keys.len());
    for key in keys {
        let header_name = http::header::HeaderName::from_str(key)
            .map_err(|e| anyhow::anyhow!("无效的 Header 键 [{}]: {}", key, e))?;
        headers.push(header_name);
    }
    Ok(headers)
}
