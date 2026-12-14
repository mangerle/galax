use crate::body_collector::{BodyCollectStep, SharedRequestBody};
use crate::impls::{
    adaptive_concurrency::AdaptiveConcurrencyGuard, api_signature::BodyDigestState,
    body_size_limit::BodySizeState, circuit_breaker::BreakerProbeState,
    concurrency_limit::ConcurrencyGuard, debug_headers::DebugState,
    request_decompression::RequestDecompressState, request_transform::RequestTransformState,
    request_validator::ValidatorState, response_cache::PendingCacheState,
    response_transform::ResponseTransformState, traffic_mirror::MirrorPendingState,
    traffic_routing::TrafficRoutingState, waf_lite::WafBodyState,
};
use crate::runtime::BodyMemoryBudget;
use bytes::Bytes;
use galax_model::ServiceInstance;
use std::borrow::Cow;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 槽位隔离的强类型插件状态枚举（零 `unsafe`、零运行时 `TypeId` 擦除）。
///
/// # 设计原理（Why）
/// 本 crate 仅存在固定集合的内置有状态插件。通过封闭强类型枚举取代原基于
/// `MaybeUninit`/`ptr::write`/`drop_fn` 的不安全擦除容器，编译期即可确定全部判别式分支；
/// 高频小状态（如 `BodySizeState`、`BreakerProbeState`、`ConcurrencyGuard`、`WafBodyState` 等）
/// 直接内联于枚举内避免每请求堆分配，体量较大的跨阶段状态（`PendingCacheState`、
/// `MirrorPendingState`、`ResponseTransformState`、`BodyDigestState`）以 `Box` 包装，
/// 使单槽位尺寸保持紧凑（<= 56 字节，比原 64 字节擦除包装更小）。
pub(crate) enum SlotState {
    AdaptiveConcurrency(AdaptiveConcurrencyGuard),
    ApiSignatureBody(Box<BodyDigestState>),
    BodySize(BodySizeState),
    BreakerProbe(BreakerProbeState),
    Concurrency(ConcurrencyGuard),
    DebugHeaders(DebugState),
    RequestDecompression(RequestDecompressState),
    RequestTransform(RequestTransformState),
    RequestValidator(ValidatorState),
    ResponseCache(Box<PendingCacheState>),
    ResponseTransform(Box<ResponseTransformState>),
    TrafficMirror(Box<MirrorPendingState>),
    TrafficRouting(TrafficRoutingState),
    WafBody(WafBodyState),
}

/// 封闭的插件状态映射特型：在零 `unsafe` 前提下为内置插件保留简洁的 `set_state` / `get_state::<T>()` 调用契约。
pub(crate) trait PluginSlotState: Sized {
    fn into_slot_state(self) -> SlotState;
    fn ref_from_slot_state(slot: &SlotState) -> Option<&Self>;
    fn mut_from_slot_state(slot: &mut SlotState) -> Option<&mut Self>;
    fn take_from_slot_state(slot: SlotState) -> Option<Self>;
}

macro_rules! impl_inline_slot_state {
    ($($ty:ty => $variant:ident),+ $(,)?) => {
        $(
            impl PluginSlotState for $ty {
                #[inline]
                fn into_slot_state(self) -> SlotState {
                    SlotState::$variant(self)
                }

                #[inline]
                fn ref_from_slot_state(slot: &SlotState) -> Option<&Self> {
                    if let SlotState::$variant(v) = slot {
                        Some(v)
                    } else {
                        None
                    }
                }

                #[inline]
                fn mut_from_slot_state(slot: &mut SlotState) -> Option<&mut Self> {
                    if let SlotState::$variant(v) = slot {
                        Some(v)
                    } else {
                        None
                    }
                }

                #[inline]
                fn take_from_slot_state(slot: SlotState) -> Option<Self> {
                    if let SlotState::$variant(v) = slot {
                        Some(v)
                    } else {
                        None
                    }
                }
            }
        )+
    };
}

macro_rules! impl_boxed_slot_state {
    ($($ty:ty => $variant:ident),+ $(,)?) => {
        $(
            impl PluginSlotState for $ty {
                #[inline]
                fn into_slot_state(self) -> SlotState {
                    SlotState::$variant(Box::new(self))
                }

                #[inline]
                fn ref_from_slot_state(slot: &SlotState) -> Option<&Self> {
                    if let SlotState::$variant(v) = slot {
                        Some(v.as_ref())
                    } else {
                        None
                    }
                }

                #[inline]
                fn mut_from_slot_state(slot: &mut SlotState) -> Option<&mut Self> {
                    if let SlotState::$variant(v) = slot {
                        Some(v.as_mut())
                    } else {
                        None
                    }
                }

                #[inline]
                fn take_from_slot_state(slot: SlotState) -> Option<Self> {
                    if let SlotState::$variant(v) = slot {
                        Some(*v)
                    } else {
                        None
                    }
                }
            }
        )+
    };
}

impl_inline_slot_state!(
    AdaptiveConcurrencyGuard => AdaptiveConcurrency,
    BodySizeState => BodySize,
    BreakerProbeState => BreakerProbe,
    ConcurrencyGuard => Concurrency,
    DebugState => DebugHeaders,
    RequestDecompressState => RequestDecompression,
    RequestTransformState => RequestTransform,
    ValidatorState => RequestValidator,
    TrafficRoutingState => TrafficRouting,
    WafBodyState => WafBody,
);

impl_boxed_slot_state!(
    BodyDigestState => ApiSignatureBody,
    PendingCacheState => ResponseCache,
    ResponseTransformState => ResponseTransform,
    MirrorPendingState => TrafficMirror,
);

/// gRPC 响应状态扩展状态（显式强类型字段存放于 [`PluginCtx::grpc_status`]）。
#[derive(Debug, Clone)]
pub struct GrpcStatusState {
    pub status: u32,
    pub message: Option<String>,
}

/// 插件执行上下文，在 Pingora 代理生命周期各插件钩子间传递最小必要的请求级状态。
///
/// 通过将 `PluginCtx` 与网关引擎私有上下文 `ProxyCtx` 彻底隔离，消除插件层对路由树和
/// 服务发现的反向依赖；同时采用编译期槽位索引 `slot_states` 替代 `TypeId` 哈希表，
/// 彻底杜绝全局插件与路由插件挂载同类插件时互踩状态的高危缺陷并消灭每请求 `HashMap` 分配。
/// 客户端 IP 的轻量 Display 包装器，避免访问日志为每个请求分配临时 String。
pub struct ClientIpDisplay<'a> {
    parsed: Option<IpAddr>,
    raw: Option<&'a str>,
}

impl std::fmt::Display for ClientIpDisplay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(ip) = self.parsed {
            write!(f, "{ip}")
        } else {
            f.write_str(self.raw.unwrap_or("-"))
        }
    }
}

#[derive(Default)]
pub struct PluginCtx {
    /// 当前命中路由 ID（由引擎在匹配完成后写入预构建 `Arc<str>`，热路径零堆分配）
    pub route_id: Option<Arc<str>>,
    /// 预编译的逗号分隔插件名称列表（供 `DebugHeaders` 等只读内省插件零分配使用）
    pub plugin_names_header: Option<Arc<str>>,
    /// 最终挑选出的物理服务后端实例
    pub target_instance: Option<Arc<ServiceInstance>>,
    /// 请求进入时间，在 `early_request_filter` 记录
    pub request_start: Option<Instant>,
    /// 请求体已全部读取、即将发往上游的时刻
    pub upstream_start: Option<Instant>,
    /// 上游响应状态码，在 `response_filter` 捕获
    pub upstream_status: Option<u16>,
    /// 是否已被插件短路
    pub short_circuited: bool,
    /// 全局唯一请求 ID（若已由客户端携带或生成）
    request_id: Option<String>,
    /// 客户端真实 IP 地址（栈上 `IpAddr` 零堆分配存储）
    client_ip_addr: Option<IpAddr>,
    /// 非标准 IP 格式的 `X-Forwarded-For` 回落原始文本
    client_ip_raw: Option<String>,
    /// 实际发往上游后端的 URI
    pub upstream_uri: Option<String>,
    /// 触发短路的插件名称（静态切片，零堆分配）
    pub short_circuit_plugin: Option<&'static str>,
    /// 触发短路的具体原因
    pub short_circuit_reason: Option<Cow<'static, str>>,
    /// 响应体是否在中途中断/截断
    pub response_body_truncated: bool,
    /// 发往上游前是否需要移除 `Content-Length`（由 `RequestTransform` / `RequestDecompression` 标记，
    /// 延迟到 `upstream_request_filter` 改写上游头，避免破坏 Pingora 下游 `BodyReader` 长度解析）
    pub strip_upstream_content_length: bool,
    /// 发往上游前是否需要移除 `Content-Encoding`（由 `RequestDecompression` 解压后标记）
    pub strip_upstream_content_encoding: bool,
    /// 是否为 WebSocket 请求
    pub is_websocket: bool,
    /// 是否为长连接请求（如 SSE）
    pub is_long_connection: bool,
    /// WS 连接是否已计入活跃指标
    pub has_incremented_ws_active: bool,
    /// gRPC 响应状态
    pub grpc_status: Option<GrpcStatusState>,
    /// 插件请求头阶段声明的上游读超时上限（如 `GrpcGovernance` 解析出的 `grpc-timeout`）
    pub upstream_read_timeout: Option<Duration>,
    /// 路由内置 URI 改写前的原始路径
    pub original_path: Option<String>,
    /// query 凭证剥离前的原始 query 串
    pub original_query: Option<String>,
    /// 请求是否携带身份认证凭据
    pub has_auth_credentials: bool,
    /// 当前正在执行钩子的插件在流水线中的编译期槽位索引
    current_slot: usize,
    /// 按插件实例槽位隔离的请求级私有状态（O(1) 存取，强类型枚举内联小对象并按需 Box 大状态）
    slot_states: Vec<Option<SlotState>>,
    /// 请求体共享已解析 JSON DOM 缓存（由先序校验/解析插件写入，后序转换插件零重复解析直接复用）
    cached_request_json: Option<(Bytes, serde_json::Value)>,
    /// 请求体缓冲容量提示（来自请求头预检 `Content-Length`）
    shared_body_capacity_hint: usize,
    /// 请求级共享完整 Body 缓冲器，避免多全量体插件重复缓冲与重复计费配额
    shared_request_body: Option<SharedRequestBody>,
}

impl PluginCtx {
    /// 记录请求体预检阶段观测到的 `Content-Length` 容量提示，供共享缓冲器按需一次性预分配。
    #[inline]
    pub fn hint_request_body_capacity(&mut self, hint: usize) {
        if hint > self.shared_body_capacity_hint {
            self.shared_body_capacity_hint = hint;
        }
    }

    /// 驱动请求级共享完整 Body 收集器；跨插件复用同一份底层缓冲与全局内存配额。
    pub fn drive_shared_request_body(
        &mut self,
        plugin_name: &str,
        max_size: usize,
        budget: BodyMemoryBudget,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) -> BodyCollectStep {
        let hint = self.shared_body_capacity_hint;
        let shared = self
            .shared_request_body
            .get_or_insert_with(|| SharedRequestBody::new(max_size, budget, hint));
        shared.drive_or_reject(plugin_name, max_size, body, end_of_stream)
    }

    /// 缓存当前请求体对应的已解析 JSON DOM，供同一请求后续插件免重复反序列化直接复用。
    ///
    /// 通过同时持有原始 `Bytes` 句柄保证底层内存指针在请求期间不被Allocator复用；
    /// 后续插件只需 O(1) 比对指针与长度即可确认 `*body` 未被上游其他插件篡改。
    #[inline]
    pub fn set_cached_request_json(&mut self, raw: Bytes, value: serde_json::Value) {
        self.cached_request_json = Some((raw, value));
    }

    /// 若缓存命中且原始字节切片未发生变化，则取出请求体 JSON DOM 所有权，避免后续原地修改前整树克隆。
    #[inline]
    pub fn take_cached_request_json_if_matches(
        &mut self,
        body: &Bytes,
    ) -> Option<serde_json::Value> {
        let (cached_bytes, _) = self.cached_request_json.as_ref()?;
        if cached_bytes.as_ptr() == body.as_ptr() && cached_bytes.len() == body.len() {
            self.cached_request_json.take().map(|(_, val)| val)
        } else {
            None
        }
    }
    /// 切换当前活跃的插件槽位索引（由核心引擎在调用插件钩子前设置）。
    #[inline]
    pub fn set_active_slot(&mut self, slot: usize) {
        self.current_slot = slot;
    }

    /// 存入当前插件槽位对应的扩展状态（按槽位隔离，全局与路由同类插件互不覆盖）。
    pub(crate) fn set_state<T: PluginSlotState>(&mut self, state: T) {
        if self.slot_states.len() <= self.current_slot {
            self.slot_states.resize_with(self.current_slot + 1, || None);
        }
        self.slot_states[self.current_slot] = Some(state.into_slot_state());
    }

    /// 获取当前插件槽位扩展状态的不可变引用。
    pub(crate) fn get_state<T: PluginSlotState>(&self) -> Option<&T> {
        self.slot_states
            .get(self.current_slot)
            .and_then(|opt| opt.as_ref())
            .and_then(T::ref_from_slot_state)
    }

    /// 获取当前插件槽位扩展状态的可变引用。
    pub(crate) fn get_state_mut<T: PluginSlotState>(&mut self) -> Option<&mut T> {
        self.slot_states
            .get_mut(self.current_slot)
            .and_then(|opt| opt.as_mut())
            .and_then(T::mut_from_slot_state)
    }

    /// 取出并移除当前插件槽位的扩展状态。
    pub(crate) fn take_state<T: PluginSlotState>(&mut self) -> Option<T> {
        let slot = self.slot_states.get_mut(self.current_slot)?;
        let entry = slot.take()?;
        T::take_from_slot_state(entry)
    }

    /// 检查当前插件槽位是否存在指定类型的扩展状态。
    pub(crate) fn has_state<T: PluginSlotState>(&self) -> bool {
        self.get_state::<T>().is_some()
    }

    /// 设置全链路请求 ID。
    #[inline]
    pub fn set_request_id(&mut self, id: String) {
        self.request_id = Some(id);
    }

    /// 获取全链路请求 ID，若尚未生成则惰性生成 UUID v4。
    pub fn ensure_request_id(&mut self) -> &str {
        self.request_id
            .get_or_insert_with(|| uuid::Uuid::new_v4().to_string())
            .as_str()
    }

    /// 只读获取当前请求 ID（若尚未生成则返回 `"-"`）。
    #[inline]
    pub fn request_id_str(&self) -> &str {
        self.request_id.as_deref().unwrap_or("-")
    }

    /// 记录解析后的标准客户端 IP 地址（零堆分配）。
    #[inline]
    pub fn set_client_ip_addr(&mut self, ip: IpAddr) {
        self.client_ip_addr = Some(ip);
    }

    /// 记录非标准 IP 文本形式的客户端地址回落值。
    #[inline]
    pub fn set_client_ip_raw(&mut self, raw: String) {
        self.client_ip_raw = Some(raw);
    }

    /// 返回零分配的客户端 IP Display 包装器，供访问日志直接写入格式化器。
    pub fn client_ip_display(&self) -> ClientIpDisplay<'_> {
        ClientIpDisplay {
            parsed: self.client_ip_addr,
            raw: self.client_ip_raw.as_deref(),
        }
    }

    /// 按需格式化客户端 IP 字符串。
    pub fn client_ip_str(&self) -> Cow<'_, str> {
        if let Some(ip) = self.client_ip_addr {
            Cow::Owned(ip.to_string())
        } else if let Some(raw) = &self.client_ip_raw {
            Cow::Borrowed(raw.as_str())
        } else {
            Cow::Borrowed("-")
        }
    }

    /// 零堆分配获取客户端 IP 原始字节序列（用于一致性哈希算子）。
    pub fn client_ip_hash_bytes<'a>(&'a self, buf: &'a mut [u8; 16]) -> Option<&'a [u8]> {
        match self.client_ip_addr {
            Some(IpAddr::V4(v4)) => {
                let octets = v4.octets();
                buf[..4].copy_from_slice(&octets);
                Some(&buf[..4])
            }
            Some(IpAddr::V6(v6)) => {
                *buf = v6.octets();
                Some(buf)
            }
            None => self.client_ip_raw.as_deref().map(str::as_bytes),
        }
    }

    /// 返回当前请求的路由 ID，未匹配路由时返回 `"unmatched"`。
    #[inline]
    pub fn route_id(&self) -> &str {
        self.route_id.as_deref().unwrap_or("unmatched")
    }

    /// 统一标记当前请求已被网关或插件短路拦截。
    pub fn mark_short_circuit(
        &mut self,
        status: u16,
        plugin: Option<&'static str>,
        reason: Option<Cow<'static, str>>,
    ) {
        self.short_circuited = true;
        self.upstream_status = Some(status);
        self.short_circuit_plugin = plugin;
        self.short_circuit_reason = reason;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::body_collector::BodyBufferCollector;

    #[test]
    fn test_mark_short_circuit_sets_all_fields() {
        let mut ctx = PluginCtx::default();
        ctx.mark_short_circuit(
            413,
            Some("BodySizeLimit"),
            Some(Cow::Borrowed("请求体超限")),
        );
        assert!(ctx.short_circuited);
        assert_eq!(ctx.upstream_status, Some(413));
        assert_eq!(ctx.short_circuit_plugin, Some("BodySizeLimit"));
        assert_eq!(ctx.short_circuit_reason.as_deref(), Some("请求体超限"));
    }

    #[test]
    fn test_slot_state_size_remains_compact() {
        assert!(
            std::mem::size_of::<SlotState>() <= 56,
            "SlotState 体积应保持紧凑（大状态必须 Box 包装），实际为 {} 字节",
            std::mem::size_of::<SlotState>()
        );
    }

    #[test]
    fn test_slot_state_isolation_prevents_same_type_overwrite() {
        let mut ctx = PluginCtx::default();
        ctx.set_active_slot(0);
        ctx.set_state(TrafficRoutingState {
            active_tag: "global".to_string(),
        });

        ctx.set_active_slot(1);
        assert!(
            ctx.get_state::<TrafficRoutingState>().is_none(),
            "不同槽位的同类插件状态必须完全隔离"
        );
        ctx.set_state(TrafficRoutingState {
            active_tag: "route".to_string(),
        });

        ctx.set_active_slot(0);
        assert_eq!(
            ctx.get_state::<TrafficRoutingState>()
                .map(|s| s.active_tag.as_str()),
            Some("global")
        );
        ctx.set_active_slot(1);
        assert_eq!(
            ctx.get_state::<TrafficRoutingState>()
                .map(|s| s.active_tag.as_str()),
            Some("route")
        );
    }

    #[test]
    fn test_inline_and_boxed_slot_lifecycle_no_leak_or_double_drop() {
        let budget = BodyMemoryBudget::new(64 * 1024);

        {
            let mut ctx = PluginCtx::default();
            ctx.set_active_slot(0);
            ctx.set_state(BodySizeState::default());
            assert_eq!(
                ctx.get_state::<BodySizeState>(),
                Some(&BodySizeState::default())
            );
            // 跨类型读取不得命中
            assert!(ctx.get_state::<TrafficRoutingState>().is_none());

            // 盒装大状态写入、覆盖、take 与析构后，全局预算必须精准归零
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
            "上下文析构后所有盒装与内联槽位状态均应精准释放"
        );
    }
}
