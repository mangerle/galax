//! 有界可复用 Gzip 流式压缩器对象池。
//!
//! # 设计原理（Why）
//! Pingora 原生 `ResponseCompression` 模块底层基于 `flate2::write::GzEncoder`，会在每个 HTTP 响应上
//! 新建并销毁一套完整的 `zlib-ng` deflate 状态（窗口、哈希表与待发送缓冲合计约 256 KB）。在高频中小包
//! API 场景下，每请求一次 `deflateInit2` 的堆分配与 `memset` 清零成为首要 CPU 热点（实测全量组件压测中
//! `__memset_avx2_unaligned_erms` 独占 ~8.1% 总 CPU，且推高 RSS 30+ MB）。
//!
//! 本模块采用「有界对象池 + RAII 归还守卫 + `deflateReset` 状态复用」架构：
//! - 池内直接缓存已初始化的 `flate2::Compress`、CRC32 计算器与输出暂存缓冲区；
//! - 每次请求获取压缩器时仅调用 `Compress::reset()` 复用底层内存，彻底消除每请求 256 KB 堆分配与销毁；
//! - 通过 [`GzipStreamState`] 实现 `Drop` 自动归还，确保客户端中途断连或流取消时绝不泄漏池槽位；
//! - 池容量严格受 [`MAX_POOLED_ENCODERS`] 上限约束，且归还时裁剪超长输出缓冲区，杜绝大响应钉死内存。
//!
//! # 代价与局限（Trade-offs）
//! - 池采用 `parking_lot::Mutex<Vec<_>>` 保护仅几十纳秒的 `pop/push` 短临界区，不跨 `.await`；
//! - 并发压缩请求数瞬时超过池容量时，超出部分按需新建并在 `Drop` 时直接释放，不会阻塞请求；
//! - 仅覆盖使用最广的 Gzip 路径；Brotli / Zstd 仍委托 Pingora 原生流式压缩模块处理。

use std::sync::Arc;

use bytes::Bytes;
use flate2::{Compress, Compression, Crc, FlushCompress, Status};
use parking_lot::Mutex;

/// RFC 1952 标准 10 字节 Gzip 文件头（ID1=0x1f, ID2=0x8b, CM=8 deflate, OS=255 unknown）。
const GZIP_HEADER: [u8; 10] = [0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff];

/// 单个压缩插件实例最多缓存的空闲 Gzip 压缩器数量，防止内存无界增长。
const MAX_POOLED_ENCODERS: usize = 64;

/// 归还到池中时允许保留的最大输出暂存缓冲容量（64 KiB），超过则重建释放多余堆内存。
const MAX_RETAINED_OUT_BUF_CAP: usize = 64 * 1024;

/// 初始输出暂存缓冲容量（4 KiB），足以覆盖绝大多数中小 API 响应的压缩输出。
const INITIAL_OUT_BUF_CAP: usize = 4 * 1024;

/// 单次 `compress` 推进步长，用于输出空间不足时扩容。
const COMPRESS_GROW_STEP: usize = 4 * 1024;

/// 可复用的底层 Gzip 压缩引擎状态（堆上固定驻留，随对象池跨请求复用）。
struct GzipEncoderInner {
    compress: Compress,
    crc: Crc,
    out_buf: Vec<u8>,
}

impl GzipEncoderInner {
    fn new(level: u32) -> Self {
        Self {
            compress: Compress::new(Compression::new(level), false),
            crc: Crc::new(),
            out_buf: Vec::with_capacity(INITIAL_OUT_BUF_CAP),
        }
    }

    /// 重置压缩流与校验和，准备服务下一次响应。
    #[inline]
    fn reset_for_reuse(&mut self) {
        self.compress.reset();
        self.crc.reset();
        if self.out_buf.capacity() > MAX_RETAINED_OUT_BUF_CAP {
            self.out_buf = Vec::with_capacity(INITIAL_OUT_BUF_CAP);
        } else {
            self.out_buf.clear();
        }
    }
}

/// 线程安全的有界 Gzip 压缩器对象池。
pub(crate) struct GzipEncoderPool {
    level: u32,
    idle: Mutex<Vec<GzipEncoderInner>>,
}

impl GzipEncoderPool {
    /// 创建绑定指定压缩等级的有界对象池。
    pub(crate) fn new(level: u32) -> Arc<Self> {
        Arc::new(Self {
            level,
            idle: Mutex::new(Vec::with_capacity(16)),
        })
    }

    /// 获取一个已重置的流式 Gzip 状态守卫；池空时按需新建。
    pub(crate) fn acquire(self: &Arc<Self>) -> GzipStreamState {
        let mut inner = {
            let mut guard = self.idle.lock();
            guard.pop()
        }
        .unwrap_or_else(|| GzipEncoderInner::new(self.level));
        inner.reset_for_reuse();
        GzipStreamState {
            pool: Arc::clone(self),
            inner: Some(inner),
            header_written: false,
            finished: false,
        }
    }

    /// 归还压缩器到池中；若池已满则直接丢弃释放底层内存。
    fn release(&self, mut inner: GzipEncoderInner) {
        if inner.out_buf.capacity() > MAX_RETAINED_OUT_BUF_CAP {
            inner.out_buf = Vec::with_capacity(INITIAL_OUT_BUF_CAP);
        } else {
            inner.out_buf.clear();
        }
        let mut guard = self.idle.lock();
        if guard.len() < MAX_POOLED_ENCODERS {
            guard.push(inner);
        }
    }

    /// 当前池内空闲压缩器数量（供单元测试验证复用行为）。
    #[cfg(test)]
    pub(crate) fn idle_len(&self) -> usize {
        self.idle.lock().len()
    }
}

/// 绑定单次响应生命周期的流式 Gzip 压缩状态（存储于 `PluginCtx` 槽位中，支持 RAII 自动归还）。
pub(crate) struct GzipStreamState {
    pool: Arc<GzipEncoderPool>,
    inner: Option<GzipEncoderInner>,
    header_written: bool,
    finished: bool,
}

impl GzipStreamState {
    /// 压缩一个响应体分片；`end_of_stream` 为 `true` 时写入 RFC 1952 尾标并立刻归还压缩器至对象池。
    ///
    /// # Errors
    /// 底层 `flate2` 压缩器报告异常流错误时返回中文错误描述。
    pub(crate) fn compress_chunk(
        &mut self,
        input: &[u8],
        end_of_stream: bool,
    ) -> Result<Option<Bytes>, String> {
        if self.finished {
            return Ok(None);
        }
        let Some(inner) = self.inner.as_mut() else {
            return Ok(None);
        };

        inner.out_buf.clear();
        if !self.header_written {
            inner.out_buf.extend_from_slice(&GZIP_HEADER);
            self.header_written = true;
        }

        if !input.is_empty() {
            inner.crc.update(input);
            Self::drive_compress(
                &mut inner.compress,
                input,
                &mut inner.out_buf,
                FlushCompress::None,
            )?;
        }

        if end_of_stream {
            Self::drive_compress(
                &mut inner.compress,
                &[],
                &mut inner.out_buf,
                FlushCompress::Finish,
            )?;
            let crc_sum = inner.crc.sum().to_le_bytes();
            let isize_bytes = inner.crc.amount().to_le_bytes();
            inner.out_buf.extend_from_slice(&crc_sum);
            inner.out_buf.extend_from_slice(&isize_bytes);
            self.finished = true;
        }

        let produced = if inner.out_buf.is_empty() {
            None
        } else {
            Some(Bytes::copy_from_slice(&inner.out_buf))
        };

        if self.finished {
            self.recycle_now();
        }
        Ok(produced)
    }

    /// 将输入数据通过 `flate2::Compress` 完整推进至输出缓冲区，输出空间不足时自动扩容。
    fn drive_compress(
        compress: &mut Compress,
        input: &[u8],
        out: &mut Vec<u8>,
        flush: FlushCompress,
    ) -> Result<(), String> {
        let mut consumed = 0usize;
        loop {
            if out.capacity() - out.len() < 256 {
                out.reserve(COMPRESS_GROW_STEP);
            }
            let before_in = compress.total_in();
            let before_out = compress.total_out();

            let status = compress
                .compress_vec(&input[consumed..], out, flush)
                .map_err(|e| format!("Gzip 流式压缩失败: {e}"))?;

            let delta_in = (compress.total_in() - before_in) as usize;
            let delta_out = (compress.total_out() - before_out) as usize;
            consumed += delta_in;

            match flush {
                FlushCompress::None => {
                    if consumed >= input.len() {
                        break;
                    }
                    if delta_in == 0 && delta_out == 0 {
                        out.reserve(COMPRESS_GROW_STEP);
                    }
                }
                FlushCompress::Finish => {
                    if status == Status::StreamEnd {
                        break;
                    }
                    if delta_in == 0 && delta_out == 0 {
                        out.reserve(COMPRESS_GROW_STEP);
                    }
                }
                _ => break,
            }
        }
        Ok(())
    }

    /// 显式将底层压缩器归还对象池（可重复调用，幂等）。
    #[inline]
    fn recycle_now(&mut self) {
        if let Some(inner) = self.inner.take() {
            self.pool.release(inner);
        }
    }
}

impl Drop for GzipStreamState {
    fn drop(&mut self) {
        self.recycle_now();
    }
}
