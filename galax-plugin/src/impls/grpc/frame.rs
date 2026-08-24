use bytes::{Buf, BufMut, Bytes, BytesMut};

/// gRPC 消息帧头长度（1 字节 Compression Flag + 4 字节 Message Length）
pub const GRPC_FRAME_HEADER_SIZE: usize = 5;

/// gRPC 消息帧结构
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrpcFrame {
    /// 是否经过压缩 (0 = 未压缩, 1 = 已压缩)
    pub compressed: bool,
    /// 载荷数据（通常为 Protobuf 序列化字节）
    pub payload: Bytes,
}

impl GrpcFrame {
    pub fn new(payload: Bytes, compressed: bool) -> Self {
        Self {
            compressed,
            payload,
        }
    }

    /// 将消息打包编码为标准的 5 字节前缀 gRPC 帧
    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(GRPC_FRAME_HEADER_SIZE + self.payload.len());
        buf.put_u8(if self.compressed { 1 } else { 0 });
        buf.put_u32(self.payload.len() as u32);
        buf.put_slice(&self.payload);
        buf.freeze()
    }

    /// 从字节流中尝试解析单个 gRPC 帧
    ///
    /// 若数据不足 5 字节或未收齐完整帧，返回 Ok(None)；
    /// 成功解析返回 Ok(Some((frame, consumed_bytes)))。
    pub fn decode(src: &mut Bytes) -> anyhow::Result<Option<Self>> {
        if src.len() < GRPC_FRAME_HEADER_SIZE {
            return Ok(None);
        }

        let compressed = src[0] != 0;
        let mut len_bytes = [0u8; 4];
        len_bytes.copy_from_slice(&src[1..5]);
        let msg_len = u32::from_be_bytes(len_bytes) as usize;

        if src.len() < GRPC_FRAME_HEADER_SIZE + msg_len {
            // 数据帧尚未接收完整
            return Ok(None);
        }

        // 推进并切片出 payload
        src.advance(GRPC_FRAME_HEADER_SIZE);
        let payload = src.split_to(msg_len);

        Ok(Some(Self {
            compressed,
            payload,
        }))
    }
}
