use bytes::Bytes;
use galax_common::ServiceInstance;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::context::PluginCtx;
use crate::runtime::PluginBuildContext;

/// 异步插件钩子装箱 Future 类型。
pub type BoxHookFuture<'a, T> = Pin<Box<dyn Future<Output = anyhow::Result<T>> + Send + 'a>>;

/// 同步优先、按需异步的插件钩子返回值。
///
/// 绝大多数纯内存插件可直接返回 [`HookOutput::Ready`]，彻底避免每请求 `Box::pin` 堆分配；
/// 仅在确实需要挂起 `.await`（如人工延迟、线程池卸载）时返回 [`HookOutput::Pending`]。
pub enum HookOutput<'a, T> {
    Ready(anyhow::Result<T>),
    Pending(BoxHookFuture<'a, T>),
}

impl<'a, T> HookOutput<'a, T> {
    #[inline]
    pub fn ready(res: anyhow::Result<T>) -> Self {
        Self::Ready(res)
    }

    #[inline]
    pub fn pending<F>(fut: F) -> Self
    where
        F: Future<Output = anyhow::Result<T>> + Send + 'a,
    {
        Self::Pending(Box::pin(fut))
    }

    /// 消费并解析钩子结果（同步分支零轮询开销）。
    #[inline]
    pub async fn resolve(self) -> anyhow::Result<T> {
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

/// 零克隆候选节点视图：在 `upstream_peer_filter` 阶段直接借用后端节点切片，
/// 彻底消除每请求 `Vec<Arc<ServiceInstance>>` 克隆与 `HashSet` 重建开销。
pub struct PeerCandidates<'a> {
    items: Vec<(usize, &'a ServiceInstance)>,
}

impl<'a> PeerCandidates<'a> {
    /// 由带原始下标的实例迭代器构造候选视图。
    pub fn from_indexed<I>(iter: I) -> Self
    where
        I: IntoIterator<Item = (usize, &'a ServiceInstance)>,
    {
        Self {
            items: iter.into_iter().collect(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = &'a ServiceInstance> + '_ {
        self.items.iter().map(|&(_, inst)| inst)
    }

    #[inline]
    pub fn retain<F>(&mut self, mut predicate: F)
    where
        F: FnMut(&ServiceInstance) -> bool,
    {
        self.items.retain(|&(_, inst)| predicate(inst));
    }

    #[inline]
    pub fn clear(&mut self) {
        self.items.clear();
    }

    /// 提取过滤后保留的原始节点下标列表。
    #[inline]
    pub fn into_indices(self) -> Vec<usize> {
        self.items.into_iter().map(|(idx, _)| idx).collect()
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

    /// 声明插件是否覆盖了 `upstream_peer_filter` 钩子。
    fn has_upstream_peer_filter(&self) -> bool {
        false
    }

    /// 尝试原位热更新插件配置（有状态插件如熔断器/限流器可覆写以保留运行时统计）。
    fn try_reconfigure(&self, _args: Option<&serde_json::Value>) -> anyhow::Result<bool> {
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
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// 4. 响应头过滤（洋葱模型逆序退栈）。
    fn response_filter(
        &self,
        _session: &mut Session,
        _upstream_response: &mut ResponseHeader,
        _ctx: &mut PluginCtx,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// 5. 响应体过滤（洋葱模型逆序退栈）。
    fn response_body_filter(
        &self,
        _session: &mut Session,
        _body: &mut Option<Bytes>,
        _end_of_stream: bool,
        _ctx: &mut PluginCtx,
    ) -> anyhow::Result<PluginAction> {
        Ok(PluginAction::Continue)
    }

    /// 6. 代理异常阶段通知（洋葱模型逆序退栈）。
    fn on_proxy_error(&self, _ctx: &mut PluginCtx) -> anyhow::Result<()> {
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
    fn validate(&self, args: Option<&serde_json::Value>) -> anyhow::Result<()> {
        self.create(args).map(|_| ())
    }

    /// 根据配置参数实例化插件对象。
    fn create(&self, args: Option<&serde_json::Value>) -> anyhow::Result<Arc<dyn GatewayPlugin>>;
}

/// 具有强类型配置的插件特征。
pub trait GatewayPluginWithConfig: GatewayPlugin {
    /// 插件对应的配置结构体。
    type Config: serde::de::DeserializeOwned + Send + Sync;

    /// 纯配置校验（默认反序列化后调用 `create_with_config`，有后台副作用的插件应显式覆写）。
    fn validate_config(config: Self::Config) -> anyhow::Result<()>
    where
        Self: Sized,
    {
        Self::create_with_config(config).map(|_| ())
    }

    /// 基于强类型配置创建插件实例。
    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>>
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
    ) -> anyhow::Result<<F as GatewayPluginWithConfig>::Config>
    where
        F: GatewayPluginWithConfig,
    {
        let val = match args {
            Some(serde_json::Value::Null) | None => serde_json::json!({}),
            Some(v) => v.clone(),
        };
        serde_json::from_value(val)
            .map_err(|e| anyhow::anyhow!("插件 [{}] 的配置解析失败: {}", self.name, e))
    }
}

impl<F> PluginCreator for AutoPluginCreator<F>
where
    F: GatewayPluginWithConfig + 'static,
{
    fn plugin_name(&self) -> &'static str {
        self.name
    }

    fn validate(&self, args: Option<&serde_json::Value>) -> anyhow::Result<()> {
        let config = self.parse_config(args)?;
        F::validate_config(config)
    }

    fn create(&self, args: Option<&serde_json::Value>) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        let config = self.parse_config(args)?;
        F::create_with_config(config)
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
}
