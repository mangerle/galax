use crate::impls::{
    adaptive_concurrency::AdaptiveConcurrencyGuard,
    api_signature::BodyDigestState,
    body_size_limit::BodySizeState,
    circuit_breaker::BreakerProbeState,
    compression::{GzipStreamState, SmallGzipState},
    concurrency_limit::ConcurrencyGuard,
    debug_headers::DebugState,
    request_decompression::RequestDecompressState,
    request_transform::RequestTransformState,
    request_validator::ValidatorState,
    response_cache::PendingCacheState,
    response_transform::ResponseTransformState,
    traffic_mirror::MirrorPendingState,
    traffic_routing::TrafficRoutingState,
    waf_lite::WafBodyState,
};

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
    GzipStream(Box<GzipStreamState>),
    RequestDecompression(RequestDecompressState),
    RequestTransform(RequestTransformState),
    RequestValidator(ValidatorState),
    ResponseCache(Box<PendingCacheState>),
    ResponseTransform(Box<ResponseTransformState>),
    SmallGzip(SmallGzipState),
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
    SmallGzipState => SmallGzip,
    TrafficRoutingState => TrafficRouting,
    WafBodyState => WafBody,
);

impl_boxed_slot_state!(
    BodyDigestState => ApiSignatureBody,
    GzipStreamState => GzipStream,
    PendingCacheState => ResponseCache,
    ResponseTransformState => ResponseTransform,
    MirrorPendingState => TrafficMirror,
);
