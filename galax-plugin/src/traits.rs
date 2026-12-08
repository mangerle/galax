use async_trait::async_trait;
use bytes::Bytes;
use galax_discovery::ServiceInstance;
use pingora::http::{RequestHeader, ResponseHeader};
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
    pub const UPSTREAM_REQUEST_FILTER: Self = Self(1 << 7);
    pub const ALL: Self = Self(0b1111_1111);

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
    /// 所有插件必须显式声明自身参与的阶段，数据面将在未声明的阶段直接跳过，
    /// 避免为纯请求过滤插件在响应/Body/日志/实例选择阶段无意义地分配 Future 或克隆实例列表。
    fn phases(&self) -> PluginPhases;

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

    /// 尝试在不重建实例的前提下原位热更新插件配置，保留内部运行态（如并发计数、熔断窗口）。
    ///
    /// 返回 `Ok(true)` 表示已原位更新成功并可继续复用当前实例；
    /// 返回 `Ok(false)` 表示配置变更涉及不可热切字段或本插件不支持原位更新，需走重建流程。
    fn try_reconfigure(&self, _args: Option<&serde_json::Value>) -> anyhow::Result<bool> {
        Ok(false)
    }

    /// 2.1 对应 Pingora 的 `upstream_request_filter` 阶段。
    /// 在选定具体上游实例之后、请求发往上游之前调用，允许插件基于 `ctx.target_instance`
    /// 等信息修改发往上游的请求头。
    async fn upstream_request_filter(
        &self,
        _session: &mut Session,
        _upstream_request: &mut RequestHeader,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<()> {
        Ok(())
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
    /// 若插件内部无需 `.await`，应覆写 [`request_body_filter_sync`] 与 [`is_sync_request_body_filter`]
    /// 返回 `true`，以消除逐块 `Box::pin` Future 堆分配。
    async fn request_body_filter(
        &self,
        _session: &mut Session,
        _body: &mut Option<Bytes>,
        _end_of_stream: bool,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        Ok(PluginAction::Continue)
    }

    /// 5.1 同步请求体过滤：纯内存流式插件覆写此方法并将 [`is_sync_request_body_filter`] 设为 `true`，
    /// 数据面热路径直接同步调用，彻底避免每个 Body 分块触发 `Box::pin` Future 堆分配。
    fn request_body_filter_sync(
        &self,
        _session: &mut Session,
        _body: &mut Option<Bytes>,
        _end_of_stream: bool,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        Ok(PluginAction::Continue)
    }

    /// 声明 `request_body_filter` 是否为纯同步实现（默认 `false`，表示走异步 trait 方法）。
    fn is_sync_request_body_filter(&self) -> bool {
        false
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

/// `request_body_filter` 阶段的预分桶执行条目，区分纯同步流式插件与异步变换插件。
#[derive(Clone)]
pub struct RequestBodyFilterEntry {
    /// 是否可跳过 `Box::pin` Future 堆分配、直接调用 `request_body_filter_sync`
    pub is_sync: bool,
    pub plugin: Arc<dyn GatewayPlugin>,
}

/// 按生命周期阶段预分桶的只读插件执行流水线。
///
/// 在路由与插件配置编译期按 [`PluginPhases`] 一次性拆分至各阶段紧凑切片，
/// 数据面热路径无需在每个阶段遍历整条链并判断位掩码；未挂载任何插件的阶段
/// 切片为空，直接零开销跳过。
#[derive(Clone)]
pub struct CompiledPluginPipeline {
    /// 完整有序插件列表（供调试响应头与运行时内省使用）
    pub all: Arc<[Arc<dyn GatewayPlugin>]>,
    /// `request_filter` 阶段切片
    pub request_filters: Arc<[Arc<dyn GatewayPlugin>]>,
    /// `upstream_peer_filter` 阶段切片
    pub upstream_peer_filters: Arc<[Arc<dyn GatewayPlugin>]>,
    /// `upstream_request_filter` 阶段切片
    pub upstream_request_filters: Arc<[Arc<dyn GatewayPlugin>]>,
    /// `request_body_filter` 阶段切片（按原始顺序保留，同时标记是否同步执行）
    pub request_body_filters: Arc<[RequestBodyFilterEntry]>,
    /// `response_filter` 阶段切片
    pub response_filters: Arc<[Arc<dyn GatewayPlugin>]>,
    /// `response_body_filter` 阶段切片
    pub response_body_filters: Arc<[Arc<dyn GatewayPlugin>]>,
    /// `on_proxy_error` 阶段切片
    pub on_proxy_error_filters: Arc<[Arc<dyn GatewayPlugin>]>,
    /// `logging` 阶段切片
    pub logging_filters: Arc<[Arc<dyn GatewayPlugin>]>,
}

impl CompiledPluginPipeline {
    /// 根据已排序的插件列表在控制面编译各阶段执行切片。
    pub fn from_plugins(plugins: Vec<Arc<dyn GatewayPlugin>>) -> Self {
        let filter_by = |phase: PluginPhases| -> Arc<[Arc<dyn GatewayPlugin>]> {
            plugins
                .iter()
                .filter(|p| p.phases().contains(phase))
                .cloned()
                .collect::<Vec<_>>()
                .into()
        };

        let request_filters = filter_by(PluginPhases::REQUEST_FILTER);
        let upstream_peer_filters = filter_by(PluginPhases::UPSTREAM_PEER_FILTER);
        let upstream_request_filters = filter_by(PluginPhases::UPSTREAM_REQUEST_FILTER);
        let request_body_filters: Arc<[RequestBodyFilterEntry]> = plugins
            .iter()
            .filter(|p| p.phases().contains(PluginPhases::REQUEST_BODY_FILTER))
            .map(|p| RequestBodyFilterEntry {
                is_sync: p.is_sync_request_body_filter(),
                plugin: p.clone(),
            })
            .collect::<Vec<_>>()
            .into();
        let response_filters = filter_by(PluginPhases::RESPONSE_FILTER);
        let response_body_filters = filter_by(PluginPhases::RESPONSE_BODY_FILTER);
        let on_proxy_error_filters = filter_by(PluginPhases::ON_PROXY_ERROR);
        let logging_filters = filter_by(PluginPhases::LOGGING);

        Self {
            all: plugins.into(),
            request_filters,
            upstream_peer_filters,
            upstream_request_filters,
            request_body_filters,
            response_filters,
            response_body_filters,
            on_proxy_error_filters,
            logging_filters,
        }
    }

    /// 判断当前流水线是否包含任意 `upstream_peer_filter` 插件。
    #[inline]
    pub fn has_upstream_peer_filters(&self) -> bool {
        !self.upstream_peer_filters.is_empty()
    }
}
