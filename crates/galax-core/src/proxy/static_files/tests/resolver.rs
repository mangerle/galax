//! 静态目标统一解析器测试：受限打开、预压缩选择与目录/SPA 目标解析。

use galax_model::PrecompressedEncoding;
use http::{HeaderMap, HeaderValue};

use super::super::resolve::{Representation, TargetDecision, resolve_and_open_sync};

use super::super::*;
use super::support::*;
use tempfile::TempDir;

fn hints_with_accept_encoding(site: &StaticSiteRuntime, value: &str) -> NegotiationHints {
    let mut headers = HeaderMap::new();
    if !value.is_empty() {
        headers.insert(
            http::header::ACCEPT_ENCODING,
            HeaderValue::from_str(value).expect("构造 Accept-Encoding 测试头失败"),
        );
    }
    NegotiationHints::from_headers(&headers, site.precompressed(), site.spa_fallback())
}

#[test]
fn fast_path_prepares_regular_file_and_precompressed_variant_with_lightweight_stat() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "app.js", b"raw-js");
    write_file(dir.path(), "app.js.br", b"compressed-br");
    let mut site = static_site_config(dir.path());
    site.precompressed = vec![PrecompressedEncoding::Br];
    let runtime = StaticSiteRuntime::compile(&site).expect("合法站点应编译成功");

    let with_br = hints_with_accept_encoding(&runtime, "br");
    match resolve_and_open_sync(&runtime, &Arc::<str>::from("/app.js"), false, &with_br)
        .expect("统一解析不应失败")
    {
        TargetDecision::File(opened) => {
            assert_eq!(opened.relative_path.as_str(), "app.js");
            assert_eq!(
                opened.representation.encoding(),
                Some(PrecompressedEncoding::Br)
            );
            assert_eq!(
                opened.representation.base_path().file_name(),
                Some(std::ffi::OsStr::new("app.js"))
            );
            assert_eq!(opened.stat.len(), b"compressed-br".len() as u64);
        }
        _ => panic!("普通文件应命中统一解析与预压缩受限打开路径"),
    }

    let identity = hints_with_accept_encoding(&runtime, "");
    match resolve_and_open_sync(&runtime, &Arc::<str>::from("/app.js"), false, &identity)
        .expect("统一解析不应失败")
    {
        TargetDecision::File(opened) => {
            assert_eq!(opened.representation.encoding(), None);
            assert_eq!(opened.stat.len(), b"raw-js".len() as u64);
        }
        _ => panic!("未协商预压缩编码时应命中基础文件"),
    }
}

#[cfg(unix)]
#[test]
fn unified_resolve_handles_internal_symlink_and_directory_targets() {
    let dir = TempDir::new().expect("创建临时目录失败");
    write_file(dir.path(), "ok.txt", b"ok");
    write_file(dir.path(), "index.html", b"home");
    std::os::unix::fs::symlink(dir.path().join("ok.txt"), dir.path().join("link.txt"))
        .expect("创建内部符号链接失败");
    let runtime =
        StaticSiteRuntime::compile(&static_site_config(dir.path())).expect("合法站点应编译成功");
    let hints = hints_with_accept_encoding(&runtime, "");

    match resolve_and_open_sync(&runtime, &Arc::<str>::from("/link.txt"), false, &hints)
        .expect("符号链接解析不应失败")
    {
        TargetDecision::File(opened) => {
            assert!(matches!(
                opened.representation,
                Representation::Identity { ref path } if path.ends_with("ok.txt")
            ));
            assert_eq!(opened.relative_path.as_str(), "link.txt");
        }
        _ => panic!("内部符号链接必须解析为 root 内真实文件"),
    }

    match resolve_and_open_sync(&runtime, &Arc::<str>::from("/"), true, &hints)
        .expect("目录解析不应失败")
    {
        TargetDecision::File(opened) => assert_eq!(opened.relative_path.as_str(), "index.html"),
        _ => panic!("目录目标必须解析为默认文档"),
    }
}
