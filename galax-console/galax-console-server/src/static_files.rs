use axum::{Router, http::StatusCode, response::IntoResponse};
#[cfg(not(feature = "embed"))]
use std::path::{Path, PathBuf};

#[cfg(not(feature = "embed"))]
use tower_http::services::{ServeDir, ServeFile};

// 如果启用了编译期嵌入特性，声明嵌入前端资源的结构体
#[cfg(feature = "embed")]
#[derive(rust_embed::RustEmbed)]
#[folder = "../frontend/dist"]
struct FrontendAssets;

// 编译期嵌入网页的 fallback 处理器
#[cfg(feature = "embed")]
async fn fallback_embed_handler(req: axum::http::Request<axum::body::Body>) -> impl IntoResponse {
    let path = req.uri().path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };

    match FrontendAssets::get(path) {
        Some(content) => {
            let mime = mime_guess::from_path(path).first_or_octet_stream();
            (
                [(axum::http::header::CONTENT_TYPE, mime.as_ref())],
                content.data.into_owned(),
            )
                .into_response()
        }
        None => match FrontendAssets::get("index.html") {
            Some(index_content) => (
                [(axum::http::header::CONTENT_TYPE, "text/html")],
                index_content.data.into_owned(),
            )
                .into_response(),
            None => (StatusCode::NOT_FOUND, "404 - index.html 丢失").into_response(),
        },
    }
}

#[cfg(feature = "embed")]
pub fn setup_frontend_routing(app: Router) -> Router {
    log::info!("已启动编译期嵌入（rust-embed）托管前端网页");
    app.fallback(fallback_embed_handler)
}

#[cfg(not(feature = "embed"))]
pub fn setup_frontend_routing(app: Router) -> Router {
    let frontend_dist_path = if Path::new("./dist").exists() {
        PathBuf::from("./dist")
    } else if Path::new("./galax-console/frontend/dist").exists() {
        PathBuf::from("./galax-console/frontend/dist")
    } else {
        PathBuf::from("../frontend/dist")
    };

    if frontend_dist_path.exists() {
        log::info!(
            "【条件编译特性】已检测到前端 dist 目录，启用运行期磁盘托管: {:?}",
            frontend_dist_path
        );
        let static_service = ServeDir::new(&frontend_dist_path)
            .fallback(ServeFile::new(frontend_dist_path.join("index.html")));
        app.fallback_service(static_service)
    } else {
        log::warn!("【条件编译特性】未启用嵌入且前端 dist 目录不存在。当前控制台仅以 API 模式运行");
        app
    }
}
