//! 面向小体积已知长度响应的零 `memset` 世代号 Gzip 快速编码器。
//!
//! # 设计原理（Why）
//! `libz-ng-sys` (`zlib-ng`) 将匹配哈希表硬编码为 65,536 个槽位（128 KiB），即便借助
//! 对象池复用压缩器，每次 `zng_deflateReset()` 仍会调用 `lm_init -> CLEAR_HASH` 对全部
//! 128 KiB 执行一次 `memset(0)`，并伴随动态哈夫曼树构建（`build_tree` / `scan_tree`）。
//! 在中小响应（如 `<= 4 KiB`）高并发场景下，清零 128 KiB 的内存写开销占总 CPU 近 10%。
//!
//! 本模块针对已知 `Content-Length <= SMALL_GZIP_MAX_LEN`（4 KiB）的响应实现专用编码路径：
//! 1. **世代号（Epoch）哈希表（`2048` 槽位 × 4B = `8 KiB`，常驻 L1 数据缓存）**：每槽记录
//!    `(epoch: u16, pos: u16)`。每次请求仅执行 `epoch = epoch.wrapping_add(1)`，彻底实现
//!    **单次请求 0 字节 `memset`**；仅当 `epoch` 每 65,535 次请求回绕归零时才清零一次。
//! 2. **RFC 1951 固定 Huffman 编码（`BFINAL=1, BTYPE=01`）**：使用编译期反转生成的静态
//!    码表，彻底跳过 `build_tree` 与 `scan_tree` 统计/建树阶段。
//! 3. **线程本地无锁 Scratch**：仅在同步 `response_body_filter` 内瞬间借用，零锁争用与堆分配；
//!    CRC32 直接复用 `flate2::Crc`（底层为硬件加速 `crc32fast`）。
//!
//! # 代价与局限（Trade-offs）
//! - 采用单槽直接映射与固定 Huffman 表，面对超大或高度特异的载荷压缩率略低于 `zlib-ng`
//!   动态树，因此严格限定仅用于 `<= 4096` 字节的小响应；流式未知长度与 `> 4096` 字节响应
//!   仍继续由 `GzipEncoderPool`（`zlib-ng`）处理。

use bytes::Bytes;

mod encoder;
#[cfg(test)]
mod tests;

use encoder::compress_small_gzip;

/// 走小响应快速 Gzip 路径的最大响应体字节数（4 KiB）。
pub(crate) const SMALL_GZIP_MAX_LEN: usize = 4096;

/// 绑定单次小响应生命周期的轻量流式状态。
///
/// 绝大多数 `<= 4 KiB` 响应在首次 `response_body_filter` 即携带 `end_of_stream=true`，
/// 此时全程不分配内部 `Vec` 缓冲；仅当上游拆分成多个小分片下发时按需累积至完整后一次性压缩。
pub(crate) struct SmallGzipState {
    buf: Vec<u8>,
    expected_len: u16,
    finished: bool,
}

impl SmallGzipState {
    #[inline]
    pub(crate) fn new(expected_len: usize) -> Self {
        Self {
            buf: Vec::new(),
            expected_len: expected_len.min(SMALL_GZIP_MAX_LEN) as u16,
            finished: false,
        }
    }

    #[inline]
    pub(crate) fn is_finished(&self) -> bool {
        self.finished
    }

    /// 缓冲分片；若总字节数超出 [`SMALL_GZIP_MAX_LEN`]（上游虚报 `Content-Length`），
    /// 返回 `Err` 并将累计数据归还调用方，以便透明回落至流式 `GzipEncoderPool`。
    pub(crate) fn push_or_overflow(&mut self, chunk: &[u8]) -> Result<(), Vec<u8>> {
        let next_len = self.buf.len().saturating_add(chunk.len());
        if next_len > SMALL_GZIP_MAX_LEN {
            let mut prev = std::mem::take(&mut self.buf);
            prev.extend_from_slice(chunk);
            self.finished = true;
            return Err(prev);
        }
        if self.buf.is_empty() && !chunk.is_empty() {
            let cap = (self.expected_len as usize).max(next_len);
            self.buf.reserve(cap);
        }
        self.buf.extend_from_slice(chunk);
        Ok(())
    }

    #[inline]
    pub(crate) fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// 标记完成并消费已缓冲字节执行单次快速 Gzip 压缩。
    #[inline]
    pub(crate) fn finish_buffered(&mut self) -> Bytes {
        self.finished = true;
        let compressed = compress_small_gzip(&self.buf);
        self.buf = Vec::new();
        compressed
    }

    /// 标记完成并对单分片输入直接执行压缩（零中间 `Vec` 堆分配）。
    #[inline]
    pub(crate) fn finish_single_chunk(&mut self, input: &[u8]) -> Bytes {
        self.finished = true;
        compress_small_gzip(input)
    }
}
