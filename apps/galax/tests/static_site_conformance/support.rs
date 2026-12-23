//! 静态资源差分测试支撑模块：夹具准备、双进程生命周期、原始 HTTP 客户端与响应头规范化。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use galax_model::{
    PrecompressedEncoding, Predicates, RouteDefinition, RuntimeConfig, StaticMountMode,
    StaticSiteConfig,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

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
pub(crate) struct Response {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl Response {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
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
pub(crate) struct Harness {
    _dir: TempDir,
    pub(crate) dynamic_path: PathBuf,
    pub(crate) galax_port: u16,
    pub(crate) observability_port: u16,
    pub(crate) nginx_port: u16,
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

/// 是否强制要求执行真实 Nginx 差分（CI 设置 `REQUIRE_NGINX_CONFORMANCE=1`）。
pub(crate) fn require_nginx_conformance() -> bool {
    std::env::var("REQUIRE_NGINX_CONFORMANCE")
        .is_ok_and(|value| matches!(value.trim(), "1") || value.trim().eq_ignore_ascii_case("true"))
}

pub(crate) fn find_nginx() -> Option<String> {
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
        retry: None,
        grpc_web: false,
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

pub(crate) async fn request(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> Response {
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

pub(crate) async fn spawn_services(nginx_bin: &str) -> Harness {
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
        dynamic_path,
        galax_port,
        observability_port,
        nginx_port,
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

pub(crate) fn assert_header_parity(case: &str, galax: &Response, nginx: &Response, header: &str) {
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
