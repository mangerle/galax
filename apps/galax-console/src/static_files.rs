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
fn build_etag(sha256: &[u8; 32]) -> String {
    let mut hex = String::with_capacity(66);
    hex.push('"');
    for byte in sha256 {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex.push('"');
    hex
}

#[cfg(feature = "embed")]
fn embed_asset_response(
    req_headers: &http::HeaderMap,
    path: &str,
    content: rust_embed::EmbeddedFile,
    content_type: &str,
) -> axum::response::Response {
    let etag = build_etag(&content.metadata.sha256_hash());
    // Vite 构建产物的 assets/* 文件名自带内容哈希，可长期强缓存；
    // index.html 及根路径需每次协商校验，确保升级后第一时间加载新版本入口。
    let cache_control = if path.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };

    if req_headers
        .get(http::header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|client_etag| client_etag.trim() == etag)
    {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (http::header::ETAG, etag),
                (http::header::CACHE_CONTROL, cache_control.to_string()),
            ],
        )
            .into_response();
    }

    let body = match content.data {
        std::borrow::Cow::Borrowed(bytes) => axum::body::Body::from(bytes),
        std::borrow::Cow::Owned(bytes) => axum::body::Body::from(bytes),
    };
    let mut response = axum::response::Response::new(body);
    let headers = response.headers_mut();
    if let Ok(ct) = http::HeaderValue::from_str(content_type) {
        headers.insert(http::header::CONTENT_TYPE, ct);
    }
    if let Ok(etag_val) = http::HeaderValue::from_str(&etag) {
        headers.insert(http::header::ETAG, etag_val);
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
            let mime = mime_guess::from_path(path).first_or_octet_stream();
            embed_asset_response(req.headers(), path, content, mime.as_ref())
        }
        None => match FrontendAssets::get("index.html") {
            Some(index_content) => embed_asset_response(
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

#[cfg(all(feature = "runtime-assets", not(feature = "embed")))]
pub fn setup_frontend_routing(app: Router) -> Router {
    let frontend_dist_path = if Path::new("./dist").exists() {
        PathBuf::from("./dist")
    } else if Path::new("./apps/galax-console/frontend/dist").exists() {
        PathBuf::from("./apps/galax-console/frontend/dist")
    } else {
        PathBuf::from("./frontend/dist")
    };

    if frontend_dist_path.exists() {
        // 本分支即运行期磁盘托管(由未启用 embed 特性决定),与「条件编译
        // 特性」无关——旧文案会误导排障者认为行为由编译特性控制。
        log::info!(
            "已检测到前端 dist 目录，启用运行期磁盘托管: {:?}",
            frontend_dist_path
        );
        let static_service = ServeDir::new(&frontend_dist_path)
            .fallback(ServeFile::new(frontend_dist_path.join("index.html")));
        app.fallback_service(static_service)
    } else {
        log::warn!("未启用嵌入且前端 dist 目录不存在，当前控制台仅以 API 模式运行");
        app
    }
}

#[cfg(not(any(feature = "embed", feature = "runtime-assets")))]
pub fn setup_frontend_routing(app: Router) -> Router {
    log::warn!("未启用前端嵌入或运行期资源托管，当前控制台仅以 API 模式运行");
    app
}
