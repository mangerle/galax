//! 流式协议会话（[`StreamCodecSession`]）与 Tap 实时耗时诊断访问器。
//!
//! # 设计原理（Why）
//! 核心请求状态不再感知具体协议类型（MCP / gRPC 等）：流式协议会话直接存放在
//! `ProxyCtx::stream_codec` 顶层字段，与 `ProxyCtx::state` 分片并行借用，彻底消除
//! `take -> call -> restore` 在异步取消路径丢失协议会话的隐患。

use std::time::Instant;

use super::{ProxyCtx, RequestState};
use crate::proxy::protocol::StreamCodecSession;
use crate::tap::TapProfiler;

impl ProxyCtx {
    /// 挂载当前请求的可选流式协议编解码会话。
    #[inline]
    pub(crate) fn set_stream_codec(&mut self, codec: Box<dyn StreamCodecSession>) {
        self.stream_codec = Some(codec);
    }
}

impl RequestState {
    /// 激活当前请求的 Tap 微秒级耗时瀑布采集器（仅在有活跃 Tap 订阅时调用）。
    #[inline]
    pub(crate) fn enable_tap_profiler(&mut self) {
        self.cold.get_or_insert_with(Default::default).tap_profiler = Some(TapProfiler::default());
    }

    /// 可变借用当前请求的 Tap 采集器（无订阅时为 `None`）。
    #[inline]
    pub(crate) fn tap_profiler_mut(&mut self) -> Option<&mut TapProfiler> {
        self.cold.as_mut().and_then(|c| c.tap_profiler.as_mut())
    }

    /// 取出当前请求的 Tap 采集器（用于 `logging` 阶段零克隆构造 `TapEvent`）。
    #[inline]
    pub(crate) fn take_tap_profiler(&mut self) -> Option<TapProfiler> {
        self.cold.as_mut().and_then(|c| c.tap_profiler.take())
    }

    /// 单点 Tap 打点：开始路由匹配计时（无订阅时零 `Instant::now()` 开销）。
    #[inline]
    pub(crate) fn tap_start_route_match(&mut self) -> Option<Instant> {
        self.tap_profiler_mut().map(|_| Instant::now())
    }

    /// 单点 Tap 打点：结束路由匹配计时。
    #[inline]
    pub(crate) fn tap_finish_route_match(&mut self, started: Option<Instant>) {
        if let (Some(t0), Some(profiler)) = (started, self.tap_profiler_mut()) {
            profiler.finish_route_match(t0);
        }
    }

    /// 单点 Tap 打点：标记开始连接上游。
    #[inline]
    pub(crate) fn tap_mark_upstream_connect_start(&mut self) {
        if let Some(profiler) = self.tap_profiler_mut() {
            profiler.mark_upstream_connect_start();
        }
    }

    /// 单点 Tap 打点：标记上游连接就绪。
    #[inline]
    pub(crate) fn tap_mark_upstream_connected(&mut self, reused: bool) {
        if let Some(profiler) = self.tap_profiler_mut() {
            profiler.mark_upstream_connected(reused);
        }
    }

    /// 单点 Tap 打点：标记上游响应首字节到达。
    #[inline]
    pub(crate) fn tap_mark_upstream_first_byte(&mut self) {
        if let Some(profiler) = self.tap_profiler_mut() {
            profiler.mark_upstream_first_byte();
        }
    }
}
