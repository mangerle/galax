//! 静态资源安全沙箱测试：符号链接、权限拒绝与自定义 404 越界防护。

use galax_model::{PrecompressedEncoding, StaticCacheRule};

use super::super::open::{OpenedStaticFile, open_static_file_sync};

use super::super::*;
use super::support::*;
use tempfile::TempDir;

#[cfg(unix)]
#[tokio::test]
async fn symlink_escape_is_rejected_for_files_and_precompressed_variants() {
    let dir = TempDir::new().expect("创建临时目录失败");
    let outside = TempDir::new().expect("创建外部目录失败");
    write_file(outside.path(), "secret.txt", b"OUTSIDE-SECRET");
    write_file(dir.path(), "app.js", b"raw");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        dir.path().join("leak.txt"),
    )
    .expect("创建文件符号链接失败");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        dir.path().join("app.js.br"),
    )
    .expect("创建预压缩符号链接失败");
    let mut site = static_site_config(dir.path());
    site.precompressed = vec![PrecompressedEncoding::Br];
    let gateway = gateway_for(runtime_config(site));

    let (leak, _) = send_request(&gateway, "GET", "/leak.txt", &[]).await;
    assert_eq!(leak.status, 404, "指向 root 外部的符号链接必须拒绝");
    assert!(
        !leak.body.windows(14).any(|w| w == b"OUTSIDE-SECRET"),
        "响应体不得包含沙箱外文件内容"
    );

    let (precompressed, _) =
        send_request(&gateway, "GET", "/app.js", &[("Accept-Encoding", "br")]).await;
    assert_eq!(precompressed.status, 200);
    assert_eq!(precompressed.body, b"raw", "逃逸的预压缩变体必须跳过");
    assert_eq!(precompressed.header("content-encoding"), None);
}

#[cfg(unix)]
#[tokio::test]
async fn permission_denied_is_uniform_404_without_path_leak() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "index.html", b"home");
    let secret = dir.path().join("secret.txt");
    write_file(dir.path(), "secret.txt", b"TOP-SECRET");
    let mut permissions = std::fs::metadata(&secret)
        .expect("读取测试文件元数据应成功")
        .permissions();
    permissions.set_mode(0o000);
    std::fs::set_permissions(&secret, permissions).expect("设置测试文件权限应成功");

    let gateway = gateway_for(runtime_config(static_site_config(dir.path())));
    let (response, _) = send_request(&gateway, "GET", "/secret.txt", &[]).await;

    let mut restore = std::fs::metadata(&secret)
        .expect("读取测试文件元数据应成功")
        .permissions();
    restore.set_mode(0o644);
    std::fs::set_permissions(&secret, restore).expect("恢复测试文件权限应成功");

    assert_eq!(
        response.status, 404,
        "权限拒绝按统一不可访问语义返回 404，避免与缺失状态产生存在性差异"
    );
    assert_eq!(response.header("content-type"), Some("application/json"));
    assert!(
        !response.body.windows(10).any(|w| w == b"TOP-SECRET"),
        "错误响应不得泄漏文件内容"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn restricted_open_rejects_symlink_final_component() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "ok.txt", b"ok");
    std::os::unix::fs::symlink(dir.path().join("ok.txt"), dir.path().join("link.txt"))
        .expect("创建符号链接失败");
    let runtime =
        StaticSiteRuntime::compile(&static_site_config(dir.path())).expect("合法站点应编译成功");

    let opened = open_static_file_sync(&runtime, &dir.path().join("ok.txt"))
        .expect("打开普通文件不应返回 IO 错误");
    assert!(
        matches!(opened, OpenedStaticFile::File(_)),
        "普通文件应成功打开"
    );

    let rejected = open_static_file_sync(&runtime, &dir.path().join("link.txt"))
        .expect("符号链接拒绝应语义化为资源不可访问");
    assert!(
        matches!(rejected, OpenedStaticFile::Unavailable),
        "O_NOFOLLOW 必须拒绝最终路径段符号链接，即使链接目标位于 root 内"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn internal_symlink_precompressed_and_custom_not_found_stay_consistent() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "app.js", b"raw");
    write_file(dir.path(), "shared/app.br", b"symlinked-br");
    write_file(dir.path(), "shared/404.html", b"<h1>custom-404</h1>");
    std::os::unix::fs::symlink(
        dir.path().join("shared/app.br"),
        dir.path().join("app.js.br"),
    )
    .expect("创建内部预压缩符号链接失败");
    std::os::unix::fs::symlink(
        dir.path().join("shared/404.html"),
        dir.path().join("404.html"),
    )
    .expect("创建内部 404 符号链接失败");

    let mut site = static_site_config(dir.path());
    site.precompressed = vec![PrecompressedEncoding::Br];
    site.not_found = Some("404.html".to_string());
    site.cache_control = vec![StaticCacheRule {
        prefix: String::new(),
        value: "public, max-age=3600".to_string(),
    }];
    let gateway = gateway_for(runtime_config(site));

    let (compressed, _) =
        send_request(&gateway, "GET", "/app.js", &[("Accept-Encoding", "br")]).await;
    assert_eq!(compressed.status, 200);
    assert_eq!(compressed.header("content-encoding"), Some("br"));
    assert_eq!(
        compressed.header("cache-control"),
        Some("public, max-age=3600")
    );
    assert_eq!(compressed.body, b"symlinked-br");

    let (missing, _) = send_request(&gateway, "GET", "/absent", &[]).await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.body, b"<h1>custom-404</h1>");
    assert_eq!(
        missing.header("vary"),
        None,
        "未做预压缩协商的自定义 404 不应附带误导性 Vary: Accept-Encoding"
    );
    assert_eq!(
        missing.header("cache-control"),
        None,
        "自定义 404 不得被兜底 cache_control 规则强缓存"
    );
    assert_eq!(missing.header("etag"), None);
    assert_eq!(missing.header("last-modified"), None);
}

#[cfg(unix)]
#[tokio::test]
async fn custom_not_found_rejects_symlink_escape_and_falls_back_to_json() {
    let dir = TempDir::new().expect("创建临时目录失败");
    let outside = TempDir::new().expect("创建外部目录失败");
    write_file(dir.path(), "index.html", b"home");
    write_file(outside.path(), "404.html", b"OUTSIDE-404");
    std::os::unix::fs::symlink(outside.path(), dir.path().join("errors"))
        .expect("创建目录符号链接失败");
    let mut site = static_site_config(dir.path());
    site.not_found = Some("errors/404.html".to_string());
    let gateway = gateway_for(runtime_config(site));

    let (response, _) = send_request(&gateway, "GET", "/missing", &[]).await;
    assert_eq!(response.status, 404);
    assert_eq!(response.header("content-type"), Some("application/json"));
    assert!(
        !response
            .body
            .windows(b"OUTSIDE-404".len())
            .any(|window| window == b"OUTSIDE-404"),
        "越出站点 root 的自定义 404 页面不得被读取或泄露"
    );
}
