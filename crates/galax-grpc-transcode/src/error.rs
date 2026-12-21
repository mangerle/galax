//! gRPC 自动转码领域错误定义。

use thiserror::Error;

/// HTTP/JSON ↔ gRPC 自动转码错误枚举。
#[derive(Debug, Error)]
pub enum TranscodeError {
    #[error("加载 Protobuf 描述符 [{source_desc}] 失败: {reason}")]
    DescriptorLoad { source_desc: String, reason: String },
    #[error("转码规则配置非法 [{service_id}]: {reason}")]
    InvalidBinding { service_id: String, reason: String },
    #[error("HTTP 请求转码为 Protobuf 失败 [{method}]: {reason}")]
    RequestEncode { method: String, reason: String },
    #[error("gRPC 响应帧解码失败 [{method}]: {reason}")]
    ResponseDecode { method: String, reason: String },
    #[error("gRPC 响应帧体积超过安全上限 ({actual} > {limit} 字节)")]
    FrameTooLarge { actual: usize, limit: usize },
    #[error("gRPC 响应帧解码器已进入终态，拒绝继续输入数据")]
    DecoderAborted,
    #[error("当前不支持压缩的 gRPC 响应帧 (compressed flag={flag})")]
    UnsupportedCompression { flag: u8 },
}

pub type TranscodeResult<T> = Result<T, TranscodeError>;
