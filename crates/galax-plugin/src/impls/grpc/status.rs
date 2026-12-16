/// 标准 gRPC 状态码定义（规范基于 Google gRPC 协议）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum GrpcStatusCode {
    /// 成功（OK）
    Ok = 0,
    /// 操作已取消（CANCELLED）
    Cancelled = 1,
    /// 未知错误（UNKNOWN）
    Unknown = 2,
    /// 客户端请求参数无效（INVALID_ARGUMENT）
    InvalidArgument = 3,
    /// 请求超时（DEADLINE_EXCEEDED）
    DeadlineExceeded = 4,
    /// 请求的资源不存在（NOT_FOUND）
    NotFound = 5,
    /// 尝试创建的实体已存在（ALREADY_EXISTS）
    AlreadyExists = 6,
    /// 权限不足（PERMISSION_DENIED）
    PermissionDenied = 7,
    /// 资源耗尽或触发限流（RESOURCE_EXHAUSTED）
    ResourceExhausted = 8,
    /// 系统前置条件不满足（FAILED_PRECONDITION）
    FailedPrecondition = 9,
    /// 操作已中止（ABORTED）
    Aborted = 10,
    /// 超出有效取值范围（OUT_OF_RANGE）
    OutOfRange = 11,
    /// 服务或方法未实现（UNIMPLEMENTED）
    Unimplemented = 12,
    /// 内部系统故障（INTERNAL）
    Internal = 13,
    /// 服务暂时不可用（UNAVAILABLE）
    Unavailable = 14,
    /// 不可恢复的数据丢失或损坏（DATA_LOSS）
    DataLoss = 15,
    /// 请求未携带有效的认证凭据（UNAUTHENTICATED）
    Unauthenticated = 16,
}

impl GrpcStatusCode {
    /// 从数字数值还原 gRPC 状态码
    pub fn from_u32(code: u32) -> Self {
        match code {
            0 => GrpcStatusCode::Ok,
            1 => GrpcStatusCode::Cancelled,
            2 => GrpcStatusCode::Unknown,
            3 => GrpcStatusCode::InvalidArgument,
            4 => GrpcStatusCode::DeadlineExceeded,
            5 => GrpcStatusCode::NotFound,
            6 => GrpcStatusCode::AlreadyExists,
            7 => GrpcStatusCode::PermissionDenied,
            8 => GrpcStatusCode::ResourceExhausted,
            9 => GrpcStatusCode::FailedPrecondition,
            10 => GrpcStatusCode::Aborted,
            11 => GrpcStatusCode::OutOfRange,
            12 => GrpcStatusCode::Unimplemented,
            13 => GrpcStatusCode::Internal,
            14 => GrpcStatusCode::Unavailable,
            15 => GrpcStatusCode::DataLoss,
            16 => GrpcStatusCode::Unauthenticated,
            _ => GrpcStatusCode::Unknown,
        }
    }

    /// 获取状态码的英文标准名称
    pub fn as_str(&self) -> &'static str {
        match self {
            GrpcStatusCode::Ok => "OK",
            GrpcStatusCode::Cancelled => "CANCELLED",
            GrpcStatusCode::Unknown => "UNKNOWN",
            GrpcStatusCode::InvalidArgument => "INVALID_ARGUMENT",
            GrpcStatusCode::DeadlineExceeded => "DEADLINE_EXCEEDED",
            GrpcStatusCode::NotFound => "NOT_FOUND",
            GrpcStatusCode::AlreadyExists => "ALREADY_EXISTS",
            GrpcStatusCode::PermissionDenied => "PERMISSION_DENIED",
            GrpcStatusCode::ResourceExhausted => "RESOURCE_EXHAUSTED",
            GrpcStatusCode::FailedPrecondition => "FAILED_PRECONDITION",
            GrpcStatusCode::Aborted => "ABORTED",
            GrpcStatusCode::OutOfRange => "OUT_OF_RANGE",
            GrpcStatusCode::Unimplemented => "UNIMPLEMENTED",
            GrpcStatusCode::Internal => "INTERNAL",
            GrpcStatusCode::Unavailable => "UNAVAILABLE",
            GrpcStatusCode::DataLoss => "DATA_LOSS",
            GrpcStatusCode::Unauthenticated => "UNAUTHENTICATED",
        }
    }

    /// 获取状态码的中文描述
    pub fn description_zh(&self) -> &'static str {
        match self {
            GrpcStatusCode::Ok => "请求成功",
            GrpcStatusCode::Cancelled => "操作已被客户端或服务端取消",
            GrpcStatusCode::Unknown => "未知的上游系统异常",
            GrpcStatusCode::InvalidArgument => "客户端请求参数不合法",
            GrpcStatusCode::DeadlineExceeded => "请求处理超时",
            GrpcStatusCode::NotFound => "目标资源未找到",
            GrpcStatusCode::AlreadyExists => "创建的资源已存在",
            GrpcStatusCode::PermissionDenied => "访问权限不足",
            GrpcStatusCode::ResourceExhausted => "上游资源耗尽或已触发限流",
            GrpcStatusCode::FailedPrecondition => "系统前置条件不满足",
            GrpcStatusCode::Aborted => "并发冲突导致操作已中止",
            GrpcStatusCode::OutOfRange => "参数超出合法范围",
            GrpcStatusCode::Unimplemented => "目标方法或服务未实现",
            GrpcStatusCode::Internal => "上游系统内部严重错误",
            GrpcStatusCode::Unavailable => "上游服务暂时不可用",
            GrpcStatusCode::DataLoss => "严重数据损坏或丢失",
            GrpcStatusCode::Unauthenticated => "未提供有效的认证凭据",
        }
    }

    /// 将 gRPC 状态码映射为等价的 HTTP 状态码
    pub fn to_http_status(&self) -> u16 {
        match self {
            GrpcStatusCode::Ok => 200,
            GrpcStatusCode::Cancelled => 499,
            GrpcStatusCode::Unknown => 500,
            GrpcStatusCode::InvalidArgument => 400,
            GrpcStatusCode::DeadlineExceeded => 504,
            GrpcStatusCode::NotFound => 404,
            GrpcStatusCode::AlreadyExists => 409,
            GrpcStatusCode::PermissionDenied => 403,
            GrpcStatusCode::ResourceExhausted => 429,
            GrpcStatusCode::FailedPrecondition => 400,
            GrpcStatusCode::Aborted => 409,
            GrpcStatusCode::OutOfRange => 400,
            GrpcStatusCode::Unimplemented => 501,
            GrpcStatusCode::Internal => 500,
            GrpcStatusCode::Unavailable => 503,
            GrpcStatusCode::DataLoss => 500,
            GrpcStatusCode::Unauthenticated => 401,
        }
    }
}
