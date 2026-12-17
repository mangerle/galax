//! 静态资源差分场景执行：一致性矩阵、条件请求动态闭环与配置发布状态端到端场景。

use std::time::Duration;

use galax_config::{ConfigBackend, FileConfigStore};
use galax_model::StaticSiteConfig;

use crate::matrix::{MatrixExpectation, semantic_matrix};
use crate::support::{Harness, assert_header_parity, request};

pub(crate) async fn run_matrix(harness: &Harness) {
    let matrix = semantic_matrix();
    for case in &matrix {
        let galax = request(harness.galax_port, case.method, case.path, case.headers).await;
        let nginx = request(harness.nginx_port, case.method, case.path, case.headers).await;
        match &case.expectation {
            MatrixExpectation::Parity {
                status,
                headers,
                compare_body,
            } => {
                assert_eq!(
                    galax.status,
                    *status,
                    "用例 [{}] Galax 状态码不符: body={:?}",
                    case.id,
                    String::from_utf8_lossy(&galax.body)
                );
                assert_eq!(
                    nginx.status,
                    *status,
                    "用例 [{}] Nginx 状态码不符: body={:?}",
                    case.id,
                    String::from_utf8_lossy(&nginx.body)
                );
                for header in *headers {
                    assert_header_parity(case.id, &galax, &nginx, header);
                }
                if *compare_body {
                    assert_eq!(galax.body, nginx.body, "用例 [{}] 响应体不一致", case.id);
                }
            }
            MatrixExpectation::Divergence {
                galax_status,
                nginx_status,
                note,
            } => {
                assert_eq!(
                    galax.status, *galax_status,
                    "用例 [{}] Galax 预期 {galax_status}，备注: {note}",
                    case.id
                );
                assert_eq!(
                    nginx.status, *nginx_status,
                    "用例 [{}] Nginx 预期 {nginx_status}，备注: {note}",
                    case.id
                );
            }
        }
        println!("[矩阵通过] {}", case.id);
    }
}

pub(crate) async fn run_async_semantics(harness: &Harness) {
    // 1. 条件请求（ETag / Last-Modified / If-Range）按各自服务返回的校验器闭环验证。
    for (label, port) in [("galax", harness.galax_port), ("nginx", harness.nginx_port)] {
        let initial = request(port, "GET", "/alias/plain.txt", &[]).await;
        assert_eq!(initial.status, 200, "{label} 基线文件响应应为 200");
        let etag = initial
            .header("etag")
            .unwrap_or_else(|| panic!("{label} 缺少 ETag"))
            .to_string();
        let last_modified = initial
            .header("last-modified")
            .unwrap_or_else(|| panic!("{label} 缺少 Last-Modified"))
            .to_string();
        assert!(
            etag.starts_with('"') && etag.ends_with('"'),
            "{label} ETag 必须带双引号"
        );

        let not_modified =
            request(port, "GET", "/alias/plain.txt", &[("If-None-Match", &etag)]).await;
        assert_eq!(not_modified.status, 304, "{label} If-None-Match 应返回 304");
        assert!(not_modified.body.is_empty());
        assert_eq!(not_modified.header("etag"), Some(etag.as_str()));

        let ims = request(
            port,
            "GET",
            "/alias/plain.txt",
            &[("If-Modified-Since", &last_modified)],
        )
        .await;
        assert_eq!(ims.status, 304, "{label} If-Modified-Since 应返回 304");

        let stale = request(
            port,
            "GET",
            "/alias/plain.txt",
            &[("If-None-Match", "\"stale\"")],
        )
        .await;
        assert_eq!(stale.status, 200, "{label} ETag 不匹配应返回 200");

        let if_range_hit = request(
            port,
            "GET",
            "/alias/plain.txt",
            &[("Range", "bytes=0-1"), ("If-Range", &etag)],
        )
        .await;
        assert_eq!(if_range_hit.status, 206);
        assert_eq!(if_range_hit.body, b"01");

        let if_range_miss = request(
            port,
            "GET",
            "/alias/plain.txt",
            &[("Range", "bytes=0-1"), ("If-Range", "\"stale\"")],
        )
        .await;
        assert_eq!(if_range_miss.status, 200);
        assert_eq!(if_range_miss.body, b"0123456789");

        // gzip 预压缩变体条件请求闭环，同时锁定 Galax ETag 编码后缀设计。
        let gzip_initial =
            request(port, "GET", "/gz/plain.txt", &[("Accept-Encoding", "gzip")]).await;
        assert_eq!(gzip_initial.status, 200);
        let gzip_etag = gzip_initial
            .header("etag")
            .expect("gzip 响应应包含 ETag")
            .to_string();
        if label == "galax" {
            assert!(
                gzip_etag.ends_with("-gzip\""),
                "Galax 预压缩变体 ETag 必须带编码后缀以区分表示"
            );
        }
        let gzip_304 = request(
            port,
            "GET",
            "/gz/plain.txt",
            &[("Accept-Encoding", "gzip"), ("If-None-Match", &gzip_etag)],
        )
        .await;
        assert_eq!(gzip_304.status, 304);
        assert!(gzip_304.body.is_empty());

        let head = request(port, "HEAD", "/alias/plain.txt", &[]).await;
        assert_eq!(head.status, 200);
        assert_eq!(
            head.header("content-length"),
            initial.header("content-length")
        );
        assert!(head.body.is_empty());
    }

    // 2. 405 响应头差异：Galax 按 RFC 附带 Allow，Nginx 静态模块默认不附带。
    let galax_405 = request(harness.galax_port, "POST", "/alias/index.html", &[]).await;
    assert_eq!(galax_405.header("allow"), Some("GET, HEAD"));
    let nginx_405 = request(harness.nginx_port, "POST", "/alias/index.html", &[]).await;
    assert_eq!(nginx_405.status, 405);
    assert_eq!(nginx_405.header("allow"), None);
    println!("[矩阵通过] method_allow_header_divergence");

    // 3. 符号链接逃逸：Galax 规范化沙箱拒绝 404；Nginx 默认跟随符号链接返回外部文件。
    #[cfg(unix)]
    {
        let galax_leak = request(harness.galax_port, "GET", "/alias/leak.txt", &[]).await;
        assert_eq!(galax_leak.status, 404, "Galax 必须阻断符号链接逃逸");
        assert!(
            !galax_leak.body.windows(14).any(|w| w == b"OUTSIDE-SECRET"),
            "Galax 响应不得泄漏沙箱外文件内容"
        );
        let nginx_leak = request(harness.nginx_port, "GET", "/alias/leak.txt", &[]).await;
        assert_eq!(
            nginx_leak.status, 200,
            "Nginx 默认配置会跟随符号链接（用于对照说明 Galax 的加固策略）"
        );
        assert_eq!(nginx_leak.body, b"OUTSIDE-SECRET");
        println!("[矩阵通过] symlink_escape_divergence");
    }
}

async fn health_json(port: u16) -> serde_json::Value {
    let response = request(port, "GET", "/health", &[]).await;
    assert_eq!(response.status, 200, "/health 应返回 200");
    serde_json::from_slice(&response.body).expect("/health 应返回合法 JSON")
}

async fn wait_health<F>(harness: &Harness, desc: &str, mut predicate: F) -> serde_json::Value
where
    F: FnMut(&serde_json::Value) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let value = health_json(harness.observability_port).await;
        if predicate(&value) {
            return value;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("等待 [{desc}] 超时，最后 /health 快照: {value}");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

pub(crate) async fn run_publish_status_scenario(harness: &Harness) {
    let initial = wait_health(harness, "初始配置生效", |value| {
        value["config_state"] == "applied"
    })
    .await;
    assert!(initial["active_generation"].as_u64().unwrap_or(0) >= 1);
    assert!(initial["last_success_generation"].as_u64().unwrap_or(0) >= 1);
    assert!(initial["last_failure"].is_null());

    let store = FileConfigStore::new(&harness.dynamic_path).expect("构造文件配置源失败");
    store
        .modify_all(Box::new(|config| {
            config.static_sites.push(StaticSiteConfig {
                id: "broken".to_string(),
                root: "./missing-galax-conformance-root".to_string(),
                ..Default::default()
            });
            Ok(())
        }))
        .await
        .expect("写入坏静态站点配置应成功持久化");

    let failed = wait_health(harness, "坏配置发布失败状态", |value| {
        value["config_state"] == "failed"
    })
    .await;
    assert_eq!(
        failed["last_failure"]["category"],
        "static_site_root_not_found"
    );
    assert_eq!(
        failed["last_failure"]["summary"],
        "静态站点 root 目录不存在"
    );
    assert!(
        failed["last_failure"].get("entities").is_none(),
        "/health 属无鉴权端点，不得暴露实体级 root 路径明细"
    );
    assert!(
        !failed
            .to_string()
            .contains("missing-galax-conformance-root"),
        "/health 响应不得泄漏失败配置中的宿主机路径"
    );
    assert_eq!(
        failed["active_generation"], initial["active_generation"],
        "发布失败必须保留旧代际"
    );
    assert_eq!(
        failed["last_success_generation"], initial["last_success_generation"],
        "最后一次成功代际不得被失败尝试覆盖"
    );
    assert_eq!(
        failed["last_success_revision"],
        initial["last_success_revision"]
    );
    let still_serving = request(harness.galax_port, "GET", "/alias/", &[]).await;
    assert_eq!(still_serving.status, 200, "旧代际必须继续服务");
    assert_eq!(still_serving.body, b"site-home");
    println!("[发布状态] 坏配置发布失败已暴露结构化原因且旧代际持续服务");

    store
        .modify_all(Box::new(|config| {
            config.static_sites.retain(|site| site.id != "broken");
            Ok(())
        }))
        .await
        .expect("移除坏站点配置应成功持久化");

    let recovered = wait_health(harness, "修复后配置重新生效", |value| {
        value["config_state"] == "applied" && value["last_failure"].is_null()
    })
    .await;
    assert!(
        recovered["active_generation"].as_u64().unwrap_or(0)
            > initial["active_generation"].as_u64().unwrap_or(0),
        "修复后应发布新代际"
    );
    assert_eq!(
        recovered["last_success_generation"], recovered["active_generation"],
        "发布成功后最近成功代际应更新为当前生效代际"
    );
    println!("[发布状态] 修复配置后自动收敛并推进成功代际");
}
