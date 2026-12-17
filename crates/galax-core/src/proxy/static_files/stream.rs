//! 静态资源响应体分块流式写回：有界通道衔接阻塞文件读取与异步下游写回。

use std::fs::File;
use std::io::ErrorKind;
use std::io::{Read as _, Seek as _, SeekFrom};

use bytes::Bytes;
use pingora::proxy::Session;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

/// 流式响应体单块大小：兼顾吞吐与首字节延迟，避免大文件整块驻留内存。
pub(super) const STATIC_CHUNK_SIZE: usize = 64 * 1024;
/// 阻塞读取任务与异步写回之间的有界缓冲块数（显式背压上限，内存上界 4 * 64 KiB）。
const STREAM_CHANNEL_CAPACITY: usize = 4;

/// 单个待写响应体分块及是否为最后一块标记。
struct StreamChunk {
    data: Bytes,
    is_last: bool,
}

/// 阻塞文件读取任务句柄：就绪握手、有界分块通道与可回收 JoinHandle。
///
/// # 设计原理（Why）
/// 常规小文件已在阻塞解析阶段直读；大文件与 Range 响应通过单一阻塞任务顺序读取并经受控
/// 有界通道向异步写回侧提供背压，避免 `tokio::fs` 每块一次阻塞线程池调度开销，同时保证
/// 任务句柄被显式等待、下游写失败时及时关闭通道促使读取任务退出，符合结构化并发约束。
/// # 代价与局限
/// 每个活跃大文件传输占用一个阻塞线程池任务，适合静态大文件低并发场景；高并发海量下载
/// 需结合容量规划或专用文件 IO 执行器评估。
pub(super) struct FileStream {
    ready: Option<oneshot::Receiver<std::io::Result<()>>>,
    chunks: Option<mpsc::Receiver<std::io::Result<StreamChunk>>>,
    handle: Option<JoinHandle<()>>,
}

impl FileStream {
    /// 启动阻塞文件读取任务并返回流式句柄；`start_offset` 非零时在读取前完成定位。
    pub(super) fn spawn(file: File, start_offset: u64, content_length: u64) -> Self {
        let (ready_tx, ready_rx) = oneshot::channel();
        let (chunk_tx, chunk_rx) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
        let handle = tokio::task::spawn_blocking(move || {
            run_file_stream(file, start_offset, content_length, ready_tx, chunk_tx);
        });
        Self {
            ready: Some(ready_rx),
            chunks: Some(chunk_rx),
            handle: Some(handle),
        }
    }

    /// 等待阻塞任务完成定位并返回定位结果（在写出响应头之前调用以保持错误语义）。
    pub(super) async fn wait_ready(&mut self) -> std::io::Result<()> {
        let Some(ready) = self.ready.take() else {
            return Ok(());
        };
        match ready.await {
            Ok(result) => result,
            Err(_) => Err(std::io::Error::new(
                ErrorKind::BrokenPipe,
                "文件流式读取任务在就绪前异常退出",
            )),
        }
    }

    /// 丢弃未消费分块并等待阻塞任务退出，返回任务异常（panic/取消）信息。
    pub(super) async fn reap(mut self) -> Option<tokio::task::JoinError> {
        self.chunks.take();
        let handle = self.handle.take();
        match handle {
            Some(handle) => handle.await.err(),
            None => None,
        }
    }
}

/// 阻塞任务主体：完成可选定位后按 `content_length` 顺序读取并经有界通道发送分块。
fn run_file_stream(
    mut file: File,
    start_offset: u64,
    content_length: u64,
    ready_tx: oneshot::Sender<std::io::Result<()>>,
    chunk_tx: mpsc::Sender<std::io::Result<StreamChunk>>,
) {
    let ready = if start_offset > 0 {
        file.seek(SeekFrom::Start(start_offset)).map(|_| ())
    } else {
        Ok(())
    };
    if ready_tx.send(ready).is_err() {
        return;
    }
    let mut remaining = content_length;
    while remaining > 0 {
        let want = remaining.min(STATIC_CHUNK_SIZE as u64) as usize;
        let mut chunk = vec![0u8; want];
        match file.read(&mut chunk) {
            Ok(0) => {
                let _ = chunk_tx.blocking_send(Err(std::io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "静态文件实际长度小于待写响应长度",
                )));
                return;
            }
            Ok(read) => {
                remaining -= read as u64;
                chunk.truncate(read);
                let is_last = remaining == 0;
                if chunk_tx
                    .blocking_send(Ok(StreamChunk {
                        data: Bytes::from(chunk),
                        is_last,
                    }))
                    .is_err()
                {
                    return;
                }
                if is_last {
                    return;
                }
            }
            Err(error) => {
                let _ = chunk_tx.blocking_send(Err(error));
                return;
            }
        }
    }
}

/// 分块流式读取文件并写回下游，直到写完 `content_length` 字节。
pub(super) async fn stream_file_body(
    session: &mut Session,
    mut stream: FileStream,
) -> pingora::Result<()> {
    let mut chunks = stream
        .chunks
        .take()
        .ok_or_else(|| pingora::Error::new_str("StaticFileStreamConsumed"))?;
    let mut handle = stream.handle.take();
    loop {
        match chunks.recv().await {
            Some(Ok(chunk)) => {
                let is_last = chunk.is_last;
                if let Err(error) = session.write_response_body(Some(chunk.data), is_last).await {
                    drop(chunks);
                    if let Some(handle) = handle.take() {
                        let _ = handle.await;
                    }
                    return Err(error);
                }
                if is_last {
                    break;
                }
            }
            Some(Err(error)) => {
                drop(chunks);
                if let Some(handle) = handle.take() {
                    let _ = handle.await;
                }
                return Err(pingora::Error::because(
                    pingora::ErrorType::InternalError,
                    "读取静态资源文件失败",
                    error,
                ));
            }
            None => {
                drop(chunks);
                if let Some(handle) = handle.take() {
                    return match handle.await {
                        Ok(()) => Err(pingora::Error::new_str("StaticFileStreamIncomplete")),
                        Err(join_error) => Err(pingora::Error::because(
                            pingora::ErrorType::InternalError,
                            "静态文件流式读取任务异常退出",
                            join_error,
                        )),
                    };
                }
                return Err(pingora::Error::new_str("StaticFileStreamIncomplete"));
            }
        }
    }
    if let Some(handle) = handle.take()
        && let Err(join_error) = handle.await
    {
        return Err(pingora::Error::because(
            pingora::ErrorType::InternalError,
            "静态文件流式读取任务异常退出",
            join_error,
        ));
    }
    Ok(())
}
