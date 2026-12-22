//! 插件请求上下文：只读核心元数据视图与插件私有扩展状态。

mod extensions;
mod state;
mod view;

use std::any::Any;
use std::borrow::Cow;
use std::net::IpAddr;
use std::time::{Duration, Instant};

pub use state::{PluginState, ProtocolStatusRecord, UpstreamHeaderDirectives};
pub use view::{ClientCertInfo, ClientIpDisplay, RequestCoreView, RequestIdView};

/// 插件请求上下文（只读核心元数据视图 + 可变插件私有状态借用）。
///
/// # 设计原理（Why）
/// 核心 `ProxyCtx` 持有全部请求级数据所有权，并在调用插件钩子时于栈上构造
/// [`PluginCtx`] 视图传入：插件通过 [`RequestInfo`] / [`UpstreamInfo`] 只读视图读取路由、
/// 上游状态与客户端信息，通过槽位状态与类型化扩展保存自身需要跨钩子共享的数据。
/// 该设计解决历史 `PluginCtx` 所有权倒置与具体插件字段反向泄漏问题，且不引入额外
/// 堆分配或原子引用计数写；代价是钩子上下文只能在插件调用期间借用，不能脱离核心上下文长期持有。
pub struct PluginCtx<'a> {
    view: RequestCoreView<'a>,
    state: &'a mut PluginState,
}

impl<'a> PluginCtx<'a> {
    /// 基于核心只读视图与插件私有状态构造钩子上下文。
    #[inline]
    pub fn new(view: RequestCoreView<'a>, state: &'a mut PluginState) -> Self {
        Self { view, state }
    }

    /// 切换当前活跃的插件槽位索引（由核心引擎在调用插件钩子前设置）。
    #[inline]
    pub fn set_active_slot(&mut self, slot: usize) {
        self.state.set_active_slot(slot);
    }

    /// 清除活跃槽位索引，避免后续误用上一次钩子遗留的槽位。
    #[inline]
    pub fn clear_active_slot(&mut self) {
        self.state.clear_active_slot();
    }

    /// 存入当前插件槽位对应的扩展状态（按槽位隔离，全局与路由同类插件互不覆盖）。
    ///
    /// 未设置活跃槽位时拒绝写入并记录错误日志，返回 `false`，避免所有插件静默共享槽位 0。
    #[inline]
    pub fn set_state<T: Any + Send + Sync>(&mut self, state: T) -> bool {
        self.state.set_state(state)
    }

    /// 获取当前插件槽位扩展状态的不可变引用；未设置活跃槽位时返回 `None`。
    #[inline]
    pub fn get_state<T: Any>(&self) -> Option<&T> {
        self.state.get_state::<T>()
    }

    /// 获取当前插件槽位扩展状态的可变引用；未设置活跃槽位时返回 `None`。
    #[inline]
    pub fn get_state_mut<T: Any>(&mut self) -> Option<&mut T> {
        self.state.get_state_mut::<T>()
    }

    /// 取出并移除当前插件槽位的扩展状态；未设置活跃槽位时返回 `None`。
    #[inline]
    pub fn take_state<T: Any>(&mut self) -> Option<T> {
        self.state.take_state::<T>()
    }

    /// 检查当前插件槽位是否存在指定类型的扩展状态。
    #[inline]
    pub fn has_state<T: Any>(&self) -> bool {
        self.get_state::<T>().is_some()
    }

    /// 写入或覆盖指定类型的请求级共享扩展。
    #[inline]
    pub fn set_extension<T: Any + Send + Sync>(&mut self, value: T) {
        self.state.set_extension(value);
    }

    /// 读取指定类型的请求级共享扩展。
    #[inline]
    pub fn extension<T: Any>(&self) -> Option<&T> {
        self.state.extension::<T>()
    }

    /// 读取指定类型的请求级共享扩展可变引用。
    #[inline]
    pub fn extension_mut<T: Any>(&mut self) -> Option<&mut T> {
        self.state.extension_mut::<T>()
    }

    /// 若请求级扩展不存在则初始化后返回可变引用。
    #[inline]
    pub fn extension_or_insert_with<T: Any + Send + Sync>(
        &mut self,
        init: impl FnOnce() -> T,
    ) -> &mut T {
        self.state.extension_or_insert_with(init)
    }

    /// 取出并移除指定类型的请求级共享扩展。
    #[inline]
    pub fn take_extension<T: Any>(&mut self) -> Option<T> {
        self.state.take_extension::<T>()
    }

    /// 记录请求是否携带身份认证凭据。
    #[inline]
    pub fn set_has_auth_credentials(&mut self, has_auth_credentials: bool) {
        self.state.set_has_auth_credentials(has_auth_credentials);
    }

    /// 标记当前请求携带非标准认证凭据或已剥离凭据。
    #[inline]
    pub fn set_custom_auth_credentials(&mut self) {
        self.state.set_custom_auth_credentials();
    }

    /// 当前请求是否携带非标准认证凭据或已剥离凭据。
    #[inline]
    pub fn has_custom_auth_credentials(&self) -> bool {
        self.state.has_custom_auth_credentials()
    }

    /// 设置插件请求头阶段声明的上游读超时上限。
    #[inline]
    pub fn set_upstream_read_timeout(&mut self, timeout: Duration) {
        self.state.set_upstream_read_timeout(timeout);
    }

    /// 返回发往上游前的请求头剥离指令快照。
    #[inline]
    pub fn upstream_header_directives(&self) -> UpstreamHeaderDirectives {
        self.state.upstream_header_directives()
    }

    /// 返回发往上游前的请求头剥离指令可变引用。
    #[inline]
    pub fn upstream_header_directives_mut(&mut self) -> &mut UpstreamHeaderDirectives {
        self.state.upstream_header_directives_mut()
    }

    /// 记录协议无关的结构化 RPC 状态，供核心访问日志只读消费。
    #[inline]
    pub fn set_protocol_status(&mut self, code: u32, message: Option<String>) {
        self.state.set_protocol_status(code, message);
    }

    /// 读取协议无关的结构化 RPC 状态。
    #[inline]
    pub fn protocol_status(&self) -> Option<&ProtocolStatusRecord> {
        self.state.protocol_status()
    }
}

/// 请求元数据只读视图：插件与内核通过该领域接口读取请求标识、连接属性与认证标记。
pub trait RequestInfo {
    /// 只读获取当前请求 ID 的零分配展示视图（支持外部传入与核心惰性生成的 UUID）。
    fn request_id(&self) -> RequestIdView<'_>;
    /// 读取已缓存的 TCP 直连对端 IP（仅来自内核套接字对端地址，不受未受信任代理头影响）。
    fn direct_client_ip(&self) -> Option<IpAddr>;
    /// 返回零分配的客户端 IP Display 包装器，供访问日志直接写入格式化器。
    fn client_ip_display(&self) -> ClientIpDisplay<'_>;
    /// 按需格式化客户端 IP 字符串。
    fn client_ip_str(&self) -> Cow<'_, str>;
    /// 零堆分配获取客户端 IP 原始字节序列（用于一致性哈希算子）。
    fn client_ip_hash_bytes<'a>(&'a self, buf: &'a mut [u8; 16]) -> Option<&'a [u8]>;
    /// 返回当前请求的路由 ID，未匹配路由时返回 `"unmatched"`。
    fn route_id(&self) -> &str;
    /// 返回预编译的逗号分隔插件名称列表。
    fn plugin_names_header(&self) -> Option<&str>;
    /// 返回请求进入网关的起始时刻。
    fn request_start(&self) -> Option<Instant>;
    /// 请求是否为 WebSocket 握手请求。
    fn is_websocket(&self) -> bool;
    /// 返回路由内置 URI 改写前的原始路径。
    fn original_path(&self) -> Option<&str>;
    /// 请求是否携带身份认证凭据。
    fn has_auth_credentials(&self) -> bool;
}

/// 上游选点与响应元数据只读视图：目标实例、上游耗时/状态与超时上限。
pub trait UpstreamInfo {
    /// 返回当前请求选中的目标物理实例。
    fn target_instance(&self) -> Option<&galax_model::ServiceInstance>;
    /// 返回上游请求起始时刻。
    fn upstream_start(&self) -> Option<Instant>;
    /// 返回上游响应状态码。
    fn upstream_status(&self) -> Option<u16>;
    /// 返回插件请求头阶段声明的上游读超时上限。
    fn upstream_read_timeout(&self) -> Option<Duration>;
}

impl RequestInfo for PluginCtx<'_> {
    #[inline]
    fn request_id(&self) -> RequestIdView<'_> {
        self.view.request_id
    }
    #[inline]
    fn direct_client_ip(&self) -> Option<IpAddr> {
        self.view.direct_client_ip
    }
    #[inline]
    fn client_ip_display(&self) -> ClientIpDisplay<'_> {
        ClientIpDisplay::new(self.view.client_ip_addr, self.view.client_ip_raw)
    }
    fn client_ip_str(&self) -> Cow<'_, str> {
        if let Some(ip) = self.view.client_ip_addr {
            Cow::Owned(ip.to_string())
        } else if let Some(raw) = self.view.client_ip_raw {
            Cow::Borrowed(raw)
        } else {
            Cow::Borrowed("-")
        }
    }
    fn client_ip_hash_bytes<'a>(&'a self, buf: &'a mut [u8; 16]) -> Option<&'a [u8]> {
        match self.view.client_ip_addr {
            Some(IpAddr::V4(v4)) => {
                let octets = v4.octets();
                buf[..4].copy_from_slice(&octets);
                Some(&buf[..4])
            }
            Some(IpAddr::V6(v6)) => {
                *buf = v6.octets();
                Some(buf)
            }
            None => self.view.client_ip_raw.map(str::as_bytes),
        }
    }
    #[inline]
    fn route_id(&self) -> &str {
        self.view.route_id
    }
    #[inline]
    fn plugin_names_header(&self) -> Option<&str> {
        self.view.plugin_names_header
    }
    #[inline]
    fn request_start(&self) -> Option<Instant> {
        self.view.request_start
    }
    #[inline]
    fn is_websocket(&self) -> bool {
        self.view.is_websocket
    }
    #[inline]
    fn original_path(&self) -> Option<&str> {
        self.view.original_path
    }
    #[inline]
    fn has_auth_credentials(&self) -> bool {
        self.state.has_auth_credentials()
    }
}

impl UpstreamInfo for PluginCtx<'_> {
    #[inline]
    fn target_instance(&self) -> Option<&galax_model::ServiceInstance> {
        self.view.target_instance
    }
    #[inline]
    fn upstream_start(&self) -> Option<Instant> {
        self.view.upstream_start
    }
    #[inline]
    fn upstream_status(&self) -> Option<u16> {
        self.view.upstream_status
    }
    #[inline]
    fn upstream_read_timeout(&self) -> Option<Duration> {
        self.state.upstream_read_timeout()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::body_collector::BodyBufferCollector;
    use crate::impls::{
        body_size_limit::BodySizeState, response_transform::ResponseTransformState,
        traffic_routing::TrafficRoutingState,
    };
    use crate::runtime::BodyMemoryBudget;
    use bytes::Bytes;
    use std::sync::Arc;

    #[test]
    fn test_plugin_state_stays_compact() {
        let size = std::mem::size_of::<PluginState>();
        assert!(
            size <= 16,
            "热路径插件私有状态体积应控制在 16 字节以内，当前 {size} 字节"
        );
    }

    #[test]
    fn test_state_access_without_active_slot_returns_none_and_rejects_writes() {
        let mut state = PluginState::default();
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut state);
        assert!(
            ctx.get_state::<TrafficRoutingState>().is_none(),
            "未设置活跃槽位时不得读取任何插件槽位状态"
        );
        assert!(
            ctx.get_state_mut::<TrafficRoutingState>().is_none(),
            "未设置活跃槽位时不得获取可变状态"
        );
        assert!(
            ctx.take_state::<TrafficRoutingState>().is_none(),
            "未设置活跃槽位时不得取出状态"
        );
        assert!(!ctx.has_state::<TrafficRoutingState>());
        assert!(
            !ctx.set_state(TrafficRoutingState {
                active_tag: Arc::from("orphan"),
            }),
            "未设置活跃槽位时必须拒绝状态写入，避免静默落入槽位 0"
        );
        assert!(
            !ctx.has_state::<TrafficRoutingState>(),
            "被拒绝的写入不得污染任何槽位"
        );

        ctx.set_active_slot(0);
        assert!(ctx.set_state(TrafficRoutingState {
            active_tag: Arc::from("slot0"),
        }));
        assert_eq!(
            ctx.get_state::<TrafficRoutingState>()
                .map(|state| state.active_tag.as_ref()),
            Some("slot0")
        );
        ctx.clear_active_slot();
        assert!(ctx.get_state::<TrafficRoutingState>().is_none());
    }

    #[test]
    fn test_slot_state_isolation_prevents_same_type_overwrite() {
        let mut state = PluginState::with_active_slot(0);
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut state);
        ctx.set_active_slot(0);
        ctx.set_state(TrafficRoutingState {
            active_tag: Arc::from("global"),
        });

        ctx.set_active_slot(1);
        assert!(
            ctx.get_state::<TrafficRoutingState>().is_none(),
            "不同槽位的同类插件状态必须完全隔离"
        );
        ctx.set_state(TrafficRoutingState {
            active_tag: Arc::from("route"),
        });

        ctx.set_active_slot(0);
        assert_eq!(
            ctx.get_state::<TrafficRoutingState>()
                .map(|s| s.active_tag.as_ref()),
            Some("global")
        );
        ctx.set_active_slot(1);
        assert_eq!(
            ctx.get_state::<TrafficRoutingState>()
                .map(|s| s.active_tag.as_ref()),
            Some("route")
        );
    }

    #[test]
    fn test_slot_state_lifecycle_no_leak_or_double_drop() {
        let budget = BodyMemoryBudget::new(64 * 1024);

        {
            let mut state = PluginState::with_active_slot(0);
            let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut state);
            ctx.set_active_slot(0);
            ctx.set_state(BodySizeState::default());
            assert_eq!(
                ctx.get_state::<BodySizeState>(),
                Some(&BodySizeState::default())
            );
            // 跨类型读取不得命中
            assert!(ctx.get_state::<TrafficRoutingState>().is_none());

            // 盒装大状态写入、覆盖与 take 后，全局预算必须精准归零
            ctx.set_active_slot(1);
            let mut c1 = BodyBufferCollector::with_budget(4096, budget.clone());
            let mut chunk1 = Some(Bytes::from_static(b"hello"));
            let _ = c1.collect_chunk(&mut chunk1, false);
            assert_eq!(budget.used_bytes(), 5);
            ctx.set_state(ResponseTransformState { collector: c1 });

            let mut c2 = BodyBufferCollector::with_budget(4096, budget.clone());
            let mut chunk2 = Some(Bytes::from_static(b"world!"));
            let _ = c2.collect_chunk(&mut chunk2, false);
            assert_eq!(budget.used_bytes(), 11);
            // 覆盖写回：旧收集器 c1 立即析构归还 5 字节
            ctx.set_state(ResponseTransformState { collector: c2 });
            assert_eq!(budget.used_bytes(), 6);

            let taken = ctx.take_state::<ResponseTransformState>();
            assert!(taken.is_some());
            assert_eq!(budget.used_bytes(), 6);
            drop(taken);
            assert_eq!(budget.used_bytes(), 0);

            let mut c3 = BodyBufferCollector::with_budget(4096, budget.clone());
            let mut chunk3 = Some(Bytes::from_static(b"12345678"));
            let _ = c3.collect_chunk(&mut chunk3, false);
            ctx.set_state(ResponseTransformState { collector: c3 });
            assert_eq!(budget.used_bytes(), 8);
        }

        assert_eq!(
            budget.used_bytes(),
            0,
            "上下文析构后所有槽位状态均应精准释放"
        );
    }

    #[test]
    fn test_request_extensions_shared_and_typed() {
        #[derive(Debug, PartialEq)]
        struct Marker(&'static str);
        let mut state = PluginState::default();
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut state);
        assert!(ctx.extension::<Marker>().is_none());
        ctx.set_extension(Marker("first"));
        assert_eq!(ctx.extension::<Marker>(), Some(&Marker("first")));
        ctx.set_extension(Marker("second"));
        assert_eq!(ctx.extension::<Marker>(), Some(&Marker("second")));
        assert_eq!(ctx.take_extension::<Marker>(), Some(Marker("second")));
        assert!(ctx.extension::<Marker>().is_none());
    }

    #[test]
    fn test_request_view_exposes_core_metadata() {
        let view = RequestCoreView {
            route_id: "route-a",
            plugin_names_header: Some("Cors, Jwt"),
            request_start: Some(Instant::now()),
            upstream_status: Some(200),
            request_id: RequestIdView::External("req-1"),
            ..Default::default()
        };
        let mut state = PluginState::default();
        let mut ctx = PluginCtx::new(view, &mut state);
        assert_eq!(ctx.route_id(), "route-a");
        assert_eq!(ctx.plugin_names_header(), Some("Cors, Jwt"));
        assert_eq!(ctx.request_id(), RequestIdView::External("req-1"));
        assert_eq!(ctx.request_id().to_string(), "req-1");
        assert_eq!(ctx.upstream_status(), Some(200));
        ctx.set_has_auth_credentials(true);
        assert!(ctx.has_auth_credentials());
        ctx.set_upstream_read_timeout(Duration::from_millis(200));
        assert_eq!(
            ctx.upstream_read_timeout(),
            Some(Duration::from_millis(200))
        );
    }

    #[test]
    fn test_take_state_type_mismatch_preserves_existing_slot_value() {
        let mut state = PluginState::default();
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut state);
        ctx.set_active_slot(1);
        assert!(ctx.set_state::<u64>(42));

        assert_eq!(
            ctx.take_state::<String>(),
            None,
            "错误类型 take_state 应返回 None"
        );
        assert_eq!(
            ctx.get_state::<u64>(),
            Some(&42),
            "错误类型 take_state 不得静默销毁槽位中原有数据"
        );
        assert_eq!(ctx.take_state::<u64>(), Some(42));
        assert_eq!(ctx.get_state::<u64>(), None);
    }
}
