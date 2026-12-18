use crate::body_collector::{BodyCollectStep, SharedRequestBody};
use crate::runtime::BodyMemoryBudget;
use bytes::Bytes;
use galax_model::ServiceInstance;
use std::any::{Any, TypeId};
use std::borrow::Cow;
use std::cell::RefCell;
use std::mem::MaybeUninit;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// gRPC 响应状态扩展状态（显式强类型字段存放于冷路径扩展 [`ColdPluginExt::grpc_status`]）。
#[derive(Debug, Clone)]
pub struct GrpcStatusState {
    /// gRPC 状态码
    pub(crate) status: u32,
    /// gRPC 状态描述（可选）
    pub(crate) message: Option<String>,
}

impl GrpcStatusState {
    /// 返回 gRPC 状态码。
    #[inline]
    pub fn status(&self) -> u32 {
        self.status
    }

    /// 返回 gRPC 状态描述。
    #[inline]
    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }
}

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

/// 请求标识、连接属性与认证标记（仅 `PluginCtx` 内部持有，通过公开访问方法读写）。
#[derive(Default)]
struct RequestMeta {
    /// 当前命中路由 ID（由引擎在匹配完成后写入预构建 `Arc<str>`，热路径零堆分配）
    route_id: Option<Arc<str>>,
    /// 预编译的逗号分隔插件名称列表（供 `DebugHeaders` 等只读内省插件零分配使用）
    plugin_names_header: Option<Arc<str>>,
    /// 请求进入时间，在 `early_request_filter` 记录
    request_start: Option<Instant>,
    /// 全局唯一请求 ID（若已由客户端携带或生成）
    request_id: Option<String>,
    /// 客户端真实 IP 地址（栈上 `IpAddr` 零堆分配存储，含非受信任 XFF 回落仅用于日志展示）
    client_ip_addr: Option<IpAddr>,
    /// TCP 直连对端 IP（仅在 `early_request_filter` 由 `session.client_addr()` 写入，不可被代理头伪造，
    /// 供安全/限流插件直接复用，避免每插件重复触发 `getpeername` 系统调用）
    direct_client_ip: Option<IpAddr>,
    /// 请求是否携带身份认证凭据
    has_auth_credentials: bool,
    /// 请求是否携带非标准认证凭据（如 API Key、签名、自定义 JWT 头或已被前置插件剥离的凭据），
    /// 供 `ResponseCache` 执行 Fail-Closed 认证隔离，避免跨用户共享缓存。
    has_custom_auth_credentials: bool,
    /// 是否为 WebSocket 请求
    is_websocket: bool,
}

/// 上游选点、代理响应与超时控制状态。
#[derive(Default)]
struct UpstreamMeta {
    /// 最终挑选出的物理服务后端实例
    target_instance: Option<Arc<ServiceInstance>>,
    /// 请求体已全部读取、即将发往上游的时刻
    upstream_start: Option<Instant>,
    /// 上游响应状态码，在 `response_filter` 捕获
    upstream_status: Option<u16>,
    /// 插件请求头阶段声明的上游读超时上限（如 `GrpcGovernance` 解析出的 `grpc-timeout`）
    upstream_read_timeout: Option<Duration>,
}

/// 插件上下文冷路径扩展状态（仅在启用 Body 缓冲、JSON 缓存、路径改写快照、gRPC 或非标准 IP 时按需堆分配）。
///
/// # 设计原理（Why）
/// 绝大多数纯代理/鉴权/限流请求不会触发全量请求体缓冲、JSON DOM 缓存、gRPC 状态或原始路径快照；
/// 将这些冷路径字段收敛到 `Option<Box<ColdPluginExt>>`（仅占 8 字节），可将热路径 `PluginCtx`
/// 体积由 ~560 字节压缩至 <= 256 字节，显著降低每请求清零初始化与 CPU 缓存行占用。
#[derive(Default)]
struct ColdPluginExt {
    /// 非标准 IP 格式的 `X-Forwarded-For` 回落原始文本
    client_ip_raw: Option<String>,
    /// 路由内置 URI 改写前的原始路径
    original_path: Option<String>,
    /// query 凭证剥离前的原始 query 串
    original_query: Option<String>,
    /// gRPC 响应状态
    grpc_status: Option<GrpcStatusState>,
    /// 请求体共享已解析 JSON DOM 缓存（由先序校验/解析插件写入，后序转换插件零重复解析直接复用）
    cached_request_json: Option<(Bytes, serde_json::Value)>,
    /// 请求体缓冲容量提示（来自请求头预检 `Content-Length`）
    shared_body_capacity_hint: usize,
    /// 请求级共享完整 Body 缓冲器，避免多全量体插件重复缓冲与重复计费配额
    shared_request_body: Option<SharedRequestBody>,
}

/// 请求处理结果、短路信息与上游头改写标记。
#[derive(Default)]
struct OutcomeMeta {
    /// 是否已被插件短路
    short_circuited: bool,
    /// 触发短路的插件名称（静态切片，零堆分配）
    short_circuit_plugin: Option<&'static str>,
    /// 触发短路的具体原因
    short_circuit_reason: Option<Cow<'static, str>>,
    /// 响应体是否在中途中断/截断
    response_body_truncated: bool,
    /// 发往上游前是否需要移除 `Content-Length`（由 `RequestTransform` / `RequestDecompression` 标记，
    /// 延迟到 `upstream_request_filter` 改写上游头，避免破坏 Pingora 下游 `BodyReader` 长度解析）
    strip_upstream_content_length: bool,
    /// 发往上游前是否需要移除 `Content-Encoding`（由 `RequestDecompression` 解压后标记）
    strip_upstream_content_encoding: bool,
}

/// 插件执行上下文，在 Pingora 代理生命周期各插件钩子间传递最小必要的请求级状态。
///
/// 通过将 `PluginCtx` 与网关引擎私有上下文 `ProxyCtx` 彻底隔离，消除插件层对路由树和
/// 服务发现的反向依赖；同时采用编译期槽位索引 `slot_states` 替代每请求 `HashMap` 分配，
/// 彻底杜绝全局插件与路由插件挂载同类插件时互踩状态的高危缺陷。槽位内容采用类型擦除
/// `Box<dyn Any + Send + Sync>` 存储，使插件框架不再反向引用任何内置插件实现类型。
///
/// 内部字段按热/冷路径分离：热路径核心字段内联存储，Body 缓冲/JSON 缓存/gRPC 等冷路径字段
/// 延迟装入 `cold: Option<Box<ColdPluginExt>>`。有状态插件状态按槽位统一装箱为类型擦除
/// `Box<dyn Any + Send + Sync>`，单次堆分配换取插件框架与内置插件实现彻底解耦
/// （新增有状态插件无需修改框架代码）。
///
/// `slot_states` 底层缓冲通过线程本地有界池跨请求复用（见 [`SLOT_STATE_POOL_BUDGET`]），
/// 避免高并发下有状态插件请求反复触发 `Vec` 扩容分配，同时保持 `PluginCtx` 本身体积不变；
/// 该缓冲池仅复用外层 `Vec` 容量，不复用状态对象自身的装箱。
#[derive(Default)]
pub struct PluginCtx {
    /// 请求标识、连接属性与认证标记
    request: RequestMeta,
    /// 上游选点、响应状态与超时信息
    upstream: UpstreamMeta,
    /// 短路、截断与上游头改写等结果状态
    outcome: OutcomeMeta,
    /// 当前正在执行钩子的插件在流水线中的编译期槽位索引；未由执行器设置时为 `None`
    current_slot: Option<usize>,
    /// 按插件实例槽位隔离的请求级私有状态（O(1) 存取，按槽位类型擦除装箱存储）
    slot_states: SlotStateBuffer,
    /// 冷路径按需扩展状态（零初始化堆分配）
    cold: Option<Box<ColdPluginExt>>,
}

/// 每线程复用的槽位状态缓冲总容量预算（槽位个数）。
const SLOT_STATE_POOL_BUDGET: usize = 512;
/// 每线程最多缓存的槽位状态缓冲数量。
const SLOT_STATE_POOL_MAX_BUFFERS: usize = 32;

/// 内联状态槽位可容纳的最大字节数。
const INLINE_SLOT_STATE_CAPACITY: usize = 32;
/// 内联状态槽位最大对齐（与内联存储 `#[repr(C, align(8))]` 保持一致）。
const INLINE_SLOT_STATE_ALIGN: usize = 8;

/// 对齐的栈内联存储容器，避免小状态对象每请求堆分配。
#[repr(C, align(8))]
struct InlineSlotStorage {
    bytes: MaybeUninit<[u8; INLINE_SLOT_STATE_CAPACITY]>,
}

impl InlineSlotStorage {
    fn uninit() -> Self {
        Self {
            bytes: MaybeUninit::uninit(),
        }
    }

    #[inline]
    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.bytes.as_mut_ptr().cast::<u8>()
    }

    #[inline]
    fn as_ptr(&self) -> *const u8 {
        self.bytes.as_ptr().cast::<u8>()
    }
}

/// 内联存放的小型状态对象，析构时按保存的函数指针原位调用 `drop_in_place`。
struct InlineSlotState {
    type_id: TypeId,
    drop_fn: Option<unsafe fn(*mut u8)>,
    storage: InlineSlotStorage,
}

impl Drop for InlineSlotState {
    fn drop(&mut self) {
        if let Some(drop_fn) = self.drop_fn.take() {
            // SAFETY: storage 仅在该槽位类型匹配时写入有效 T，且仅在 Drop 或
            // take 成功读走（此时将 drop_fn 置 None）之外调用一次；指针按 T 对齐。
            unsafe { drop_fn(self.storage.as_mut_ptr()) }
        }
    }
}

/// 类型擦除调用 `T::drop_in_place` 的辅助函数。
///
/// # Safety
/// `ptr` 必须指向已初始化且对齐的 `T`，调用后该内存视为未初始化。
unsafe fn drop_inline_state<T>(ptr: *mut u8) {
    // SAFETY: 调用方契约保证指针有效且对齐。
    unsafe { ptr.cast::<T>().drop_in_place() }
}

/// 类型擦除的插件状态槽位载荷：小尺寸状态内联存储（零堆分配），大尺寸状态退化为
/// `Box<dyn Any + Send + Sync>`。插件框架仍不依赖任何具体插件状态类型。
enum BoxedSlotState {
    Inline(InlineSlotState),
    Heap(Box<dyn Any + Send + Sync>),
}

impl BoxedSlotState {
    #[inline]
    fn new<T: Any + Send + Sync>(state: T) -> Self {
        if std::mem::size_of::<T>() <= INLINE_SLOT_STATE_CAPACITY
            && std::mem::align_of::<T>() <= INLINE_SLOT_STATE_ALIGN
        {
            let mut storage = InlineSlotStorage::uninit();
            // SAFETY: T 尺寸与对齐均不超过内联存储容量，写入唯一一次并由
            // InlineSlotState::drop 或 take 成功时回收。
            unsafe { std::ptr::write(storage.as_mut_ptr().cast::<T>(), state) };
            Self::Inline(InlineSlotState {
                type_id: TypeId::of::<T>(),
                drop_fn: Some(drop_inline_state::<T>),
                storage,
            })
        } else {
            Self::Heap(Box::new(state))
        }
    }

    #[inline]
    fn downcast_ref<T: Any>(&self) -> Option<&T> {
        match self {
            Self::Inline(inline) if inline.type_id == TypeId::of::<T>() => {
                // SAFETY: 类型匹配保证存储内是已初始化的 T，生命周期受 &self 约束。
                Some(unsafe { &*inline.storage.as_ptr().cast::<T>() })
            }
            Self::Inline(_) => None,
            Self::Heap(boxed) => boxed.downcast_ref::<T>(),
        }
    }

    #[inline]
    fn downcast_mut<T: Any>(&mut self) -> Option<&mut T> {
        match self {
            Self::Inline(inline) if inline.type_id == TypeId::of::<T>() => {
                // SAFETY: 类型匹配保证存储内是已初始化的 T，生命周期受 &mut self 约束。
                Some(unsafe { &mut *inline.storage.as_mut_ptr().cast::<T>() })
            }
            Self::Inline(_) => None,
            Self::Heap(boxed) => boxed.downcast_mut::<T>(),
        }
    }

    #[inline]
    fn into_typed<T: Any>(self) -> Option<T> {
        match self {
            Self::Heap(boxed) => boxed.downcast::<T>().ok().map(|boxed| *boxed),
            Self::Inline(mut inline) => {
                if inline.type_id != TypeId::of::<T>() {
                    return None;
                }
                // SAFETY: 类型匹配且存储已初始化；读出所有权后清除 drop_fn 防止重复析构。
                let value = unsafe { std::ptr::read(inline.storage.as_ptr().cast::<T>()) };
                inline.drop_fn = None;
                Some(value)
            }
        }
    }
}

/// 请求级槽位状态缓冲。
type SlotStateBuffer = Vec<Option<BoxedSlotState>>;

/// 线程本地插件槽位状态缓冲池（有界容量，随线程生命周期自动回收）。
#[derive(Default)]
struct SlotStatePool {
    buffers: Vec<SlotStateBuffer>,
    total_capacity: usize,
}

thread_local! {
    static SLOT_STATE_POOL: RefCell<SlotStatePool> = RefCell::new(SlotStatePool::default());
}

/// 从线程本地池取出可复用缓冲；线程析构阶段安全降级为空缓冲。
fn take_slot_state_buffer() -> SlotStateBuffer {
    SLOT_STATE_POOL
        .try_with(|pool| {
            let mut pool = pool.borrow_mut();
            let Some(mut buffer) = pool.buffers.pop() else {
                return Vec::new();
            };
            pool.total_capacity = pool.total_capacity.saturating_sub(buffer.capacity());
            buffer.clear();
            buffer
        })
        .unwrap_or_default()
}

/// 请求上下文析构时将槽位状态缓冲归还线程本地池（超预算直接释放，防止线程占用无限膨胀）。
impl Drop for PluginCtx {
    fn drop(&mut self) {
        let mut buffer = std::mem::take(&mut self.slot_states);
        let capacity = buffer.capacity();
        if capacity == 0 {
            return;
        }
        // 归还缓冲池前必须清空槽位状态，确保插件状态中的 RAII 守卫与内存预算立即释放。
        buffer.clear();
        let _ = SLOT_STATE_POOL.try_with(|pool| {
            let mut pool = pool.borrow_mut();
            if pool.buffers.len() < SLOT_STATE_POOL_MAX_BUFFERS
                && pool.total_capacity.saturating_add(capacity) <= SLOT_STATE_POOL_BUDGET
            {
                pool.total_capacity += capacity;
                pool.buffers.push(buffer);
            }
        });
    }
}

/// 请求元数据只读视图：插件与内核通过该领域接口读取请求标识、连接属性与认证标记。
///
/// # 设计原理（Why）
/// `PluginCtx` 同时服务核心代理生命周期与内置插件；将只读访问按「请求元数据、上游状态、
/// 处理结果」拆分为独立领域 trait，使各调用方仅依赖所需契约，不再面对膨胀的扁平方法
/// 列表；核心元数据统一由 `PluginCtx` 单一持有，避免与 `ProxyCtx` 双写漂移。
pub trait RequestInfo {
    /// 只读获取当前请求 ID（若尚未生成则返回 `"-"`）。
    fn request_id_str(&self) -> &str;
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
    /// 返回 query 凭证剥离前的原始 query 串。
    fn original_query(&self) -> Option<&str>;
    /// 请求是否携带身份认证凭据。
    fn has_auth_credentials(&self) -> bool;
}

/// 上游选点与响应元数据只读视图：目标实例、上游耗时/状态与超时/头改写标记。
pub trait UpstreamInfo {
    /// 返回当前请求选中的目标物理实例。
    fn target_instance(&self) -> Option<&ServiceInstance>;
    /// 返回上游请求起始时刻。
    fn upstream_start(&self) -> Option<Instant>;
    /// 返回上游响应状态码。
    fn upstream_status(&self) -> Option<u16>;
    /// 返回插件请求头阶段声明的上游读超时上限。
    fn upstream_read_timeout(&self) -> Option<Duration>;
    /// 返回 gRPC 响应状态（仅设置时存在）。
    fn grpc_status(&self) -> Option<&GrpcStatusState>;
    /// 发往上游前是否需要移除 `Content-Length`。
    fn strip_upstream_content_length(&self) -> bool;
    /// 发往上游前是否需要移除 `Content-Encoding`。
    fn strip_upstream_content_encoding(&self) -> bool;
}

/// 请求处理结果只读视图：短路拦截与响应体截断状态。
pub trait OutcomeInfo {
    /// 请求是否已被网关或插件短路拦截。
    fn is_short_circuited(&self) -> bool;
    /// 返回触发短路的插件名称（静态切片）。
    fn short_circuit_plugin(&self) -> Option<&'static str>;
    /// 返回触发短路的具体原因。
    fn short_circuit_reason(&self) -> Option<&str>;
    /// 响应体是否已被截断/中断。
    fn is_response_body_truncated(&self) -> bool;
}

impl RequestInfo for PluginCtx {
    #[inline]
    fn request_id_str(&self) -> &str {
        self.request.request_id.as_deref().unwrap_or("-")
    }
    #[inline]
    fn direct_client_ip(&self) -> Option<IpAddr> {
        self.request.direct_client_ip
    }
    fn client_ip_display(&self) -> ClientIpDisplay<'_> {
        ClientIpDisplay {
            parsed: self.request.client_ip_addr,
            raw: self
                .cold
                .as_deref()
                .and_then(|c| c.client_ip_raw.as_deref()),
        }
    }
    fn client_ip_str(&self) -> Cow<'_, str> {
        if let Some(ip) = self.request.client_ip_addr {
            Cow::Owned(ip.to_string())
        } else if let Some(raw) = self
            .cold
            .as_deref()
            .and_then(|c| c.client_ip_raw.as_deref())
        {
            Cow::Borrowed(raw)
        } else {
            Cow::Borrowed("-")
        }
    }
    fn client_ip_hash_bytes<'a>(&'a self, buf: &'a mut [u8; 16]) -> Option<&'a [u8]> {
        match self.request.client_ip_addr {
            Some(IpAddr::V4(v4)) => {
                let octets = v4.octets();
                buf[..4].copy_from_slice(&octets);
                Some(&buf[..4])
            }
            Some(IpAddr::V6(v6)) => {
                *buf = v6.octets();
                Some(buf)
            }
            None => self
                .cold
                .as_deref()
                .and_then(|c| c.client_ip_raw.as_deref())
                .map(str::as_bytes),
        }
    }
    #[inline]
    fn route_id(&self) -> &str {
        self.request.route_id.as_deref().unwrap_or("unmatched")
    }
    #[inline]
    fn plugin_names_header(&self) -> Option<&str> {
        self.request.plugin_names_header.as_deref()
    }
    #[inline]
    fn request_start(&self) -> Option<Instant> {
        self.request.request_start
    }
    #[inline]
    fn is_websocket(&self) -> bool {
        self.request.is_websocket
    }
    #[inline]
    fn original_path(&self) -> Option<&str> {
        self.cold
            .as_deref()
            .and_then(|c| c.original_path.as_deref())
    }
    #[inline]
    fn original_query(&self) -> Option<&str> {
        self.cold
            .as_deref()
            .and_then(|c| c.original_query.as_deref())
    }
    #[inline]
    fn has_auth_credentials(&self) -> bool {
        self.request.has_auth_credentials
    }
}

impl UpstreamInfo for PluginCtx {
    #[inline]
    fn target_instance(&self) -> Option<&ServiceInstance> {
        self.upstream.target_instance.as_deref()
    }
    #[inline]
    fn upstream_start(&self) -> Option<Instant> {
        self.upstream.upstream_start
    }
    #[inline]
    fn upstream_status(&self) -> Option<u16> {
        self.upstream.upstream_status
    }
    #[inline]
    fn upstream_read_timeout(&self) -> Option<Duration> {
        self.upstream.upstream_read_timeout
    }
    #[inline]
    fn grpc_status(&self) -> Option<&GrpcStatusState> {
        self.cold.as_deref().and_then(|c| c.grpc_status.as_ref())
    }
    #[inline]
    fn strip_upstream_content_length(&self) -> bool {
        self.outcome.strip_upstream_content_length
    }
    #[inline]
    fn strip_upstream_content_encoding(&self) -> bool {
        self.outcome.strip_upstream_content_encoding
    }
}

impl OutcomeInfo for PluginCtx {
    #[inline]
    fn is_short_circuited(&self) -> bool {
        self.outcome.short_circuited
    }
    #[inline]
    fn short_circuit_plugin(&self) -> Option<&'static str> {
        self.outcome.short_circuit_plugin
    }
    #[inline]
    fn short_circuit_reason(&self) -> Option<&str> {
        self.outcome.short_circuit_reason.as_deref()
    }
    #[inline]
    fn is_response_body_truncated(&self) -> bool {
        self.outcome.response_body_truncated
    }
}

impl PluginCtx {
    #[inline]
    fn cold_mut(&mut self) -> &mut ColdPluginExt {
        self.cold.get_or_insert_with(Box::default)
    }

    /// 记录请求体预检阶段观测到的 `Content-Length` 容量提示，供共享缓冲器按需一次性预分配。
    #[inline]
    pub(crate) fn hint_request_body_capacity(&mut self, hint: usize) {
        let cold = self.cold_mut();
        if hint > cold.shared_body_capacity_hint {
            cold.shared_body_capacity_hint = hint;
        }
    }

    /// 驱动请求级共享完整 Body 收集器；跨插件复用同一份底层缓冲与全局内存配额。
    pub(crate) fn drive_shared_request_body(
        &mut self,
        plugin_name: &str,
        max_size: usize,
        budget: BodyMemoryBudget,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) -> BodyCollectStep {
        let cold = self.cold_mut();
        let hint = cold.shared_body_capacity_hint;
        let shared = cold
            .shared_request_body
            .get_or_insert_with(|| SharedRequestBody::new(max_size, budget, hint));
        shared.drive_or_reject(plugin_name, max_size, body, end_of_stream)
    }

    /// 缓存当前请求体对应的已解析 JSON DOM，供同一请求后续插件免重复反序列化直接复用。
    ///
    /// 通过同时持有原始 `Bytes` 句柄保证底层内存指针在请求期间不被Allocator复用；
    /// 后续插件只需 O(1) 比对指针与长度即可确认 `*body` 未被上游其他插件篡改。
    #[inline]
    pub(crate) fn set_cached_request_json(&mut self, raw: Bytes, value: serde_json::Value) {
        self.cold_mut().cached_request_json = Some((raw, value));
    }

    /// 若缓存命中且原始字节切片未发生变化，则取出请求体 JSON DOM 所有权，避免后续原地修改前整树克隆。
    #[inline]
    pub(crate) fn take_cached_request_json_if_matches(
        &mut self,
        body: &Bytes,
    ) -> Option<serde_json::Value> {
        let cold = self.cold.as_deref_mut()?;
        let (cached_bytes, _) = cold.cached_request_json.as_ref()?;
        if cached_bytes.as_ptr() == body.as_ptr() && cached_bytes.len() == body.len() {
            cold.cached_request_json.take().map(|(_, val)| val)
        } else {
            None
        }
    }
    /// 创建已绑定活跃槽位的上下文（供执行器或测试初始化使用）。
    pub fn with_active_slot(slot: usize) -> Self {
        let mut ctx = Self::default();
        ctx.current_slot = Some(slot);
        ctx
    }

    /// 切换当前活跃的插件槽位索引（由核心引擎在调用插件钩子前设置）。
    #[inline]
    pub fn set_active_slot(&mut self, slot: usize) {
        self.current_slot = Some(slot);
    }

    /// 清除活跃槽位索引，避免后续误用上一次钩子遗留的槽位。
    #[inline]
    pub fn clear_active_slot(&mut self) {
        self.current_slot = None;
    }

    /// 存入当前插件槽位对应的扩展状态（按槽位隔离，全局与路由同类插件互不覆盖）。
    ///
    /// 未设置活跃槽位时拒绝写入并记录错误日志，返回 `false`，避免所有插件静默共享槽位 0。
    pub(crate) fn set_state<T: Any + Send + Sync>(&mut self, state: T) -> bool {
        let Some(slot) = self.current_slot else {
            log::error!("插件状态写入失败: 当前未设置活跃插件槽位");
            return false;
        };
        if self.slot_states.is_empty() {
            self.slot_states = take_slot_state_buffer();
        }
        if self.slot_states.len() <= slot {
            self.slot_states.resize_with(slot + 1, || None);
        }
        self.slot_states[slot] = Some(BoxedSlotState::new(state));
        true
    }

    /// 获取当前插件槽位扩展状态的不可变引用；未设置活跃槽位时返回 `None`。
    pub(crate) fn get_state<T: Any>(&self) -> Option<&T> {
        let slot = self.current_slot?;
        self.slot_states.get(slot)?.as_ref()?.downcast_ref::<T>()
    }

    /// 获取当前插件槽位扩展状态的可变引用；未设置活跃槽位时返回 `None`。
    pub(crate) fn get_state_mut<T: Any>(&mut self) -> Option<&mut T> {
        let slot = self.current_slot?;
        self.slot_states
            .get_mut(slot)?
            .as_mut()?
            .downcast_mut::<T>()
    }

    /// 取出并移除当前插件槽位的扩展状态；未设置活跃槽位时返回 `None`。
    pub(crate) fn take_state<T: Any>(&mut self) -> Option<T> {
        let slot = self.current_slot?;
        let entry = self.slot_states.get_mut(slot)?.take()?;
        entry.into_typed::<T>()
    }

    /// 检查当前插件槽位是否存在指定类型的扩展状态。
    pub(crate) fn has_state<T: Any>(&self) -> bool {
        self.get_state::<T>().is_some()
    }

    /// 设置全链路请求 ID。
    #[inline]
    pub fn set_request_id(&mut self, id: String) {
        self.request.request_id = Some(id);
    }

    /// 获取全链路请求 ID，若尚未生成则惰性生成 UUID v4。
    pub fn ensure_request_id(&mut self) -> &str {
        self.request
            .request_id
            .get_or_insert_with(|| uuid::Uuid::new_v4().to_string())
            .as_str()
    }

    /// 记录 TCP 直连对端 IP（同时同步至日志展示字段 `client_ip_addr`，零堆分配）。
    #[inline]
    pub fn set_direct_client_ip(&mut self, ip: IpAddr) {
        self.request.direct_client_ip = Some(ip);
        self.request.client_ip_addr = Some(ip);
    }

    /// 记录解析后的标准客户端 IP 地址（零堆分配）。
    #[inline]
    pub fn set_client_ip_addr(&mut self, ip: IpAddr) {
        self.request.client_ip_addr = Some(ip);
    }

    /// 记录非标准 IP 文本形式的客户端地址回落值。
    #[inline]
    pub fn set_client_ip_raw(&mut self, raw: String) {
        self.cold_mut().client_ip_raw = Some(raw);
    }

    /// 写入当前命中的路由 ID。
    #[inline]
    pub fn set_route_id(&mut self, route_id: Arc<str>) {
        self.request.route_id = Some(route_id);
    }

    /// 写入预编译的逗号分隔插件名称列表。
    #[inline]
    pub fn set_plugin_names_header(&mut self, header: Arc<str>) {
        self.request.plugin_names_header = Some(header);
    }

    /// 记录请求进入网关的起始时刻。
    #[inline]
    pub fn mark_request_start(&mut self, at: Instant) {
        self.request.request_start = Some(at);
    }

    /// 记录上游请求体读取完成、即将发往上游的时刻。
    #[inline]
    pub fn mark_upstream_start(&mut self, at: Instant) {
        self.upstream.upstream_start = Some(at);
    }

    /// 若尚未记录上游起始时刻则写入（用于上游请求头阶段兜底埋点）。
    #[inline]
    pub fn ensure_upstream_start(&mut self, at: Instant) {
        self.upstream.upstream_start.get_or_insert(at);
    }

    /// 记录上游响应状态码。
    #[inline]
    pub fn set_upstream_status(&mut self, status: u16) {
        self.upstream.upstream_status = Some(status);
    }

    /// 绑定当前请求选中的目标物理实例。
    #[inline]
    pub fn set_target_instance(&mut self, instance: Arc<ServiceInstance>) {
        self.upstream.target_instance = Some(instance);
    }

    /// 取出当前请求选中的目标物理实例所有权（连接失败重试避让时使用）。
    #[inline]
    pub fn take_target_instance(&mut self) -> Option<Arc<ServiceInstance>> {
        self.upstream.target_instance.take()
    }

    /// 记录请求是否为 WebSocket 握手请求。
    #[inline]
    pub fn set_websocket(&mut self, is_websocket: bool) {
        self.request.is_websocket = is_websocket;
    }

    /// 标记响应体已被截断/中断。
    #[inline]
    pub fn mark_response_body_truncated(&mut self) {
        self.outcome.response_body_truncated = true;
    }

    /// 写入路由内置 URI 改写前的原始路径。
    #[inline]
    pub fn set_original_path(&mut self, original_path: String) {
        self.cold_mut().original_path = Some(original_path);
    }

    /// 标记当前请求携带了非标准或已剥离的认证凭据，禁止共享响应缓存。
    #[inline]
    pub(crate) fn mark_custom_auth_credentials(&mut self) {
        self.request.has_auth_credentials = true;
        self.request.has_custom_auth_credentials = true;
    }

    /// 返回当前请求是否携带非标准或已剥离的认证凭据。
    #[inline]
    pub(crate) fn has_custom_auth_credentials(&self) -> bool {
        self.request.has_custom_auth_credentials
    }

    /// 记录请求是否携带身份认证凭据。
    #[inline]
    pub fn set_has_auth_credentials(&mut self, has_auth_credentials: bool) {
        self.request.has_auth_credentials = has_auth_credentials;
    }

    /// 若尚未记录原始 query 串则写入（供凭证剥离插件在改写 URI 前快照）。
    #[inline]
    pub(crate) fn ensure_original_query(&mut self, query: &str) {
        self.cold_mut()
            .original_query
            .get_or_insert_with(|| query.to_string());
    }

    /// 标记发往上游前需要移除 `Content-Length`。
    #[inline]
    pub fn mark_strip_upstream_content_length(&mut self) {
        self.outcome.strip_upstream_content_length = true;
    }

    /// 标记发往上游前需要移除 `Content-Encoding`。
    #[inline]
    pub fn mark_strip_upstream_content_encoding(&mut self) {
        self.outcome.strip_upstream_content_encoding = true;
    }

    /// 设置插件请求头阶段声明的上游读超时上限。
    #[inline]
    pub fn set_upstream_read_timeout(&mut self, timeout: Duration) {
        self.upstream.upstream_read_timeout = Some(timeout);
    }

    /// 写入 gRPC 响应状态。
    #[inline]
    pub fn set_grpc_status(&mut self, status: GrpcStatusState) {
        self.cold_mut().grpc_status = Some(status);
    }

    /// 统一标记当前请求已被网关或插件短路拦截。
    pub fn mark_short_circuit(
        &mut self,
        status: u16,
        plugin: Option<&'static str>,
        reason: Option<Cow<'static, str>>,
    ) {
        self.outcome.short_circuited = true;
        self.upstream.upstream_status = Some(status);
        self.outcome.short_circuit_plugin = plugin;
        self.outcome.short_circuit_reason = reason;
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

    #[test]
    fn test_plugin_ctx_size_stays_compact() {
        let size = std::mem::size_of::<PluginCtx>();
        assert!(
            size <= 256,
            "热路径 PluginCtx 体积应控制在 256 字节以内，当前 {size} 字节"
        );
    }

    #[test]
    fn test_mark_short_circuit_sets_all_fields() {
        let mut ctx = PluginCtx::with_active_slot(0);
        ctx.mark_short_circuit(
            413,
            Some("BodySizeLimit"),
            Some(Cow::Borrowed("请求体超限")),
        );
        assert!(ctx.is_short_circuited());
        assert_eq!(ctx.upstream_status(), Some(413));
        assert_eq!(ctx.short_circuit_plugin(), Some("BodySizeLimit"));
        assert_eq!(ctx.short_circuit_reason(), Some("请求体超限"));
    }

    #[test]
    fn test_state_access_without_active_slot_returns_none_and_rejects_writes() {
        let mut ctx = PluginCtx::default();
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
                active_tag: std::sync::Arc::from("orphan"),
            }),
            "未设置活跃槽位时必须拒绝状态写入，避免静默落入槽位 0"
        );
        assert!(
            !ctx.has_state::<TrafficRoutingState>(),
            "被拒绝的写入不得污染任何槽位"
        );

        ctx.set_active_slot(0);
        assert!(ctx.set_state(TrafficRoutingState {
            active_tag: std::sync::Arc::from("slot0"),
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
    fn test_boxed_slot_state_handle_stays_compact() {
        assert!(
            std::mem::size_of::<Option<BoxedSlotState>>() <= 64,
            "内联类型擦除槽位句柄应保持紧凑体积，实际为 {} 字节",
            std::mem::size_of::<Option<BoxedSlotState>>()
        );
    }

    #[test]
    fn test_inline_and_heap_slot_state_drop_once_and_take() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static DROPS: AtomicUsize = AtomicUsize::new(0);
        struct SmallDropGuard;
        impl Drop for SmallDropGuard {
            fn drop(&mut self) {
                DROPS.fetch_add(1, Ordering::SeqCst);
            }
        }
        let mut ctx = PluginCtx::with_active_slot(0);
        assert!(ctx.set_state(SmallDropGuard));
        assert!(ctx.get_state::<SmallDropGuard>().is_some());
        let taken = ctx.take_state::<SmallDropGuard>();
        assert!(taken.is_some());
        assert_eq!(DROPS.load(Ordering::SeqCst), 0);
        drop(taken);
        assert_eq!(DROPS.load(Ordering::SeqCst), 1);
        assert!(ctx.set_state(SmallDropGuard));
        drop(ctx);
        assert_eq!(DROPS.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn test_slot_state_isolation_prevents_same_type_overwrite() {
        let mut ctx = PluginCtx::with_active_slot(0);
        ctx.set_active_slot(0);
        ctx.set_state(TrafficRoutingState {
            active_tag: std::sync::Arc::from("global"),
        });

        ctx.set_active_slot(1);
        assert!(
            ctx.get_state::<TrafficRoutingState>().is_none(),
            "不同槽位的同类插件状态必须完全隔离"
        );
        ctx.set_state(TrafficRoutingState {
            active_tag: std::sync::Arc::from("route"),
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
            let mut ctx = PluginCtx::with_active_slot(0);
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
            "上下文析构后所有槽位状态均应精准释放"
        );
    }

    #[test]
    fn test_slot_state_buffer_is_reused_across_request_contexts() {
        SLOT_STATE_POOL.with(|pool| {
            *pool.borrow_mut() = SlotStatePool::default();
        });
        let mut first = PluginCtx::with_active_slot(0);
        assert!(first.set_state(TrafficRoutingState {
            active_tag: std::sync::Arc::from("first"),
        }));
        let pointer = first.slot_states.as_ptr();
        let capacity = first.slot_states.capacity();
        assert!(capacity >= 1);
        drop(first);

        let mut second = PluginCtx::with_active_slot(0);
        assert!(second.set_state(TrafficRoutingState {
            active_tag: std::sync::Arc::from("second"),
        }));
        assert_eq!(
            second.slot_states.as_ptr(),
            pointer,
            "同线程后续请求必须复用线程本地槽位状态缓冲，避免再次分配"
        );
        assert_eq!(second.slot_states.capacity(), capacity);
    }

    #[test]
    fn test_slot_state_buffer_pool_is_bounded() {
        SLOT_STATE_POOL.with(|pool| {
            *pool.borrow_mut() = SlotStatePool::default();
        });
        for idx in 0..(SLOT_STATE_POOL_MAX_BUFFERS + 8) {
            let mut ctx = PluginCtx::with_active_slot(0);
            assert!(ctx.set_state(TrafficRoutingState {
                active_tag: std::sync::Arc::from(format!("ctx-{idx}")),
            }));
        }
        SLOT_STATE_POOL.with(|pool| {
            let pool = pool.borrow();
            assert!(pool.buffers.len() <= SLOT_STATE_POOL_MAX_BUFFERS);
            assert!(pool.total_capacity <= SLOT_STATE_POOL_BUDGET);
        });
    }
}
