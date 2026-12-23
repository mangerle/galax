//! 异步零堆分配精确边界读取器（严禁预读多余的 TLS ClientHello 或业务首包字节）。

use std::io::ErrorKind;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::time::Instant;

use super::v1::{V1_MAX_LEN, V1_PREFIX, parse_v1};
use super::v2::{
    V2_CMD_LOCAL, V2_CMD_PROXY, V2_HEADER_LEN, V2_MAX_PAYLOAD_LEN, V2_SIGNATURE, parse_v2,
};
use super::{ParseStatus, ProxyProtocolError, ProxyProtocolHeader};

/// 异步从流中精确读取并消费一段 PROXY protocol v1/v2 头部，不预读多余的业务/TLS 字节。
///
/// # 性能与安全设计（Why）
/// - v2 使用栈数组 `[0u8; V2_HEADER_LEN + V2_MAX_PAYLOAD_LEN]`（1040B），单连接零堆分配，
///   仅两次 `read_exact`（16B 头 + 精确载荷长度）；
/// - v1 使用栈数组 `[0u8; V1_MAX_LEN]`（107B），先一次性校验余下 5 字节 `PROXY ` 前缀，
///   减少前缀探测阶段的异步 syscall 次数，随后按字节读取直至 `\n` 严格止于协议边界；
///   由于 v1 无定长头，最坏仍需约 101 次单字节读取，高并发生产环境建议优先使用 v2（固定 2 次 syscall）。
///
/// # Errors
/// 超时、连接提前关闭、I/O 故障或协议格式非法时返回错误。
pub async fn read_proxy_protocol_exact<R>(
    reader: &mut R,
    timeout: Duration,
) -> Result<ProxyProtocolHeader, ProxyProtocolError>
where
    R: AsyncRead + Unpin,
{
    let deadline = Instant::now() + timeout;
    let timeout_ms = timeout.as_millis() as u64;

    let first = read_exact_byte(reader, deadline, timeout_ms).await?;
    if first == V2_SIGNATURE[0] {
        return read_v2_exact(reader, first, deadline, timeout_ms).await;
    }
    if first == V1_PREFIX[0] {
        return read_v1_exact(reader, first, deadline, timeout_ms).await;
    }
    Err(ProxyProtocolError::InvalidSignature)
}

async fn read_v2_exact<R>(
    reader: &mut R,
    first: u8,
    deadline: Instant,
    timeout_ms: u64,
) -> Result<ProxyProtocolHeader, ProxyProtocolError>
where
    R: AsyncRead + Unpin,
{
    let mut full = [0u8; V2_HEADER_LEN + V2_MAX_PAYLOAD_LEN];
    full[0] = first;
    read_exact_with_deadline(reader, &mut full[1..V2_HEADER_LEN], deadline, timeout_ms).await?;
    if &full[..12] != V2_SIGNATURE {
        return Err(ProxyProtocolError::InvalidSignature);
    }
    let ver_cmd = full[12];
    if ver_cmd != V2_CMD_LOCAL && ver_cmd != V2_CMD_PROXY {
        return Err(ProxyProtocolError::InvalidV2VersionOrCommand { ver_cmd });
    }
    let payload_len = u16::from_be_bytes([full[14], full[15]]) as usize;
    if payload_len > V2_MAX_PAYLOAD_LEN {
        return Err(ProxyProtocolError::V2PayloadTooLarge {
            len: payload_len,
            max_len: V2_MAX_PAYLOAD_LEN,
        });
    }
    let total_len = V2_HEADER_LEN + payload_len;
    if payload_len > 0 {
        read_exact_with_deadline(
            reader,
            &mut full[V2_HEADER_LEN..total_len],
            deadline,
            timeout_ms,
        )
        .await?;
    }
    match parse_v2(&full[..total_len])? {
        ParseStatus::Complete(parsed) => Ok(parsed.header),
        ParseStatus::Incomplete => Err(ProxyProtocolError::UnexpectedEof),
    }
}

async fn read_v1_exact<R>(
    reader: &mut R,
    first: u8,
    deadline: Instant,
    timeout_ms: u64,
) -> Result<ProxyProtocolHeader, ProxyProtocolError>
where
    R: AsyncRead + Unpin,
{
    let mut line = [0u8; V1_MAX_LEN];
    line[0] = first;
    let prefix_len = V1_PREFIX.len();
    read_exact_with_deadline(reader, &mut line[1..prefix_len], deadline, timeout_ms).await?;
    if &line[..prefix_len] != V1_PREFIX {
        return Err(ProxyProtocolError::InvalidSignature);
    }
    let mut pos = prefix_len;
    while pos < V1_MAX_LEN {
        let b = read_exact_byte(reader, deadline, timeout_ms).await?;
        line[pos] = b;
        pos += 1;
        if b == b'\n' {
            return match parse_v1(&line[..pos])? {
                ParseStatus::Complete(parsed) => Ok(parsed.header),
                ParseStatus::Incomplete => Err(ProxyProtocolError::UnexpectedEof),
            };
        }
    }
    Err(ProxyProtocolError::V1TooLong {
        max_len: V1_MAX_LEN,
    })
}

async fn read_exact_byte<R>(
    reader: &mut R,
    deadline: Instant,
    timeout_ms: u64,
) -> Result<u8, ProxyProtocolError>
where
    R: AsyncRead + Unpin,
{
    let mut byte = [0u8; 1];
    read_exact_with_deadline(reader, &mut byte, deadline, timeout_ms).await?;
    Ok(byte[0])
}

async fn read_exact_with_deadline<R>(
    reader: &mut R,
    buf: &mut [u8],
    deadline: Instant,
    timeout_ms: u64,
) -> Result<(), ProxyProtocolError>
where
    R: AsyncRead + Unpin,
{
    let remain = deadline.saturating_duration_since(Instant::now());
    if remain.is_zero() {
        return Err(ProxyProtocolError::Timeout { timeout_ms });
    }
    match tokio::time::timeout(remain, reader.read_exact(buf)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(err)) if err.kind() == ErrorKind::UnexpectedEof => {
            Err(ProxyProtocolError::UnexpectedEof)
        }
        Ok(Err(err)) => Err(ProxyProtocolError::Io {
            message: err.to_string(),
        }),
        Err(_) => Err(ProxyProtocolError::Timeout { timeout_ms }),
    }
}
