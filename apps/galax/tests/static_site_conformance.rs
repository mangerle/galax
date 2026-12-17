//! 静态资源语义矩阵与真实 Nginx 差分一致性测试。
//!
//! # 设计原理（Why）
//! 静态文件行为最容易出现“凭记忆实现、凭感觉争论语义”的问题。本测试用同一份磁盘夹具
//! 同时拉起真实 `galax` 网关与真实 `nginx` 进程，按与
//! `docs/static_site_semantics_matrix.md` 一致的决策矩阵逐项发送相同请求并比对：
//! - `Parity` 用例断言两端状态码、指定规范化响应头与响应体一致；
//! - `Divergence` 用例显式锁住有意设计的差异（并断言两端各自预期结果），防止未来
//!   无意变更造成语义漂移；
//! - 动态场景覆盖条件请求（304 / If-Range）、HEAD、gzip + Range 组合；
//! - 发布状态端到端场景验证“控制面写入坏配置 -> 旧代际继续服务 + `/health` 暴露
//!   失败原因与最后成功代际 -> 修复后自动收敛”的 Fail-Closed 闭环。
//!
//! 运行：`cargo test -p galax --test static_site_conformance -- --nocapture`
//! 环境缺少 `nginx` 可执行文件时打印跳过原因并直接返回，避免在无 Nginx 的开发环境中
//! 误报失败；CI 可通过 `REQUIRE_NGINX_CONFORMANCE=1` 强制要求存在 Nginx，缺失时直接失败。

#[path = "static_site_conformance/matrix.rs"]
mod matrix;
#[path = "static_site_conformance/scenarios.rs"]
mod scenarios;
#[path = "static_site_conformance/support.rs"]
mod support;

use scenarios::{run_async_semantics, run_matrix, run_publish_status_scenario};
use support::{find_nginx, require_nginx_conformance, spawn_services};

/// 校验 `docs/static_site_semantics_matrix.md` 与可执行语义矩阵用例 ID 保持一一对应。
#[test]
fn semantic_matrix_doc_matches_executable_matrix_ids() {
    let doc = include_str!("../../../docs/static_site_semantics_matrix.md");
    let matrix_section = doc
        .split("## 2. 与真实 Nginx 的差分用例矩阵")
        .nth(1)
        .and_then(|rest| rest.split("### 其他由端到端测试锁定的行为").next())
        .expect("语义矩阵文档应包含第 2 节用例表");
    let doc_ids: std::collections::HashSet<&str> = matrix_section
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let rest = line.strip_prefix("| `")?;
            rest.split_once('`').map(|(id, _)| id)
        })
        .collect();
    let case_ids: std::collections::HashSet<&str> = matrix::semantic_matrix()
        .iter()
        .map(|case| case.id)
        .chain(matrix::DYNAMIC_CASE_IDS)
        .collect();

    let missing_in_doc: Vec<&str> = case_ids.difference(&doc_ids).copied().collect();
    let stale_in_doc: Vec<&str> = doc_ids.difference(&case_ids).copied().collect();
    assert!(
        missing_in_doc.is_empty(),
        "语义矩阵文档缺少可执行用例条目: {missing_in_doc:?}"
    );
    assert!(
        stale_in_doc.is_empty(),
        "语义矩阵文档存在已不存在的用例条目: {stale_in_doc:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn static_site_semantics_matrix_matches_real_nginx_and_apply_status() {
    let Some(nginx_bin) = find_nginx() else {
        assert!(
            !require_nginx_conformance(),
            "REQUIRE_NGINX_CONFORMANCE 已启用但未找到 nginx 可执行文件（可通过 NGINX_BIN 指定路径）"
        );
        eprintln!("跳过静态站点 Nginx 差分测试：未找到 nginx 可执行文件（可通过 NGINX_BIN 指定）");
        return;
    };
    let harness = spawn_services(&nginx_bin).await;
    run_matrix(&harness).await;
    run_async_semantics(&harness).await;
    run_publish_status_scenario(&harness).await;
}
