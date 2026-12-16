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

use std::cell::RefCell;

use bytes::Bytes;
use flate2::Crc;

/// 走小响应快速 Gzip 路径的最大响应体字节数（4 KiB）。
pub(crate) const SMALL_GZIP_MAX_LEN: usize = 4096;

/// RFC 1952 标准 10 字节 Gzip 文件头（ID1=0x1f, ID2=0x8b, CM=8 deflate, OS=255 unknown）。
const GZIP_HEADER: [u8; 10] = [0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff];

/// 世代号哈希表槽位数（2 的幂，8 KiB 恰好常驻 CPU L1d 缓存）。
const HASH_SLOTS: usize = 2048;
const HASH_MASK: usize = HASH_SLOTS - 1;

/// Deflate 最小与最大匹配长度（RFC 1951 规范区间为 3..=258）。
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;

/// 预分配输出缓冲容量：覆盖 4 KiB 不可压缩最坏膨胀（~4.6 KiB）与 Gzip 头尾开销。
const SCRATCH_OUT_CAP: usize = 5120;

/// 绑定单次小响应生命周期的轻量流式状态（可内联于 `SlotState` 枚举，仅 32 字节）。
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

/// 哈希表槽位：记录该槽最近写入时的世代号与起始下标（4 字节对齐）。
#[derive(Clone, Copy)]
struct HashEntry {
    epoch: u16,
    pos: u16,
}

impl HashEntry {
    const EMPTY: Self = Self { epoch: 0, pos: 0 };
}

/// 线程本地复用的快速 Gzip 工作区（无锁、零每请求 `memset`）。
struct SmallGzipScratch {
    epoch: u16,
    hash_table: Box<[HashEntry; HASH_SLOTS]>,
    crc: Crc,
    out_buf: Vec<u8>,
}

impl SmallGzipScratch {
    fn new() -> Self {
        Self {
            epoch: 0,
            hash_table: Box::new([HashEntry::EMPTY; HASH_SLOTS]),
            crc: Crc::new(),
            out_buf: Vec::with_capacity(SCRATCH_OUT_CAP),
        }
    }

    /// 推进世代号；仅每 65,535 次回绕时执行一次清零，其余请求零 `memset`。
    #[inline]
    fn next_epoch(&mut self) -> u16 {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.hash_table.fill(HashEntry::EMPTY);
            self.epoch = 1;
        }
        self.epoch
    }
}

thread_local! {
    static SMALL_GZIP_SCRATCH: RefCell<SmallGzipScratch> = RefCell::new(SmallGzipScratch::new());
}

/// 将不超过 [`SMALL_GZIP_MAX_LEN`] 字节的完整响应体编码为合规 RFC 1952 Gzip [`Bytes`]。
pub(crate) fn compress_small_gzip(input: &[u8]) -> Bytes {
    SMALL_GZIP_SCRATCH.with(|cell| {
        if let Ok(mut scratch) = cell.try_borrow_mut() {
            compress_with_scratch(&mut scratch, input)
        } else {
            let mut fallback = SmallGzipScratch::new();
            compress_with_scratch(&mut fallback, input)
        }
    })
}

/// 在指定工作区内执行 RFC 1952 Gzip 编码。
fn compress_with_scratch(scratch: &mut SmallGzipScratch, input: &[u8]) -> Bytes {
    let epoch = scratch.next_epoch();
    scratch.crc.reset();
    scratch.out_buf.clear();
    scratch.out_buf.extend_from_slice(&GZIP_HEADER);

    if !input.is_empty() {
        scratch.crc.update(input);
    }

    let mut bw = BitWriter::new(&mut scratch.out_buf);
    // 写入 BFINAL=1 (1 bit) + BTYPE=01 Fixed Huffman (2 bits，LSB-first 即 0b011)
    bw.write_bits(0b011, 3);
    encode_lz77_fixed_huffman(input, epoch, &mut scratch.hash_table, &mut bw);
    // 写入 EOB (256) 并补齐字节边界
    let eob = LIT_LEN_TABLE[256];
    bw.write_bits(u32::from(eob.code_rev), eob.len);
    bw.flush_to_byte();

    let crc_sum = scratch.crc.sum().to_le_bytes();
    let isize_bytes = scratch.crc.amount().to_le_bytes();
    scratch.out_buf.extend_from_slice(&crc_sum);
    scratch.out_buf.extend_from_slice(&isize_bytes);

    Bytes::copy_from_slice(&scratch.out_buf)
}

/// 计算 3 字节前缀的哈希槽索引（3 字节乘加扰动，适配 2048 槽）。
#[inline]
fn hash3(b0: u8, b1: u8, b2: u8) -> usize {
    let v = (u32::from(b0)) | (u32::from(b1) << 8) | (u32::from(b2) << 16);
    ((v.wrapping_mul(0x1e35_a7bd)) >> 21) as usize & HASH_MASK
}

/// 对输入切片执行贪心 1-step LZ77 查找并以静态 Huffman 码表输出。
fn encode_lz77_fixed_huffman(
    input: &[u8],
    epoch: u16,
    hash_table: &mut [HashEntry; HASH_SLOTS],
    bw: &mut BitWriter<'_>,
) {
    let len = input.len();
    let mut i = 0usize;

    while i + MIN_MATCH <= len {
        let h = hash3(input[i], input[i + 1], input[i + 2]);
        let entry = hash_table[h];
        hash_table[h] = HashEntry {
            epoch,
            pos: i as u16,
        };

        if entry.epoch == epoch {
            let candidate = entry.pos as usize;
            let dist = i.saturating_sub(candidate);
            if (1..=SMALL_GZIP_MAX_LEN).contains(&dist)
                && input[candidate..candidate + 3] == input[i..i + 3]
            {
                let max_ext = (len - i).min(MAX_MATCH);
                let mut mlen = MIN_MATCH;
                while mlen < max_ext && input[candidate + mlen] == input[i + mlen] {
                    mlen += 1;
                }
                emit_match(mlen, dist, bw);
                // 跳过匹配内部位置（仅在末尾补插邻近哈希以平衡速度与压缩比）
                let end = i + mlen;
                let step = mlen.min(4);
                let mut k = i + 1;
                while k < end && k + MIN_MATCH <= len {
                    let kh = hash3(input[k], input[k + 1], input[k + 2]);
                    hash_table[kh] = HashEntry {
                        epoch,
                        pos: k as u16,
                    };
                    k += step;
                }
                i = end;
                continue;
            }
        }

        let lit = LIT_LEN_TABLE[usize::from(input[i])];
        bw.write_bits(u32::from(lit.code_rev), lit.len);
        i += 1;
    }

    while i < len {
        let lit = LIT_LEN_TABLE[usize::from(input[i])];
        bw.write_bits(u32::from(lit.code_rev), lit.len);
        i += 1;
    }
}

/// 将匹配 `(length, distance)` 编码为静态 Huffman 码字与 LSB-first 扩展位。
#[inline]
fn emit_match(length: usize, distance: usize, bw: &mut BitWriter<'_>) {
    let l_idx = LENGTH_SLOT[length] as usize;
    let l_sym = 257 + l_idx;
    let l_code = LIT_LEN_TABLE[l_sym];
    bw.write_bits(u32::from(l_code.code_rev), l_code.len);

    let l_extra_bits = LENGTH_EXTRA_BITS[l_idx];
    if l_extra_bits > 0 {
        let extra = (length - usize::from(LENGTH_BASE[l_idx])) as u32;
        bw.write_bits(extra, l_extra_bits);
    }

    let d_idx = distance_slot(distance);
    let d_code_rev = DIST_CODE_REV[d_idx];
    bw.write_bits(u32::from(d_code_rev), 5);

    let d_extra_bits = DIST_EXTRA_BITS[d_idx];
    if d_extra_bits > 0 {
        let extra = (distance - usize::from(DIST_BASE[d_idx])) as u32;
        bw.write_bits(extra, d_extra_bits);
    }
}

/// 64 位寄存器缓冲的 LSB-first Deflate 位流写入器。
struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    acc: u64,
    bits: u8,
}

impl<'a> BitWriter<'a> {
    #[inline]
    fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            acc: 0,
            bits: 0,
        }
    }

    #[inline]
    fn write_bits(&mut self, value: u32, len: u8) {
        self.acc |= u64::from(value) << self.bits;
        self.bits += len;
        if self.bits >= 32 {
            self.out.extend_from_slice(&(self.acc as u32).to_le_bytes());
            self.acc >>= 32;
            self.bits -= 32;
        }
    }

    #[inline]
    fn flush_to_byte(&mut self) {
        while self.bits >= 8 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.bits -= 8;
        }
        if self.bits > 0 {
            self.out.push(self.acc as u8);
            self.acc = 0;
            self.bits = 0;
        }
    }
}

/// 编译期静态 Huffman 码表条目（码字已完成 MSB->LSB 反转，可直接 LSB-first 写入）。
#[derive(Clone, Copy)]
struct HuffEntry {
    code_rev: u16,
    len: u8,
}

const fn reverse_bits(mut code: u16, len: u8) -> u16 {
    let mut rev = 0u16;
    let mut i = 0;
    while i < len {
        rev = (rev << 1) | (code & 1);
        code >>= 1;
        i += 1;
    }
    rev
}

/// RFC 1951 §3.2.6 静态 Literal/Length 码表（符号 0..=285）。
const LIT_LEN_TABLE: [HuffEntry; 286] = {
    let mut table = [HuffEntry {
        code_rev: 0,
        len: 0,
    }; 286];
    let mut s = 0usize;
    while s <= 143 {
        table[s] = HuffEntry {
            code_rev: reverse_bits(0x30 + s as u16, 8),
            len: 8,
        };
        s += 1;
    }
    while s <= 255 {
        table[s] = HuffEntry {
            code_rev: reverse_bits(0x190 + (s as u16 - 144), 9),
            len: 9,
        };
        s += 1;
    }
    while s <= 279 {
        table[s] = HuffEntry {
            code_rev: reverse_bits(s as u16 - 256, 7),
            len: 7,
        };
        s += 1;
    }
    while s <= 285 {
        table[s] = HuffEntry {
            code_rev: reverse_bits(0xC0 + (s as u16 - 280), 8),
            len: 8,
        };
        s += 1;
    }
    table
};

/// RFC 1951 §3.2.6 静态 5-bit Distance 码字（符号 0..=29，已按位反转）。
const DIST_CODE_REV: [u8; 30] = {
    let mut arr = [0u8; 30];
    let mut d = 0usize;
    while d < 30 {
        arr[d] = reverse_bits(d as u16, 5) as u8;
        d += 1;
    }
    arr
};

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];

const LENGTH_EXTRA_BITS: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

/// 长度 `3..=258` 到长度符号偏移 `0..=28` 的编译期 O(1) 查找表。
const LENGTH_SLOT: [u8; 259] = {
    let mut slots = [0u8; 259];
    let mut idx = 0usize;
    while idx < 29 {
        let base = LENGTH_BASE[idx] as usize;
        let next = if idx == 28 {
            259
        } else {
            LENGTH_BASE[idx + 1] as usize
        };
        let mut l = base;
        while l < next {
            slots[l] = idx as u8;
            l += 1;
        }
        idx += 1;
    }
    slots
};

const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];

const DIST_EXTRA_BITS: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

/// 4 KiB 距离内（`1..=4096`）O(1) 分组查表（256 字节小表，热点直算）。
#[inline]
fn distance_slot(distance: usize) -> usize {
    if distance <= 256 {
        usize::from(DIST_SLOT_LOW[distance])
    } else {
        let hi = (distance - 1) >> 7;
        usize::from(DIST_SLOT_HIGH[hi])
    }
}

const DIST_SLOT_LOW: [u8; 257] = {
    let mut arr = [0u8; 257];
    let mut d = 1usize;
    while d <= 256 {
        let mut slot = 0usize;
        while slot + 1 < 30 && (DIST_BASE[slot + 1] as usize) <= d {
            slot += 1;
        }
        arr[d] = slot as u8;
        d += 1;
    }
    arr
};

const DIST_SLOT_HIGH: [u8; 256] = {
    let mut arr = [0u8; 256];
    let mut hi = 0usize;
    while hi < 256 {
        let d = (hi << 7) + 1;
        let mut slot = 0usize;
        while slot + 1 < 30 && (DIST_BASE[slot + 1] as usize) <= d {
            slot += 1;
        }
        arr[hi] = slot as u8;
        hi += 1;
    }
    arr
};

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use proptest::prelude::*;
    use std::io::Read;

    fn gunzip(compressed: &[u8]) -> Vec<u8> {
        let mut dec = GzDecoder::new(compressed);
        let mut out = Vec::new();
        dec.read_to_end(&mut out).expect("Gzip 解压失败");
        out
    }

    #[test]
    fn test_distance_slot_matches_rfc1951_table_for_all_small_distances() {
        for d in 1..=SMALL_GZIP_MAX_LEN {
            let mut expected = 0usize;
            while expected + 1 < 30 && (DIST_BASE[expected + 1] as usize) <= d {
                expected += 1;
            }
            assert_eq!(distance_slot(d), expected, "distance={} 映射错误", d);
        }
    }

    #[test]
    fn test_small_gzip_edge_lengths_and_patterns() {
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            vec![b'a'],
            vec![b'a', b'b'],
            vec![b'a', b'b', b'c'],
            vec![b'x'; 64],
            vec![b'x'; 256],
            vec![b'x'; 4096],
            (0..=255u8).cycle().take(1500).collect(),
            b"{\"id\":1,\"items\":[\"hello-world\",\"hello-world\",\"hello-world\"]}".to_vec(),
            (0..4096u32)
                .map(|i| ((i.wrapping_mul(1103515245).wrapping_add(12345)) >> 16) as u8)
                .collect(),
        ];

        for raw in cases {
            let gz = compress_small_gzip(&raw);
            assert!(gz.starts_with(&[0x1f, 0x8b]), "必须带 Gzip 魔数");
            assert_eq!(
                gunzip(&gz),
                raw,
                "解压结果必须与原始输入一致 (len={})",
                raw.len()
            );
        }
    }

    #[test]
    fn test_epoch_wraparound_resets_safely_without_stale_matches() {
        let mut scratch = SmallGzipScratch::new();
        // 预先压入一批与后续无关的数据，并将 epoch 推至回绕边界
        let _ = compress_with_scratch(&mut scratch, b"stale-prefix-pattern-stale-prefix");
        scratch.epoch = u16::MAX;

        let target = b"wraparound-clean-payload-wraparound-clean-payload";
        let gz = compress_with_scratch(&mut scratch, target);
        assert_eq!(scratch.epoch, 1);
        assert_eq!(gunzip(&gz), target);

        // 回绕后紧接另一组全不同数据，验证哈希表已完整清空无陈旧误匹配
        let next_payload: Vec<u8> = (0..512u16).map(|i| (i % 251) as u8).collect();
        let gz2 = compress_with_scratch(&mut scratch, &next_payload);
        assert_eq!(gunzip(&gz2), next_payload);
    }

    proptest! {
        #[test]
        fn prop_small_gzip_roundtrip_arbitrary_bytes(data in proptest::collection::vec(any::<u8>(), 0..=SMALL_GZIP_MAX_LEN)) {
            let gz = compress_small_gzip(&data);
            prop_assert_eq!(gunzip(&gz), data);
        }
    }
}
