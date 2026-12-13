use crate::runtime::{BodyMemoryBudget, BodyMemoryReservation};
use crate::traits::PluginAction;
use bytes::Bytes;

/// 判断 HTTP 方法是否通常不携带请求体。
#[inline]
pub fn is_no_body_method(method: &http::Method) -> bool {
    matches!(
        *method,
        http::Method::GET
            | http::Method::HEAD
            | http::Method::DELETE
            | http::Method::OPTIONS
            | http::Method::TRACE
    )
}

/// 零堆分配判定 `Content-Type` 是否为 JSON 类型（支持 `application/json`、`application/problem+json` 及 `*+json`）。
#[inline]
pub fn is_json_content_type(headers: &http::HeaderMap) -> bool {
    let Some(ct) = headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let bytes = ct.as_bytes();
    (bytes.len() >= 16 && bytes[..16].eq_ignore_ascii_case(b"application/json"))
        || (bytes.len() >= 24 && bytes[..24].eq_ignore_ascii_case(b"application/problem+json"))
        || ct.contains("+json")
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
    plugin_name: &str,
    headers: &http::HeaderMap,
    max_body_size: usize,
) -> Option<PluginAction> {
    let content_length = parse_content_length(headers)?;
    if content_length > max_body_size {
        let _ = plugin_name;
        Some(PluginAction::reject(
            413,
            "Payload Too Large",
            &format!("请求体大小超出限制，最大允许 {} 字节", max_body_size),
        ))
    } else {
        None
    }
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

/// 通用流式 Body 缓冲防护收集器。
///
/// 专为需要全量 Body 语义的插件（如 JSON Schema 校验、WAF 规则扫描、JSON 转换、请求体解压缩等）设计：
/// 1. **严格扣留（Zero Leakage）**：在分块流式传输期间（`end_of_stream == false`）通过 `body.take()` 自动扣留数据，
///    确保未经验证或转换的数据块绝不提前泄漏给下游或上游后端；
/// 2. **内存有界防护（DoS Prevention）**：在追加每个分块前执行边界检查，一旦累积字节超过 `max_size` 立即返回 `BufferResult::Exceeded`，
///    从根源上杜绝恶意构造的大 Payload 撑爆网关内存引发 OOM；
/// 3. **安全交付与重放**：到达 `end_of_stream` 时无缝移交完整的 `Bytes`，插件校验或转换通过后可一次性写回 `*body = Some(...)`。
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

    /// 使用指定网关实例预算创建收集器。
    pub fn with_budget(max_size: usize, budget: BodyMemoryBudget) -> Self {
        let reservation = BodyMemoryReservation::new(budget);
        Self {
            buffer: Vec::new(),
            max_size,
            exceeded: false,
            retained_len: 0,
            reservation,
        }
    }

    /// 处理一个传入的数据分块。
    ///
    /// - 自动从 `body` 中 `take()` 出分块字节（使原 `*body = None`），避免数据提前泄漏；
    /// - 检查累积大小是否超过 `max_size`，超限立即标记 `exceeded` 并返回 `BufferResult::Exceeded`；
    /// - 当 `end_of_stream` 为 `true` 时，若未超限则返回完整的 `BufferResult::Completed`。
    pub fn collect_chunk(&mut self, body: &mut Option<Bytes>, end_of_stream: bool) -> BufferResult {
        let taken = body.take();
        if self.exceeded {
            let current = self
                .retained_len
                .saturating_add(taken.as_ref().map(|b| b.len()).unwrap_or(0));
            return BufferResult::Exceeded {
                current_len: current,
                limit: self.max_size,
            };
        }
        // 单包结束或前序全量缓冲插件在 end_of_stream 一次性写回完整 Bytes 时，直接零拷贝移交
        if end_of_stream && self.buffer.is_empty() {
            return match taken {
                Some(chunk) if chunk.len() > self.max_size => {
                    self.exceeded = true;
                    BufferResult::Exceeded {
                        current_len: chunk.len(),
                        limit: self.max_size,
                    }
                }
                Some(chunk) => {
                    if !self.reservation.try_grow(chunk.len()) {
                        return BufferResult::BudgetExhausted;
                    }
                    BufferResult::Completed(chunk)
                }
                None => BufferResult::Completed(Bytes::new()),
            };
        }
        self.push_slice_inner(taken.as_deref(), end_of_stream)
    }

    /// 旁路观察一个传入的数据分块（不修改或消费原 `*body`，供响应缓存、流量镜像等透明旁路插件复用）。
    ///
    /// 复用与 [`collect_chunk`] 完全一致的 `max_size` 边界保护与超限内存释放机制，
    /// 但保留原分块数据继续向下游或上游透传。
    pub fn tap_chunk(&mut self, body: Option<&Bytes>, end_of_stream: bool) -> BufferResult {
        if self.exceeded {
            let current = self
                .retained_len
                .saturating_add(body.map(|b| b.len()).unwrap_or(0));
            return BufferResult::Exceeded {
                current_len: current,
                limit: self.max_size,
            };
        }
        // 单块结束时直接复用 Bytes 引用计数切片，避免整包 Vec 分配与拷贝
        if end_of_stream && self.buffer.is_empty() {
            return match body {
                Some(chunk) if chunk.len() > self.max_size => {
                    self.exceeded = true;
                    BufferResult::Exceeded {
                        current_len: chunk.len(),
                        limit: self.max_size,
                    }
                }
                Some(chunk) => {
                    if !self.reservation.try_grow(chunk.len()) {
                        return BufferResult::BudgetExhausted;
                    }
                    BufferResult::Completed(chunk.clone())
                }
                None => BufferResult::Completed(Bytes::new()),
            };
        }
        self.push_slice_inner(body.map(|b| b.as_ref()), end_of_stream)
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
            if !self.reservation.try_grow(chunk.len()) {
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

    /// 重置收集器状态。
    pub fn reset(&mut self) {
        self.buffer.clear();
        self.exceeded = false;
        self.reservation.clear();
    }

    /// 统一驱动单次分块收集，并将预算耗尽/超限直接转换为标准 `PluginAction` 短路响应。
    pub fn drive_or_reject(
        &mut self,
        plugin_name: &str,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) -> BodyCollectStep {
        match self.collect_chunk(body, end_of_stream) {
            BufferResult::Buffering => BodyCollectStep::Buffering,
            BufferResult::BudgetExhausted => {
                let _ = plugin_name;
                BodyCollectStep::ShortCircuit(PluginAction::reject(
                    503,
                    "Service Unavailable",
                    "全局 Body 缓冲内存配额耗尽，请稍后重试",
                ))
            }
            BufferResult::Exceeded {
                current_len: _,
                limit,
            } => BodyCollectStep::ShortCircuit(PluginAction::reject(
                413,
                "Payload Too Large",
                &format!("请求体大小超出限制，最大允许 {} 字节", limit),
            )),
            BufferResult::Completed(full_bytes) => BodyCollectStep::Completed(full_bytes),
        }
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
        assert!(chunk1.is_none(), "中间块必须被扣留清空为 None");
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
}
