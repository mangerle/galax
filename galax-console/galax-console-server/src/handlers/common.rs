//! 控制台 handler 共享项:错误标记类型、错误响应生成器、内置插件元数据、会话辅助。
//!
//! 各资源 handler 子模块经 `use super::common::*` 引入这些共享项;
//! `load_config_or_err!` 宏定义在 [`crate::handlers`] 根,展开处依赖此处的
//! `internal_server_error`,故使用该宏的子模块需 `use super::common::*`。

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use std::time::Duration;

use crate::service::ApiResponse;

/// 业务冲突标记错误(重复创建、引用约束等)。
/// 在 modify_all 闭包内以 `anyhow::bail!(ConflictErr(..))` 抛出,
/// 由 [`map_store_err`] 精确 downcast 后映射为 400。
#[derive(Debug)]
pub(crate) struct ConflictErr(pub(crate) String);

impl std::fmt::Display for ConflictErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConflictErr {}

/// 目标不存在标记错误,由 [`map_store_err`] 映射为 404。
#[derive(Debug)]
pub(crate) struct NotFoundErr(pub(crate) String);

impl std::fmt::Display for NotFoundErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotFoundErr {}

/// 统一映射配置仓库写入错误:业务冲突 -> 400,目标不存在 -> 404,
/// 其余(语义校验失败 / IO 失败等) -> 500。
pub(crate) fn map_store_err(e: anyhow::Error) -> Response {
    if let Some(c) = e.downcast_ref::<ConflictErr>() {
        return bad_request(c.0.clone());
    }
    if let Some(n) = e.downcast_ref::<NotFoundErr>() {
        return not_found(n.0.clone());
    }
    log::error!("写入动态配置失败: {:?}", e);
    internal_server_error(format!("保存动态配置失败: {}", e))
}

pub(crate) struct BuiltInPluginMeta {
    pub(crate) name: &'static str,
    pub(crate) title: &'static str,
    pub(crate) description: &'static str,
    pub(crate) category: &'static str,
}

pub(crate) const BUILT_IN_PLUGINS: &[BuiltInPluginMeta] = &[
    BuiltInPluginMeta {
        name: "Header",
        title: "Header 头修饰 (Header)",
        description: "在请求或响应的不同阶段，进行追加、设置、覆盖或删除 HTTP 头操作。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "ApiSignature",
        title: "API 签名校验 (ApiSignature)",
        description: "针对客户端请求携带的签名及时间戳进行完整性与合法性校验。",
        category: "auth",
    },
    BuiltInPluginMeta {
        name: "CircuitBreaker",
        title: "熔断降级 (CircuitBreaker)",
        description: "对异常或响应过慢的路由服务进行主动拦截熔断，避免级联故障雪崩。",
        category: "security",
    },
    BuiltInPluginMeta {
        name: "Cors",
        title: "跨域配置 (Cors)",
        description: "为特定的路由或全局服务统一配置跨域资源共享 (CORS) 头访问规则。",
        category: "security",
    },
    BuiltInPluginMeta {
        name: "GrayRelease",
        title: "灰度发布 (GrayRelease)",
        description: "通过特定的请求头参数将部分流量智能分流路由到灰度版本物理上游。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "IPRestriction",
        title: "IP 访问控制 (IPRestriction)",
        description: "配置基于单个 IP 或子网 CIDR 的白名单或黑名单访问安全规则拦截。",
        category: "security",
    },
    BuiltInPluginMeta {
        name: "RateLimit",
        title: "限流保护 (RateLimit)",
        description: "基于令牌桶与滑动窗口算法限流，支持客户端 IP 或请求头细粒度频次限流。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "Redirect",
        title: "协议重定向 (Redirect)",
        description: "对特定的 HTTP 请求执行包含指定状态码的 URI 协议重定向跳转。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "RequestId",
        title: "链路唯一标识 (RequestId)",
        description: "网关自动为每个传入的 HTTP 请求生成并注入链路唯一跟踪的 Request-ID 头。",
        category: "security",
    },
    BuiltInPluginMeta {
        name: "BodySizeLimit",
        title: "Body 大小限制 (BodySizeLimit)",
        description: "流式累计请求体与响应体字节数，超出限额即截断。支持 chunked 请求体，防大 body 滥用与 OOM。",
        category: "security",
    },
    BuiltInPluginMeta {
        name: "Mock",
        title: "Mock 固定响应 (Mock)",
        description: "命中路由即短路返回固定状态码、响应体与响应头的模拟响应，支持固定或随机延迟，用于联调占位与容错测试。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "Jwt",
        title: "JWT 鉴权 (Jwt)",
        description: "校验 JWT 签名与 exp/nbf/iss/aud 声明，支持 HMAC/RSA/ECDSA/EdDSA 全算法，并可将指定 claims 注入下游请求头。",
        category: "auth",
    },
    BuiltInPluginMeta {
        name: "ApiKey",
        title: "API Key 鉴权 (ApiKey)",
        description: "校验请求头或 Query 参数中的 API Key 凭证，通过 $O(1)$ 常数时间哈希比对，支持 Client ID 注入与凭证自动剥离。",
        category: "auth",
    },
    BuiltInPluginMeta {
        name: "BasicAuth",
        title: "Basic Auth 账密鉴权 (BasicAuth)",
        description: "解析 HTTP 标准 Basic Base64 账密凭证，验证失败返回 401 提示框 Header，支持用户名注入与凭证自动剥离。",
        category: "auth",
    },
    BuiltInPluginMeta {
        name: "FaultInjection",
        title: "故障注入 (FaultInjection)",
        description: "为微服务容错性测试与混沌工程提供按概率注入响应延迟 (Delay) 与 HTTP 错误码短路 (Abort) 的能力。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "TrafficColoration",
        title: "全链路流量染色 (TrafficColoration)",
        description: "基于请求特征或 Header 提取染色标签，进行微服务物理节点软匹配、全链路 Header 透传与无匹配自动降级回退。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "CanarySplit",
        title: "金丝雀按比例切流 (CanarySplit)",
        description: "零 Header 依赖，纯粹按权重百分比进行新老物理节点的概率切流，包含目标节点全灭自动无缝降级与极值短路优化。",
        category: "traffic",
    },
];

/// 当前登录用户,由认证中间件解析后注入到请求扩展中供下游 handler 使用。
#[derive(Clone)]
pub struct CurrentUser {
    pub username: String,
    pub token: String,
}

/// 会话有效期:勾选"自动登录"为 7 天,否则为 1 小时。
pub(crate) fn session_ttl(remember: bool) -> Duration {
    if remember {
        Duration::from_secs(7 * 24 * 60 * 60)
    } else {
        Duration::from_secs(60 * 60)
    }
}

pub(crate) fn error_response(
    status: StatusCode,
    code: u16,
    message: impl Into<String>,
) -> Response {
    (
        status,
        Json(ApiResponse {
            code,
            data: (),
            message: message.into(),
        }),
    )
        .into_response()
}

pub(crate) fn bad_request(message: impl Into<String>) -> Response {
    error_response(StatusCode::BAD_REQUEST, 400, message)
}

pub(crate) fn unauthorized(message: impl Into<String>) -> Response {
    error_response(StatusCode::UNAUTHORIZED, 401, message)
}

pub(crate) fn not_found(message: impl Into<String>) -> Response {
    error_response(StatusCode::NOT_FOUND, 404, message)
}

pub(crate) fn internal_server_error(message: impl Into<String>) -> Response {
    error_response(StatusCode::INTERNAL_SERVER_ERROR, 500, message)
}
