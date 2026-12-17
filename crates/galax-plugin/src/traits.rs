use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use std::borrow::Cow;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use galax_plugin_schema::PluginValidationError;

use crate::context::PluginCtx;
use crate::runtime::PluginBuildContext;

pub use crate::peer_candidates::{PeerCandidateIter, PeerCandidateSelection, PeerCandidates};
pub use crate::plugin_error::{PluginError, PluginResult};

/// 异步插件钩子装箱 Future 类型。
pub type BoxHookFuture<'a, T> = Pin<Box<dyn Future<Output = PluginResult<T>> + Send + 'a>>;

/// 同步优先、按需异步的插件钩子返回值。
///
/// 绝大多数纯内存插件可直接返回 [`HookOutput::Ready`]，彻底避免每请求 `Box::pin` 堆分配；
/// 仅在确实需要挂起 `.await`（如人工延迟、线程池卸载）时返回 [`HookOutput::Pending`]。
pub enum HookOutput<'a, T> {
    Ready(PluginResult<T>),
    Pending(BoxHookFuture<'a, T>),
}

impl<'a, T> HookOutput<'a, T> {
    #[inline]
    pub fn ready(res: PluginResult<T>) -> Self {
        Self::Ready(res)
    }

    #[inline]
    pub fn pending<F>(fut: F) -> Self
    where
        F: Future<Output = PluginResult<T>> + Send + 'a,
    {
        Self::Pending(Box::pin(fut))
    }

    /// 消费并解析钩子结果（同步分支零轮询开销）。
    #[inline]
    pub async fn resolve(self) -> PluginResult<T> {
        match self {
            Self::Ready(res) => res,
            Self::Pending(fut) => fut.await,
        }
    }
}

/// 插件生命周期阶段。
///
/// 与 [`PluginPhases`] 位掩码一一对应：`PluginPhase::bit()` 是唯一的阶段到阶段位映射，
/// 位掩码常量均由该方法派生，避免两套阶段表达在命名与位定义上再次漂移。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginPhase {
    RequestFilter,
    RequestBodyFilter,
    UpstreamPeerFilter,
    ResponseFilter,
    ResponseBodyFilter,
    OnProxyError,
    Logging,
}

impl PluginPhase {
    /// 全部阶段，按生命周期顺序排列。
    pub const ALL: [Self; 7] = [
        Self::RequestFilter,
        Self::UpstreamPeerFilter,
        Self::RequestBodyFilter,
        Self::ResponseFilter,
        Self::ResponseBodyFilter,
        Self::OnProxyError,
        Self::Logging,
    ];

    /// 返回该阶段对应的阶段位标志（阶段到掩码的唯一映射）。
    pub const fn bit(self) -> PluginPhases {
        PluginPhases(match self {
            Self::RequestFilter => 1 << 0,
            Self::UpstreamPeerFilter => 1 << 1,
            Self::RequestBodyFilter => 1 << 2,
            Self::ResponseFilter => 1 << 3,
            Self::ResponseBodyFilter => 1 << 4,
            Self::OnProxyError => 1 << 5,
            Self::Logging => 1 << 6,
        })
    }

    /// 返回该阶段默认错误策略。
    pub const fn default_error_policy(self) -> PluginErrorPolicy {
        match self {
            Self::RequestFilter
            | Self::RequestBodyFilter
            | Self::UpstreamPeerFilter
            | Self::ResponseFilter => PluginErrorPolicy::FailClosed,
            Self::ResponseBodyFilter | Self::OnProxyError | Self::Logging => {
                PluginErrorPolicy::FailOpen
            }
        }
    }
}

/// 插件钩子执行失败时的网关策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginErrorPolicy {
    /// 终止当前请求或响应流，防止安全或数据转换插件失效后继续放行。
    FailClosed,
    /// 记录并跳过错失插件，优先保持主链路可用。
    FailOpen,
}

impl PluginErrorPolicy {
    /// 是否必须终止当前阶段。
    pub const fn should_abort(self) -> bool {
        matches!(self, Self::FailClosed)
    }
}

/// 插件参与的 Pingora 代理生命周期阶段位掩码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginPhases(u8);

impl PluginPhases {
    pub const EMPTY: Self = Self(0);
    pub const REQUEST_FILTER: Self = PluginPhase::RequestFilter.bit();
    pub const UPSTREAM_PEER_FILTER: Self = PluginPhase::UpstreamPeerFilter.bit();
    pub const REQUEST_BODY_FILTER: Self = PluginPhase::RequestBodyFilter.bit();
    pub const RESPONSE_FILTER: Self = PluginPhase::ResponseFilter.bit();
    pub const RESPONSE_BODY_FILTER: Self = PluginPhase::ResponseBodyFilter.bit();
    pub const ON_PROXY_ERROR: Self = PluginPhase::OnProxyError.bit();
    pub const LOGGING: Self = PluginPhase::Logging.bit();
    pub const ALL: Self = Self(0b0111_1111);

    /// 判断当前位掩码是否包含指定阶段标志。
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// 判断当前位掩码是否包含指定生命周期阶段。
    pub const fn contains_phase(self, phase: PluginPhase) -> bool {
        self.contains(phase.bit())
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

/// 预编译的短路响应头条目，直接在配置期持有强类型 `(HeaderName, HeaderValue)`。
///
/// # 设计原理（Why）
/// 过去使用 `Arc<[(String, String)]>` 时，`CorsPlugin`、`ResponseCachePlugin` 等插件
/// 在热路径不得不把预编译头转回堆 `String`，响应写回函数还要重新执行 `from_str` 解析校验；
/// 改为强类型 `(HeaderName, HeaderValue)` 后，`HeaderValue` 内部基于引用计数 `Bytes` 零分配复用，
/// 写回阶段也可直接附加响应头而跳过重复校验。
pub type ShortCircuitHeader = (HeaderName, HeaderValue);

/// 插件短路响应头共享切片类型（不可变共享，消除静态响应插件每请求克隆的堆分配）。
pub type ShortCircuitHeaders = Arc<[ShortCircuitHeader]>;

/// 插件在 `request_filter` 阶段的执行决策流。
#[derive(Debug, Clone, PartialEq)]
pub enum PluginAction {
    /// 允许请求继续向下传递。
    Continue,
    /// 主动短路拦截请求，并声明状态码、响应体、可选响应头与拦截原因。
    ShortCircuit {
        status: u16,
        body: Bytes,
        headers: Option<ShortCircuitHeaders>,
        reason: Option<Cow<'static, str>>,
    },
}

/// 响应体阶段可表达的唯一决策。
///
/// 响应头已经发出后，插件不能再声明新的 HTTP 状态码、响应头或完整响应体；
/// 因此该阶段只允许继续传输或截断后续响应体。
#[derive(Debug, Clone, PartialEq)]
pub enum ResponseBodyAction {
    /// 继续传输当前响应体块。
    Continue,
    /// 截断响应体并终止当前下游流。
    Truncate { reason: Cow<'static, str> },
}

impl PluginAction {
    /// 预序列化标准格式的短路 JSON 响应体（`{"error": ..., "message": ...}`）。
    ///
    /// # 设计原理（Why）
    /// 将错误响应的 JSON 结构收敛到单一原语，既供 `reject` / `reject_with_reason` 复用，
    /// 也允许高并发插件在初始化阶段预生成不可变 `Bytes` 并在热路径零分配复用。
    pub fn reject_json_bytes(error: &str, message: &str) -> Bytes {
        #[derive(serde::Serialize)]
        struct RejectBody<'a> {
            error: &'a str,
            message: &'a str,
        }
        let body = serde_json::to_string(&RejectBody { error, message })
            .unwrap_or_else(|_| r#"{"error":"Internal Server Error","message":""}"#.to_string());
        Bytes::from(body)
    }

    /// 统一生成标准格式的短路 JSON 响应体。
    pub fn reject(status: u16, error: impl Into<Cow<'static, str>>, message: &str) -> Self {
        let error = error.into();
        let body = Self::reject_json_bytes(error.as_ref(), message);
        let reason = if message.is_empty() {
            error
        } else {
            Cow::Owned(format!("{error}: {message}"))
        };
        Self::ShortCircuit {
            status,
            body,
            headers: None,
            reason: Some(reason),
        }
    }

    /// 统一生成带自定义拦截原因的短路 JSON 响应体。
    pub fn reject_with_reason(
        status: u16,
        error: &str,
        message: &str,
        reason: impl Into<Cow<'static, str>>,
    ) -> Self {
        let body = Self::reject_json_bytes(error, message);
        Self::ShortCircuit {
            status,
            body,
            headers: None,
            reason: Some(reason.into()),
        }
    }
}

/// 统一的网关内置插件特征，提供与 Pingora 代理执行阶段对应的 7 个切面回调。
///
/// # 稳定性边界
/// 本特征是 `galax-plugin` **内置插件框架**的内部扩展契约，不是对外稳定 SPI：钩子直接暴露
/// Pingora `Session` / `ResponseHeader` 与流控类型，且请求状态槽位为 crate 内闭集枚举。
/// 外部扩展能力将通过独立的领域协议层另行设计，禁止直接依赖或复制本 trait 作为第三方接口。
///
/// `request_filter` 与 `request_body_filter` 采用 [`HookOutput`] 同步优先返回值；
/// 其余 5 个阶段全同步执行（`response_body_filter` 与 Pingora 0.9 `ProxyHttp` 同步流式契约对齐），
/// 彻底消除不必要的 `Box::pin` 堆分配。
pub trait GatewayPlugin: Send + Sync {
    /// 插件名称（静态字符串切片，用于访问日志、指标标签与短路记录且零堆分配）。
    fn name(&self) -> &'static str;

    /// 注入构建期运行依赖；纯内存插件使用默认空实现。
    fn attach_build_context(&self, _context: &PluginBuildContext) {}

    /// 声明插件实际参与的代理生命周期阶段位掩码。
    fn phases(&self) -> PluginPhases {
        PluginPhases::EMPTY
    }

    /// 声明插件是否依赖路由内置路径改写前的原始路径与 query（如 API 签名校验）。
    ///
    /// 默认关闭；由流水线编译期汇总为 [`CompiledPluginPipeline::needs_original_path`]，
    /// 避免不需要原始路径的请求产生无谓字符串分配，并消除对具体插件名称的硬编码判断。
    fn needs_original_path(&self) -> bool {
        false
    }

    /// 声明插件的 `response_filter` 是否可安全作用于本地静态资源响应（如 CORS、RequestId、DebugHeaders）。
    ///
    /// # 设计原理（Why）
    /// 本地静态响应由数据面直接写出并流式传输，不经过网络上游与 `response_body_filter`：
    /// 仅修改辅助响应头且不改变响应体/帧长度的插件可安全参与本地响应头装饰；
    /// 压缩、缓存、响应体改写与上游熔断类插件必须跳过，防止破坏 `Content-Length`
    /// 与流式写回一致性。
    fn supports_local_response_filter(&self) -> bool {
        false
    }

    /// 返回插件在指定阶段的错误策略；默认由阶段安全边界决定。
    fn error_policy(&self, phase: PluginPhase) -> PluginErrorPolicy {
        phase.default_error_policy()
    }

    /// 基于新配置派生一个代际独立的新插件实例。
    ///
    /// # 设计原理（Why）
    /// 热更新期间旧请求仍可能持有旧插件实例。原位修改 `self` 会让同一请求在生命周期的
    /// 不同阶段观察到不同配置，并破坏运行快照的回滚语义，因此实现禁止原地变更配置。
    /// 能安全保留运行态的有状态插件可在这里创建共享状态容器的新实例；无法安全共享状态时
    /// 返回 `None`，由插件缓存通过工厂创建全新实例。
    ///
    /// # 契约
    /// 本方法只允许构造并返回新实例，禁止修改 `self`。返回实例的配置必须与 `args`
    /// 严格对应，且不得与旧实例共享可变配置视图。
    fn fork_with_config(
        &self,
        _args: Option<&serde_json::Value>,
    ) -> PluginResult<Option<Arc<dyn GatewayPlugin>>> {
        Ok(None)
    }

    /// 1. 请求进入阶段过滤：在网关路由匹配完成后立刻触发。
    fn request_filter<'a>(
        &'a self,
        _session: &'a mut Session,
        _ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        debug_assert!(
            !self.phases().contains_phase(PluginPhase::RequestFilter),
            "插件 [{}] 在 phases 中声明了 request_filter 阶段但未覆写对应钩子",
            self.name()
        );
        HookOutput::Ready(Ok(PluginAction::Continue))
    }

    /// 2. 请求体过滤（同步优先，支持需要阻塞卸载的异步变换）。
    fn request_body_filter<'a>(
        &'a self,
        _session: &'a mut Session,
        _body: &'a mut Option<Bytes>,
        _end_of_stream: bool,
        _ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        debug_assert!(
            !self.phases().contains_phase(PluginPhase::RequestBodyFilter),
            "插件 [{}] 在 phases 中声明了 request_body_filter 阶段但未覆写对应钩子",
            self.name()
        );
        HookOutput::Ready(Ok(PluginAction::Continue))
    }

    /// 3. 上游节点过滤：在负载均衡选点前根据业务规则原地筛选候选节点视图。
    fn upstream_peer_filter(
        &self,
        _session: &mut Session,
        _candidates: &mut PeerCandidates<'_>,
        _ctx: &mut PluginCtx,
    ) -> PluginResult<()> {
        debug_assert!(
            !self
                .phases()
                .contains_phase(PluginPhase::UpstreamPeerFilter),
            "插件 [{}] 在 phases 中声明了 upstream_peer_filter 阶段但未覆写对应钩子",
            self.name()
        );
        Ok(())
    }

    /// 4. 响应头过滤（洋葱模型逆序退栈）。
    fn response_filter(
        &self,
        _session: &mut Session,
        _upstream_response: &mut ResponseHeader,
        _ctx: &mut PluginCtx,
    ) -> PluginResult<()> {
        debug_assert!(
            !self.phases().contains_phase(PluginPhase::ResponseFilter),
            "插件 [{}] 在 phases 中声明了 response_filter 阶段但未覆写对应钩子",
            self.name()
        );
        Ok(())
    }

    /// 5. 响应体过滤（洋葱模型逆序退栈）。
    fn response_body_filter(
        &self,
        _session: &mut Session,
        _body: &mut Option<Bytes>,
        _end_of_stream: bool,
        _ctx: &mut PluginCtx,
    ) -> PluginResult<ResponseBodyAction> {
        debug_assert!(
            !self
                .phases()
                .contains_phase(PluginPhase::ResponseBodyFilter),
            "插件 [{}] 在 phases 中声明了 response_body_filter 阶段但未覆写对应钩子",
            self.name()
        );
        Ok(ResponseBodyAction::Continue)
    }

    /// 6. 代理异常阶段通知（洋葱模型逆序退栈）。
    fn on_proxy_error(&self, _ctx: &mut PluginCtx) -> PluginResult<()> {
        debug_assert!(
            !self.phases().contains_phase(PluginPhase::OnProxyError),
            "插件 [{}] 在 phases 中声明了 on_proxy_error 阶段但未覆写对应钩子",
            self.name()
        );
        Ok(())
    }

    /// 7. 请求结束阶段回调（洋葱模型逆序退栈）。
    fn logging(&self, _session: &mut Session, _ctx: &mut PluginCtx) {
        debug_assert!(
            !self.phases().contains_phase(PluginPhase::Logging),
            "插件 [{}] 在 phases 中声明了 logging 阶段但未覆写对应钩子",
            self.name()
        );
    }
}

/// 插件创建器特征，用于在工厂和注册表中校验或实例化特定插件。
pub trait PluginCreator: Send + Sync {
    /// 插件名称。
    fn plugin_name(&self) -> &'static str;

    /// 纯配置校验（仅反序列化与规则检查，禁止启动后台任务或执行网络/IO 副作用）。
    fn validate(&self, args: Option<&serde_json::Value>) -> PluginResult<()> {
        self.create(args).map(|_| ())
    }

    /// 根据配置参数实例化插件对象。
    fn create(&self, args: Option<&serde_json::Value>) -> PluginResult<Arc<dyn GatewayPlugin>>;
}

/// 具有强类型配置的内置插件特征。
///
/// 配置解析与语义校验统一由 `galax-plugin-schema` 的校验注册表负责
/// （见 [`galax_plugin_schema::validate_plugin_config`]），本特征只保留运行期实例构造职责，
/// 避免插件侧与 schema 侧维护两套校验逻辑。
pub trait GatewayPluginWithConfig: GatewayPlugin {
    /// 插件对应的配置结构体。
    type Config: serde::de::DeserializeOwned + Send + Sync;

    /// 基于强类型配置创建插件实例。
    fn create_with_config(config: Self::Config) -> PluginResult<Arc<dyn GatewayPlugin>>
    where
        Self: Sized;
}

/// 自动根据 JSON Value 反序列化并校验/构造插件的通用创建器。
pub struct AutoPluginCreator<F> {
    name: &'static str,
    _marker: std::marker::PhantomData<F>,
}

/// 零克隆反序列化插件配置（复用 `galax-plugin-schema` 的单一解析实现，并补充插件领域错误上下文）。
pub fn parse_plugin_config<T: serde::de::DeserializeOwned>(
    plugin_name: &str,
    args: Option<&serde_json::Value>,
) -> PluginResult<T> {
    galax_plugin_schema::parse_plugin_config(args)
        .map_err(|error| PluginError::config_parse(plugin_name, error))
}

impl<F> AutoPluginCreator<F> {
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            _marker: std::marker::PhantomData,
        }
    }

    fn parse_config(
        &self,
        args: Option<&serde_json::Value>,
    ) -> PluginResult<<F as GatewayPluginWithConfig>::Config>
    where
        F: GatewayPluginWithConfig,
    {
        parse_plugin_config(self.name, args)
    }
}

impl<F> PluginCreator for AutoPluginCreator<F>
where
    F: GatewayPluginWithConfig + 'static,
{
    fn plugin_name(&self) -> &'static str {
        self.name
    }

    fn validate(&self, args: Option<&serde_json::Value>) -> PluginResult<()> {
        // 配置校验唯一事实源为 galax-plugin-schema，避免插件侧与 schema 侧双轨校验漂移。
        galax_plugin_schema::validate_plugin_config(self.name, args).map_err(|error| match error {
            PluginValidationError::UnknownPlugin { plugin } => {
                PluginError::UnknownPlugin { plugin }
            }
            PluginValidationError::InvalidConfig { message, .. } => {
                PluginError::validation(self.name, message)
            }
        })
    }

    fn create(&self, args: Option<&serde_json::Value>) -> PluginResult<Arc<dyn GatewayPlugin>> {
        let config = self.parse_config(args)?;
        F::create_with_config(config).map_err(|error| error.with_plugin(self.name))
    }
}

/// 声明式向全局 `inventory` 注册一个实现 [`GatewayPluginWithConfig`] 的内置插件创建器。
///
/// 展示元数据与配置校验统一由 `galax-plugin-schema` 持有，宏仅读取传入的 schema `META.name`
/// 作为创建器名称，不再在插件侧保存第二份元数据副本。
#[macro_export]
macro_rules! register_plugin {
    ($plugin_ty:ty, $meta:expr) => {
        inventory::submit! {
            $crate::meta::PluginDescriptor {
                creator: &$crate::traits::AutoPluginCreator::<$plugin_ty>::new(($meta).name)
                    as &'static dyn $crate::traits::PluginCreator,
            }
        }
    };
}

/// 可跨路由复用的插件流水线布局骨架。
///
/// # 设计原理（Why）
/// 同一组插件定义在各路由上持有各自独立的插件实例（保证限流/熔断等运行状态按路由隔离），
/// 但各阶段的分桶顺序、槽位索引、插件名摘要与原始路径能力完全由插件配置决定。将这部分
/// 布局拆为可共享骨架后，路由编译期只需按唯一配置组合编译一次布局，其余路由仅分配有序
/// 插件实例数组并复用共享布局，避免每条路由重复分配 8 个阶段切片与名称字符串。
#[derive(Debug)]
pub struct PluginPipelineLayout {
    plugin_names_header: Arc<str>,
    request_filters: Arc<[u32]>,
    upstream_peer_filters: Arc<[u32]>,
    request_body_filters: Arc<[u32]>,
    response_filters: Arc<[u32]>,
    local_response_filters: Arc<[u32]>,
    response_body_filters: Arc<[u32]>,
    on_proxy_error_filters: Arc<[u32]>,
    logging_filters: Arc<[u32]>,
    needs_original_path: bool,
}

impl PluginPipelineLayout {
    /// 根据已排序的插件实例编译各阶段槽位布局（为每个插件分配唯一 `slot`）。
    pub fn compile(plugins: &[Arc<dyn GatewayPlugin>]) -> Self {
        let forward_by = |phase: PluginPhases| -> Arc<[u32]> {
            plugins
                .iter()
                .enumerate()
                .filter(|(_, p)| p.phases().contains(phase))
                .map(|(slot, _)| slot as u32)
                .collect::<Vec<_>>()
                .into()
        };
        let reverse_by = |phase: PluginPhases| -> Arc<[u32]> {
            plugins
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, p)| p.phases().contains(phase))
                .map(|(slot, _)| slot as u32)
                .collect::<Vec<_>>()
                .into()
        };
        let local_response_filters: Arc<[u32]> = plugins
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, p)| {
                p.phases().contains(PluginPhases::RESPONSE_FILTER)
                    && p.supports_local_response_filter()
            })
            .map(|(slot, _)| slot as u32)
            .collect::<Vec<_>>()
            .into();
        let needs_original_path = plugins.iter().any(|p| p.needs_original_path());
        let plugin_names_header: Arc<str> = plugins
            .iter()
            .map(|p| p.name())
            .collect::<Vec<_>>()
            .join(", ")
            .into();
        Self {
            plugin_names_header,
            request_filters: forward_by(PluginPhases::REQUEST_FILTER),
            upstream_peer_filters: forward_by(PluginPhases::UPSTREAM_PEER_FILTER),
            request_body_filters: forward_by(PluginPhases::REQUEST_BODY_FILTER),
            response_filters: reverse_by(PluginPhases::RESPONSE_FILTER),
            local_response_filters,
            response_body_filters: reverse_by(PluginPhases::RESPONSE_BODY_FILTER),
            on_proxy_error_filters: reverse_by(PluginPhases::ON_PROXY_ERROR),
            logging_filters: reverse_by(PluginPhases::LOGGING),
            needs_original_path,
        }
    }

    /// 返回指定阶段的有序槽位索引切片。
    #[inline]
    fn slots_for(&self, phase: PluginPhase) -> &[u32] {
        match phase {
            PluginPhase::RequestFilter => &self.request_filters,
            PluginPhase::UpstreamPeerFilter => &self.upstream_peer_filters,
            PluginPhase::RequestBodyFilter => &self.request_body_filters,
            PluginPhase::ResponseFilter => &self.response_filters,
            PluginPhase::ResponseBodyFilter => &self.response_body_filters,
            PluginPhase::OnProxyError => &self.on_proxy_error_filters,
            PluginPhase::Logging => &self.logging_filters,
        }
    }

    /// 预编译的逗号分隔插件名列表（零分配供调试插件使用）。
    #[inline]
    pub fn plugin_names_header(&self) -> &Arc<str> {
        &self.plugin_names_header
    }

    /// 布局是否包含声明 [`GatewayPlugin::needs_original_path`] 的插件。
    #[inline]
    pub fn needs_original_path(&self) -> bool {
        self.needs_original_path
    }
}

/// 按生命周期阶段预分桶的只读插件执行流水线。
///
/// 请求侧阶段按 `order` 升序（正序）执行，响应/错误/日志阶段按 `order` 降序（洋葱模型退栈）执行，
/// 且每个插件绑定独立 `slot` 索引，实现 O(1) 隔离扩展状态访问。阶段分桶顺序与元信息由
/// 可共享的 [`PluginPipelineLayout`] 承载，流水线本体仅持有本路由独立的插件实例数组。
#[derive(Clone)]
pub struct CompiledPluginPipeline {
    plugins: Arc<[Arc<dyn GatewayPlugin>]>,
    layout: Arc<PluginPipelineLayout>,
}

impl CompiledPluginPipeline {
    /// 根据已排序的插件列表编译完整流水线（布局独立编译）。
    pub fn from_plugins(plugins: Vec<Arc<dyn GatewayPlugin>>) -> Self {
        let layout = Arc::new(PluginPipelineLayout::compile(&plugins));
        Self::from_layout(plugins, layout)
    }

    /// 复用已编译布局骨架构造流水线，仅分配本路由独立的插件实例数组。
    pub fn from_layout(
        plugins: Vec<Arc<dyn GatewayPlugin>>,
        layout: Arc<PluginPipelineLayout>,
    ) -> Self {
        Self {
            plugins: plugins.into(),
            layout,
        }
    }

    /// 返回指定阶段按执行顺序排列的 `(槽位索引, 插件)` 迭代器。
    #[inline]
    pub fn phase_plugins(
        &self,
        phase: PluginPhase,
    ) -> impl Iterator<Item = (usize, &Arc<dyn GatewayPlugin>)> + '_ {
        self.layout
            .slots_for(phase)
            .iter()
            .filter_map(move |&slot| {
                let slot = slot as usize;
                self.plugins.get(slot).map(|plugin| (slot, plugin))
            })
    }

    /// 返回可安全作用于本地静态资源响应的 `response_filter` 插件迭代器（按响应退栈降序）。
    #[inline]
    pub fn local_response_plugins(
        &self,
    ) -> impl Iterator<Item = (usize, &Arc<dyn GatewayPlugin>)> + '_ {
        self.layout
            .local_response_filters
            .iter()
            .filter_map(move |&slot| {
                let slot = slot as usize;
                self.plugins.get(slot).map(|plugin| (slot, plugin))
            })
    }

    /// 按阶段内序号返回对应插件（越界时返回 `None`）。
    #[inline]
    pub fn phase_plugin(
        &self,
        phase: PluginPhase,
        index: usize,
    ) -> Option<&Arc<dyn GatewayPlugin>> {
        let slot = *self.layout.slots_for(phase).get(index)? as usize;
        self.plugins.get(slot)
    }

    /// 判断当前流水线是否包含任意 `upstream_peer_filter` 插件。
    #[inline]
    pub fn has_upstream_peer_filters(&self) -> bool {
        !self
            .layout
            .slots_for(PluginPhase::UpstreamPeerFilter)
            .is_empty()
    }

    /// 预编译的逗号分隔插件名列表。
    #[inline]
    pub fn plugin_names_header(&self) -> &Arc<str> {
        self.layout.plugin_names_header()
    }

    /// 当前流水线是否包含声明 [`GatewayPlugin::needs_original_path`] 的插件。
    #[inline]
    pub fn needs_original_path(&self) -> bool {
        self.layout.needs_original_path()
    }

    /// 流水线是否未包含任何插件。
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    /// 流水线包含的插件总数。
    #[inline]
    pub fn len(&self) -> usize {
        self.plugins.len()
    }

    /// 返回按执行顺序排列的完整插件实例切片（供调试与测试内省使用）。
    #[inline]
    pub fn plugins(&self) -> &[Arc<dyn GatewayPlugin>] {
        &self.plugins
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct OrderedTestPlugin(&'static str);

    impl GatewayPlugin for OrderedTestPlugin {
        fn name(&self) -> &'static str {
            self.0
        }

        fn phases(&self) -> PluginPhases {
            PluginPhases::REQUEST_FILTER | PluginPhases::RESPONSE_FILTER | PluginPhases::LOGGING
        }
    }

    struct OriginalPathTestPlugin;

    impl GatewayPlugin for OriginalPathTestPlugin {
        fn name(&self) -> &'static str {
            "OriginalPath"
        }

        fn needs_original_path(&self) -> bool {
            true
        }
    }

    #[test]
    fn test_plugin_error_policy_defaults_follow_phase_boundaries() {
        assert_eq!(
            PluginPhase::RequestFilter.default_error_policy(),
            PluginErrorPolicy::FailClosed
        );
        assert_eq!(
            PluginPhase::RequestBodyFilter.default_error_policy(),
            PluginErrorPolicy::FailClosed
        );
        assert_eq!(
            PluginPhase::UpstreamPeerFilter.default_error_policy(),
            PluginErrorPolicy::FailClosed
        );
        assert_eq!(
            PluginPhase::ResponseFilter.default_error_policy(),
            PluginErrorPolicy::FailClosed
        );
        assert_eq!(
            PluginPhase::ResponseBodyFilter.default_error_policy(),
            PluginErrorPolicy::FailOpen
        );
        assert_eq!(
            PluginPhase::OnProxyError.default_error_policy(),
            PluginErrorPolicy::FailOpen
        );
        assert_eq!(
            PluginPhase::Logging.default_error_policy(),
            PluginErrorPolicy::FailOpen
        );
    }

    struct DeclaredButUnimplementedPlugin;

    impl GatewayPlugin for DeclaredButUnimplementedPlugin {
        fn name(&self) -> &'static str {
            "DeclaredButUnimplemented"
        }

        fn phases(&self) -> PluginPhases {
            PluginPhases::REQUEST_FILTER
        }
    }

    #[test]
    fn test_phase_bits_are_unique_and_cover_all_mask() {
        let mut combined = PluginPhases::EMPTY;
        for phase in PluginPhase::ALL {
            let bit = phase.bit();
            assert!(!combined.contains(bit), "阶段位必须互不重复: {phase:?}");
            assert!(bit.contains_phase(phase));
            combined = combined.union(bit);
        }
        assert_eq!(combined, PluginPhases::ALL, "阶段位并集必须覆盖 ALL");
    }

    #[test]
    #[should_panic(expected = "未覆写对应钩子")]
    fn test_default_hook_rejects_declared_but_unimplemented_phase() {
        let plugin = DeclaredButUnimplementedPlugin;
        let mut session = crate::impls::test_support::mock_empty_session();
        let mut ctx = PluginCtx::with_active_slot(0);
        let _ = plugin.request_filter(&mut session, &mut ctx);
    }

    #[test]
    fn test_compiled_pipeline_onion_order_and_slots() {
        let plugins: Vec<Arc<dyn GatewayPlugin>> = vec![
            Arc::new(OrderedTestPlugin("p0")),
            Arc::new(OrderedTestPlugin("p1")),
            Arc::new(OrderedTestPlugin("p2")),
        ];
        let pipeline = CompiledPluginPipeline::from_plugins(plugins);

        let req_names: Vec<(&str, usize)> = pipeline
            .phase_plugins(PluginPhase::RequestFilter)
            .map(|(slot, plugin)| (plugin.name(), slot))
            .collect();
        assert_eq!(req_names, vec![("p0", 0), ("p1", 1), ("p2", 2)]);

        let resp_names: Vec<(&str, usize)> = pipeline
            .phase_plugins(PluginPhase::ResponseFilter)
            .map(|(slot, plugin)| (plugin.name(), slot))
            .collect();
        assert_eq!(resp_names, vec![("p2", 2), ("p1", 1), ("p0", 0)]);

        let log_names: Vec<(&str, usize)> = pipeline
            .phase_plugins(PluginPhase::Logging)
            .map(|(slot, plugin)| (plugin.name(), slot))
            .collect();
        assert_eq!(log_names, vec![("p2", 2), ("p1", 1), ("p0", 0)]);
        assert!(
            !pipeline.needs_original_path(),
            "未声明原始路径能力的插件不得触发原始路径快照"
        );
    }

    #[test]
    fn test_compiled_pipeline_reads_original_path_capability() {
        let plugins: Vec<Arc<dyn GatewayPlugin>> = vec![
            Arc::new(OrderedTestPlugin("p0")),
            Arc::new(OriginalPathTestPlugin),
        ];
        let pipeline = CompiledPluginPipeline::from_plugins(plugins);
        assert!(
            pipeline.needs_original_path(),
            "流水线应汇总插件声明的原始路径能力"
        );
    }
}
