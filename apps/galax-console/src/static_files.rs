use axum::Router;
#[cfg(feature = "embed")]
use axum::{http::StatusCode, response::IntoResponse};
#[cfg(all(feature = "runtime-assets", not(feature = "embed")))]
use std::path::{Path, PathBuf};

#[cfg(all(feature = "runtime-assets", not(feature = "embed")))]
use tower_http::services::{ServeDir, ServeFile};

// 如果启用了编译期嵌入特性，声明嵌入前端资源的结构体
#[cfg(feature = "embed")]
#[derive(rust_embed::RustEmbed)]
#[folder = "frontend/dist"]
struct FrontendAssets;

#[cfg(feature = "embed")]
fn build_etag(sha256: &[u8; 32], encoding_suffix: Option<&str>) -> String {
    let mut hex = String::with_capacity(72);
    hex.push('"');
    for byte in sha256 {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    if let Some(enc) = encoding_suffix {
        hex.push('-');
        hex.push_str(enc);
    }
    hex.push('"');
    hex
}

#[cfg(feature = "embed")]
fn accepts_encoding_embed(headers: &http::HeaderMap, token: &str) -> bool {
    let mut explicit: Option<f32> = None;
    let mut wildcard: Option<f32> = None;
    for header in headers.get_all(http::header::ACCEPT_ENCODING) {
        let Ok(raw) = header.to_str() else {
            continue;
        };
        for item in raw.split(',') {
            let mut parts = item.split(';');
            let name = parts.next().unwrap_or("").trim();
            if name.is_empty() {
                continue;
            }
            let mut q = 1.0f32;
            for param in parts {
                let param = param.trim();
                if let Some(val) = param
                    .strip_prefix("q=")
                    .or_else(|| param.strip_prefix("Q="))
                {
                    q = val.trim().parse::<f32>().unwrap_or(0.0).clamp(0.0, 1.0);
                }
            }
            if name.eq_ignore_ascii_case(token) {
                explicit = Some(q);
            } else if name == "*" {
                wildcard = Some(q);
            }
        }
    }
    explicit.or(wildcard).is_some_and(|q| q > 0.0)
}

#[cfg(feature = "embed")]
fn if_none_match_hit(req_headers: &http::HeaderMap, etag: &str) -> bool {
    let Some(raw) = req_headers
        .get(http::header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let current = etag.strip_prefix("W/").unwrap_or(etag);
    raw.split(',').any(|candidate| {
        let candidate = candidate.trim();
        candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == current
    })
}

#[cfg(feature = "embed")]
fn content_type_for_embed(path: &str) -> String {
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let essence = mime.essence_str();
    let is_textual = essence.starts_with("text/")
        || matches!(
            essence,
            "application/javascript"
                | "application/x-javascript"
                | "application/json"
                | "application/xml"
                | "application/manifest+json"
                | "image/svg+xml"
        );
    if is_textual {
        format!("{essence}; charset=utf-8")
    } else {
        essence.to_string()
    }
}

/// 在嵌入资源中按 `br` -> `gzip` 顺序选择客户端接受的预压缩变体，并返回是否具有压缩副本以输出 `Vary`。
#[cfg(feature = "embed")]
fn select_embed_representation(
    req_headers: &http::HeaderMap,
    path: &str,
    identity: rust_embed::EmbeddedFile,
) -> (rust_embed::EmbeddedFile, Option<&'static str>, bool) {
    let mut has_variants = false;
    for (ext, token) in [(".br", "br"), (".gz", "gzip")] {
        let variant_path = format!("{path}{ext}");
        if let Some(variant) = FrontendAssets::get(&variant_path) {
            has_variants = true;
            if accepts_encoding_embed(req_headers, token) {
                return (variant, Some(token), true);
            }
        }
    }
    (identity, None, has_variants)
}

#[cfg(feature = "embed")]
fn embed_asset_response(
    method: &http::Method,
    req_headers: &http::HeaderMap,
    path: &str,
    identity: rust_embed::EmbeddedFile,
    content_type: &str,
) -> axum::response::Response {
    let (content, encoding, has_variants) =
        select_embed_representation(req_headers, path, identity);
    let etag = build_etag(&content.metadata.sha256_hash(), encoding);
    // Vite 构建产物的 assets/* 文件名自带内容哈希，可长期强缓存；
    // index.html 及根路径需每次协商校验，确保升级后第一时间加载新版本入口。
    let cache_control = if path.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };

    if if_none_match_hit(req_headers, &etag) {
        let mut resp = (
            StatusCode::NOT_MODIFIED,
            [
                (http::header::ETAG, etag),
                (http::header::CACHE_CONTROL, cache_control.to_string()),
            ],
        )
            .into_response();
        if has_variants {
            resp.headers_mut().insert(
                http::header::VARY,
                http::HeaderValue::from_static("Accept-Encoding"),
            );
        }
        return resp;
    }

    let body = if *method == http::Method::HEAD {
        axum::body::Body::empty()
    } else {
        match content.data {
            std::borrow::Cow::Borrowed(bytes) => axum::body::Body::from(bytes),
            std::borrow::Cow::Owned(bytes) => axum::body::Body::from(bytes),
        }
    };
    let mut response = axum::response::Response::new(body);
    let headers = response.headers_mut();
    if let Ok(ct) = http::HeaderValue::from_str(content_type) {
        headers.insert(http::header::CONTENT_TYPE, ct);
    }
    if let Ok(etag_val) = http::HeaderValue::from_str(&etag) {
        headers.insert(http::header::ETAG, etag_val);
    }
    if let Some(enc) = encoding {
        headers.insert(
            http::header::CONTENT_ENCODING,
            http::HeaderValue::from_static(enc),
        );
    }
    if has_variants {
        headers.insert(
            http::header::VARY,
            http::HeaderValue::from_static("Accept-Encoding"),
        );
    }
    headers.insert(
        http::header::CACHE_CONTROL,
        http::HeaderValue::from_static(cache_control),
    );
    response
}

// 编译期嵌入网页的 fallback 处理器
#[cfg(feature = "embed")]
async fn fallback_embed_handler(req: http::Request<axum::body::Body>) -> impl IntoResponse {
    let path = req.uri().path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };

    match FrontendAssets::get(path) {
        Some(content) => {
            let content_type = content_type_for_embed(path);
            embed_asset_response(req.method(), req.headers(), path, content, &content_type)
        }
        None => match FrontendAssets::get("index.html") {
            Some(index_content) => embed_asset_response(
                req.method(),
                req.headers(),
                "index.html",
                index_content,
                "text/html; charset=utf-8",
            ),
            None => (StatusCode::NOT_FOUND, "404 - index.html 丢失").into_response(),
        },
    }
}

#[cfg(feature = "embed")]
pub fn setup_frontend_routing(app: Router) -> Router {
    log::info!("已启动编译期嵌入（rust-embed）托管前端网页");
    app.fallback(fallback_embed_handler)
}

/// 按环境变量 -> 可执行文件邻近目录 -> 工作目录常见路径顺序定位运行期前端产物目录。
#[cfg(all(feature = "runtime-assets", not(feature = "embed")))]
fn resolve_runtime_assets_dir() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("GALAX_CONSOLE_ASSETS_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.is_dir() {
                return Some(path);
            }
            log::warn!(
                "环境变量 GALAX_CONSOLE_ASSETS_DIR 指向的路径 [{}] 不是有效目录",
                path.display()
            );
            return None;
        }
    }
    let mut candidates = Vec::with_capacity(6);
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        candidates.push(exe_dir.join("dist"));
        candidates.push(exe_dir.join("../share/galax-console/dist"));
    }
    candidates.push(PathBuf::from("./dist"));
    candidates.push(PathBuf::from("./apps/galax-console/frontend/dist"));
    candidates.push(PathBuf::from("./frontend/dist"));
    candidates.into_iter().find(|path| Path::is_dir(path))
}

#[cfg(all(feature = "runtime-assets", not(feature = "embed")))]
pub fn setup_frontend_routing(app: Router) -> Router {
    if let Some(frontend_dist_path) = resolve_runtime_assets_dir() {
        log::info!(
            "已检测到前端 dist 目录，启用运行期磁盘托管: {:?}",
            frontend_dist_path
        );
        let static_service = ServeDir::new(&frontend_dist_path)
            .fallback(ServeFile::new(frontend_dist_path.join("index.html")));
        app.fallback_service(static_service)
    } else {
        log::warn!(
            "未启用嵌入且未找到前端 dist 目录（可通过 GALAX_CONSOLE_ASSETS_DIR 指定），当前控制台仅以 API 模式运行"
        );
        app
    }
}

#[cfg(not(any(feature = "embed", feature = "runtime-assets")))]
pub fn setup_frontend_routing(app: Router) -> Router {
    log::warn!("未启用前端嵌入或运行期资源托管，当前控制台仅以 API 模式运行");
    app
}
