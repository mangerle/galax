use async_trait::async_trait;
use bytes::Bytes;
use galax_discovery::ServiceInstance;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use std::sync::Arc;

use crate::context::GatewayCtx;

/// 插件参与的 Pingora 代理生命周期阶段位掩码。
///
/// 调度器在调用各异步/同步切面前先检查对应比特位，未声明的阶段直接跳过，
/// 避免为纯请求过滤插件在响应/Body/日志阶段无意义地分配 `Pin<Box<dyn Future>>`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginPhases(u8);

impl PluginPhases {
    pub const EMPTY: Self = Self(0);
    pub const REQUEST_FILTER: Self = Self(1 << 0);
    pub const UPSTREAM_PEER_FILTER: Self = Self(1 << 1);
    pub const REQUEST_BODY_FILTER: Self = Self(1 << 2);
    pub const RESPONSE_FILTER: Self = Self(1 << 3);
    pub const RESPONSE_BODY_FILTER: Self = Self(1 << 4);
    pub const ON_PROXY_ERROR: Self = Self(1 << 5);
    pub const LOGGING: Self = Self(1 << 6);
    pub const ALL: Self = Self(0b0111_1111);

    /// 判断当前位掩码是否包含指定阶段标志。
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// 合并两个阶段位掩码。
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl std::ops::BitOr for PluginPhases {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

/// 插件在 request_filter 阶段的执行决策流。
#[derive(Debug, Clone, PartialEq)]
pub enum PluginAction {
    /// 允许请求继续向下传递。
    Continue,
    /// 主动短路拦截请求，并声明需要的状态码、响应体、可选的自定义响应头列表（支持同名多值头）以及拦截原因描述。
    ShortCircuit {
        status: u16,
        /// 响应体。使用 `Bytes` 支持文本及二进制流(如 gzip 缓存、图片、mock)，
        /// clone 为引用计数浅拷贝，零内存复制开销。
        body: Bytes,
        headers: Option<Vec<(String, String)>>,
        /// 短路拦截的原因描述（用于访问日志与排查定位）。
        reason: Option<String>,
    },
}

impl PluginAction {
    /// 统一生成标准格式的短路 JSON 响应体。
    ///
    /// 直接用 `serde_json::to_string` 序列化结构体,跳过 `json!` 宏的
    /// 中间 `Value` 对象分配(宏会先构造 `Map<String, Value>` 再序列化为 String,
    /// 双倍堆分配;直接序列化只一次分配)。
    pub fn reject(status: u16, error: &str, message: &str) -> Self {
        #[derive(serde::Serialize)]
        struct RejectBody<'a> {
            error: &'a str,
            message: &'a str,
        }
        let body = serde_json::to_string(&RejectBody { error, message })
            .unwrap_or_else(|_| r#"{"error":"Internal Server Error","message":""}"#.to_string());
        let reason = if message.is_empty() {
            error.to_string()
        } else {
            format!("{}: {}", error, message)
        };
        Self::ShortCircuit {
            status,
            body: Bytes::from(body),
            headers: None,
            reason: Some(reason),
        }
    }

    /// 统一生成带自定义拦截原因的短路 JSON 响应体。
    pub fn reject_with_reason(
        status: u16,
        error: &str,
        message: &str,
        reason: impl Into<String>,
    ) -> Self {
        #[derive(serde::Serialize)]
        struct RejectBody<'a> {
            error: &'a str,
            message: &'a str,
        }
        let body = serde_json::to_string(&RejectBody { error, message })
            .unwrap_or_else(|_| r#"{"error":"Internal Server Error","message":""}"#.to_string());
        Self::ShortCircuit {
            status,
            body: Bytes::from(body),
            headers: None,
            reason: Some(reason.into()),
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

    /// 声明该插件参与的生命周期阶段位掩码。
    ///
    /// 默认返回 [`PluginPhases::ALL`] 保持向后兼容；只参与部分阶段的插件覆写本方法
    /// 后，数据面将在其余阶段直接跳过而不分配 Future。
    fn phases(&self) -> PluginPhases {
        PluginPhases::ALL
    }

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
        self.phases().contains(PluginPhases::UPSTREAM_PEER_FILTER)
    }

    /// 上游代理失败回调(fail_to_proxy 阶段):连接拒绝/超时等未产生响应的错误。
    ///
    /// 默认空实现。熔断器等需要把"连不上上游"也计入失败统计的插件实现此切面——
    /// 否则上游整体宕机(连接层故障)时熔断器在 Closed 态永远统计不到失败,
    /// 无法 Open,每次请求都直连死上游。
    async fn on_proxy_error(&self, _ctx: &mut GatewayCtx) -> anyhow::Result<()> {
        Ok(())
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
    /// 默认空实现(透传)。插件可通过 `ctx.protocol_states` 累计请求级流式字节数实现大小限制。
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
        let val = match args {
            Some(serde_json::Value::Null) | None => serde_json::json!({}),
            Some(v) => v.clone(),
        };
        let config: F::Config = serde_json::from_value(val)
            .map_err(|e| anyhow::anyhow!("插件 [{}] 的配置解析失败: {}", self.name, e))?;
        F::create_with_config(config)
    }
}

// 声明收集器，用于在编译期自动汇聚所有通过 inventory::submit! 注册 PluginCreator
inventory::collect!(&'static dyn PluginCreator);

/// 声明式向全局 `inventory` 注册一个实现 [`GatewayPluginWithConfig`] 的插件。
#[macro_export]
macro_rules! register_plugin {
    ($plugin_ty:ty, $name:expr) => {
        inventory::submit! {
            &$crate::traits::AutoPluginCreator::<$plugin_ty>::new($name)
                as &'static dyn $crate::traits::PluginCreator
        }
    };
}
