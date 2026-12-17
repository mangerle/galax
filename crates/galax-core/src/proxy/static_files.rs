//! 静态资源站点请求执行器。
//!
//! # 设计原理（Why）
//! 路由目标 `static://<site-id>` 在匹配阶段已固化到 `CompiledRoute.static_target`，请求在
//! 前置插件链放行后进入本执行器直接读取本地文件并流式写回，不经过网络上游。所有文件
//! 路径必须先经过全局 URI 规范化（编码穿越拦截），再经过本模块的隐藏路径拒绝、root
//! canonical 前缀校验与符号链接逃逸防护；大文件按固定块大小流式写出，绝不整文件入内存。

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use galax_model::PrecompressedEncoding;
use http::header::{self, HeaderName, HeaderValue};
use log::warn;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use super::proxy_err;
use super::static_http::{self, FileValidators, RangeDecision, RequestNegotiation};
use crate::ProxyCtx;
use crate::error::{GatewayErrorResponse, respond_short_circuit};
use crate::static_site::StaticSiteRuntime;

/// 流式响应体单块大小：兼顾吞吐与首字节延迟，避免大文件整块驻留内存。
const STATIC_CHUNK_SIZE: usize = 64 * 1024;

/// 解析并校验后的请求路径信息。
struct ParsedRequestPath {
    /// 客户端可见原始请求路径（路由内部改写前，用于尾斜杠重定向 Location 与日志）
    raw_path: String,
    /// 原始查询串（重定向时保留）。
    query: Option<String>,
    /// percent-decode 后的路径（用于 SPA 回退判定与隐藏路径校验）。
    decoded: String,
    /// 去除前导斜杠后的相对路径（用于 Cache-Control 前缀匹配）。
    relative: String,
    /// 路径分段（已通过 `..`、隐藏文件等安全校验）。
    segments: Vec<String>,
    /// 请求路径是否以 `/` 结尾（目录 index 判定）。
    ends_with_slash: bool,
}

/// 路径解析结果。
enum PathParseOutcome {
    Valid(ParsedRequestPath),
    NotFound,
}

/// 解析阶段文件系统条目类型（完整元数据在受限打开后从文件描述符读取）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FsEntryKind {
    File,
    Directory,
    Other,
}

/// 已确认落在站点 root 内的文件系统条目。
struct ResolvedFs {
    path: PathBuf,
    kind: FsEntryKind,
}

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

/// 路径解析决策。
enum TargetDecision {
    /// 命中普通文件或目录默认文档；`relative_path` 为相对站点 root 的实际资源路径，
    /// 用于 Cache-Control 前缀规则匹配（目录 index 与 SPA 回退均按真实返回的 index 文件计算）。
    File {
        file: ResolvedFs,
        relative_path: String,
    },
    RedirectTrailingSlash,
    NotFound,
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

/// 解析内部解析路径并执行安全校验：拒绝空字节、反斜杠、点段与隐藏路径段。
///
/// `resolve_path` 为经路由改写/alias 裁剪后用于查找文件的路径；`client_path` 为客户端
/// 原始可见路径，用于生成目录尾斜杠 301 Location，避免 alias 挂载时把内部路径泄漏给浏览器。
fn parse_request_path(
    resolve_path: &str,
    client_path: String,
    query: Option<String>,
) -> PathParseOutcome {
    let decoded = galax_model::url_util::percent_decode_preserving_plus(resolve_path);
    if decoded.contains('\0') || decoded.contains('\\') {
        return PathParseOutcome::NotFound;
    }
    let mut segments = Vec::new();
    for segment in decoded.split('/') {
        if segment.is_empty() {
            continue;
        }
        if segment == "." || segment == ".." || segment.starts_with('.') {
            return PathParseOutcome::NotFound;
        }
        segments.push(segment.to_string());
    }
    let relative = decoded.trim_start_matches('/').to_string();
    let ends_with_slash = decoded.ends_with('/');
    PathParseOutcome::Valid(ParsedRequestPath {
        raw_path: client_path,
        query,
        decoded,
        relative,
        segments,
        ends_with_slash,
    })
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

/// 构造目录重定向地址：补齐尾斜杠并保留查询串。
fn build_redirect_location(raw_path: &str, query: Option<&str>) -> String {
    let mut location = String::with_capacity(raw_path.len() + 1);
    location.push_str(raw_path);
    if !location.ends_with('/') {
        location.push('/');
    }
    if let Some(query) = query {
        location.push('?');
        location.push_str(query);
    }
    location
}

/// 在 root 沙箱内解析目标：canonicalize 后校验路径前缀，阻止符号链接逃逸。
async fn resolve_fs(root: &Path, candidate: &Path) -> std::io::Result<Option<ResolvedFs>> {
    let canonical = match tokio::fs::canonicalize(candidate).await {
        Ok(path) => path,
        Err(error) if is_missing_io(error.kind()) => return Ok(None),
        Err(error) => return Err(error),
    };
    if !canonical.starts_with(root) {
        return Ok(None);
    }
    match tokio::fs::metadata(&canonical).await {
        Ok(metadata) => {
            let kind = if metadata.is_file() {
                FsEntryKind::File
            } else if metadata.is_dir() {
                FsEntryKind::Directory
            } else {
                FsEntryKind::Other
            };
            Ok(Some(ResolvedFs {
                path: canonical,
                kind,
            }))
        }
        Err(error) if is_missing_io(error.kind()) => Ok(None),
        Err(error) => Err(error),
    }
}

/// 判断 IO 错误是否应语义化为资源不存在（统一返回 404，避免泄漏路径存在性）。
fn is_missing_io(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::PermissionDenied
    )
}

/// 在 root 沙箱内解析普通文件（目录或不存在返回 `None`）。
async fn resolve_file(root: &Path, candidate: &Path) -> std::io::Result<Option<ResolvedFs>> {
    Ok(resolve_fs(root, candidate)
        .await?
        .filter(|resolved| resolved.kind == FsEntryKind::File))
}

/// 根据安全校验后的路径分段构造候选磁盘路径。
fn build_candidate_path(site: &StaticSiteRuntime, segments: &[String]) -> PathBuf {
    let mut candidate = site.root.clone();
    for segment in segments {
        candidate.push(segment);
    }
    candidate
}

/// 解析请求目标：普通文件、目录 index（含尾斜杠重定向）或 SPA 回退。
async fn resolve_target(
    site: &StaticSiteRuntime,
    parsed: &ParsedRequestPath,
    negotiation: &RequestNegotiation,
) -> std::io::Result<TargetDecision> {
    let candidate = build_candidate_path(site, &parsed.segments);
    match resolve_fs(&site.root, &candidate).await? {
        Some(resolved) if resolved.kind == FsEntryKind::File => Ok(TargetDecision::File {
            file: resolved,
            relative_path: parsed.relative.clone(),
        }),
        Some(resolved) if resolved.kind == FsEntryKind::Directory => {
            resolve_directory(site, resolved, parsed.ends_with_slash, &parsed.relative).await
        }
        Some(_) => Ok(TargetDecision::NotFound),
        None => resolve_miss(site, parsed, negotiation).await,
    }
}

/// 目录请求：存在 index 时缺尾斜杠返回 301，带尾斜杠返回 index，否则 404。
async fn resolve_directory(
    site: &StaticSiteRuntime,
    directory: ResolvedFs,
    ends_with_slash: bool,
    request_relative: &str,
) -> std::io::Result<TargetDecision> {
    let index_candidate = directory.path.join(&site.index);
    let Some(index) = resolve_file(&site.root, &index_candidate).await? else {
        return Ok(TargetDecision::NotFound);
    };
    if !ends_with_slash {
        return Ok(TargetDecision::RedirectTrailingSlash);
    }
    Ok(TargetDecision::File {
        file: index,
        relative_path: join_site_relative(request_relative, &site.index),
    })
}

/// 拼接目录请求路径与默认文档相对路径，得到实际返回文件的站点相对路径。
fn join_site_relative(request_relative: &str, index: &str) -> String {
    let trimmed = request_relative.trim_matches('/');
    if trimmed.is_empty() {
        return index.to_string();
    }
    let mut relative = String::with_capacity(trimmed.len() + 1 + index.len());
    relative.push_str(trimmed);
    relative.push('/');
    relative.push_str(index);
    relative
}

/// 文件未命中：按 SPA 回退判定返回根 index 或 404。
async fn resolve_miss(
    site: &StaticSiteRuntime,
    parsed: &ParsedRequestPath,
    negotiation: &RequestNegotiation,
) -> std::io::Result<TargetDecision> {
    if site.spa_fallback && static_http::spa_fallback_allowed(&parsed.decoded, negotiation) {
        let index_candidate = site.root.join(&site.index);
        if let Some(index) = resolve_file(&site.root, &index_candidate).await? {
            return Ok(TargetDecision::File {
                file: index,
                relative_path: site.index.clone(),
            });
        }
    }
    Ok(TargetDecision::NotFound)
}

/// 选择最终返回的表示：按配置顺序匹配客户端可接受且存在的预压缩变体。
async fn select_representation(
    site: &StaticSiteRuntime,
    base: ResolvedFs,
    negotiation: &RequestNegotiation,
) -> std::io::Result<Representation> {
    if !site.precompressed.is_empty() {
        for encoding in &site.precompressed {
            if !negotiation.accepts_encoding(encoding.http_token()) {
                continue;
            }
            if let Some(variant) = resolve_precompressed(site, &base.path, *encoding).await? {
                return Ok(Representation {
                    base_path: base.path.clone(),
                    serve_path: variant.path,
                    encoding: Some(*encoding),
                });
            }
        }
    }
    Ok(Representation {
        base_path: base.path.clone(),
        serve_path: base.path,
        encoding: None,
    })
}

/// 解析 `<base_path>.<ext>` 预压缩变体，并确保其仍位于 root 沙箱内。
async fn resolve_precompressed(
    site: &StaticSiteRuntime,
    base_path: &Path,
    encoding: PrecompressedEncoding,
) -> std::io::Result<Option<ResolvedFs>> {
    let mut os = base_path.as_os_str().to_os_string();
    os.push(encoding.extension());
    resolve_file(&site.root, &PathBuf::from(os)).await
}

/// 受限打开静态文件：最终路径段禁止跟随符号链接，并在 Linux 上复核已打开 fd 的真实路径
/// 仍位于站点 root 沙箱内，缩小 canonicalize 校验与 `open` 之间的 TOCTOU 窗口。
///
/// 返回 `Ok(None)` 统一语义化为资源不存在（403/符号链接拒绝等均不泄漏路径存在性）。
async fn open_static_file(
    site: &StaticSiteRuntime,
    path: &Path,
) -> std::io::Result<Option<tokio::fs::File>> {
    #[cfg(not(target_os = "linux"))]
    let _ = site;
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = match options.open(path).await {
        Ok(file) => file,
        Err(error) if is_missing_io(error.kind()) => return Ok(None),
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
        Err(error) => return Err(error),
    };
    #[cfg(target_os = "linux")]
    if site.verify_open_fd_path {
        use std::os::unix::io::AsRawFd;
        let fd_link = format!("/proc/self/fd/{}", file.as_raw_fd());
        match tokio::fs::read_link(&fd_link).await {
            Ok(actual) if actual.starts_with(&site.root) => {}
            Ok(_) => return Ok(None),
            Err(error) if is_missing_io(error.kind()) => return Ok(None),
            Err(error) => return Err(error),
        }
    }
    Ok(Some(file))
}

/// 写入静态文件响应：受限打开与元数据读取、条件协商、Range、HEAD 与分块流式写回。
async fn serve_file(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    spec: FileSpec<'_>,
) -> pingora::Result<()> {
    let site = spec.site;
    let mut file = match open_static_file(site, &spec.representation.serve_path).await {
        Ok(Some(file)) => file,
        Ok(None) => {
            // 解析命中后到受限打开之间文件被删除/替换为符号链接时统一回退标准 404；
            // 此处直接写 JSON 错误而不回调 respond_not_found，避免 async 递归并消除环路。
            return respond_error_json(
                session,
                ctx,
                404,
                Vec::new(),
                "Not Found",
                "请求的静态资源不存在",
            )
            .await;
        }
        Err(error) => {
            warn!(
                "静态站点 [{}] 打开文件 [{}] 失败: {}",
                site.id,
                spec.representation.serve_path.display(),
                error
            );
            return respond_internal_error(session, ctx).await;
        }
    };
    let metadata = match file.metadata().await {
        Ok(metadata) => metadata,
        Err(error) => {
            warn!(
                "静态站点 [{}] 读取文件 [{}] 元数据失败: {}",
                site.id,
                spec.representation.serve_path.display(),
                error
            );
            return respond_internal_error(session, ctx).await;
        }
    };
    if !metadata.is_file() {
        return respond_error_json(
            session,
            ctx,
            404,
            Vec::new(),
            "Not Found",
            "请求的静态资源不存在",
        )
        .await;
    }
    let context = FileContext::from_spec(spec, &metadata);
    let total_len = metadata.len();
    if context.options.conditional
        && static_http::is_not_modified(context.negotiation, &context.validators)
    {
        return write_not_modified(session, ctx, &context).await;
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
    let (status, content_length, range_header, start_offset) = match range_decision {
        RangeDecision::Unsatisfiable => {
            return write_range_not_satisfiable(session, ctx, &context, total_len).await;
        }
        RangeDecision::Partial { start, end } => (
            206u16,
            end.saturating_sub(start).saturating_add(1),
            Some(format!("bytes {start}-{end}/{total_len}")),
            start,
        ),
        RangeDecision::Full => (context.options.status, total_len, None, 0u64),
    };
    let is_head = session.req_header().method == http::Method::HEAD;
    if is_head || content_length == 0 {
        let header = build_file_header(&context, status, content_length, range_header.as_deref())?;
        return write_static_header(session, ctx, header, true, status).await;
    }
    if start_offset > 0
        && let Err(error) = file.seek(std::io::SeekFrom::Start(start_offset)).await
    {
        warn!(
            "静态站点 [{}] 定位文件 [{}] 偏移 {} 失败: {}",
            context.site.id,
            context.representation.serve_path.display(),
            start_offset,
            error
        );
        return respond_internal_error(session, ctx).await;
    }
    let header = build_file_header(&context, status, content_length, range_header.as_deref())?;
    write_static_header(session, ctx, header, false, status).await?;
    stream_file_body(session, file, content_length).await
}

/// 分块流式读取文件并写回下游，直到写完 `content_length` 字节。
///
/// 每块读取到独立 `Vec<u8>` 后直接 `Bytes::from` 移交所有权，避免复用缓冲再额外 memcpy。
async fn stream_file_body(
    session: &mut Session,
    mut file: tokio::fs::File,
    content_length: u64,
) -> pingora::Result<()> {
    let mut remaining = content_length;
    while remaining > 0 {
        let want = remaining.min(STATIC_CHUNK_SIZE as u64) as usize;
        let mut chunk = vec![0u8; want];
        let read = file.read(&mut chunk).await.map_err(|error| {
            pingora::Error::because(
                pingora::ErrorType::InternalError,
                "读取静态资源文件失败",
                error,
            )
        })?;
        if read == 0 {
            return Err(pingora::Error::new_str("StaticFileTruncated"));
        }
        remaining -= read as u64;
        chunk.truncate(read);
        session
            .write_response_body(Some(Bytes::from(chunk)), remaining == 0)
            .await?;
    }
    Ok(())
}

/// 构造文件响应头（Content-Type/Content-Length/校验头/缓存头/编码头）。
fn build_file_header(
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
    if context.options.range {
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
async fn write_not_modified(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    context: &FileContext<'_>,
) -> pingora::Result<()> {
    let mut header = build_header(304)?;
    append_validator_headers(&mut header, context)?;
    write_static_header(session, ctx, header, true, 304).await
}

/// 写回 416 Range Not Satisfiable 并携带 `Content-Range: bytes */<len>`。
async fn write_range_not_satisfiable(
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
async fn write_redirect(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    location: HeaderValue,
) -> pingora::Result<()> {
    let mut header = build_header(301)?;
    insert_owned_header(&mut header, header::LOCATION, location)?;
    write_static_header(session, ctx, header, true, 301).await
}

/// 写回 404：优先返回站点配置的自定义 404 静态页，缺省返回标准 JSON 错误。
async fn respond_not_found(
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
async fn respond_method_not_allowed(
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
async fn respond_internal_error(session: &mut Session, ctx: &mut ProxyCtx) -> pingora::Result<()> {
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
async fn respond_error_json(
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
async fn write_static_header(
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

#[cfg(test)]
mod tests;
