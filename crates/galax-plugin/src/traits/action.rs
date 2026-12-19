//! 插件钩子返回类型与动作定义。

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use std::borrow::Cow;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::plugin_error::PluginResult;

/// 异步插件钩子装箱 Future 类型。
pub type BoxHookFuture<'a, T> = Pin<Box<dyn Future<Output = PluginResult<T>> + Send + 'a>>;

/// 同步优先、按需异步的插件钩子返回值。
///
/// 绝大多数纯内存插件可直接返回 [`HookOutput::Ready`]，彻底避免每请求 `Box::pin` 堆分配；
/// 仅在确实需要挂起 `.await`（如人工延迟、线程池卸载）时返回 [`HookOutput::Pending`]。
pub enum HookOutput<'a, T> {
    Ready(PluginResult<T>),
    Pending(BoxHookFuture<'a, T>),
}

impl<'a, T> HookOutput<'a, T> {
    #[inline]
    pub fn ready(res: PluginResult<T>) -> Self {
        Self::Ready(res)
    }

    #[inline]
    pub fn pending<F>(fut: F) -> Self
    where
        F: Future<Output = PluginResult<T>> + Send + 'a,
    {
        Self::Pending(Box::pin(fut))
    }

    /// 消费并解析钩子结果（同步分支零轮询开销）。
    #[inline]
    pub async fn resolve(self) -> PluginResult<T> {
        match self {
            Self::Ready(res) => res,
            Self::Pending(fut) => fut.await,
        }
    }
}

/// 预编译的短路响应头条目，直接在配置期持有强类型 `(HeaderName, HeaderValue)`。
///
/// # 设计原理（Why）
/// 过去使用 `Arc<[(String, String)]>` 时，`CorsPlugin`、`ResponseCachePlugin` 等插件
/// 在热路径不得不把预编译头转回堆 `String`，响应写回函数还要重新执行 `from_str` 解析校验；
/// 改为强类型 `(HeaderName, HeaderValue)` 后，`HeaderValue` 内部基于引用计数 `Bytes` 零分配复用，
/// 写回阶段也可直接附加响应头而跳过重复校验。
pub type ShortCircuitHeader = (HeaderName, HeaderValue);

/// 插件短路响应头共享切片类型（不可变共享，消除静态响应插件每请求克隆的堆分配）。
pub type ShortCircuitHeaders = Arc<[ShortCircuitHeader]>;

/// 插件在 `request_filter` 阶段的执行决策流。
#[derive(Debug, Clone, PartialEq)]
pub enum PluginAction {
    /// 允许请求继续向下传递。
    Continue,
    /// 主动短路拦截请求，并声明状态码、响应体、可选响应头与拦截原因。
    ShortCircuit {
        status: u16,
        body: Bytes,
        headers: Option<ShortCircuitHeaders>,
        reason: Option<Cow<'static, str>>,
    },
}

/// 响应体阶段可表达的唯一决策。
///
/// 响应头已经发出后，插件不能再声明新的 HTTP 状态码、响应头或完整响应体；
/// 因此该阶段只允许继续传输或截断后续响应体。
#[derive(Debug, Clone, PartialEq)]
pub enum ResponseBodyAction {
    /// 继续传输当前响应体块。
    Continue,
    /// 截断响应体并终止当前下游流。
    Truncate { reason: Cow<'static, str> },
}

impl PluginAction {
    /// 预序列化标准格式的短路 JSON 响应体（`{"error": ..., "message": ...}`）。
    ///
    /// # 设计原理（Why）
    /// 将错误响应的 JSON 结构收敛到单一原语，既供 `reject` / `reject_with_reason` 复用，
    /// 也允许高并发插件在初始化阶段预生成不可变 `Bytes` 并在热路径零分配复用。
    pub fn reject_json_bytes(error: &str, message: &str) -> Bytes {
        #[derive(serde::Serialize)]
        struct RejectBody<'a> {
            error: &'a str,
            message: &'a str,
        }
        let body = serde_json::to_vec(&RejectBody { error, message })
            .unwrap_or_else(|_| br#"{"error":"Internal Server Error","message":""}"#.to_vec());
        Bytes::from(body)
    }

    /// 统一生成标准格式的短路 JSON 响应体。
    pub fn reject(status: u16, error: impl Into<Cow<'static, str>>, message: &str) -> Self {
        let error = error.into();
        let body = Self::reject_json_bytes(error.as_ref(), message);
        let reason = if message.is_empty() {
            error
        } else {
            Cow::Owned(format!("{error}: {message}"))
        };
        Self::ShortCircuit {
            status,
            body,
            headers: None,
            reason: Some(reason),
        }
    }

    /// 统一生成带自定义拦截原因的短路 JSON 响应体。
    pub fn reject_with_reason(
        status: u16,
        error: &str,
        message: &str,
        reason: impl Into<Cow<'static, str>>,
    ) -> Self {
        let body = Self::reject_json_bytes(error, message);
        Self::ShortCircuit {
            status,
            body,
            headers: None,
            reason: Some(reason.into()),
        }
    }
}
