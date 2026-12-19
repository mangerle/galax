//! 静态资源响应头构造、本地响应头插件装饰与 304/416/301/错误 JSON 写回。

use std::path::Path;

use bytes::Bytes;
use http::header::{self, HeaderName, HeaderValue};
use pingora::http::ResponseHeader;
use pingora::proxy::Session;

use super::resolve::{NotFoundFile, Representation};
use crate::ProxyCtx;
use crate::error::GatewayErrorResponse;
use crate::proxy::plugin_runner::run_local_response_filters;
use crate::proxy::static_http::{self, FileValidators};
use crate::static_site::StaticSiteRuntime;
use galax_plugin::PluginCtx;

/// 构造文件响应头所需的只读上下文（收敛多参列表）。
pub(super) struct FileResponseHeader<'a> {
    pub(super) site: &'a StaticSiteRuntime,
    pub(super) representation: &'a Representation,
    pub(super) relative_path: &'a str,
    pub(super) validators: &'a FileValidators,
    pub(super) status: u16,
    pub(super) content_length: u64,
    pub(super) range_header: Option<&'a str>,
}

/// 构造文件响应头（Content-Type/Content-Length/校验头/缓存头/编码头）。
pub(super) fn build_file_header(spec: &FileResponseHeader<'_>) -> pingora::Result<ResponseHeader> {
    let mut header = build_header(spec.status)?;
    insert_owned_header(
        &mut header,
        header::CONTENT_TYPE,
        static_http::content_type_header(spec.representation.base_path()),
    )?;
    insert_u64_header(&mut header, header::CONTENT_LENGTH, spec.content_length)?;
    // 与 Nginx 行为对齐：完整 200 响应声明支持 Range，206 响应由 Content-Range 表达区间。
    if spec.status != 206 {
        insert_owned_header(
            &mut header,
            header::ACCEPT_RANGES,
            HeaderValue::from_static("bytes"),
        )?;
    }
    if let Some(range_header) = spec.range_header {
        insert_str_header(
            &mut header,
            header::CONTENT_RANGE,
            range_header,
            "写入 Content-Range 响应头失败",
        )?;
    }
    if let Some(encoding) = spec.representation.encoding() {
        insert_owned_header(
            &mut header,
            header::CONTENT_ENCODING,
            HeaderValue::from_static(encoding.http_token()),
        )?;
    }
    append_validator_headers(&mut header, spec.site, spec.relative_path, spec.validators)?;
    Ok(header)
}

/// 构造自定义 404 静态页面响应头：保留内容类型、长度与站点附加安全头，
/// 不应用 `cache_control` 兜底缓存规则，也不附带条件校验头及未参与协商的 `Vary: Accept-Encoding`。
pub(super) fn build_not_found_file_header(
    site: &StaticSiteRuntime,
    not_found: &NotFoundFile,
) -> pingora::Result<ResponseHeader> {
    let mut header = build_header(404)?;
    insert_owned_header(
        &mut header,
        header::CONTENT_TYPE,
        static_http::content_type_header(Path::new(&not_found.path)),
    )?;
    insert_u64_header(&mut header, header::CONTENT_LENGTH, not_found.stat.len())?;
    append_custom_headers(&mut header, site)?;
    Ok(header)
}

/// 追加 ETag/Last-Modified/Vary 与站点策略头（Cache-Control 与自定义 headers）。
fn append_validator_headers(
    header: &mut ResponseHeader,
    site: &StaticSiteRuntime,
    relative_path: &str,
    validators: &FileValidators,
) -> pingora::Result<()> {
    insert_owned_header(header, header::ETAG, validators.etag().clone())?;
    if let Some(last_modified) = validators.last_modified() {
        insert_owned_header(header, header::LAST_MODIFIED, last_modified.clone())?;
    }
    append_site_policy_headers(header, site, relative_path)?;
    if !site.precompressed().is_empty() {
        insert_owned_header(
            header,
            header::VARY,
            HeaderValue::from_static("Accept-Encoding"),
        )?;
    }
    Ok(())
}

/// 写入站点级缓存规则与自定义附加响应头。
fn append_site_policy_headers(
    header: &mut ResponseHeader,
    site: &StaticSiteRuntime,
    relative_path: &str,
) -> pingora::Result<()> {
    if let Some(cache_control) = site.cache_control_for(relative_path) {
        insert_owned_header(header, header::CACHE_CONTROL, cache_control.clone())?;
    }
    append_custom_headers(header, site)
}

/// 仅写入站点配置的附加响应头（用于自定义 404 页面，避免被兜底缓存规则强缓存）。
fn append_custom_headers(
    header: &mut ResponseHeader,
    site: &StaticSiteRuntime,
) -> pingora::Result<()> {
    for (name, value) in site.headers() {
        insert_owned_header(header, name.clone(), value.clone())?;
    }
    Ok(())
}

/// 写回 304 Not Modified（仅带缓存校验相关响应头，无响应体）。
pub(super) async fn write_not_modified(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    spec: &FileResponseHeader<'_>,
) -> pingora::Result<()> {
    let mut header = build_header(304)?;
    append_validator_headers(&mut header, spec.site, spec.relative_path, spec.validators)?;
    write_static_header(session, ctx, header, true).await
}

/// 写回 416 Range Not Satisfiable 并携带 `Content-Range: bytes */<len>`。
pub(super) async fn write_range_not_satisfiable(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    spec: &FileResponseHeader<'_>,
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
    insert_owned_header(
        &mut header,
        header::CONTENT_LENGTH,
        HeaderValue::from_static("0"),
    )?;
    if let Some(encoding) = spec.representation.encoding() {
        insert_owned_header(
            &mut header,
            header::CONTENT_ENCODING,
            HeaderValue::from_static(encoding.http_token()),
        )?;
    }
    append_validator_headers(&mut header, spec.site, spec.relative_path, spec.validators)?;
    write_static_header(session, ctx, header, true).await
}

/// 写回目录尾斜杠重定向响应。
pub(super) async fn write_redirect(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    location: HeaderValue,
) -> pingora::Result<()> {
    let mut header = build_header(301)?;
    insert_owned_header(&mut header, header::LOCATION, location)?;
    write_static_header(session, ctx, header, true).await
}

/// 写回标准 404 JSON 响应。
pub(super) async fn respond_file_not_found(
    session: &mut Session,
    ctx: &mut ProxyCtx,
) -> pingora::Result<()> {
    respond_local_json(
        session,
        ctx,
        404,
        &[],
        ("Not Found", "请求的静态资源不存在"),
    )
    .await
}

/// 写回 405 Method Not Allowed（仅允许 GET / HEAD）。
pub(super) async fn respond_method_not_allowed(
    session: &mut Session,
    ctx: &mut ProxyCtx,
) -> pingora::Result<()> {
    let headers = [(header::ALLOW, HeaderValue::from_static("GET, HEAD"))];
    respond_local_json(
        session,
        ctx,
        405,
        &headers,
        ("Method Not Allowed", "静态资源路由仅支持 GET 与 HEAD 方法"),
    )
    .await
}

/// 写回 500 内部错误（文件 IO 失败等）。
pub(super) async fn respond_internal_error(
    session: &mut Session,
    ctx: &mut ProxyCtx,
) -> pingora::Result<()> {
    respond_local_json(
        session,
        ctx,
        500,
        &[],
        ("Internal Server Error", "读取静态资源文件失败"),
    )
    .await
}

/// 写回统一 JSON 错误响应并经过本地响应头插件（如 CORS / RequestId）装饰。
pub(super) async fn respond_local_json(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    status: u16,
    extra_headers: &[(HeaderName, HeaderValue)],
    error_detail: (&str, &str),
) -> pingora::Result<()> {
    let body = Bytes::from(GatewayErrorResponse::new_json(
        None,
        error_detail.0,
        error_detail.1,
    ));
    let mut header = build_header(status)?;
    for (name, value) in extra_headers {
        insert_owned_header(&mut header, name.clone(), value.clone())?;
    }
    insert_owned_header(
        &mut header,
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    )?;
    insert_u64_header(&mut header, header::CONTENT_LENGTH, body.len() as u64)?;
    write_static_header(session, ctx, header, false).await?;
    if let Err(error) = session.write_response_body(Some(body), true).await {
        ctx.mark_local_response_stream_failed();
        return Err(error);
    }
    Ok(())
}

/// 执行本地响应头插件装饰、写出静态响应头并同步状态码与本地响应标记。
pub(super) async fn write_static_header(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    mut header: ResponseHeader,
    end_of_stream: bool,
) -> pingora::Result<()> {
    let status = header.status.as_u16();
    {
        let ProxyCtx {
            core,
            plugin: plugin_state,
            matched_entry,
            ..
        } = &mut *ctx;
        if let Some(matched) = matched_entry.as_ref() {
            let mut plugin_ctx =
                PluginCtx::new(ProxyCtx::build_view(core, Some(matched)), plugin_state);
            run_local_response_filters(
                session,
                &mut header,
                &matched.payload.plugins,
                &mut plugin_ctx,
            )?;
        }
    }
    session
        .write_response_header(Box::new(header), end_of_stream)
        .await?;
    ctx.set_upstream_status(status);
    ctx.mark_local_static_committed();
    Ok(())
}

/// 将 u64 整数栈上编码为 `HeaderValue` 写入响应头，零堆分配。
fn insert_u64_header(
    header: &mut ResponseHeader,
    name: HeaderName,
    value: u64,
) -> pingora::Result<()> {
    let mut buf = [0u8; 20];
    let mut n = value;
    let mut idx = buf.len();
    loop {
        idx -= 1;
        buf[idx] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    let header_value = HeaderValue::from_bytes(&buf[idx..])
        .map_err(|error| internal_header_error("构造数字响应头值失败", error))?;
    insert_owned_header(header, name, header_value)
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
