//! 实时流量透视（Tap）控制面 SSE 代理端点：将指定在线网关节点的 `/internal/tap` 流转发至管理端浏览器。

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::Stream;
use serde::Deserialize;
use tokio::sync::OwnedSemaphorePermit;

use super::common::*;
use crate::server::AppState;

/// 绑定并发许可的 SSE 响应流包装器：流正常结束或客户端断开 Drop 时自动归还并发配额。
struct PermitGuardedStream<S> {
    inner: S,
    _permit: OwnedSemaphorePermit,
}

impl<S: Stream + Unpin> Stream for PermitGuardedStream<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

/// 管理端实时流量透视查询参数。
#[derive(Debug, Deserialize)]
pub struct TapStreamQuery {
    /// 目标节点 ID（留空时自动选择最新心跳的在线节点）。
    #[serde(default)]
    pub node_id: Option<String>,
    /// 可选路由 ID 过滤。
    #[serde(default)]
    pub route: Option<String>,
    /// 可选 HTTP 方法过滤。
    #[serde(default)]
    pub method: Option<String>,
    /// 可选最小状态码过滤（如 400、500）。
    #[serde(default)]
    pub status_min: Option<u16>,
    /// 可选请求头过滤（`Header` 或 `Header=Value`）。
    #[serde(default)]
    pub header: Option<String>,
}

/// 代理网关数据面 `/internal/tap` SSE 事件流至控制台前端（受管理员鉴权与并发连接数上限保护）。
pub async fn stream_traffic_tap(
    State(state): State<Arc<AppState>>,
    Query(query): Query<TapStreamQuery>,
) -> Result<Response, ApiError> {
    let permit = state
        .tap_semaphore
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            ApiError::too_many_requests(
                "实时流量透视并发连接数已达上限，请关闭其他透视标签页后重试",
            )
        })?;

    let mut filters: Vec<(&str, String)> = Vec::new();
    if let Some(ref r) = query.route
        && !r.trim().is_empty()
    {
        filters.push(("route", r.trim().to_string()));
    }
    if let Some(ref m) = query.method
        && !m.trim().is_empty()
    {
        filters.push(("method", m.trim().to_ascii_uppercase()));
    }
    if let Some(code) = query.status_min {
        filters.push(("status_min", code.to_string()));
    }
    if let Some(ref h) = query.header
        && !h.trim().is_empty()
    {
        filters.push(("header", h.trim().to_string()));
    }

    let upstream_resp = state
        .runtime_client()
        .open_tap_stream(query.node_id.as_deref(), &filters)
        .await
        .map_err(|err| map_runtime_error("建立实时流量透视 SSE 流失败", err))?;

    let stream = PermitGuardedStream {
        inner: upstream_resp.bytes_stream(),
        _permit: permit,
    };
    let body = Body::from_stream(stream);
    let response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .body(body)
        .map_err(|err| ApiError::internal("构建 SSE 响应失败", err))?;
    Ok(response.into_response())
}
