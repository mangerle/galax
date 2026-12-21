//! Kubernetes API HTTP 客户端错误类型定义。

use std::fmt;

/// K8s HTTP 请求错误分类，供上层精准映射为配置存储或服务发现领域错误。
#[derive(Debug)]
pub enum K8sHttpError {
    /// 请求超时。
    Timeout { operation: String, timeout_ms: u64 },
    /// API Server 返回非 2xx HTTP 状态码（保留精确状态码供 404/409/410 分支处理）。
    HttpStatus { status: u16, message: String },
    /// 配置或凭据初始化/网络/反序列化异常。
    Other(String),
}

impl K8sHttpError {
    /// 若错误来自非 2xx HTTP 响应，返回对应状态码。
    #[inline]
    pub fn status_code(&self) -> Option<u16> {
        match self {
            Self::HttpStatus { status, .. } => Some(*status),
            _ => None,
        }
    }

    #[inline]
    pub fn is_not_found(&self) -> bool {
        self.status_code() == Some(404)
    }

    #[inline]
    pub fn is_conflict(&self) -> bool {
        self.status_code() == Some(409)
    }

    #[inline]
    pub fn is_gone(&self) -> bool {
        self.status_code() == Some(410)
    }
}

impl fmt::Display for K8sHttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout {
                operation,
                timeout_ms,
            } => write!(f, "{operation} 超时（{timeout_ms}ms）"),
            Self::HttpStatus { message, .. } => f.write_str(message),
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for K8sHttpError {}
