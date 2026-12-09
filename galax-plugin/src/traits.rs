use bytes::Bytes;
use galax_common::ServiceInstance;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use thiserror::Error;

use crate::context::PluginCtx;
use crate::runtime::PluginBuildContext;

/// 插件领域错误。
///
/// 公开 API 只暴露本类型，插件内部仍可使用 `anyhow` 组织实现细节；在边界处通过
/// [`PluginError::from_anyhow`] 补充插件名和操作阶段，避免调用方依赖宽泛错误类型。
#[derive(Debug, Error)]
pub enum PluginError {
    /// 配置引用了未注册的插件。
    #[error("未知插件 [name={plugin}],请检查插件名拼写")]
    UnknownPlugin { plugin: String },

    /// 插件创建、校验或执行失败。
    #[error("插件 [{plugin}] {operation} 失败: {details}")]
    OperationFailed {
        plugin: String,
        operation: String,
        details: String,
    },
}

impl PluginError {
    /// 补充发生错误的插件名。
    pub(crate) fn with_plugin(mut self, plugin: impl Into<String>) -> Self {
        match &mut self {
            Self::UnknownPlugin {
                plugin: current, ..
            }
            | Self::OperationFailed {
                plugin: current, ..
            } => *current = plugin.into(),
        }
        self
    }

    /// 补充插件错误发生的操作阶段。
    pub(crate) fn with_operation(mut self, operation: impl Into<String>) -> Self {
        if let Self::OperationFailed {
            operation: current, ..
        } = &mut self
        {
            *current = operation.into();
        }
        self
    }

    /// 使用插件名、操作阶段和底层错误构造领域错误。
    pub fn from_anyhow(
        plugin: impl Into<String>,
        operation: impl Into<String>,
        error: anyhow::Error,
    ) -> Self {
        Self::OperationFailed {
            plugin: plugin.into(),
            operation: operation.into(),
            details: format!("{error:#}"),
        }
    }
}

impl From<anyhow::Error> for PluginError {
    fn from(error: anyhow::Error) -> Self {
        Self::from_anyhow("未知插件", "执行", error)
    }
}

macro_rules! impl_plugin_error_from {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl From<$ty> for PluginError {
                fn from(error: $ty) -> Self {
                    Self::from_anyhow("未知插件", "执行", anyhow::Error::new(error))
                }
            }
        )+
    };
}

impl_plugin_error_from!(
    serde_json::Error,
    http::Error,
    http::header::InvalidHeaderName,
    http::header::InvalidHeaderValue,
    std::io::Error,
    regex::Error,
    reqwest::Error,
    jsonwebtoken::errors::Error,
    url::ParseError,
    uuid::Error,
    tokio::task::JoinError,
    Box<pingora::Error>,
);

/// 插件统一结果类型。
pub type PluginResult<T> = Result<T, PluginError>;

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

/// 插件参与的 Pingora 代理生命周期阶段位掩码。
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

/// 插件在 `request_filter` 阶段的执行决策流。
#[derive(Debug, Clone, PartialEq)]
pub enum PluginAction {
    /// 允许请求继续向下传递。
    Continue,
    /// 主动短路拦截请求，并声明状态码、响应体、可选响应头与拦截原因。
    ShortCircuit {
        status: u16,
        body: Bytes,
        headers: Option<Vec<(String, String)>>,
        reason: Option<String>,
    },
}

impl PluginAction {
    /// 统一生成标准格式的短路 JSON 响应体。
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

/// 零克隆候选节点视图：在 `upstream_peer_filter` 阶段直接借用后端节点，
/// 常见节点规模使用栈内存储，避免每请求堆分配。
pub struct PeerCandidates<'a> {
    inline: [Option<CandidateRef<'a>>; INLINE_PEER_CAPACITY],
    len: usize,
    overflow: Option<Vec<CandidateRef<'a>>>,
}

/// 候选集内联容量。覆盖绝大多数单服务实例规模，超出后自动回退堆存储。
const INLINE_PEER_CAPACITY: usize = 16;
/// 选点位图覆盖的最大后端数量。
const PEER_SELECTION_BITMASK_LIMIT: usize = 128;

type CandidateRef<'a> = (usize, &'a ServiceInstance);

/// 插件过滤后的候选节点选择结果。
pub enum PeerCandidateSelection {
    /// 后端数不超过 128 时的零堆分配位图。
    Bitmask(u128),
    /// 大后端集合使用的有序下标列表。
    Indices(Vec<usize>),
}

impl<'a> PeerCandidates<'a> {
    /// 由带原始下标的实例迭代器构造候选视图。
    pub fn from_indexed<I>(iter: I) -> Self
    where
        I: IntoIterator<Item = (usize, &'a ServiceInstance)>,
    {
        let mut iter = iter.into_iter();
        if iter.size_hint().0 > INLINE_PEER_CAPACITY {
            return Self {
                inline: [None; INLINE_PEER_CAPACITY],
                len: 0,
                overflow: Some(iter.collect()),
            };
        }

        let mut items = [None; INLINE_PEER_CAPACITY];
        let mut len = 0;
        while let Some(item) = iter.next() {
            if len == INLINE_PEER_CAPACITY {
                let mut heap = Vec::with_capacity(len.saturating_add(1));
                heap.extend(items.iter().flatten().copied());
                heap.push(item);
                heap.extend(iter);
                return Self {
                    inline: [None; INLINE_PEER_CAPACITY],
                    len: 0,
                    overflow: Some(heap),
                };
            }
            items[len] = Some(item);
            len += 1;
        }
        Self {
            inline: items,
            len,
            overflow: None,
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.overflow.as_ref().map_or(self.len, Vec::len)
    }

    #[inline]
    pub fn iter(&self) -> PeerCandidateIter<'a, '_> {
        match &self.overflow {
            Some(items) => PeerCandidateIter::Heap(items.iter()),
            None => PeerCandidateIter::Inline(self.inline[..self.len].iter()),
        }
    }

    #[inline]
    pub fn retain<F>(&mut self, mut predicate: F)
    where
        F: FnMut(&ServiceInstance) -> bool,
    {
        match &mut self.overflow {
            Some(items) => items.retain(|&(_, inst)| predicate(inst)),
            None => {
                let old_len = self.len;
                let mut write = 0;
                for read in 0..old_len {
                    if let Some(item) = self.inline[read]
                        && predicate(item.1)
                    {
                        self.inline[write] = Some(item);
                        write += 1;
                    }
                }
                for item in &mut self.inline[write..old_len] {
                    *item = None;
                }
                self.len = write;
            }
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        match &mut self.overflow {
            Some(items) => items.clear(),
            None => {
                for item in &mut self.inline[..self.len] {
                    *item = None;
                }
                self.len = 0;
            }
        }
    }

    /// 消费候选集并生成选点结果。
    ///
    /// 后端数不超过 128 时生成栈上位图，避免把候选下标再次收集到堆 `Vec`。
    pub fn into_selection(self, node_count: usize) -> PeerCandidateSelection {
        if node_count <= PEER_SELECTION_BITMASK_LIMIT {
            let mut mask = 0u128;
            self.for_each_index(|idx| {
                if idx < node_count && idx < PEER_SELECTION_BITMASK_LIMIT {
                    mask |= 1u128 << idx;
                }
            });
            PeerCandidateSelection::Bitmask(mask)
        } else {
            let mut indices = Vec::with_capacity(self.len());
            self.for_each_index(|idx| indices.push(idx));
            PeerCandidateSelection::Indices(indices)
        }
    }

    fn for_each_index(self, mut f: impl FnMut(usize)) {
        match self.overflow {
            Some(items) => {
                for (idx, _) in items {
                    f(idx);
                }
            }
            None => {
                for item in self.inline.into_iter().take(self.len).flatten() {
                    f(item.0);
                }
            }
        }
    }
}

/// [`PeerCandidates::iter`] 返回的统一迭代器。
pub enum PeerCandidateIter<'a, 'b> {
    Inline(std::slice::Iter<'b, Option<CandidateRef<'a>>>),
    Heap(std::slice::Iter<'b, CandidateRef<'a>>),
}

impl<'a> Iterator for PeerCandidateIter<'a, '_> {
    type Item = &'a ServiceInstance;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Inline(iter) => iter.find_map(|item| item.map(|(_, instance)| instance)),
            Self::Heap(iter) => iter.next().map(|(_, instance)| *instance),
        }
    }
}

/// 统一的网关插件特征，提供与 Pingora 代理执行阶段对应的 7 个切面回调。
///
/// `request_filter` 与 `request_body_filter` 采用 [`HookOutput`] 同步优先返回值；
/// 其余 5 个阶段全同步执行，彻底消除不必要的 `Box::pin` 堆分配。
pub trait GatewayPlugin: Send + Sync {
    /// 插件名称（用于日志和识别）。
    fn name(&self) -> &str;

    /// 注入构建期运行依赖；纯内存插件使用默认空实现。
    fn attach_build_context(&self, _context: &PluginBuildContext) {}

    /// 声明插件实际参与的代理生命周期阶段位掩码。
    fn phases(&self) -> PluginPhases {
        PluginPhases::ALL
    }

    /// 尝试原位热更新插件配置（有状态插件如熔断器/限流器可覆写以保留运行时统计）。
    fn try_reconfigure(&self, _args: Option<&serde_json::Value>) -> PluginResult<bool> {
        Ok(false)
    }

    /// 1. 请求进入阶段过滤：在网关路由匹配完成后立刻触发。
    fn request_filter<'a>(
        &'a self,
        _session: &'a mut Session,
        _ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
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
        HookOutput::Ready(Ok(PluginAction::Continue))
    }

    /// 3. 上游节点过滤：在负载均衡选点前根据业务规则原地筛选候选节点视图。
    fn upstream_peer_filter(
        &self,
        _session: &mut Session,
        _candidates: &mut PeerCandidates<'_>,
        _ctx: &mut PluginCtx,
    ) -> PluginResult<()> {
        Ok(())
    }

    /// 4. 响应头过滤（洋葱模型逆序退栈）。
    fn response_filter(
        &self,
        _session: &mut Session,
        _upstream_response: &mut ResponseHeader,
        _ctx: &mut PluginCtx,
    ) -> PluginResult<()> {
        Ok(())
    }

    /// 5. 响应体过滤（洋葱模型逆序退栈）。
    fn response_body_filter(
        &self,
        _session: &mut Session,
        _body: &mut Option<Bytes>,
        _end_of_stream: bool,
        _ctx: &mut PluginCtx,
    ) -> PluginResult<PluginAction> {
        Ok(PluginAction::Continue)
    }

    /// 6. 代理异常阶段通知（洋葱模型逆序退栈）。
    fn on_proxy_error(&self, _ctx: &mut PluginCtx) -> PluginResult<()> {
        Ok(())
    }

    /// 7. 请求结束阶段回调（洋葱模型逆序退栈）。
    fn logging(&self, _session: &mut Session, _ctx: &mut PluginCtx) {}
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

/// 具有强类型配置的插件特征。
pub trait GatewayPluginWithConfig: GatewayPlugin {
    /// 插件对应的配置结构体。
    type Config: serde::de::DeserializeOwned + Send + Sync;

    /// 纯配置校验。
    ///
    /// 默认实现不实例化插件，避免预检触发缓存、线程、网络客户端等真实副作用；
    /// 具有语义约束的插件必须显式覆写并只做解析与规则检查。
    fn validate_config(config: Self::Config) -> PluginResult<()>
    where
        Self: Sized,
    {
        let _ = config;
        Ok(())
    }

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
        let val = match args {
            Some(serde_json::Value::Null) | None => serde_json::json!({}),
            Some(v) => v.clone(),
        };
        serde_json::from_value(val).map_err(|error| {
            PluginError::from_anyhow(
                self.name,
                "解析配置",
                anyhow::anyhow!("插件配置解析失败: {error}"),
            )
        })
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
        let config = self.parse_config(args)?;
        F::validate_config(config)
            .map_err(|error| error.with_plugin(self.name).with_operation("校验配置"))
    }

    fn create(&self, args: Option<&serde_json::Value>) -> PluginResult<Arc<dyn GatewayPlugin>> {
        let config = self.parse_config(args)?;
        F::create_with_config(config)
            .map_err(|error| error.with_plugin(self.name).with_operation("创建"))
    }
}

/// 声明式向全局 `inventory` 注册一个实现 [`GatewayPluginWithConfig`] 的插件及其元数据。
#[macro_export]
macro_rules! register_plugin {
    ($plugin_ty:ty, $name:expr, $title:expr, $description:expr, $category:expr) => {
        inventory::submit! {
            $crate::meta::PluginDescriptor {
                meta: $crate::meta::PluginMeta {
                    name: $name,
                    title: $title,
                    description: $description,
                    category: $category,
                },
                creator: &$crate::traits::AutoPluginCreator::<$plugin_ty>::new($name)
                    as &'static dyn $crate::traits::PluginCreator,
            }
        }
    };
}

/// 绑定编译期槽位索引的插件执行条目。
#[derive(Clone)]
pub struct SlottedPlugin {
    pub slot: usize,
    pub plugin: Arc<dyn GatewayPlugin>,
}

/// 按生命周期阶段预分桶的只读插件执行流水线。
///
/// 请求侧阶段按 `order` 升序（正序）执行，响应/错误/日志阶段按 `order` 降序（洋葱模型退栈）执行，
/// 且每个插件绑定独立 `slot` 索引，实现 O(1) 隔离扩展状态访问。
#[derive(Clone)]
pub struct CompiledPluginPipeline {
    /// 完整有序插件列表（供调试响应头与运行时内省使用）
    pub all: Arc<[Arc<dyn GatewayPlugin>]>,
    /// 预编译的逗号分隔插件名列表（零分配供调试插件使用）
    pub plugin_names_header: Arc<str>,
    /// `request_filter` 阶段切片（正序）
    pub request_filters: Arc<[SlottedPlugin]>,
    /// `upstream_peer_filter` 阶段切片（正序）
    pub upstream_peer_filters: Arc<[SlottedPlugin]>,
    /// `request_body_filter` 阶段切片（正序）
    pub request_body_filters: Arc<[SlottedPlugin]>,
    /// `response_filter` 阶段切片（洋葱逆序）
    pub response_filters: Arc<[SlottedPlugin]>,
    /// `response_body_filter` 阶段切片（洋葱逆序）
    pub response_body_filters: Arc<[SlottedPlugin]>,
    /// `on_proxy_error` 阶段切片（洋葱逆序）
    pub on_proxy_error_filters: Arc<[SlottedPlugin]>,
    /// `logging` 阶段切片（洋葱逆序）
    pub logging_filters: Arc<[SlottedPlugin]>,
}

impl CompiledPluginPipeline {
    /// 根据已排序的插件列表在控制面编译各阶段执行切片（为每个插件分配唯一 `slot`）。
    pub fn from_plugins(plugins: Vec<Arc<dyn GatewayPlugin>>) -> Self {
        let forward_by = |phase: PluginPhases| -> Arc<[SlottedPlugin]> {
            plugins
                .iter()
                .enumerate()
                .filter(|(_, p)| p.phases().contains(phase))
                .map(|(slot, p)| SlottedPlugin {
                    slot,
                    plugin: p.clone(),
                })
                .collect::<Vec<_>>()
                .into()
        };
        let reverse_by = |phase: PluginPhases| -> Arc<[SlottedPlugin]> {
            plugins
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, p)| p.phases().contains(phase))
                .map(|(slot, p)| SlottedPlugin {
                    slot,
                    plugin: p.clone(),
                })
                .collect::<Vec<_>>()
                .into()
        };

        let plugin_names_header: Arc<str> = plugins
            .iter()
            .map(|p| p.name())
            .collect::<Vec<_>>()
            .join(", ")
            .into();

        Self {
            request_filters: forward_by(PluginPhases::REQUEST_FILTER),
            upstream_peer_filters: forward_by(PluginPhases::UPSTREAM_PEER_FILTER),
            request_body_filters: forward_by(PluginPhases::REQUEST_BODY_FILTER),
            response_filters: reverse_by(PluginPhases::RESPONSE_FILTER),
            response_body_filters: reverse_by(PluginPhases::RESPONSE_BODY_FILTER),
            on_proxy_error_filters: reverse_by(PluginPhases::ON_PROXY_ERROR),
            logging_filters: reverse_by(PluginPhases::LOGGING),
            plugin_names_header,
            all: plugins.into(),
        }
    }

    /// 判断当前流水线是否包含任意 `upstream_peer_filter` 插件。
    #[inline]
    pub fn has_upstream_peer_filters(&self) -> bool {
        !self.upstream_peer_filters.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(id: usize) -> ServiceInstance {
        ServiceInstance {
            instance_id: format!("instance-{id}"),
            service_name: "svc".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8080,
            metadata: Default::default(),
            weight: 1,
            sni_host: None,
        }
    }

    struct OrderedTestPlugin(&'static str);

    impl GatewayPlugin for OrderedTestPlugin {
        fn name(&self) -> &str {
            self.0
        }

        fn phases(&self) -> PluginPhases {
            PluginPhases::REQUEST_FILTER | PluginPhases::RESPONSE_FILTER | PluginPhases::LOGGING
        }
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
            .request_filters
            .iter()
            .map(|e| (e.plugin.name(), e.slot))
            .collect();
        assert_eq!(req_names, vec![("p0", 0), ("p1", 1), ("p2", 2)]);

        let resp_names: Vec<(&str, usize)> = pipeline
            .response_filters
            .iter()
            .map(|e| (e.plugin.name(), e.slot))
            .collect();
        assert_eq!(resp_names, vec![("p2", 2), ("p1", 1), ("p0", 0)]);

        let log_names: Vec<(&str, usize)> = pipeline
            .logging_filters
            .iter()
            .map(|e| (e.plugin.name(), e.slot))
            .collect();
        assert_eq!(log_names, vec![("p2", 2), ("p1", 1), ("p0", 0)]);
    }

    #[test]
    fn test_peer_candidates_inline_storage_and_bitmask_selection() {
        let instances = [instance(0), instance(1), instance(2)];
        let mut candidates = PeerCandidates::from_indexed(instances.iter().enumerate());
        assert!(candidates.overflow.is_none());
        candidates.retain(|instance| instance.instance_id != "instance-1");
        assert_eq!(
            candidates
                .iter()
                .map(|i| i.instance_id.as_str())
                .collect::<Vec<_>>(),
            vec!["instance-0", "instance-2"]
        );

        match candidates.into_selection(instances.len()) {
            PeerCandidateSelection::Bitmask(mask) => assert_eq!(mask, 0b101),
            PeerCandidateSelection::Indices(_) => panic!("小规模候选集必须使用位图"),
        }
    }

    #[test]
    fn test_peer_candidates_spills_to_heap_for_large_sets() {
        let instances: Vec<ServiceInstance> = (0..33).map(instance).collect();
        let candidates = PeerCandidates::from_indexed(instances.iter().enumerate());
        assert!(candidates.overflow.is_some());
        match candidates.into_selection(129) {
            PeerCandidateSelection::Indices(indices) => assert_eq!(indices.len(), 33),
            PeerCandidateSelection::Bitmask(_) => panic!("大后端集合必须使用下标列表"),
        }
    }
}
