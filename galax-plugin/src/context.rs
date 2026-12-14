use crate::body_collector::{BodyCollectStep, SharedRequestBody};
use crate::runtime::BodyMemoryBudget;
use bytes::Bytes;
use galax_model::ServiceInstance;
use std::any::{Any, TypeId};
use std::borrow::Cow;
use std::mem::{ManuallyDrop, MaybeUninit};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 内联槽位状态缓冲字节上限（32 字节），覆盖指针、计数、时间窗探针等高频小型插件状态。
const INLINE_SLOT_BYTES: usize = 32;

/// 槽位隔离的任意类型存储容器：满足大小与对齐要求的对象直接内联，超限对象退化为 `Box`。
///
/// # 设计原理（Why）
/// 高并发热路径上有状态插件（如 `BodySizeState`、`BreakerProbeState`、`ConcurrencyGuard`、
/// `AdaptiveConcurrencyGuard`）原本每请求都会触发一次 `Box::new` 小对象堆分配。
/// 本容器将 32 字节内且对齐不超过 `u64` 的状态直接内联在 `slot_states` 数组元素内，
/// 彻底消灭每请求小块堆分配；仅超过上限或特殊对齐的状态才会走堆分配回落分支。
///
/// # 代价与局限
/// 每个枚举槽位体积约 48 字节，因此空上下文仅持有一个空 `Vec`（延迟到首个有状态插件调用才增长）。
enum SlotEntry {
    Inline(InlineSlotValue),
    Boxed(Box<dyn Any + Send + Sync>),
}

struct InlineSlotValue {
    type_id: TypeId,
    data: [MaybeUninit<u64>; INLINE_SLOT_BYTES / std::mem::size_of::<u64>()],
    drop_fn: unsafe fn(*mut u8),
}

unsafe fn drop_inline_typed<T>(ptr: *mut u8) {
    // SAFETY: `InlineSlotValue::new` 仅在对齐与大小均合法时通过 `ptr::write` 写入有效 `T`，
    // 且 `drop_in_place` 在生命周期内最多调用一次（`into_inner` 会通过 `ManuallyDrop` 跳过析构）。
    unsafe {
        std::ptr::drop_in_place(ptr.cast::<T>());
    }
}

impl InlineSlotValue {
    #[inline]
    fn fits<T>() -> bool {
        std::mem::size_of::<T>() <= INLINE_SLOT_BYTES
            && std::mem::align_of::<T>() <= std::mem::align_of::<u64>()
    }

    #[inline]
    fn new<T: Any + Send + Sync>(value: T) -> Self {
        let mut data =
            [MaybeUninit::<u64>::uninit(); INLINE_SLOT_BYTES / std::mem::size_of::<u64>()];
        // SAFETY: 调用方已校验 `fits::<T>()`，`data` 具有足够字节长度且满足 8 字节对齐。
        unsafe {
            std::ptr::write(data.as_mut_ptr().cast::<T>(), value);
        }
        Self {
            type_id: TypeId::of::<T>(),
            data,
            drop_fn: drop_inline_typed::<T>,
        }
    }

    #[inline]
    fn downcast_ref<T: Any>(&self) -> Option<&T> {
        if self.type_id != TypeId::of::<T>() {
            return None;
        }
        // SAFETY: `type_id` 精确匹配 `T`，且 `data` 在本对象析构前始终持有已初始化的 `T`。
        Some(unsafe { &*self.data.as_ptr().cast::<T>() })
    }

    #[inline]
    fn downcast_mut<T: Any>(&mut self) -> Option<&mut T> {
        if self.type_id != TypeId::of::<T>() {
            return None;
        }
        // SAFETY: `type_id` 精确匹配 `T`，且可变借用保证独占访问。
        Some(unsafe { &mut *self.data.as_mut_ptr().cast::<T>() })
    }

    #[inline]
    fn into_inner<T: Any>(self) -> Option<T> {
        if self.type_id != TypeId::of::<T>() {
            return None;
        }
        let md = ManuallyDrop::new(self);
        // SAFETY: 通过 `ManuallyDrop` 禁止原容器再次调用 `drop_fn`，由返回的 `T` 接管所有权。
        Some(unsafe { std::ptr::read(md.data.as_ptr().cast::<T>()) })
    }
}

impl Drop for InlineSlotValue {
    fn drop(&mut self) {
        // SAFETY: 仅当未通过 `into_inner` 转移所有权时触发，按原始类型就地析构一次。
        unsafe {
            (self.drop_fn)(self.data.as_mut_ptr().cast::<u8>());
        }
    }
}

impl SlotEntry {
    #[inline]
    fn new<T: Any + Send + Sync>(value: T) -> Self {
        if InlineSlotValue::fits::<T>() {
            Self::Inline(InlineSlotValue::new(value))
        } else {
            Self::Boxed(Box::new(value))
        }
    }

    #[inline]
    fn downcast_ref<T: Any + Send + Sync>(&self) -> Option<&T> {
        match self {
            Self::Inline(v) => v.downcast_ref::<T>(),
            Self::Boxed(b) => b.downcast_ref::<T>(),
        }
    }

    #[inline]
    fn downcast_mut<T: Any + Send + Sync>(&mut self) -> Option<&mut T> {
        match self {
            Self::Inline(v) => v.downcast_mut::<T>(),
            Self::Boxed(b) => b.downcast_mut::<T>(),
        }
    }

    #[inline]
    fn into_inner<T: Any + Send + Sync>(self) -> Option<T> {
        match self {
            Self::Inline(v) => v.into_inner::<T>(),
            Self::Boxed(b) => b.downcast::<T>().ok().map(|v| *v),
        }
    }
}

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
    /// 按插件实例槽位隔离的请求级私有状态（O(1) 存取，小对象内联存储消除每请求 Box 分配）
    slot_states: Vec<Option<SlotEntry>>,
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
    pub fn set_state<T: Any + Send + Sync>(&mut self, state: T) {
        if self.slot_states.len() <= self.current_slot {
            self.slot_states.resize_with(self.current_slot + 1, || None);
        }
        self.slot_states[self.current_slot] = Some(SlotEntry::new(state));
    }

    /// 获取当前插件槽位扩展状态的不可变引用。
    pub fn get_state<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.slot_states
            .get(self.current_slot)
            .and_then(|opt| opt.as_ref())
            .and_then(|entry| entry.downcast_ref::<T>())
    }

    /// 获取当前插件槽位扩展状态的可变引用。
    pub fn get_state_mut<T: Any + Send + Sync>(&mut self) -> Option<&mut T> {
        self.slot_states
            .get_mut(self.current_slot)
            .and_then(|opt| opt.as_mut())
            .and_then(|entry| entry.downcast_mut::<T>())
    }

    /// 取出并移除当前插件槽位的扩展状态。
    pub fn take_state<T: Any + Send + Sync>(&mut self) -> Option<T> {
        let slot = self.slot_states.get_mut(self.current_slot)?;
        let entry = slot.take()?;
        entry.into_inner::<T>()
    }

    /// 检查当前插件槽位是否存在指定类型的扩展状态。
    pub fn has_state<T: Any + Send + Sync>(&self) -> bool {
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
    use std::sync::atomic::{AtomicUsize, Ordering};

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
    fn test_slot_state_isolation_prevents_same_type_overwrite() {
        #[derive(Debug, PartialEq)]
        struct GuardState(&'static str);

        let mut ctx = PluginCtx::default();
        ctx.set_active_slot(0);
        ctx.set_state(GuardState("global"));

        ctx.set_active_slot(1);
        assert!(
            ctx.get_state::<GuardState>().is_none(),
            "不同槽位的同类插件状态必须完全隔离"
        );
        ctx.set_state(GuardState("route"));

        ctx.set_active_slot(0);
        assert_eq!(ctx.get_state::<GuardState>(), Some(&GuardState("global")));
        ctx.set_active_slot(1);
        assert_eq!(ctx.get_state::<GuardState>(), Some(&GuardState("route")));
    }

    #[test]
    fn test_inline_and_boxed_slot_lifecycle_no_leak_or_double_drop() {
        struct StaticDropCounter(&'static AtomicUsize);
        impl Drop for StaticDropCounter {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        struct LargeDropCounter([u8; 64], &'static AtomicUsize);
        impl Drop for LargeDropCounter {
            fn drop(&mut self) {
                let _ = self.0[0];
                self.1.fetch_add(1, Ordering::Relaxed);
            }
        }
        #[repr(align(16))]
        struct Aligned16(&'static AtomicUsize);
        impl Drop for Aligned16 {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        static DROPS: AtomicUsize = AtomicUsize::new(0);
        let before = DROPS.load(Ordering::Relaxed);

        {
            let mut ctx = PluginCtx::default();
            ctx.set_active_slot(0);
            ctx.set_state(StaticDropCounter(&DROPS));
            ctx.set_state(StaticDropCounter(&DROPS));
            assert_eq!(DROPS.load(Ordering::Relaxed) - before, 1);

            let taken = ctx.take_state::<StaticDropCounter>();
            assert!(taken.is_some());
            assert_eq!(DROPS.load(Ordering::Relaxed) - before, 1);
            drop(taken);
            assert_eq!(DROPS.load(Ordering::Relaxed) - before, 2);

            ctx.set_state(StaticDropCounter(&DROPS));
            ctx.set_active_slot(1);
            ctx.set_state(LargeDropCounter([1u8; 64], &DROPS));
            assert!(ctx.get_state::<LargeDropCounter>().is_some());
            ctx.set_active_slot(2);
            ctx.set_state(Aligned16(&DROPS));
            assert!(ctx.get_state::<Aligned16>().is_some());
        }

        assert_eq!(
            DROPS.load(Ordering::Relaxed) - before,
            5,
            "内联、覆盖、take 与 Box 回落对象都必须准确析构一次"
        );
    }
}
