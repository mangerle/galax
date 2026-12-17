//! 静态站点编译与运行期视图单元测试。

use super::*;
use galax_common::{ConfigApplyEntityFailure, ConfigApplyEntityKind, ConfigApplyFailureCategory};
use galax_model::{PrecompressedEncoding, RuntimeConfig, StaticCacheRule, StaticSiteConfig};
use std::collections::BTreeMap;

#[test]
fn compile_rejects_missing_and_invalid_roots_with_structured_cause() {
    let mut site = StaticSiteConfig {
        id: "web".to_string(),
        root: "./definitely-does-not-exist-galax-static".to_string(),
        ..Default::default()
    };
    let error = StaticSiteRuntime::compile(&site)
        .err()
        .expect("不存在目录应编译失败");
    assert_eq!(
        error.category(),
        ConfigApplyFailureCategory::StaticSiteRootNotFound
    );
    assert_eq!(error.site_id(), "web");
    assert_eq!(
        error.entity_failure().entity_type,
        ConfigApplyEntityKind::StaticSite
    );

    site.root = "/".to_string();
    let error = StaticSiteRuntime::compile(&site)
        .err()
        .expect("文件系统根目录应拒绝");
    assert_eq!(
        error.category(),
        ConfigApplyFailureCategory::StaticSiteRootForbidden
    );

    site.root = "/.".to_string();
    let error = StaticSiteRuntime::compile(&site)
        .err()
        .expect("规范化后指向文件系统根目录应拒绝");
    assert_eq!(
        error.category(),
        ConfigApplyFailureCategory::StaticSiteRootForbidden
    );
}

#[test]
fn compile_rejects_file_root_and_reserved_headers() {
    let dir = tempfile::tempdir().expect("临时目录应创建成功");
    let file_path = dir.path().join("file.txt");
    std::fs::write(&file_path, "x").expect("测试文件应写入成功");
    let site = StaticSiteConfig {
        id: "web".to_string(),
        root: file_path.display().to_string(),
        ..Default::default()
    };
    let error = StaticSiteRuntime::compile(&site)
        .err()
        .expect("root 指向文件必须拒绝");
    assert_eq!(
        error.category(),
        ConfigApplyFailureCategory::StaticSiteRootNotDirectory
    );

    let site = StaticSiteConfig {
        id: "web".to_string(),
        root: dir.path().display().to_string(),
        headers: BTreeMap::from([("etag".to_string(), "\"x\"".to_string())]),
        ..Default::default()
    };
    let error = StaticSiteRuntime::compile(&site)
        .err()
        .expect("覆盖保留头必须拒绝");
    assert_eq!(
        error.category(),
        ConfigApplyFailureCategory::StaticSiteConfigInvalid
    );
}

#[test]
fn compile_collects_all_site_failures_for_status_reporting() {
    let config = RuntimeConfig {
        static_sites: vec![
            StaticSiteConfig {
                id: "first".to_string(),
                root: "./missing-galax-static-a".to_string(),
                ..Default::default()
            },
            StaticSiteConfig {
                id: "second".to_string(),
                root: "./missing-galax-static-b".to_string(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let error = compile_static_sites(&config).err().expect("编译应失败");
    assert_eq!(error.failures.len(), 2);
    let entities: Vec<ConfigApplyEntityFailure> = error
        .failures
        .iter()
        .map(StaticSiteCompileError::entity_failure)
        .collect();
    assert_eq!(entities[0].entity_id, "first");
    assert_eq!(entities[1].entity_id, "second");
}

#[test]
fn compile_canonicalizes_root_and_precompiles_rules() {
    let dir = tempfile::tempdir().expect("临时目录应创建成功");
    let site = StaticSiteConfig {
        id: "web".to_string(),
        root: dir.path().display().to_string(),
        precompressed: vec![PrecompressedEncoding::Br, PrecompressedEncoding::Gzip],
        cache_control: vec![
            StaticCacheRule {
                prefix: "assets/".to_string(),
                value: "public, max-age=31536000, immutable".to_string(),
            },
            StaticCacheRule {
                prefix: String::new(),
                value: "no-cache".to_string(),
            },
        ],
        headers: BTreeMap::from([("X-Content-Type-Options".to_string(), "nosniff".to_string())]),
        ..Default::default()
    };
    let runtime = StaticSiteRuntime::compile(&site).expect("合法站点应编译成功");
    assert!(runtime.root().is_absolute());
    assert_eq!(runtime.configured_root(), site.root);
    assert_eq!(
        runtime
            .cache_control_for("assets/app.js")
            .and_then(|v| v.to_str().ok()),
        Some("public, max-age=31536000, immutable")
    );
    assert_eq!(
        runtime
            .cache_control_for("index.html")
            .and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );
    assert_eq!(runtime.headers().len(), 1);
}
