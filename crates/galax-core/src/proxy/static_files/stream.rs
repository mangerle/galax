//! 静态资源响应体分块流式写回。

use bytes::Bytes;
use pingora::proxy::Session;
use tokio::io::AsyncReadExt;

/// 流式响应体单块大小：兼顾吞吐与首字节延迟，避免大文件整块驻留内存。
pub(super) const STATIC_CHUNK_SIZE: usize = 64 * 1024;

/// 分块流式读取文件并写回下游，直到写完 `content_length` 字节。
///
/// 每块读取到独立 `Vec<u8>` 后直接 `Bytes::from` 移交所有权，避免复用缓冲再额外 memcpy。
pub(super) async fn stream_file_body(
    session: &mut Session,
    mut file: tokio::fs::File,
    content_length: u64,
) -> pingora::Result<()> {
    let mut remaining = content_length;
    while remaining > 0 {
        let want = remaining.min(STATIC_CHUNK_SIZE as u64) as usize;
        let mut chunk = vec![0u8; want];
        let read = file.read(&mut chunk).await.map_err(|error| {
            pingora::Error::because(
                pingora::ErrorType::InternalError,
                "读取静态资源文件失败",
                error,
            )
        })?;
        if read == 0 {
            return Err(pingora::Error::new_str("StaticFileTruncated"));
        }
        remaining -= read as u64;
        chunk.truncate(read);
        session
            .write_response_body(Some(Bytes::from(chunk)), remaining == 0)
            .await?;
    }
    Ok(())
}
