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
//! 环境缺少 `nginx` 可执行文件时打印跳过原因并直接返回，避免在无 Nginx 的开发/CI
//! 环境中误报失败。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use galax_config::{ConfigBackend, FileConfigStore};
use galax_model::{
    PrecompressedEncoding, Predicates, RouteDefinition, RuntimeConfig, StaticMountMode,
    StaticSiteConfig,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// 测试用确定性 gzip 字节（压缩内容为 `0123456789`）。
const PLAIN_GZIP_BYTES: &[u8] = &[
    31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 51, 48, 52, 50, 54, 49, 53, 51, 183, 176, 4, 0, 198, 199,
    132, 166, 10, 0, 0, 0,
];

/// 网关启动配置模板（占位符：网关端口、可观测端口、动态配置路径）。
const GATEWAY_YAML_TEMPLATE: &str = "\
http:
  enabled: true
  port: {port}
tls:
  enabled: false
dynamic_route: false
pingora:
  threads: 1
  daemon: false
  error_log: \"\"
log:
  level: \"error\"
  format: compact
  console:
    enabled: true
    target: stdout
  file:
    enabled: false
observability:
  enabled: true
  port: {observability_port}
dynamic_config:
  type: \"File\"
  path: \"{dynamic_path}\"
";

/// HTTP 响应原始解析结果。
#[derive(Debug, Clone)]
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// 子进程守卫：测试结束或 panic 时回收网关/Nginx 进程。
struct ProcessGuard {
    child: Child,
    nginx: Option<NginxStopInfo>,
}

struct NginxStopInfo {
    bin: String,
    prefix: String,
    config: String,
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        if let Some(info) = &self.nginx {
            let _ = Command::new(&info.bin)
                .args(["-p", &info.prefix, "-c", &info.config, "-s", "stop"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 测试夹具与两个被测服务。
struct Harness {
    _dir: TempDir,
    base: PathBuf,
    rootfs: PathBuf,
    site: PathBuf,
    dynamic_path: PathBuf,
    galax_port: u16,
    observability_port: u16,
    nginx_port: u16,
    nginx_bin: String,
    _galax: ProcessGuard,
    _nginx: ProcessGuard,
}

fn write_file(root: &Path, relative: &str, content: &[u8]) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("创建夹具目录失败");
    }
    std::fs::write(&path, content).expect("写入夹具文件失败");
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定随机端口失败");
    listener.local_addr().expect("读取随机端口失败").port()
}

fn find_nginx() -> Option<String> {
    if let Ok(bin) = std::env::var("NGINX_BIN")
        && !bin.trim().is_empty()
    {
        return Some(bin);
    }
    for candidate in ["/usr/sbin/nginx", "/usr/local/sbin/nginx", "/usr/bin/nginx"] {
        if Path::new(candidate).is_file() {
            return Some(candidate.to_string());
        }
    }
    Command::new("nginx")
        .arg("-v")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()
        .filter(|status| status.success())
        .map(|_| "nginx".to_string())
}

fn build_static_route(
    id: &str,
    site_id: &str,
    path: &str,
    mount: StaticMountMode,
) -> RouteDefinition {
    RouteDefinition {
        id: id.to_string(),
        uri: format!("static://{site_id}"),
        order: 0,
        predicates: Predicates {
            path: Some(vec![path.to_string()]),
            ..Default::default()
        },
        plugins: Vec::new(),
        strip_prefix: None,
        strip_index: None,
        static_mount: Some(mount),
        timeout: None,
    }
}

fn build_dynamic_config(rootfs: &Path, site: &Path) -> RuntimeConfig {
    let rootfs_str = rootfs.to_string_lossy().into_owned();
    let site_str = site.to_string_lossy().into_owned();
    RuntimeConfig {
        static_sites: vec![
            StaticSiteConfig {
                id: "rootweb".to_string(),
                root: rootfs_str.clone(),
                index: "index.html".to_string(),
                ..Default::default()
            },
            StaticSiteConfig {
                id: "aliasweb".to_string(),
                root: site_str.clone(),
                index: "index.html".to_string(),
                ..Default::default()
            },
            StaticSiteConfig {
                id: "gzweb".to_string(),
                root: site_str.clone(),
                index: "index.html".to_string(),
                precompressed: vec![PrecompressedEncoding::Gzip],
                ..Default::default()
            },
            StaticSiteConfig {
                id: "spaweb".to_string(),
                root: site_str,
                index: "index.html".to_string(),
                spa_fallback: true,
                ..Default::default()
            },
        ],
        routes: vec![
            build_static_route("root-route", "rootweb", "/root/**", StaticMountMode::Root),
            build_static_route(
                "alias-route",
                "aliasweb",
                "/alias/**",
                StaticMountMode::Alias,
            ),
            build_static_route("gz-route", "gzweb", "/gz/**", StaticMountMode::Alias),
            build_static_route("spa-route", "spaweb", "/spa/**", StaticMountMode::Alias),
        ],
        ..Default::default()
    }
}

fn nginx_config(base: &Path, rootfs: &Path, site: &Path, port: u16) -> String {
    format!(
        "\
worker_processes 1;
pid {base}/nginx.pid;
error_log {base}/nginx-error.log error;
events {{ worker_connections 64; }}
http {{
  include /etc/nginx/mime.types;
  default_type application/octet-stream;
  access_log off;
  absolute_redirect off;
  server {{
    listen 127.0.0.1:{port};
    root {rootfs};
    index index.html;
    location ~ /\\. {{ return 404; }}
    location = /alias {{ return 301 /alias/; }}
    location /root/ {{ root {rootfs}; index index.html; }}
    location /alias/ {{ alias {site}/; index index.html; }}
    location /gz/ {{ alias {site}/; index index.html; gzip_static on; gzip_vary on; }}
    location /spa/ {{ root {base}; index index.html; try_files $uri $uri/ /spa/index.html; }}
  }}
}}
",
        base = base.display(),
        rootfs = rootfs.display(),
        site = site.display(),
        port = port
    )
}

async fn try_request(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> anyhow::Result<Response> {
    let mut stream = tokio::time::timeout(
        Duration::from_secs(3),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await??;
    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut raw = Vec::with_capacity(4096);
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut raw)).await??;
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| anyhow::anyhow!("响应缺少头体分隔符"))?;
    let head = std::str::from_utf8(&raw[..split])?;
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| anyhow::anyhow!("响应缺少状态行"))?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| anyhow::anyhow!("响应状态行缺少状态码"))?;
    let mut parsed_headers = Vec::with_capacity(16);
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            parsed_headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    Ok(Response {
        status,
        headers: parsed_headers,
        body: raw[split + 4..].to_vec(),
    })
}

async fn request(port: u16, method: &str, path: &str, headers: &[(&str, &str)]) -> Response {
    try_request(port, method, path, headers)
        .await
        .unwrap_or_else(|error| panic!("请求 {method} {path} 失败: {error}"))
}

async fn wait_http_ready(port: u16, label: &str, log_path: &Path) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(response) = try_request(port, "GET", "/alias/", &[]).await
            && response.status == 200
        {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            let log = std::fs::read_to_string(log_path).unwrap_or_default();
            panic!("等待 {label} 就绪超时，日志:\n{log}");
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

fn prepare_fixture(base: &Path) -> (PathBuf, PathBuf) {
    let rootfs = base.join("rootfs");
    let site = base.join("spa");
    let outside = base.join("outside");
    // root 语义站点：请求 /root/** 映射到 rootfs/root/**。
    write_file(&rootfs, "root/index.html", b"root-home");
    write_file(&rootfs, "root/a.js", b"root-js");
    write_file(&rootfs, "root/sub/index.html", b"root-sub-home");
    // alias 语义站点：站点根目录位于 base/spa，Nginx SPA 使用 root base + try_files。
    write_file(&site, "index.html", b"site-home");
    write_file(&site, "assets/app.js", b"console.log('site');");
    write_file(&site, "sub/index.html", b"sub-home");
    write_file(&site, "plain.txt", b"0123456789");
    write_file(&site, "plain.txt.gz", PLAIN_GZIP_BYTES);
    write_file(&site, ".env", b"SECRET-ENV");
    write_file(&outside, "secret.txt", b"OUTSIDE-SECRET");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join("secret.txt"), site.join("leak.txt"))
            .expect("创建符号链接夹具失败");
    }
    (rootfs, site)
}

async fn spawn_services(nginx_bin: &str) -> Harness {
    let dir = TempDir::new().expect("创建临时目录失败");
    let base = dir.path().to_path_buf();
    let (rootfs, site) = prepare_fixture(&base);

    let galax_port = free_port();
    let observability_port = free_port();
    let nginx_port = free_port();

    let dynamic_path = base.join("dynamic.yaml");
    let dynamic_config = build_dynamic_config(&rootfs, &site);
    let dynamic_yaml = yaml_serde::to_string(&dynamic_config).expect("序列化动态配置失败");
    std::fs::write(&dynamic_path, dynamic_yaml).expect("写入动态配置失败");

    let gateway_yaml_path = base.join("gateway.yaml");
    let gateway_yaml = GATEWAY_YAML_TEMPLATE
        .replace("{port}", &galax_port.to_string())
        .replace("{observability_port}", &observability_port.to_string())
        .replace(
            "{dynamic_path}",
            &dynamic_path.to_string_lossy().replace('\\', "/"),
        );
    std::fs::write(&gateway_yaml_path, gateway_yaml).expect("写入网关配置失败");

    let galax_log = base.join("galax.log");
    let galax_stdout = std::fs::File::create(&galax_log).expect("创建网关日志失败");
    let galax_stderr = galax_stdout.try_clone().expect("复制网关日志句柄失败");
    let galax_child = Command::new(env!("CARGO_BIN_EXE_galax"))
        .arg("-c")
        .arg(&gateway_yaml_path)
        .stdout(Stdio::from(galax_stdout))
        .stderr(Stdio::from(galax_stderr))
        .spawn()
        .expect("启动 galax 子进程失败");
    let galax_guard = ProcessGuard {
        child: galax_child,
        nginx: None,
    };

    let nginx_conf_path = base.join("nginx.conf");
    let nginx_conf = nginx_config(&base, &rootfs, &site, nginx_port);
    std::fs::write(&nginx_conf_path, &nginx_conf).expect("写入 Nginx 配置失败");
    let nginx_log = base.join("nginx.stdout.log");
    let nginx_stdout = std::fs::File::create(&nginx_log).expect("创建 Nginx 日志失败");
    let nginx_stderr = nginx_stdout.try_clone().expect("复制 Nginx 日志句柄失败");
    let nginx_child = Command::new(nginx_bin)
        .args([
            "-p",
            base.to_string_lossy().as_ref(),
            "-c",
            nginx_conf_path.to_string_lossy().as_ref(),
            "-g",
            "daemon off;",
        ])
        .stdout(Stdio::from(nginx_stdout))
        .stderr(Stdio::from(nginx_stderr))
        .spawn()
        .expect("启动 Nginx 子进程失败");
    let nginx_guard = ProcessGuard {
        child: nginx_child,
        nginx: Some(NginxStopInfo {
            bin: nginx_bin.to_string(),
            prefix: base.to_string_lossy().into_owned(),
            config: nginx_conf_path.to_string_lossy().into_owned(),
        }),
    };

    wait_http_ready(galax_port, "galax", &galax_log).await;
    wait_http_ready(nginx_port, "nginx", &nginx_log).await;

    Harness {
        _dir: dir,
        base,
        rootfs,
        site,
        dynamic_path,
        galax_port,
        observability_port,
        nginx_port,
        nginx_bin: nginx_bin.to_string(),
        _galax: galax_guard,
        _nginx: nginx_guard,
    }
}

fn normalize_header(name: &str, value: Option<&str>) -> Option<String> {
    let value = value?;
    let normalized = match name {
        "content-type" => {
            let essence = value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            if essence == "application/javascript" {
                "text/javascript".to_string()
            } else {
                essence
            }
        }
        "vary" => {
            let mut tokens: Vec<String> = value
                .split(',')
                .map(|token| token.trim().to_ascii_lowercase())
                .filter(|token| !token.is_empty())
                .collect();
            tokens.sort();
            tokens.join(",")
        }
        "location" => {
            // 将绝对重定向规范化为 path?query（镜像 Nginx absolute_redirect off 语义）。
            match value
                .strip_prefix("http://")
                .or_else(|| value.strip_prefix("https://"))
            {
                Some(rest) => match rest.find('/') {
                    Some(index) => rest[index..].to_string(),
                    None => "/".to_string(),
                },
                None => value.to_string(),
            }
        }
        _ => value.trim().to_string(),
    };
    Some(normalized)
}

fn assert_header_parity(case: &str, galax: &Response, nginx: &Response, header: &str) {
    let left = normalize_header(header, galax.header(header));
    let right = normalize_header(header, nginx.header(header));
    assert_eq!(
        left,
        right,
        "用例 [{case}] 响应头 [{header}] 不一致: galax={:?}, nginx={:?}",
        galax.header(header),
        nginx.header(header)
    );
}

/// 语义矩阵条目：一致性用例与显式差异用例共用同一执行器。
enum MatrixExpectation {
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

struct MatrixCase {
    id: &'static str,
    method: &'static str,
    path: &'static str,
    headers: &'static [(&'static str, &'static str)],
    expectation: MatrixExpectation,
}

fn semantic_matrix() -> Vec<MatrixCase> {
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
                headers: &["content-range", "content-length", "content-type"],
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

async fn run_matrix(harness: &Harness) {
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

async fn run_async_semantics(harness: &Harness) {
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

async fn run_publish_status_scenario(harness: &Harness) {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn static_site_semantics_matrix_matches_real_nginx_and_apply_status() {
    let Some(nginx_bin) = find_nginx() else {
        eprintln!("跳过静态站点 Nginx 差分测试：未找到 nginx 可执行文件（可通过 NGINX_BIN 指定）");
        return;
    };
    let harness = spawn_services(&nginx_bin).await;
    run_matrix(&harness).await;
    run_async_semantics(&harness).await;
    run_publish_status_scenario(&harness).await;
    // 保持夹具目录字段被读取以确认夹具完整存在。
    assert!(harness.base.exists() && harness.rootfs.exists() && harness.site.exists());
    assert!(!harness.nginx_bin.is_empty());
}
