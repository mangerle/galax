//! 静态资源站点请求执行器与响应编排。
//!
//! # 设计原理（Why）
//! 路由目标 `static://<site-id>` 在匹配阶段固化站点标识与 `alias` 裁剪段数，请求在
//! 前置插件链放行后进入本执行器完成“路径内部映射 -> 单次阻塞线程池同步解析/受限打开/
//! 小文件直读 -> 条件/Range 协商 -> 本地响应头插件装饰 -> 写回响应”全流程，不篡改全局
//! 请求 URI，保持访问日志与插件语义纯净。

mod open;
mod path;
mod resolve;
mod response;
mod stream;
#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use http::header::HeaderValue;
use log::warn;
use pingora::proxy::Session;

use super::ProxyErrorCode;
use super::RequestState;
use super::ctx::StreamAbortMeta;
use super::path::rewrite_static_resolve_path;
use super::protocol::LocalRouteHandler;
use super::static_http::{self, FileValidators, NegotiationHints, RangeDecision};
use crate::ProxyCtx;
use crate::engine::ProxyEngine;
use crate::static_site::StaticSiteRuntime;
use path::{ParsedRequestPath, PathParseOutcome, build_redirect_location, parse_request_path};
use resolve::{
    FilePayload, NotFoundFile, OpenedFile, TargetDecision, open_not_found_sync,
    resolve_and_open_sync,
};
use response::{
    FileResponseHeader, build_file_header, build_not_found_file_header, respond_file_not_found,
    respond_internal_error, respond_local_json, respond_method_not_allowed, write_not_modified,
    write_range_not_satisfiable, write_redirect, write_static_header,
};
use stream::{FileStream, stream_file_body};

/// Range 与条件协商计算后的响应计划。
struct NegotiatedRange {
    status: u16,
    content_length: u64,
    range_header: Option<String>,
    start_offset: u64,
}

/// 单次文件体写回的站点上下文（收敛站点标识、路径、长度与偏移参数）。
#[derive(Clone, Copy)]
struct FileWriteSpec<'a> {
    site_id: &'a str,
    serve_path: &'a Path,
    content_length: u64,
    start_offset: u64,
}

/// 已构建响应头与文件体载荷的统一写回计划。
struct FileWritePlan<'a> {
    spec: FileWriteSpec<'a>,
    header: pingora::http::ResponseHeader,
    payload: FilePayload,
}

/// 静态资源路由本地托管处理器（实现开放扩展点 [`LocalRouteHandler`]）。
///
/// 仅持有轻量的站点 ID 与 `alias` 裁剪段数，运行期从同代际 `GatewayGeneration::static_sites`
/// 查询 [`StaticSiteRuntime`]，使静态站点配置热更新无需重建显式路由树。
pub(crate) struct StaticRouteHandler {
    site_id: Arc<str>,
    alias_segments: Option<usize>,
}

impl StaticRouteHandler {
    pub(crate) fn new(site_id: Arc<str>, alias_segments: Option<usize>) -> Self {
        Self {
            site_id,
            alias_segments,
        }
    }
}

#[async_trait]
impl LocalRouteHandler for StaticRouteHandler {
    fn preserves_session_uri(&self) -> bool {
        true
    }

    fn needs_generation_anchor(&self) -> bool {
        true
    }

    fn on_route_matched(&self, ctx: &mut RequestState) {
        ctx.begin_local_streaming();
    }

    async fn handle(
        &self,
        _engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        handle_static_request(session, ctx, self.site_id.as_ref(), self.alias_segments).await
    }
}

/// 静态资源请求入口（在路由前置插件链执行之后调用）。
async fn handle_static_request(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    site_id: &str,
    alias_segments: Option<usize>,
) -> pingora::Result<()> {
    let site = resolve_matched_site(ctx, site_id)?;
    let is_head = match session.req_header().method {
        http::Method::GET => false,
        http::Method::HEAD => true,
        _ => return respond_method_not_allowed(session, ctx).await,
    };

    let parsed = {
        let req_header = session.req_header();
        let client_path = req_header.uri.path();
        let route = ctx.route();
        let strip_prefix = route.and_then(|r| r.strip_prefix);
        let strip_index = route.and_then(|r| r.strip_index);
        let resolve_path =
            rewrite_static_resolve_path(client_path, alias_segments, strip_prefix, strip_index);
        parse_request_path(resolve_path.as_ref())
    };
    let hints = NegotiationHints::from_headers_for_method(
        &session.req_header().headers,
        site.precompressed(),
        site.spa_fallback(),
        is_head,
    );

    let parsed = match parsed {
        PathParseOutcome::Valid(parsed) => parsed,
        PathParseOutcome::NotFound => {
            return respond_missing_target(session, ctx, &site, is_head).await;
        }
    };
    serve_parsed_request(session, ctx, &site, parsed, hints).await
}

/// 从当前代际快照中解析已匹配路由绑定的 [`StaticSiteRuntime`]。
fn resolve_matched_site(ctx: &ProxyCtx, site_id: &str) -> pingora::Result<Arc<StaticSiteRuntime>> {
    ctx.generation()
        .and_then(|generation| generation.static_sites().get(site_id))
        .cloned()
        .ok_or_else(|| ProxyErrorCode::RouteMissing.into_pingora_error())
}

/// 当请求路径在解析阶段即被拒绝时，按需在阻塞池打开自定义 404 页面或写出标准 JSON 404。
async fn respond_missing_target(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    site: &Arc<StaticSiteRuntime>,
    is_head: bool,
) -> pingora::Result<()> {
    if site.not_found().is_none() {
        return respond_file_not_found(session, ctx).await;
    }
    let site_cloned = Arc::clone(site);
    let custom = tokio::task::spawn_blocking(move || open_not_found_sync(&site_cloned, is_head))
        .await
        .ok()
        .flatten();
    respond_not_found_outcome(session, ctx, site, custom).await
}

/// 单次阻塞调度完成目标解析、受限打开与小文件直读，随后按决策异步写回响应。
async fn serve_parsed_request(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    site: &Arc<StaticSiteRuntime>,
    parsed: ParsedRequestPath,
    hints: NegotiationHints,
) -> pingora::Result<()> {
    let site_cloned = Arc::clone(site);
    let ParsedRequestPath {
        decoded,
        ends_with_slash,
    } = parsed;
    let decision = tokio::task::spawn_blocking(move || {
        resolve_and_open_sync(&site_cloned, &decoded, ends_with_slash, &hints)
    })
    .await;

    match decision {
        Ok(Ok(TargetDecision::File(opened))) => serve_opened_file(session, ctx, site, opened).await,
        Ok(Ok(TargetDecision::RedirectTrailingSlash)) => {
            respond_directory_redirect(session, ctx, site).await
        }
        Ok(Ok(TargetDecision::NotFound(custom))) => {
            respond_not_found_outcome(session, ctx, site, custom).await
        }
        Ok(Err(error)) => {
            warn!(
                "静态站点 [{}] 解析并打开请求路径 [{}] 失败: {}",
                site.id(),
                session.req_header().uri.path(),
                error
            );
            respond_internal_error(session, ctx).await
        }
        Err(join_error) => {
            warn!(
                "静态站点 [{}] 阻塞文件解析任务异常 [{}]: {}",
                site.id(),
                session.req_header().uri.path(),
                join_error
            );
            respond_internal_error(session, ctx).await
        }
    }
}

/// 写出目录缺失尾斜杠时的 301 重定向。
async fn respond_directory_redirect(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    site: &StaticSiteRuntime,
) -> pingora::Result<()> {
    let location = {
        let uri = &session.req_header().uri;
        build_redirect_location(uri.path(), uri.query())
    };
    match HeaderValue::from_str(&location) {
        Ok(value) => write_redirect(session, ctx, value).await,
        Err(error) => {
            warn!(
                "静态站点 [{}] 重定向 Location [{}] 非法: {}",
                site.id(),
                location,
                error
            );
            respond_local_json(
                session,
                ctx,
                400,
                &[],
                ("Bad Request", "目录重定向地址非法"),
            )
            .await
        }
    }
}

/// 写出自定义 404 静态页或标准 JSON 404。
async fn respond_not_found_outcome(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    site: &StaticSiteRuntime,
    custom: Option<NotFoundFile>,
) -> pingora::Result<()> {
    let Some(not_found) = custom else {
        return respond_file_not_found(session, ctx).await;
    };
    let header = build_not_found_file_header(site, &not_found)?;
    let spec = FileWriteSpec {
        site_id: site.id(),
        serve_path: &not_found.path,
        content_length: not_found.stat.len(),
        start_offset: 0,
    };
    write_file_response(
        session,
        ctx,
        FileWritePlan {
            spec,
            header,
            payload: not_found.payload,
        },
    )
    .await
}

/// 对已打开的普通文件执行条件协商、Range 求值与写回（小文件直读零拷贝或大文件分块流式）。
async fn serve_opened_file(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    site: &StaticSiteRuntime,
    opened: OpenedFile,
) -> pingora::Result<()> {
    let total_len = opened.stat.len();
    let validators = FileValidators::new(
        opened.stat.modified(),
        total_len,
        opened.representation.encoding(),
    );
    let mut header_spec = FileResponseHeader {
        site,
        representation: &opened.representation,
        relative_path: opened.relative_path.as_str(),
        validators: &validators,
        status: 200,
        content_length: total_len,
        range_header: None,
    };

    if static_http::is_not_modified_headers(&session.req_header().headers, &validators) {
        return write_not_modified(session, ctx, &header_spec).await;
    }
    let Some(negotiated) = negotiate_range(session, ctx, &header_spec, total_len).await? else {
        return Ok(());
    };
    header_spec.status = negotiated.status;
    header_spec.content_length = negotiated.content_length;
    header_spec.range_header = negotiated.range_header.as_deref();
    let header = build_file_header(&header_spec)?;
    let spec = FileWriteSpec {
        site_id: site.id(),
        serve_path: opened.representation.serve_path(),
        content_length: negotiated.content_length,
        start_offset: negotiated.start_offset,
    };
    write_file_response(
        session,
        ctx,
        FileWritePlan {
            spec,
            header,
            payload: opened.payload,
        },
    )
    .await
}

/// 统一写回文件响应：处理 HEAD/零长、按偏移切片或定位流式文件，并分派内联/流式写回。
async fn write_file_response(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    plan: FileWritePlan<'_>,
) -> pingora::Result<()> {
    let FileWritePlan {
        spec,
        header,
        payload,
    } = plan;
    let is_head = session.req_header().method == http::Method::HEAD;
    if is_head || spec.content_length == 0 {
        return write_static_header(session, ctx, header, true).await;
    }
    match payload {
        FilePayload::Inlined(bytes) => {
            let body = slice_inlined_payload(session, ctx, bytes, spec).await?;
            let Some(body) = body else {
                return Ok(());
            };
            write_static_header(session, ctx, header, false).await?;
            write_inlined_body(session, ctx, body, spec).await
        }
        FilePayload::Stream(file) => {
            let mut stream = FileStream::spawn(file, spec.start_offset, spec.content_length);
            if let Err(error) = stream.wait_ready().await {
                let _ = stream.reap().await;
                warn!(
                    "静态站点 [{}] 定位文件 [{}] 偏移 {} 失败: {}",
                    spec.site_id,
                    spec.serve_path.display(),
                    spec.start_offset,
                    error
                );
                return respond_internal_error(session, ctx).await;
            }
            if let Err(error) = write_static_header(session, ctx, header, false).await {
                let _ = stream.reap().await;
                return Err(error);
            }
            stream_with_error_log(session, ctx, stream, spec).await
        }
    }
}

/// 从阻塞阶段预读的小文件字节块中按 Range 偏移切出待写响应体。
async fn slice_inlined_payload(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    bytes: bytes::Bytes,
    spec: FileWriteSpec<'_>,
) -> pingora::Result<Option<bytes::Bytes>> {
    let Ok(start) = usize::try_from(spec.start_offset) else {
        return respond_internal_error(session, ctx).await.map(|_| None);
    };
    let Ok(length) = usize::try_from(spec.content_length) else {
        return respond_internal_error(session, ctx).await.map(|_| None);
    };
    let Some(end) = start.checked_add(length) else {
        return respond_internal_error(session, ctx).await.map(|_| None);
    };
    if end > bytes.len() {
        warn!(
            "静态站点 [{}] 预读文件 [{}] 长度 {} 小于待写响应区间 [{}, {})",
            spec.site_id,
            spec.serve_path.display(),
            bytes.len(),
            start,
            end
        );
        respond_internal_error(session, ctx).await?;
        return Ok(None);
    }
    Ok(Some(bytes.slice(start..end)))
}

/// 评估 Range / If-Range；越界时直接写回 416 并返回 `None`。
async fn negotiate_range(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    header_spec: &FileResponseHeader<'_>,
    total_len: u64,
) -> pingora::Result<Option<NegotiatedRange>> {
    match static_http::evaluate_range_headers(
        &session.req_header().headers,
        header_spec.validators,
        total_len,
    ) {
        RangeDecision::Unsatisfiable => {
            write_range_not_satisfiable(session, ctx, header_spec, total_len).await?;
            Ok(None)
        }
        RangeDecision::Partial { start, end } => Ok(Some(NegotiatedRange {
            status: 206,
            content_length: end.saturating_sub(start).saturating_add(1),
            range_header: Some(format!("bytes {start}-{end}/{total_len}")),
            start_offset: start,
        })),
        RangeDecision::Full => Ok(Some(NegotiatedRange {
            status: 200,
            content_length: total_len,
            range_header: None,
            start_offset: 0,
        })),
    }
}

/// 静态资源流式写回异常中断的协议元信息。
pub(super) const STATIC_STREAM_ABORT: StreamAbortMeta = StreamAbortMeta {
    metric_label: "static_stream_error",
    message: "静态响应流式传输异常中断",
};

/// 写出阻塞阶段已完整预读的小文件体，并在下游写失败时标记流式错误供指标/日志感知。
async fn write_inlined_body(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    body: bytes::Bytes,
    spec: FileWriteSpec<'_>,
) -> pingora::Result<()> {
    if let Err(error) = session.write_response_body(Some(body), true).await {
        ctx.mark_local_response_stream_failed(&STATIC_STREAM_ABORT);
        warn!(
            "静态站点 [{}] 写回文件 [{}] 响应体失败: {}",
            spec.site_id,
            spec.serve_path.display(),
            error
        );
        return Err(error);
    }
    Ok(())
}

/// 执行流式文件体写回，并在头已写出后遭遇读文件/截断/写回失败时标记异常状态并记录告警日志。
async fn stream_with_error_log(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    stream: FileStream,
    spec: FileWriteSpec<'_>,
) -> pingora::Result<()> {
    if let Err(error) = stream_file_body(session, stream).await {
        ctx.mark_local_response_stream_failed(&STATIC_STREAM_ABORT);
        warn!(
            "静态站点 [{}] 流式写回文件 [{}] 失败: {}",
            spec.site_id,
            spec.serve_path.display(),
            error
        );
        return Err(error);
    }
    Ok(())
}
