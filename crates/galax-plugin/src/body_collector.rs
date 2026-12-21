use crate::runtime::{BodyMemoryBudget, BodyMemoryReservation};
use crate::traits::PluginAction;
use bytes::Bytes;

/// 零堆分配判定 `Content-Type` 头值是否为 JSON 媒体类型（忽略参数与大小写）。
///
/// 支持 `application/json` 与任意 `*+json` 结构化后缀类型（如 `application/problem+json`）。
#[inline]
pub fn is_json_media_type(content_type: &str) -> bool {
    let media_type = content_type.split(';').next().unwrap_or("").trim();
    if media_type.eq_ignore_ascii_case("application/json") {
        return true;
    }
    if media_type.len() <= 5 {
        return false;
    }
    media_type
        .get(media_type.len() - 5..)
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case("+json"))
}

/// 零堆分配判定 `Content-Type` 是否为 JSON 类型（支持 `application/json` 与 `*+json`）。
#[inline]
pub fn is_json_content_type(headers: &http::HeaderMap) -> bool {
    headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(is_json_media_type)
}

/// 判断是否存在非 `identity` 的 `Content-Encoding`（如 gzip/br/zstd 压缩体）。
#[inline]
pub fn is_non_identity_content_encoding(headers: &http::HeaderMap) -> bool {
    let Some(encoding) = headers
        .get(http::header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let trimmed = encoding.trim();
    !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("identity")
}

/// 解析 `Content-Length` 请求/响应头。
#[inline]
pub fn parse_content_length(headers: &http::HeaderMap) -> Option<usize> {
    headers
        .get(http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
}

/// 在请求头阶段基于 `Content-Length` 预检是否超出插件体大小上限；超限时返回 413 短路动作。
pub fn check_content_length_limit(
    headers: &http::HeaderMap,
    max_body_size: usize,
) -> Option<PluginAction> {
    let content_length = parse_content_length(headers)?;
    if content_length > max_body_size {
        Some(PluginAction::reject(
            413,
            "Payload Too Large",
            &format!("请求体大小超出限制，最大允许 {} 字节", max_body_size),
        ))
    } else {
        None
    }
}

/// 统一构造 503 全局内存预算耗尽短路响应。
fn budget_exhausted_action() -> PluginAction {
    PluginAction::reject(
        503,
        "Service Unavailable",
        "全局 Body 缓冲内存配额耗尽，请稍后重试",
    )
}

/// 统一构造 413 请求体超限短路响应。
fn payload_too_large_action(limit: usize) -> PluginAction {
    PluginAction::reject(
        413,
        "Payload Too Large",
        &format!("请求体大小超出限制，最大允许 {} 字节", limit),
    )
}

/// 驱动 `BodyBufferCollector` 并自动将超限/预算耗尽转换为标准 `PluginAction` 的结果。
pub enum BodyCollectStep {
    /// 正在缓冲中间分块，应继续放行等待后续分块。
    Buffering,
    /// 发生预算耗尽(503)或体积超限(413)，可直接短路返回。
    ShortCircuit(PluginAction),
    /// 已收集完整 Body 字节。
    Completed(Bytes),
}

/// Body 缓冲收集结果枚举。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BufferResult {
    /// 正在缓冲中间块，当前分块数据已被吸收且原 chunk 已置为 None，插件应继续等待后续分块。
    Buffering,
    /// 缓冲接收完成（到达 end_of_stream），产出完整的 Body 字节序列供插件执行全量解析/校验/转换。
    Completed(Bytes),
    /// 请求体/响应体累计字节数超过设定的最大上限，触发 413 内存防护拦截。
    Exceeded { current_len: usize, limit: usize },
    /// 网关全局 Body 缓冲内存配额已耗尽，触发 503 背压保护拦截。
    BudgetExhausted,
}

/// 单次根据 `Content-Length` 提示预分配的最大容量（64KiB）。
///
/// `Content-Length` 属于客户端可控输入，若按提示直接预分配可达 `max_size` 的缓冲，
/// 攻击者可通过伪造大 `Content-Length` + 极小实际 body 绕过全局内存预算；因此预分配
/// 统一封顶，并且预分配容量必须先通过 `BodyMemoryBudget` 申请租约，预算不足时退化为零初始容量。
pub(crate) const MAX_PREALLOCATED_CAPACITY: usize = 64 * 1024;

/// 通用流式 Body 缓冲防护收集器。
///
/// 专为需要全量 Body 语义的插件（如 JSON Schema 校验、WAF 规则扫描、JSON 转换、请求体解压缩等）设计：
/// 1. **严格扣留（Zero Leakage）**：在分块流式传输期间（`end_of_stream == false`）通过 `body.take()` 自动扣留数据，
///    确保未经验证或转换的数据块绝不提前泄漏给下游或上游后端；
/// 2. **内存有界防护（DoS Prevention）**：在追加每个分块前执行边界检查，一旦累积字节超过 `max_size` 立即返回 `BufferResult::Exceeded`，
///    从根源上杜绝恶意构造的大 Payload 撑爆网关内存引发 OOM；
/// 3. **预算记账**：预分配容量与实际缓冲字节共用全局 `BodyMemoryBudget` 租约，且预分配容量封顶
///    `MAX_PREALLOCATED_CAPACITY`，不会重复计费同一容量区间；
/// 4. **安全交付与重放**：到达 `end_of_stream` 时无缝移交完整的 `Bytes`，插件校验或转换通过后可一次性写回 `*body = Some(...)`。
#[derive(Debug)]
pub struct BodyBufferCollector {
    buffer: Vec<u8>,
    max_size: usize,
    exceeded: bool,
    /// 超限释放缓冲前已累积的字节长度，用于后续调用准确报告 current_len
    retained_len: usize,
    /// 当前收集器持有的实例级 Body 预算 RAII 租约。
    reservation: BodyMemoryReservation,
}

impl BodyBufferCollector {
    /// 创建一个新的 Body 缓冲收集器，指定最大允许缓冲的字节数。
    pub fn new(max_size: usize) -> Self {
        Self::with_budget(max_size, BodyMemoryBudget::default())
    }

    /// 使用指定网关实例预算与容量提示创建收集器，避免多 chunk 场景反复扩容。
    ///
    /// 预分配容量自动钳位到 `max_size` 与 [`MAX_PREALLOCATED_CAPACITY`]，并且必须先通过
    /// `BodyMemoryBudget` 申请到租约；预算不足时不预分配，后续按实际分块渐进申请配额。
    pub fn with_budget_and_capacity(
        max_size: usize,
        budget: BodyMemoryBudget,
        capacity_hint: usize,
    ) -> Self {
        let target = prealloc_target(capacity_hint, max_size);
        let mut reservation = BodyMemoryReservation::new(budget);
        let allocated_capacity = if target > 0 && reservation.try_grow(target) {
            target
        } else {
            0
        };
        Self {
            buffer: Vec::with_capacity(allocated_capacity),
            max_size,
            exceeded: false,
            retained_len: 0,
            reservation,
        }
    }

    /// 使用指定网关实例预算创建收集器。
    pub fn with_budget(max_size: usize, budget: BodyMemoryBudget) -> Self {
        Self::with_budget_and_capacity(max_size, budget, 0)
    }

    /// 消费收集器并取出底层内存预算租约，便于在异步后台发送期间继续维持配额占用。
    pub fn into_reservation(self) -> BodyMemoryReservation {
        self.reservation
    }

    /// 根据后续已知长度预留底层缓冲容量。
    ///
    /// 与构造期容量提示同口径：钳位到 `max_size` 与 [`MAX_PREALLOCATED_CAPACITY`]，预留容量
    /// 纳入 `BodyMemoryReservation` 记账；预算不足时放弃本次容量预留（不分配额外内存），
    /// 后续仍按实际数据渐进申请配额。实际已计入预算的容量区间不会被重复计费。
    pub fn reserve_hint(&mut self, hint: usize) {
        if self.exceeded {
            return;
        }
        let target = prealloc_target(hint, self.max_size);
        let required_reservation = target.max(self.buffer.len());
        let current_reservation = self.reservation.bytes();
        if required_reservation > current_reservation
            && !self
                .reservation
                .try_grow(required_reservation - current_reservation)
        {
            return;
        }
        if target > self.buffer.capacity() {
            self.buffer.reserve(target - self.buffer.len());
        }
    }

    /// 确保当前实际缓冲字节数已纳入全局预算；已有预分配容量覆盖的部分不重复扣费。
    fn ensure_reserved_for_len(&mut self, required_len: usize) -> bool {
        let current_reservation = self.reservation.bytes();
        if required_len <= current_reservation {
            return true;
        }
        self.reservation
            .try_grow(required_len - current_reservation)
    }

    /// 收紧允许缓冲的最大字节数（用于同一请求上多个共享收集器的插件取最小上限）。
    pub(crate) fn tighten_limit(&mut self, max_size: usize) {
        if max_size < self.max_size {
            self.max_size = max_size;
            if !self.exceeded && self.buffer.len() > max_size {
                self.exceeded = true;
                self.retained_len = self.buffer.len();
                let _ = std::mem::take(&mut self.buffer);
                self.reservation.clear();
            }
        }
    }

    /// 处理一个传入的数据分块。
    ///
    /// - 在分块未结束（`end_of_stream == false`）且需要继续扣留时，吸收分块字节并将 `*body`
    ///   设为 `Some(Bytes::new())`（遵循 Pingora `*body = None` 表示 EOF、`Some(空)` 表示
    ///   暂缓发送的流控契约），避免提前向上游泄漏数据或触发 `Upstream PrematureBodyEnd`；
    /// - 检查累积大小是否超过 `max_size`，超限立即标记 `exceeded` 并返回 `BufferResult::Exceeded`；
    /// - 当 `end_of_stream` 为 `true` 时，若未超限则返回完整的 `BufferResult::Completed`。
    pub fn collect_chunk(&mut self, body: &mut Option<Bytes>, end_of_stream: bool) -> BufferResult {
        let taken = body.take();
        let result = self.handle_chunk_inner(taken.as_ref(), end_of_stream);
        if matches!(result, BufferResult::Buffering) {
            *body = Some(Bytes::new());
        }
        result
    }

    /// 旁路观察一个传入的数据分块（不修改或消费原 `*body`，供响应缓存、流量镜像等透明旁路插件复用）。
    ///
    /// 复用与 [`collect_chunk`] 完全一致的 `max_size` 边界保护与超限内存释放机制，
    /// 但保留原分块数据继续向下游或上游透传。
    pub fn tap_chunk(&mut self, body: Option<&Bytes>, end_of_stream: bool) -> BufferResult {
        self.handle_chunk_inner(body, end_of_stream)
    }

    /// 统一处理单块直通、超限检查与多块累积逻辑，消除 `collect_chunk` 与 `tap_chunk` 的重复骨架。
    fn handle_chunk_inner(&mut self, chunk: Option<&Bytes>, end_of_stream: bool) -> BufferResult {
        if self.exceeded {
            let current = self
                .retained_len
                .saturating_add(chunk.map_or(0, |b| b.len()));
            return BufferResult::Exceeded {
                current_len: current,
                limit: self.max_size,
            };
        }
        // 单块结束且内部缓冲为空时直接零拷贝复用 Bytes 切片，跳过 Vec 拷贝；
        // 同时释放预分配但未使用的 buffer 堆内存并将全局预算租约收缩至真实载荷长度。
        if end_of_stream && self.buffer.is_empty() {
            if self.buffer.capacity() > 0 {
                self.buffer = Vec::new();
            }
            return match chunk {
                Some(c) if c.len() > self.max_size => {
                    self.exceeded = true;
                    self.retained_len = c.len();
                    self.reservation.clear();
                    BufferResult::Exceeded {
                        current_len: c.len(),
                        limit: self.max_size,
                    }
                }
                Some(c) => {
                    if !self.ensure_reserved_for_len(c.len()) {
                        self.exceeded = true;
                        self.retained_len = c.len();
                        self.reservation.clear();
                        return BufferResult::BudgetExhausted;
                    }
                    self.reservation.shrink_to(c.len());
                    BufferResult::Completed(c.clone())
                }
                None => {
                    self.reservation.clear();
                    BufferResult::Completed(Bytes::new())
                }
            };
        }
        self.push_slice_inner(chunk.map(Bytes::as_ref), end_of_stream)
    }

    /// 内部共享分块追加与大小边界检查逻辑（同时受单插件上限与全局内存配额约束）。
    fn push_slice_inner(&mut self, slice: Option<&[u8]>, end_of_stream: bool) -> BufferResult {
        if let Some(chunk) = slice {
            let new_len = self.buffer.len().saturating_add(chunk.len());
            if new_len > self.max_size {
                self.exceeded = true;
                self.retained_len = self.buffer.len();
                let _ = std::mem::take(&mut self.buffer);
                self.reservation.clear();
                return BufferResult::Exceeded {
                    current_len: new_len,
                    limit: self.max_size,
                };
            }
            if !self.ensure_reserved_for_len(new_len) {
                self.exceeded = true;
                self.retained_len = self.buffer.len();
                let _ = std::mem::take(&mut self.buffer);
                self.reservation.clear();
                return BufferResult::BudgetExhausted;
            }
            self.buffer.extend_from_slice(chunk);
        }

        if end_of_stream {
            // 配额保持在收集器中直到请求上下文析构或显式 reset；此时返回的 Bytes
            // 可能仍在响应/请求链路上存活，提前归还会让全局预算失真。
            BufferResult::Completed(Bytes::from(std::mem::take(&mut self.buffer)))
        } else {
            BufferResult::Buffering
        }
    }

    /// 获取当前已缓冲的字节数。
    pub fn current_len(&self) -> usize {
        self.buffer.len()
    }

    /// 是否已经超限。
    pub fn is_exceeded(&self) -> bool {
        self.exceeded
    }

    /// 重置收集器状态并释放底层缓冲分配及预算租约。
    pub fn reset(&mut self) {
        self.buffer = Vec::new();
        self.exceeded = false;
        self.retained_len = 0;
        self.reservation.clear();
    }

    /// 统一驱动单次分块收集，并将预算耗尽/超限直接转换为标准 `PluginAction` 短路响应。
    pub fn drive_or_reject(
        &mut self,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) -> BodyCollectStep {
        match self.collect_chunk(body, end_of_stream) {
            BufferResult::Buffering => BodyCollectStep::Buffering,
            BufferResult::BudgetExhausted => {
                BodyCollectStep::ShortCircuit(budget_exhausted_action())
            }
            BufferResult::Exceeded {
                current_len: _,
                limit,
            } => BodyCollectStep::ShortCircuit(payload_too_large_action(limit)),
            BufferResult::Completed(full_bytes) => BodyCollectStep::Completed(full_bytes),
        }
    }
}

/// 将容量提示钳位到插件缓冲上限与预分配封顶值。
fn prealloc_target(hint: usize, max_size: usize) -> usize {
    hint.min(max_size).min(MAX_PREALLOCATED_CAPACITY)
}

/// 请求级共享完整 Body 缓冲协调器。
///
/// # 设计原理（Why）
/// 当请求同时经过 `WafLite`、`RequestValidator`、`RequestTransform`、`ApiSignature` 等多个
/// 全量请求体插件时，原本每个插件各自持有独立的 `BodyBufferCollector` 并独立申请全局配额与
/// 槽位堆状态；抽取为请求级单一缓冲器后：
/// 1. 首个全量插件完成聚合后，将完整 `Bytes` 快照缓存于 `completed`；
/// 2. 后续未发生字节变更的插件在 `end_of_stream` 阶段按指针与长度 O(1) 零拷贝复用同一份 `Bytes`，
///    消除重复 `BodyBufferCollector` 分配与重复配额占用；
/// 3. 若前置 `RequestDecompression` 等插件替换了 `*body` 内容，自动按新插件上限校验并刷新快照。
#[derive(Debug)]
pub struct SharedRequestBody {
    collector: BodyBufferCollector,
    completed: Option<Bytes>,
}

impl SharedRequestBody {
    /// 初始化请求级共享体缓冲协调器。
    pub fn new(max_size: usize, budget: BodyMemoryBudget, capacity_hint: usize) -> Self {
        Self {
            collector: BodyBufferCollector::with_budget_and_capacity(
                max_size,
                budget,
                capacity_hint,
            ),
            completed: None,
        }
    }

    /// 驱动当前插件对共享请求体的一次分块/完结读取。
    pub fn drive_or_reject(
        &mut self,
        max_size: usize,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) -> BodyCollectStep {
        if let Some(ref cached) = self.completed {
            if !end_of_stream {
                if body.as_ref().is_none_or(Bytes::is_empty) {
                    *body = Some(Bytes::new());
                }
                return BodyCollectStep::Buffering;
            }
            let Some(cur) = body.as_ref() else {
                return BodyCollectStep::Completed(Bytes::new());
            };
            if cur.len() > max_size {
                return BodyCollectStep::ShortCircuit(payload_too_large_action(max_size));
            }
            if cur.as_ptr() == cached.as_ptr() && cur.len() == cached.len() {
                return BodyCollectStep::Completed(cached.clone());
            }
            let updated = cur.clone();
            self.completed = Some(updated.clone());
            return BodyCollectStep::Completed(updated);
        }

        self.collector.tighten_limit(max_size);
        match self.collector.drive_or_reject(body, end_of_stream) {
            BodyCollectStep::Completed(full_bytes) => {
                self.completed = Some(full_bytes.clone());
                BodyCollectStep::Completed(full_bytes)
            }
            step => step,
        }
    }

    /// 当转换插件（如解压）用新 `Bytes` 替换请求体并独立持有新租约时，
    /// 立即释放原收集器的缓冲与内存预算租约，并刷新共享快照，杜绝双重计费。
    pub fn replace_completed_and_release_reservation(&mut self, updated: Bytes) {
        self.collector.reset();
        self.completed = Some(updated);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_body_buffer_collector_normal_flow() {
        let mut collector = BodyBufferCollector::new(1024);

        // 块 1 (中间块)
        let mut chunk1 = Some(Bytes::from_static(b"hello "));
        let res1 = collector.collect_chunk(&mut chunk1, false);
        assert_eq!(res1, BufferResult::Buffering);
        assert!(
            chunk1.as_ref().is_some_and(Bytes::is_empty),
            "中间块扣留时必须置为空 Bytes 占位，遵循 Pingora 非 EOF 语义"
        );
        assert_eq!(collector.current_len(), 6);

        // 块 2 (结束块)
        let mut chunk2 = Some(Bytes::from_static(b"world!"));
        let res2 = collector.collect_chunk(&mut chunk2, true);
        assert!(chunk2.is_none());
        match res2 {
            BufferResult::Completed(full) => {
                assert_eq!(full.as_ref(), b"hello world!");
            }
            _ => panic!("应当返回 Completed"),
        }
    }

    #[test]
    fn test_body_buffer_collector_exceed_limit() {
        let mut collector = BodyBufferCollector::new(10);

        // 块 1: 6 字节
        let mut chunk1 = Some(Bytes::from_static(b"123456"));
        let res1 = collector.collect_chunk(&mut chunk1, false);
        assert_eq!(res1, BufferResult::Buffering);

        // 块 2: 6 字节，累计 12 > 10
        let mut chunk2 = Some(Bytes::from_static(b"789012"));
        let res2 = collector.collect_chunk(&mut chunk2, false);
        match res2 {
            BufferResult::Exceeded { current_len, limit } => {
                assert_eq!(current_len, 12);
                assert_eq!(limit, 10);
            }
            _ => panic!("应当返回 Exceeded"),
        }
        assert!(collector.is_exceeded());

        // 后续即使再收到 chunk，也持续返回 Exceeded 并扣留置 None
        let mut chunk3 = Some(Bytes::from_static(b"extra"));
        let res3 = collector.collect_chunk(&mut chunk3, true);
        assert_eq!(
            res3,
            BufferResult::Exceeded {
                current_len: 11,
                limit: 10
            }
        );
        assert!(chunk3.is_none());
    }

    #[test]
    fn test_body_buffer_collector_empty_body_stream() {
        let mut collector = BodyBufferCollector::new(1024);
        let mut empty = None;
        let res = collector.collect_chunk(&mut empty, true);
        match res {
            BufferResult::Completed(bytes) => {
                assert!(bytes.is_empty());
            }
            _ => panic!("空流应当返回空的 Completed"),
        }
    }

    #[test]
    fn test_body_buffer_collector_single_chunk_zero_copy() {
        let payload = Bytes::from(vec![b'a'; 128]);
        let orig_ptr = payload.as_ptr();

        // collect_chunk 单块直接移交原 Bytes 底层缓冲区（零拷贝）
        let mut collector = BodyBufferCollector::new(1024);
        let mut body = Some(payload.clone());
        match collector.collect_chunk(&mut body, true) {
            BufferResult::Completed(out) => {
                assert_eq!(out.as_ptr(), orig_ptr, "collect_chunk 单块应零拷贝直通");
            }
            _ => panic!("预期返回 Completed"),
        }

        // tap_chunk 单块直接复用引用计数（零拷贝且不吞掉原 body）
        let mut tap_collector = BodyBufferCollector::new(1024);
        let tap_body = Some(payload);
        match tap_collector.tap_chunk(tap_body.as_ref(), true) {
            BufferResult::Completed(out) => {
                assert_eq!(out.as_ptr(), orig_ptr, "tap_chunk 单块应零拷贝复用");
            }
            _ => panic!("预期返回 Completed"),
        }
        assert!(tap_body.is_some());
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn completed_multi_chunk_keeps_budget_until_collector_drop() {
        let mut collector = BodyBufferCollector::new(1024);
        let mut first = Some(Bytes::from_static(b"hello"));
        assert_eq!(
            collector.collect_chunk(&mut first, false),
            BufferResult::Buffering
        );
        let mut second = Some(Bytes::from_static(b"world"));
        assert!(matches!(
            collector.collect_chunk(&mut second, true),
            BufferResult::Completed(_)
        ));
        assert_eq!(
            collector.reservation.bytes(),
            10,
            "Completed 后必须保留配额，直到收集器生命周期结束"
        );
    }

    #[test]
    fn single_chunk_passthrough_reserves_global_budget() {
        let mut collector = BodyBufferCollector::new(1024);
        let mut chunk = Some(Bytes::from_static(b"single-packet"));
        assert!(matches!(
            collector.collect_chunk(&mut chunk, true),
            BufferResult::Completed(_)
        ));
        assert_eq!(collector.reservation.bytes(), 13);
    }

    #[test]
    fn preallocation_is_capped_and_charged() {
        let budget = BodyMemoryBudget::new(128 * 1024);
        let collector =
            BodyBufferCollector::with_budget_and_capacity(1024 * 1024, budget.clone(), 1024 * 1024);
        assert_eq!(
            collector.buffer.capacity(),
            MAX_PREALLOCATED_CAPACITY,
            "容量提示必须按 64KiB 上限封顶预分配"
        );
        assert_eq!(budget.used_bytes(), MAX_PREALLOCATED_CAPACITY);
        assert_eq!(collector.reservation.bytes(), MAX_PREALLOCATED_CAPACITY);
        drop(collector);
        assert_eq!(budget.used_bytes(), 0);
    }

    #[test]
    fn preallocation_falls_back_when_budget_insufficient() {
        let budget = BodyMemoryBudget::new(1024);
        let mut collector =
            BodyBufferCollector::with_budget_and_capacity(4096, budget.clone(), 4096);
        assert_eq!(collector.buffer.capacity(), 0);
        assert_eq!(collector.reservation.bytes(), 0);
        assert_eq!(budget.used_bytes(), 0);

        // reserve_hint 同样受预算约束，预算不足时不分配也不记账
        collector.reserve_hint(4096);
        assert_eq!(collector.buffer.capacity(), 0);
        assert_eq!(collector.reservation.bytes(), 0);
        assert_eq!(budget.used_bytes(), 0);

        // 小分块仍可按实际字节渐进申请预算
        let mut chunk = Some(Bytes::from_static(b"12345"));
        assert_eq!(
            collector.collect_chunk(&mut chunk, false),
            BufferResult::Buffering
        );
        assert_eq!(budget.used_bytes(), 5);
        assert_eq!(collector.reservation.bytes(), 5);
    }

    #[test]
    fn reserve_hint_charges_budget_without_double_counting_payload() {
        let budget = BodyMemoryBudget::new(128 * 1024);
        let mut collector = BodyBufferCollector::with_budget(1024 * 1024, budget.clone());
        collector.reserve_hint(1024 * 1024);
        assert_eq!(collector.buffer.capacity(), MAX_PREALLOCATED_CAPACITY);
        assert_eq!(budget.used_bytes(), MAX_PREALLOCATED_CAPACITY);

        // 实际数据小于预分配容量时不得重复扣费
        let mut small = Some(Bytes::from_static(b"0123456789"));
        assert_eq!(
            collector.collect_chunk(&mut small, false),
            BufferResult::Buffering
        );
        assert_eq!(budget.used_bytes(), MAX_PREALLOCATED_CAPACITY);

        // 实际数据超过已预分配容量后，仅补差额
        let oversized = Bytes::from(vec![b'a'; MAX_PREALLOCATED_CAPACITY + 1024]);
        let mut chunk = Some(oversized);
        assert_eq!(
            collector.collect_chunk(&mut chunk, false),
            BufferResult::Buffering
        );
        assert_eq!(budget.used_bytes(), 10 + MAX_PREALLOCATED_CAPACITY + 1024);
        assert_eq!(
            collector.reservation.bytes(),
            10 + MAX_PREALLOCATED_CAPACITY + 1024
        );
    }

    #[test]
    fn reserve_hint_clamps_to_max_size() {
        let budget = BodyMemoryBudget::new(128 * 1024);
        let mut collector = BodyBufferCollector::with_budget(100, budget.clone());
        collector.reserve_hint(1024 * 1024);
        assert_eq!(collector.buffer.capacity(), 100);
        assert_eq!(budget.used_bytes(), 100);
    }

    #[test]
    fn single_chunk_fast_path_releases_preallocated_buffer_and_shrinks_budget() {
        let budget = BodyMemoryBudget::new(128 * 1024);
        let mut collector = BodyBufferCollector::with_budget_and_capacity(
            128 * 1024,
            budget.clone(),
            MAX_PREALLOCATED_CAPACITY,
        );
        assert_eq!(collector.buffer.capacity(), MAX_PREALLOCATED_CAPACITY);
        assert_eq!(budget.used_bytes(), MAX_PREALLOCATED_CAPACITY);

        let mut single = Some(Bytes::from_static(b"tiny-body"));
        let res = collector.collect_chunk(&mut single, true);
        assert_eq!(
            res,
            BufferResult::Completed(Bytes::from_static(b"tiny-body"))
        );
        assert_eq!(
            collector.buffer.capacity(),
            0,
            "单块直通路径必须释放预分配但未使用的 Vec 堆内存"
        );
        assert_eq!(
            budget.used_bytes(),
            9,
            "单块直通路径必须将全局内存预算收缩至真实载荷长度"
        );
    }
}
