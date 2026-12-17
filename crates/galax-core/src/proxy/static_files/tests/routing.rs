//! 静态路由挂载语义测试：root/alias 映射与前綴裁剪顺序。

use galax_model::StaticMountMode;

use super::support::*;
use tempfile::TempDir;

#[tokio::test]
async fn alias_mount_maps_prefix_to_site_root_and_preserves_client_redirect_location() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "index.html", b"home");
    write_file(dir.path(), "assets/app.js", b"js");
    write_file(dir.path(), "sub/index.html", b"sub-home");
    let route = static_route_with(vec!["/test/**"], Some(StaticMountMode::Alias), None);
    let gateway = gateway_for(runtime_config_with_route(
        static_site_config(dir.path()),
        route,
    ));

    let (index, _) = send_request(&gateway, "GET", "/test", &[]).await;
    assert_eq!(index.status, 200);
    assert_eq!(index.body, b"home");
    assert_eq!(
        index.header("content-type"),
        Some("text/html; charset=utf-8")
    );

    let (index_slash, _) = send_request(&gateway, "GET", "/test/", &[]).await;
    assert_eq!(index_slash.status, 200);
    assert_eq!(index_slash.body, b"home");

    let (asset, _) = send_request(&gateway, "GET", "/test/assets/app.js", &[]).await;
    assert_eq!(asset.status, 200);
    assert_eq!(asset.body, b"js");
    assert_eq!(
        asset.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );

    let (directory, _) = send_request(&gateway, "GET", "/test/sub?tab=1", &[]).await;
    assert_eq!(directory.status, 301);
    assert_eq!(
        directory.header("location"),
        Some("/test/sub/?tab=1"),
        "alias 目录重定向必须保留客户端可见 URL 前缀，不得泄漏内部裁剪路径"
    );

    let (sub_index, _) = send_request(&gateway, "GET", "/test/sub/", &[]).await;
    assert_eq!(sub_index.status, 200);
    assert_eq!(sub_index.body, b"sub-home");

    let (missing, _) = send_request(&gateway, "GET", "/test/missing.js", &[]).await;
    assert_eq!(missing.status, 404);

    let (outside, _) = send_request(&gateway, "GET", "/other", &[]).await;
    assert_eq!(outside.status, 404);
    assert_eq!(
        outside.body,
        r#"{"error":"Not Found","message":"请求匹配失败 path: /other"}"#.as_bytes()
    );
}

#[tokio::test]
async fn root_mount_appends_full_path_and_requires_matching_subdirectory() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "test/index.html", b"root-test-home");
    write_file(dir.path(), "test/a.js", b"root-js");
    let route = static_route_with(vec!["/test/**"], Some(StaticMountMode::Root), None);
    let gateway = gateway_for(runtime_config_with_route(
        static_site_config(dir.path()),
        route,
    ));

    let (redirect, _) = send_request(&gateway, "GET", "/test", &[]).await;
    assert_eq!(redirect.status, 301);
    assert_eq!(redirect.header("location"), Some("/test/"));

    let (index, _) = send_request(&gateway, "GET", "/test/", &[]).await;
    assert_eq!(index.status, 200);
    assert_eq!(index.body, b"root-test-home");

    let (asset, _) = send_request(&gateway, "GET", "/test/a.js", &[]).await;
    assert_eq!(asset.status, 200);
    assert_eq!(asset.body, b"root-js");

    let (index_file, _) = send_request(&gateway, "GET", "/test/index.html", &[]).await;
    assert_eq!(index_file.status, 200);
    assert_eq!(index_file.body, b"root-test-home");
}

#[tokio::test]
async fn alias_mount_prefix_is_stripped_before_generic_strip_rules() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "index.html", b"home");
    write_file(dir.path(), "a.js", b"alias-strip");
    write_file(dir.path(), "b.js", b"alias-only");
    let route = static_route_with(vec!["/test/**"], Some(StaticMountMode::Alias), Some(1));
    let gateway = gateway_for(runtime_config_with_route(
        static_site_config(dir.path()),
        route,
    ));

    let (composed, _) = send_request(&gateway, "GET", "/test/v1/a.js", &[]).await;
    assert_eq!(composed.status, 200);
    assert_eq!(composed.body, b"alias-strip");

    let (stripped_once, _) = send_request(&gateway, "GET", "/test/v1/b.js", &[]).await;
    assert_eq!(stripped_once.status, 200);
    assert_eq!(stripped_once.body, b"alias-only");

    let (root_index, _) = send_request(&gateway, "GET", "/test", &[]).await;
    assert_eq!(root_index.status, 200);
    assert_eq!(root_index.body, b"home");
}

#[tokio::test]
async fn root_mount_with_explicit_strip_prefix_still_supports_legacy_configs() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "index.html", b"home");
    write_file(dir.path(), "a.js", b"legacy-strip");
    let route = static_route_with(vec!["/test/**"], None, Some(1));
    let gateway = gateway_for(runtime_config_with_route(
        static_site_config(dir.path()),
        route,
    ));

    let (index, _) = send_request(&gateway, "GET", "/test", &[]).await;
    assert_eq!(index.status, 200);
    assert_eq!(index.body, b"home");

    let (asset, _) = send_request(&gateway, "GET", "/test/a.js", &[]).await;
    assert_eq!(asset.status, 200);
    assert_eq!(asset.body, b"legacy-strip");
}
