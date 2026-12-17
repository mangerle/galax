//! 静态资源响应头构造与 304/416/301/错误 JSON 写回。

use http::header::{self, HeaderName, HeaderValue};
use pingora::http::ResponseHeader;
use pingora::proxy::Session;

use super::resolve::resolve_file;
use super::{FileContext, FileOptions, FileSpec, Representation, serve_file};
use crate::ProxyCtx;
use crate::error::{GatewayErrorResponse, respond_short_circuit};
use crate::proxy::static_http::{self, RequestNegotiation};
use crate::static_site::StaticSiteRuntime;

/// 构造文件响应头（Content-Type/Content-Length/校验头/缓存头/编码头）。
pub(super) fn build_file_header(
    context: &FileContext<'_>,
    status: u16,
    content_length: u64,
    range_header: Option<&str>,
) -> pingora::Result<ResponseHeader> {
    let mut header = build_header(status)?;
    let content_type = static_http::content_type_for(&context.representation.base_path);
    insert_str_header(
        &mut header,
        header::CONTENT_TYPE,
        &content_type,
        "写入 Content-Type 响应头失败",
    )?;
    insert_str_header(
        &mut header,
        header::CONTENT_LENGTH,
        &content_length.to_string(),
        "写入 Content-Length 响应头失败",
    )?;
    // 与 Nginx 行为对齐：完整 200 响应声明支持 Range，206 响应由 Content-Range 表达区间。
    if context.options.range && status != 206 {
        insert_owned_header(
            &mut header,
            header::ACCEPT_RANGES,
            HeaderValue::from_static("bytes"),
        )?;
    }
    if let Some(range_header) = range_header {
        insert_str_header(
            &mut header,
            header::CONTENT_RANGE,
            range_header,
            "写入 Content-Range 响应头失败",
        )?;
    }
    if let Some(encoding) = context.representation.encoding {
        insert_owned_header(
            &mut header,
            header::CONTENT_ENCODING,
            HeaderValue::from_static(encoding.http_token()),
        )?;
    }
    append_validator_headers(&mut header, context)?;
    Ok(header)
}

/// 追加 ETag/Last-Modified/Cache-Control、站点附加头与 Vary 协商头。
fn append_validator_headers(
    header: &mut ResponseHeader,
    context: &FileContext<'_>,
) -> pingora::Result<()> {
    insert_str_header(
        header,
        header::ETAG,
        &context.validators.etag,
        "写入 ETag 响应头失败",
    )?;
    if let Some(last_modified) = context.validators.last_modified.as_deref() {
        insert_str_header(
            header,
            header::LAST_MODIFIED,
            last_modified,
            "写入 Last-Modified 响应头失败",
        )?;
    }
    if let Some(cache_control) = context
        .site
        .cache_control_for(context.options.relative_path)
    {
        insert_owned_header(header, header::CACHE_CONTROL, cache_control.clone())?;
    }
    for (name, value) in &context.site.headers {
        insert_owned_header(header, name.clone(), value.clone())?;
    }
    if !context.site.precompressed.is_empty() {
        insert_owned_header(
            header,
            header::VARY,
            HeaderValue::from_static("Accept-Encoding"),
        )?;
    }
    Ok(())
}

/// 写回 304 Not Modified（仅带缓存校验相关响应头，无响应体）。
pub(super) async fn write_not_modified(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    context: &FileContext<'_>,
) -> pingora::Result<()> {
    let mut header = build_header(304)?;
    append_validator_headers(&mut header, context)?;
    write_static_header(session, ctx, header, true, 304).await
}

/// 写回 416 Range Not Satisfiable 并携带 `Content-Range: bytes */<len>`。
pub(super) async fn write_range_not_satisfiable(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    context: &FileContext<'_>,
    total_len: u64,
) -> pingora::Result<()> {
    let mut header = build_header(416)?;
    let content_range = format!("bytes */{total_len}");
    insert_str_header(
        &mut header,
        header::CONTENT_RANGE,
        &content_range,
        "写入 Content-Range 响应头失败",
    )?;
    insert_str_header(
        &mut header,
        header::CONTENT_LENGTH,
        "0",
        "写入 Content-Length 响应头失败",
    )?;
    if let Some(encoding) = context.representation.encoding {
        insert_owned_header(
            &mut header,
            header::CONTENT_ENCODING,
            HeaderValue::from_static(encoding.http_token()),
        )?;
    }
    append_validator_headers(&mut header, context)?;
    write_static_header(session, ctx, header, true, 416).await
}

/// 写回目录尾斜杠重定向响应。
pub(super) async fn write_redirect(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    location: HeaderValue,
) -> pingora::Result<()> {
    let mut header = build_header(301)?;
    insert_owned_header(&mut header, header::LOCATION, location)?;
    write_static_header(session, ctx, header, true, 301).await
}

/// 写回 404：优先返回站点配置的自定义 404 静态页，缺省返回标准 JSON 错误。
pub(super) async fn respond_not_found(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    site: &StaticSiteRuntime,
    negotiation: &RequestNegotiation,
) -> pingora::Result<()> {
    if let Some(not_found) = site.not_found.as_deref() {
        let candidate = site.root.join(not_found);
        match resolve_file(&site.root, &candidate).await {
            Ok(Some(file)) => {
                let representation = Representation {
                    base_path: file.path.clone(),
                    serve_path: file.path,
                    encoding: None,
                };
                let spec = FileSpec {
                    site,
                    representation: &representation,
                    options: FileOptions {
                        status: 404,
                        relative_path: not_found,
                        conditional: false,
                        range: false,
                    },
                    negotiation,
                };
                return serve_file(session, ctx, spec).await;
            }
            Ok(None) => {}
            Err(error) => {
                log::debug!(
                    "静态站点 [{}] 读取 not_found 文件 [{}] 失败，回退标准 404 响应: {}",
                    site.id,
                    not_found,
                    error
                );
            }
        }
    }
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

/// 写回 405 Method Not Allowed（仅允许 GET / HEAD）。
pub(super) async fn respond_method_not_allowed(
    session: &mut Session,
    ctx: &mut ProxyCtx,
) -> pingora::Result<()> {
    let headers = vec![(header::ALLOW, HeaderValue::from_static("GET, HEAD"))];
    respond_error_json(
        session,
        ctx,
        405,
        headers,
        "Method Not Allowed",
        "静态资源路由仅支持 GET 与 HEAD 方法",
    )
    .await
}

/// 写回 500 内部错误（文件 IO 失败等）。
pub(super) async fn respond_internal_error(
    session: &mut Session,
    ctx: &mut ProxyCtx,
) -> pingora::Result<()> {
    respond_error_json(
        session,
        ctx,
        500,
        Vec::new(),
        "Internal Server Error",
        "读取静态资源文件失败",
    )
    .await
}

/// 写回统一 JSON 错误响应并同步状态码记账。
pub(super) async fn respond_error_json(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    status: u16,
    extra_headers: Vec<(HeaderName, HeaderValue)>,
    error: &str,
    message: &str,
) -> pingora::Result<()> {
    let body = GatewayErrorResponse::new_json(None, error, message);
    ctx.plugin.set_upstream_status(status);
    let headers = (!extra_headers.is_empty()).then_some(extra_headers.as_slice());
    respond_short_circuit(session, status, body, headers).await?;
    ctx.local_response_written = true;
    Ok(())
}

/// 写出静态响应头并同步状态码与本地响应标记。
pub(super) async fn write_static_header(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    header: ResponseHeader,
    end_of_stream: bool,
    status: u16,
) -> pingora::Result<()> {
    session
        .write_response_header(Box::new(header), end_of_stream)
        .await?;
    ctx.plugin.set_upstream_status(status);
    ctx.local_response_written = true;
    Ok(())
}

/// 构造基础响应头并转换 Pingora 错误。
fn build_header(status: u16) -> pingora::Result<ResponseHeader> {
    ResponseHeader::build(status, None)
        .map_err(|error| internal_header_error("构建静态资源响应头失败", format_args!("{error:?}")))
}

/// 将头值写入响应头，失败时携带中文上下文返回 Pingora 内部错误。
fn insert_str_header(
    header: &mut ResponseHeader,
    name: HeaderName,
    value: &str,
    what: &'static str,
) -> pingora::Result<()> {
    let value = HeaderValue::from_str(value).map_err(|error| internal_header_error(what, error))?;
    insert_owned_header(header, name, value)
}

/// 将预编译头写入响应头，失败时携带中文上下文返回 Pingora 内部错误。
fn insert_owned_header(
    header: &mut ResponseHeader,
    name: HeaderName,
    value: HeaderValue,
) -> pingora::Result<()> {
    header
        .insert_header(name, value)
        .map_err(|error| internal_header_error("插入静态资源响应头失败", format_args!("{error:?}")))
}

/// 构造统一内部错误。
fn internal_header_error(
    message: &'static str,
    detail: impl std::fmt::Display,
) -> Box<pingora::Error> {
    pingora::Error::because(
        pingora::ErrorType::InternalError,
        message,
        anyhow::anyhow!("{detail}"),
    )
}
