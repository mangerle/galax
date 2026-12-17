//! 静态资源站点请求执行器与响应编排。
//!
//! # 设计原理（Why）
//! 路由目标 `static://<site-id>` 在匹配阶段已固化到 `CompiledRoute.static_target`，请求在
//! 前置插件链放行后进入本执行器直接读取本地文件并流式写回，不经过网络上游。模块按职责
//! 拆分为路径解析、目标解析、受限打开、响应写回与流式读取子模块，顶层仅负责生命周期编排。

mod open;
mod path;
mod resolve;
mod response;
mod stream;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;

use galax_model::PrecompressedEncoding;
use http::header::HeaderValue;
use log::warn;
use pingora::proxy::Session;
use tokio::io::AsyncSeekExt;

use super::proxy_err;
use super::static_http::{self, FileValidators, RangeDecision, RequestNegotiation};
use crate::ProxyCtx;
use crate::static_site::StaticSiteRuntime;
use open::{OpenedStaticFile, open_static_file};
use path::{ParsedRequestPath, PathParseOutcome, build_redirect_location, parse_request_path};
use resolve::{TargetDecision, resolve_target, select_representation};
use response::{
    build_file_header, respond_error_json, respond_internal_error, respond_method_not_allowed,
    respond_not_found, write_not_modified, write_range_not_satisfiable, write_redirect,
    write_static_header,
};
use stream::stream_file_body;

/// 最终响应的文件表示（可能为预压缩变体）。
///
/// 元数据不在解析阶段固化：真正响应前会受限打开文件并以文件描述符上的最新 metadata
/// 计算 Content-Length / ETag / Range，避免解析与打开之间的竞态导致头体不一致。
struct Representation {
    /// 基础资源路径（用于 MIME 推导与缓存规则匹配语义）。
    base_path: PathBuf,
    /// 实际读取的磁盘路径（预压缩启用时指向 `.br` / `.gz` 变体）。
    serve_path: PathBuf,
    /// 命中预压缩变体时的编码标识。
    encoding: Option<PrecompressedEncoding>,
}

/// 文件响应选项。
#[derive(Clone, Copy)]
struct FileOptions<'a> {
    status: u16,
    /// 实际服务文件相对站点 root 的路径，用于 Cache-Control 前缀规则匹配。
    relative_path: &'a str,
    conditional: bool,
    range: bool,
}

/// 构造单次文件响应所需的只读参数集合（收敛多参列表，避免长参数签名）。
struct FileSpec<'a> {
    site: &'a StaticSiteRuntime,
    representation: &'a Representation,
    options: FileOptions<'a>,
    negotiation: &'a RequestNegotiation,
}

/// 单次文件响应的完整上下文。
struct FileContext<'a> {
    site: &'a StaticSiteRuntime,
    representation: &'a Representation,
    options: FileOptions<'a>,
    validators: FileValidators,
    negotiation: &'a RequestNegotiation,
}

impl<'a> FileContext<'a> {
    /// 基于已受限打开文件的元数据生成校验器与响应上下文。
    fn from_spec(spec: FileSpec<'a>, metadata: &std::fs::Metadata) -> Self {
        let encoding_suffix = spec
            .representation
            .encoding
            .map(|encoding| format!("-{}", encoding.http_token()))
            .unwrap_or_default();
        let validators =
            FileValidators::new(metadata.modified().ok(), metadata.len(), &encoding_suffix);
        Self {
            site: spec.site,
            representation: spec.representation,
            options: spec.options,
            validators,
            negotiation: spec.negotiation,
        }
    }
}

/// 静态资源请求入口（在路由前置插件链执行之后调用）。
pub(crate) async fn handle_static_request(
    session: &mut Session,
    ctx: &mut ProxyCtx,
) -> pingora::Result<()> {
    let Some(site) = ctx
        .matched_entry
        .as_ref()
        .and_then(|entry| entry.payload.static_target.as_ref())
        .map(|target| Arc::clone(&target.site))
    else {
        return Err(pingora::Error::new_str(proxy_err::ROUTE_MISSING));
    };
    let method = session.req_header().method.clone();
    if method != http::Method::GET && method != http::Method::HEAD {
        return respond_method_not_allowed(session, ctx).await;
    }
    let resolve_path = session.req_header().uri.path().to_string();
    let client_path = ctx
        .original_request_path()
        .unwrap_or(resolve_path.as_str())
        .to_string();
    let query = session.req_header().uri.query().map(str::to_string);
    let negotiation = RequestNegotiation::from_headers(&session.req_header().headers);
    let parsed = match parse_request_path(&resolve_path, client_path, query) {
        PathParseOutcome::Valid(parsed) => parsed,
        PathParseOutcome::NotFound => {
            return respond_not_found(session, ctx, &site, &negotiation).await;
        }
    };
    serve_parsed_request(session, ctx, &site, parsed, &negotiation).await
}

/// 流程编排：解析目标、选择预压缩表示或重定向/404/500 响应。
async fn serve_parsed_request(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    site: &Arc<StaticSiteRuntime>,
    parsed: ParsedRequestPath,
    negotiation: &RequestNegotiation,
) -> pingora::Result<()> {
    match resolve_target(site, &parsed, negotiation).await {
        Ok(TargetDecision::File {
            file,
            relative_path,
        }) => match select_representation(site, file, negotiation).await {
            Ok(representation) => {
                let spec = FileSpec {
                    site,
                    representation: &representation,
                    options: FileOptions {
                        status: 200,
                        relative_path: &relative_path,
                        conditional: true,
                        range: true,
                    },
                    negotiation,
                };
                serve_file(session, ctx, spec).await
            }
            Err(error) => {
                warn!(
                    "静态站点 [{}] 选择静态资源表示失败 [{}]: {}",
                    site.id, parsed.raw_path, error
                );
                respond_internal_error(session, ctx).await
            }
        },
        Ok(TargetDecision::RedirectTrailingSlash) => {
            let location = build_redirect_location(&parsed.raw_path, parsed.query.as_deref());
            match HeaderValue::from_str(&location) {
                Ok(value) => write_redirect(session, ctx, value).await,
                Err(error) => {
                    warn!(
                        "静态站点 [{}] 重定向 Location [{}] 非法: {}",
                        site.id, location, error
                    );
                    respond_error_json(
                        session,
                        ctx,
                        400,
                        Vec::new(),
                        "Bad Request",
                        "目录重定向地址非法",
                    )
                    .await
                }
            }
        }
        Ok(TargetDecision::NotFound) => respond_not_found(session, ctx, site, negotiation).await,
        Err(error) => {
            warn!(
                "静态站点 [{}] 解析请求路径 [{}] 失败: {}",
                site.id, parsed.raw_path, error
            );
            respond_internal_error(session, ctx).await
        }
    }
}

/// 已通过受限打开并确认为普通文件的句柄与元数据。
struct OpenedFile {
    file: tokio::fs::File,
    metadata: std::fs::Metadata,
}

/// 条件协商与 Range 求值后的响应计划。
struct NegotiatedResponse {
    status: u16,
    content_length: u64,
    range_header: Option<String>,
    start_offset: u64,
}

/// 写出标准 404 JSON 响应（文件缺失/被替换为符号链接/非普通文件统一语义）。
async fn respond_file_not_found(session: &mut Session, ctx: &mut ProxyCtx) -> pingora::Result<()> {
    respond_error_json(
        session,
        ctx,
        404,
        Vec::new(),
        "Not Found",
        "请求的静态资源不存在",
    )
    .await
}

/// 受限打开目标文件、读取描述符元数据并校验为普通文件；失败路径直接写出对应错误响应。
async fn open_file_for_response(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    spec: &FileSpec<'_>,
) -> pingora::Result<Option<OpenedFile>> {
    let site = spec.site;
    let serve_path = &spec.representation.serve_path;
    let file = match open_static_file(site, serve_path).await {
        Ok(OpenedStaticFile::File(file)) => file,
        Ok(OpenedStaticFile::Unavailable) => {
            respond_file_not_found(session, ctx).await?;
            return Ok(None);
        }
        Err(error) => {
            warn!(
                "静态站点 [{}] 打开文件 [{}] 失败: {}",
                site.id,
                serve_path.display(),
                error
            );
            respond_internal_error(session, ctx).await?;
            return Ok(None);
        }
    };
    let metadata = match file.metadata().await {
        Ok(metadata) => metadata,
        Err(error) => {
            warn!(
                "静态站点 [{}] 读取文件 [{}] 元数据失败: {}",
                site.id,
                serve_path.display(),
                error
            );
            respond_internal_error(session, ctx).await?;
            return Ok(None);
        }
    };
    if !metadata.is_file() {
        respond_file_not_found(session, ctx).await?;
        return Ok(None);
    }
    Ok(Some(OpenedFile { file, metadata }))
}

/// 评估条件协商与 Range：已直接写出 304/416 时返回 `None`，否则返回后续写回计划。
async fn negotiate_file_response(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    context: &FileContext<'_>,
    total_len: u64,
) -> pingora::Result<Option<NegotiatedResponse>> {
    if context.options.conditional
        && static_http::is_not_modified(context.negotiation, &context.validators)
    {
        write_not_modified(session, ctx, context).await?;
        return Ok(None);
    }
    let range_decision = if context.options.range {
        static_http::evaluate_range(
            context.negotiation.range.as_deref(),
            context.negotiation.if_range.as_deref(),
            &context.validators,
            total_len,
        )
    } else {
        RangeDecision::Full
    };
    match range_decision {
        RangeDecision::Unsatisfiable => {
            write_range_not_satisfiable(session, ctx, context, total_len).await?;
            Ok(None)
        }
        RangeDecision::Partial { start, end } => Ok(Some(NegotiatedResponse {
            status: 206,
            content_length: end.saturating_sub(start).saturating_add(1),
            range_header: Some(format!("bytes {start}-{end}/{total_len}")),
            start_offset: start,
        })),
        RangeDecision::Full => Ok(Some(NegotiatedResponse {
            status: context.options.status,
            content_length: total_len,
            range_header: None,
            start_offset: 0,
        })),
    }
}

/// 写出协商后的响应头并按需定位偏移、分块流式写回文件体。
async fn write_file_response(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    context: &FileContext<'_>,
    mut file: tokio::fs::File,
    response: NegotiatedResponse,
) -> pingora::Result<()> {
    let is_head = session.req_header().method == http::Method::HEAD;
    if is_head || response.content_length == 0 {
        let header = build_file_header(
            context,
            response.status,
            response.content_length,
            response.range_header.as_deref(),
        )?;
        return write_static_header(session, ctx, header, true, response.status).await;
    }
    if response.start_offset > 0
        && let Err(error) = file
            .seek(std::io::SeekFrom::Start(response.start_offset))
            .await
    {
        warn!(
            "静态站点 [{}] 定位文件 [{}] 偏移 {} 失败: {}",
            context.site.id,
            context.representation.serve_path.display(),
            response.start_offset,
            error
        );
        return respond_internal_error(session, ctx).await;
    }
    let header = build_file_header(
        context,
        response.status,
        response.content_length,
        response.range_header.as_deref(),
    )?;
    write_static_header(session, ctx, header, false, response.status).await?;
    stream_file_body(session, file, response.content_length).await
}

/// 写入静态文件响应：打开校验、条件协商/Range 与分块流式写回的顶层编排。
async fn serve_file(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    spec: FileSpec<'_>,
) -> pingora::Result<()> {
    let Some(opened) = open_file_for_response(session, ctx, &spec).await? else {
        return Ok(());
    };
    let OpenedFile { file, metadata } = opened;
    let total_len = metadata.len();
    let context = FileContext::from_spec(spec, &metadata);
    let Some(response) = negotiate_file_response(session, ctx, &context, total_len).await? else {
        return Ok(());
    };
    write_file_response(session, ctx, &context, file, response).await
}
