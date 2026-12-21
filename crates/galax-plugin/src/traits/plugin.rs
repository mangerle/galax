//! 插件核心特质、创建器与注册宏。

use bytes::Bytes;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use std::sync::Arc;

use galax_plugin_schema::PluginValidationError;

use crate::context::PluginCtx;
use crate::peer_candidates::PeerCandidates;
use crate::plugin_error::{PluginError, PluginResult};
use crate::runtime::PluginBuildContext;
use crate::traits::action::{HookOutput, PluginAction, ResponseBodyAction};
use crate::traits::phase::{PluginErrorPolicy, PluginPhase, PluginPhases};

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

    /// 声明插件实际参与的代理生命周期阶段位掩码。
    fn phases(&self) -> PluginPhases {
        PluginPhases::EMPTY
    }

    /// 声明插件是否依赖路由内置路径改写前的原始路径与 query（如 API 签名校验）。
    ///
    /// 默认关闭；由流水线编译期汇总为 [`crate::CompiledPluginPipeline::needs_original_path`]，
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
        self.create(args, &PluginBuildContext::default())
            .map(|_| ())
    }

    /// 根据配置参数与构建期运行上下文一次性实例化插件对象（消除构造后二次 `OnceLock` 注入）。
    fn create(
        &self,
        args: Option<&serde_json::Value>,
        context: &PluginBuildContext,
    ) -> PluginResult<Arc<dyn GatewayPlugin>>;
}

/// 具有强类型配置的内置插件特征。
///
/// 配置解析与语义校验统一由 `galax-plugin-schema` 的校验注册表负责
/// （见 [`galax_plugin_schema::validate_plugin_config`]），本特征只保留运行期实例构造职责，
/// 避免插件侧与 schema 侧维护两套校验逻辑。
pub trait GatewayPluginWithConfig: GatewayPlugin {
    /// 插件对应的配置结构体。
    type Config: serde::de::DeserializeOwned + Send + Sync;

    /// 基于强类型配置创建插件实例（无运行期外部依赖的纯配置插件实现本方法即可）。
    fn create_with_config(config: Self::Config) -> PluginResult<Arc<dyn GatewayPlugin>>
    where
        Self: Sized;

    /// 基于强类型配置与网关实例级构建上下文一次性创建插件实例。
    ///
    /// 需要全局 `BodyMemoryBudget`、共享 `ResponseCachePool` 或 `ServiceEndpointResolver` 的插件
    /// 覆写本方法，在构造期一次性获取不可变依赖，彻底消除运行期 `OnceLock` 双轨与回退逻辑。
    fn create_with_config_and_context(
        config: Self::Config,
        _context: &PluginBuildContext,
    ) -> PluginResult<Arc<dyn GatewayPlugin>>
    where
        Self: Sized,
    {
        Self::create_with_config(config)
    }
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

    fn create(
        &self,
        args: Option<&serde_json::Value>,
        context: &PluginBuildContext,
    ) -> PluginResult<Arc<dyn GatewayPlugin>> {
        let config = self.parse_config(args)?;
        F::create_with_config_and_context(config, context)
            .map_err(|error| error.with_plugin(self.name))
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
