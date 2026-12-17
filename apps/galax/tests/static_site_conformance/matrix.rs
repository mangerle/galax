//! 可执行语义矩阵用例定义（与 docs/static_site_semantics_matrix.md 用例 ID 一一对应）。

/// 由动态场景执行器覆盖并在文档矩阵中登记的用例 ID。
pub(crate) const DYNAMIC_CASE_IDS: [&str; 2] = [
    "method_allow_header_divergence",
    "symlink_escape_divergence",
];

pub(crate) enum MatrixExpectation {
    /// 两端行为必须一致，断言状态码、指定响应头与可选响应体完全一致。
    Parity {
        status: u16,
        headers: &'static [&'static str],
        compare_body: bool,
    },
    /// 有意设计的差异：断言两端各自预期状态（并可在附加断言中锁定更多语义）。
    Divergence {
        galax_status: u16,
        nginx_status: u16,
        note: &'static str,
    },
}

pub(crate) struct MatrixCase {
    pub(crate) id: &'static str,
    pub(crate) method: &'static str,
    pub(crate) path: &'static str,
    pub(crate) headers: &'static [(&'static str, &'static str)],
    pub(crate) expectation: MatrixExpectation,
}

pub(crate) fn semantic_matrix() -> Vec<MatrixCase> {
    vec![
        MatrixCase {
            id: "root_bare_dir_redirect",
            method: "GET",
            path: "/root",
            headers: &[],
            expectation: MatrixExpectation::Parity {
                status: 301,
                headers: &["location"],
                compare_body: false,
            },
        },
        MatrixCase {
            id: "root_index",
            method: "GET",
            path: "/root/",
            headers: &[],
            expectation: MatrixExpectation::Parity {
                status: 200,
                headers: &["content-type", "content-length"],
                compare_body: true,
            },
        },
        MatrixCase {
            id: "root_file",
            method: "GET",
            path: "/root/a.js",
            headers: &[],
            expectation: MatrixExpectation::Parity {
                status: 200,
                headers: &["content-type", "content-length"],
                compare_body: true,
            },
        },
        MatrixCase {
            id: "root_subdir_redirect",
            method: "GET",
            path: "/root/sub",
            headers: &[],
            expectation: MatrixExpectation::Parity {
                status: 301,
                headers: &["location"],
                compare_body: false,
            },
        },
        MatrixCase {
            id: "root_subdir_index",
            method: "GET",
            path: "/root/sub/",
            headers: &[],
            expectation: MatrixExpectation::Parity {
                status: 200,
                headers: &["content-type"],
                compare_body: true,
            },
        },
        MatrixCase {
            id: "root_missing",
            method: "GET",
            path: "/root/missing",
            headers: &[],
            expectation: MatrixExpectation::Parity {
                status: 404,
                headers: &[],
                compare_body: false,
            },
        },
        MatrixCase {
            id: "alias_index",
            method: "GET",
            path: "/alias/",
            headers: &[],
            expectation: MatrixExpectation::Parity {
                status: 200,
                headers: &["content-type", "content-length"],
                compare_body: true,
            },
        },
        MatrixCase {
            id: "alias_asset",
            method: "GET",
            path: "/alias/assets/app.js",
            headers: &[],
            expectation: MatrixExpectation::Parity {
                status: 200,
                headers: &["content-type", "content-length"],
                compare_body: true,
            },
        },
        MatrixCase {
            id: "alias_subdir_redirect_preserves_prefix",
            method: "GET",
            path: "/alias/sub?tab=1",
            headers: &[],
            expectation: MatrixExpectation::Parity {
                status: 301,
                headers: &["location"],
                compare_body: false,
            },
        },
        MatrixCase {
            id: "alias_subdir_index",
            method: "GET",
            path: "/alias/sub/",
            headers: &[],
            expectation: MatrixExpectation::Parity {
                status: 200,
                headers: &["content-type"],
                compare_body: true,
            },
        },
        MatrixCase {
            id: "alias_missing",
            method: "GET",
            path: "/alias/missing",
            headers: &[],
            expectation: MatrixExpectation::Parity {
                status: 404,
                headers: &[],
                compare_body: false,
            },
        },
        MatrixCase {
            id: "hidden_dotfile_denied",
            method: "GET",
            path: "/alias/.env",
            headers: &[],
            expectation: MatrixExpectation::Parity {
                status: 404,
                headers: &[],
                compare_body: false,
            },
        },
        MatrixCase {
            id: "method_post_not_allowed",
            method: "POST",
            path: "/alias/index.html",
            headers: &[],
            expectation: MatrixExpectation::Parity {
                status: 405,
                headers: &[],
                compare_body: false,
            },
        },
        MatrixCase {
            id: "head_file",
            method: "HEAD",
            path: "/alias/index.html",
            headers: &[],
            expectation: MatrixExpectation::Parity {
                status: 200,
                headers: &["content-type", "content-length"],
                compare_body: true,
            },
        },
        MatrixCase {
            id: "range_single",
            method: "GET",
            path: "/alias/plain.txt",
            headers: &[("Range", "bytes=2-5")],
            expectation: MatrixExpectation::Parity {
                status: 206,
                headers: &[
                    "accept-ranges",
                    "content-range",
                    "content-length",
                    "content-type",
                ],
                compare_body: true,
            },
        },
        MatrixCase {
            id: "range_suffix",
            method: "GET",
            path: "/alias/plain.txt",
            headers: &[("Range", "bytes=-3")],
            expectation: MatrixExpectation::Parity {
                status: 206,
                headers: &["content-range", "content-length"],
                compare_body: true,
            },
        },
        MatrixCase {
            id: "range_unsatisfiable",
            method: "GET",
            path: "/alias/plain.txt",
            headers: &[("Range", "bytes=100-")],
            expectation: MatrixExpectation::Parity {
                status: 416,
                headers: &["content-range"],
                compare_body: false,
            },
        },
        MatrixCase {
            id: "range_invalid_interval",
            method: "GET",
            path: "/alias/plain.txt",
            headers: &[("Range", "bytes=5-1")],
            expectation: MatrixExpectation::Parity {
                status: 416,
                headers: &["content-range"],
                compare_body: false,
            },
        },
        MatrixCase {
            id: "gzip_plain_without_accept_encoding",
            method: "GET",
            path: "/gz/plain.txt",
            headers: &[],
            expectation: MatrixExpectation::Parity {
                status: 200,
                headers: &["content-encoding", "content-length", "content-type"],
                compare_body: true,
            },
        },
        MatrixCase {
            id: "gzip_variant_selected",
            method: "GET",
            path: "/gz/plain.txt",
            headers: &[("Accept-Encoding", "gzip")],
            expectation: MatrixExpectation::Parity {
                status: 200,
                headers: &["content-encoding", "vary", "content-length", "content-type"],
                compare_body: true,
            },
        },
        MatrixCase {
            id: "gzip_q_zero_falls_back_plain",
            method: "GET",
            path: "/gz/plain.txt",
            headers: &[("Accept-Encoding", "gzip;q=0")],
            expectation: MatrixExpectation::Parity {
                status: 200,
                headers: &["content-encoding", "content-length"],
                compare_body: true,
            },
        },
        MatrixCase {
            id: "gzip_with_range",
            method: "GET",
            path: "/gz/plain.txt",
            headers: &[("Accept-Encoding", "gzip"), ("Range", "bytes=0-3")],
            expectation: MatrixExpectation::Parity {
                status: 206,
                headers: &[
                    "accept-ranges",
                    "content-encoding",
                    "vary",
                    "content-range",
                    "content-length",
                ],
                compare_body: true,
            },
        },
        MatrixCase {
            id: "gzip_with_unsatisfiable_range",
            method: "GET",
            path: "/gz/plain.txt",
            headers: &[("Accept-Encoding", "gzip"), ("Range", "bytes=100-")],
            expectation: MatrixExpectation::Parity {
                status: 416,
                headers: &["content-encoding", "vary", "content-range"],
                compare_body: false,
            },
        },
        MatrixCase {
            id: "spa_existing_asset",
            method: "GET",
            path: "/spa/assets/app.js",
            headers: &[],
            expectation: MatrixExpectation::Parity {
                status: 200,
                headers: &["content-type"],
                compare_body: true,
            },
        },
        MatrixCase {
            id: "spa_history_fallback",
            method: "GET",
            path: "/spa/users/42",
            headers: &[],
            expectation: MatrixExpectation::Parity {
                status: 200,
                headers: &["content-type"],
                compare_body: true,
            },
        },
        MatrixCase {
            id: "alias_bare_prefix_divergence",
            method: "GET",
            path: "/alias",
            headers: &[],
            expectation: MatrixExpectation::Divergence {
                galax_status: 200,
                nginx_status: 301,
                note: "Galax alias 路由 /alias/** 将裸前缀直接映射为站点根 index；Nginx 标准别名配置需要显式 location = /alias 重定向到 /alias/",
            },
        },
        MatrixCase {
            id: "spa_missing_asset_divergence",
            method: "GET",
            path: "/spa/missing.js",
            headers: &[("Accept", "*/*")],
            expectation: MatrixExpectation::Divergence {
                galax_status: 404,
                nginx_status: 200,
                note: "带浏览器脚本典型 Accept:*/* 请求缺失 .js 时 Galax 仍严格 404；Nginx try_files 默认回退 200 index",
            },
        },
        MatrixCase {
            id: "multi_range_divergence",
            method: "GET",
            path: "/alias/plain.txt",
            headers: &[("Range", "bytes=0-1,4-5")],
            expectation: MatrixExpectation::Divergence {
                galax_status: 200,
                nginx_status: 206,
                note: "Galax 第一版仅支持单区间 Range，多区间按 RFC 允许忽略并返回完整 200；Nginx 返回 multipart/byteranges 206",
            },
        },
        MatrixCase {
            id: "encoded_traversal_divergence",
            method: "GET",
            path: "/alias/%2e%2e/outside/secret.txt",
            headers: &[],
            expectation: MatrixExpectation::Divergence {
                galax_status: 400,
                nginx_status: 404,
                note: "双方均拒绝越界访问，但 Galax 全局 URI 守卫直接返回 400，Nginx 解码规范化后落入不存在的文档路径返回 404",
            },
        },
    ]
}
