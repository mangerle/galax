use std::future::Future;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use galax_config::{ConfigBackend, ConfigStoreResult, FileConfigStore};
use galax_model::{
    CertificateConfig, DomainConfig, HealthCheckConfig, HealthCheckType, HttpsMode, LbPolicy,
    McpServiceConfig, OpenapiConfig, OpenapiLocation, PluginDefinition, Predicates,
    RouteDefinition, ServiceConfig, UpstreamProtocol,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

// ============================ 测试夹具与辅助 ============================

#[allow(dead_code)]
trait StoreTestExt {
    async fn upsert_route(&self, route: RouteDefinition) -> ConfigStoreResult<bool>;
    async fn delete_route(&self, id: &str) -> ConfigStoreResult<()>;
    async fn upsert_global_plugin(&self, plugin: PluginDefinition) -> ConfigStoreResult<bool>;
    async fn delete_global_plugin(&self, name: &str) -> ConfigStoreResult<()>;
    async fn upsert_service(&self, name: String, service: ServiceConfig)
    -> ConfigStoreResult<bool>;
    async fn upsert_certificate(&self, cert: CertificateConfig) -> ConfigStoreResult<bool>;
    async fn delete_certificate(&self, id: &str) -> ConfigStoreResult<()>;
    async fn upsert_domain(&self, domain: DomainConfig) -> ConfigStoreResult<bool>;
    async fn delete_domain(&self, host: &str) -> ConfigStoreResult<()>;
    async fn upsert_mcp_service(&self, svc: McpServiceConfig) -> ConfigStoreResult<bool>;
    async fn delete_mcp_service(&self, id: &str) -> ConfigStoreResult<()>;
}

impl StoreTestExt for FileConfigStore {
    async fn upsert_route(&self, route: RouteDefinition) -> ConfigStoreResult<bool> {
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let f = flag.clone();
        self.modify_all(Box::new(move |cfg| {
            if let Some(pos) = cfg.routes.iter().position(|r| r.id == route.id) {
                cfg.routes[pos] = route;
            } else {
                cfg.routes.push(route);
                f.store(true, Ordering::Relaxed);
            }
            Ok(())
        }))
        .await?;
        Ok(flag.load(Ordering::Relaxed))
    }

    async fn delete_route(&self, id: &str) -> ConfigStoreResult<()> {
        let id = id.to_string();
        self.modify_all(Box::new(move |cfg| {
            cfg.routes.retain(|r| r.id != id);
            Ok(())
        }))
        .await
        .map(|_| ())
    }

    async fn upsert_global_plugin(&self, plugin: PluginDefinition) -> ConfigStoreResult<bool> {
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let f = flag.clone();
        self.modify_all(Box::new(move |cfg| {
            if let Some(pos) = cfg
                .global_plugins
                .iter()
                .position(|p| p.name == plugin.name)
            {
                cfg.global_plugins[pos] = plugin;
            } else {
                cfg.global_plugins.push(plugin);
                f.store(true, Ordering::Relaxed);
            }
            Ok(())
        }))
        .await?;
        Ok(flag.load(Ordering::Relaxed))
    }

    async fn delete_global_plugin(&self, name: &str) -> ConfigStoreResult<()> {
        let name = name.to_string();
        self.modify_all(Box::new(move |cfg| {
            cfg.global_plugins.retain(|p| p.name != name);
            Ok(())
        }))
        .await
        .map(|_| ())
    }

    async fn upsert_service(
        &self,
        name: String,
        service: ServiceConfig,
    ) -> ConfigStoreResult<bool> {
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let f = flag.clone();
        self.modify_all(Box::new(move |cfg| {
            if cfg.services.insert(name, service).is_none() {
                f.store(true, Ordering::Relaxed);
            }
            Ok(())
        }))
        .await?;
        Ok(flag.load(Ordering::Relaxed))
    }

    async fn upsert_certificate(&self, cert: CertificateConfig) -> ConfigStoreResult<bool> {
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let f = flag.clone();
        self.modify_all(Box::new(move |cfg| {
            if let Some(pos) = cfg.certificates.iter().position(|c| c.id == cert.id) {
                cfg.certificates[pos] = cert;
            } else {
                cfg.certificates.push(cert);
                f.store(true, Ordering::Relaxed);
            }
            Ok(())
        }))
        .await?;
        Ok(flag.load(Ordering::Relaxed))
    }

    async fn delete_certificate(&self, id: &str) -> ConfigStoreResult<()> {
        let id = id.to_string();
        self.modify_all(Box::new(move |cfg| {
            cfg.certificates.retain(|c| c.id != id);
            Ok(())
        }))
        .await
        .map(|_| ())
    }

    async fn upsert_domain(&self, domain: DomainConfig) -> ConfigStoreResult<bool> {
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let f = flag.clone();
        self.modify_all(Box::new(move |cfg| {
            if let Some(pos) = cfg.domains.iter().position(|d| d.host == domain.host) {
                cfg.domains[pos] = domain;
            } else {
                cfg.domains.push(domain);
                f.store(true, Ordering::Relaxed);
            }
            Ok(())
        }))
        .await?;
        Ok(flag.load(Ordering::Relaxed))
    }

    async fn delete_domain(&self, host: &str) -> ConfigStoreResult<()> {
        let host = host.to_string();
        self.modify_all(Box::new(move |cfg| {
            cfg.domains.retain(|d| d.host != host);
            Ok(())
        }))
        .await
        .map(|_| ())
    }

    async fn upsert_mcp_service(&self, svc: McpServiceConfig) -> ConfigStoreResult<bool> {
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let f = flag.clone();
        self.modify_all(Box::new(move |cfg| {
            if let Some(pos) = cfg.mcp_services.iter().position(|s| s.id == svc.id) {
                cfg.mcp_services[pos] = svc;
            } else {
                cfg.mcp_services.push(svc);
                f.store(true, Ordering::Relaxed);
            }
            Ok(())
        }))
        .await?;
        Ok(flag.load(Ordering::Relaxed))
    }

    async fn delete_mcp_service(&self, id: &str) -> ConfigStoreResult<()> {
        let id = id.to_string();
        self.modify_all(Box::new(move |cfg| {
            cfg.mcp_services.retain(|s| s.id != id);
            Ok(())
        }))
        .await
        .map(|_| ())
    }
}

/// 测试是否顺利通过:Drop 据此决定是否打印 galax 子进程日志(失败排错用)。
static TEST_PASSED: AtomicBool = AtomicBool::new(false);

/// 静态启动配置模板(参考 `tools/bench/forward/gateway-test.yaml`,关闭 TLS / dynamic_route,
/// Static 双实例 echo,开启可观测性管理口供轮询 route_count / rebuild_failures)。
/// 占位符依次:gw_port, obs_port, echo_a_port, echo_b_port, dynamic_yaml_abs_path。
const GATEWAY_YAML_TEMPLATE: &str = "\
http:
  enabled: true
  port: {0}
tls:
  enabled: false
dynamic_route: false
pingora:
  threads: 2
  daemon: false
  error_log: \"\"
  upstream_keepalive_pool_size: 64
log:
  level: \"info,nacos_sdk=error,tracing=warn\"
  format: full
  console:
    enabled: true
    target: stdout
  file:
    enabled: false
observability:
  enabled: true
  port: {1}
discovery:
  - type: \"Static\"
    services:
      echo-svc:
        - instance_id: \"echo-a\"
          service_name: \"echo-svc\"
          ip: \"127.0.0.1\"
          port: {2}
          weight: 100
        - instance_id: \"echo-b\"
          service_name: \"echo-svc\"
          ip: \"127.0.0.1\"
          port: {3}
          weight: 100
dynamic_config:
  type: \"File\"
  path: \"{4}\"
";

/// MCP 服务使用的极简 OpenAPI 规范(本地文件),供 `build_mcp_registry` 解析生成工具表。
/// 含 GET(基线)与带 body 参数的 POST(tools/call 转发回归验证)。
const MINIMAL_OPENAPI: &str = "\
openapi: 3.0.0
info:
  title: echo
  version: \"1.0\"
paths:
  /echo:
    get:
      operationId: echoGet
      responses:
        '200':
          description: ok
    post:
      operationId: echoPost
      requestBody:
        required: true
        content:
          application/json:
            schema:
              type: object
              properties:
                msg:
                  type: string
      responses:
        '200':
          description: ok
";

/// 测试运行期持有的网关环境:子进程 + 配置仓库 + 访问地址。
struct TestEnv {
    store: FileConfigStore,
    gateway_base: String,
    health_url: String,
    child: Option<std::process::Child>,
    tmp_dir: PathBuf,
}

impl TestEnv {
    /// 在子进程 stdout/stderr 落日志失败时,至少把路径暴露出来便于排错。
    fn galax_log_path(&self) -> PathBuf {
        self.tmp_dir.join("galax.log")
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        // 测试失败时打印 galax 子进程日志,便于排错;通过时跳过避免刷屏。
        if !TEST_PASSED.load(Ordering::SeqCst)
            && let Ok(log) = std::fs::read_to_string(self.tmp_dir.join("galax.log"))
            && !log.trim().is_empty()
        {
            eprintln!("=== galax 子进程日志 ===\n{}", log);
        }
        // 临时目录清理:目录由本测试创建,删除安全。
        let _ = std::fs::remove_dir_all(&self.tmp_dir);
    }
}

/// 绑定一个空闲端口(立即释放,交由 galax 子进程重新 bind)。
fn free_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

/// 启动一个 echo 上游:`/sick*` 返回 503(供健康检查标记不健康),其余返回 200,
/// body 含实例标识(`echo-{tag}` / `sick-{tag}`),便于辨识转发落点。
/// 每连接处理一个请求后 `Connection: close`,避免上游连接池复用干扰断言。
fn spawn_echo(listener: TcpListener, tag: &'static str) {
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = match listener.accept().await {
                Ok(x) => x,
                Err(_) => continue,
            };
            tokio::spawn(async move {
                let _ = handle_echo(&mut sock, tag).await;
            });
        }
    });
}

async fn handle_echo(sock: &mut tokio::net::TcpStream, tag: &str) -> Result<()> {
    // 读到请求头结束(\r\n\r\n),随后按 Content-Length 读完请求体;
    // MCP tools/call 转发回归测试断言上游收到改写后的 body。
    let mut buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut tmp))
            .await
            .unwrap_or(Ok(0))?;
        if n == 0 {
            break None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break Some(pos + 4);
        }
        if buf.len() > 65536 {
            break None;
        }
    };
    let Some(header_end) = header_end else {
        return Ok(());
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let path = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/");
    if path.contains("/sick") {
        // 健康检查探测 /sick 时直接断开连接(无任何响应),模拟实例不健康。
        // 比返回 503 更可靠:不依赖 pingora HttpHealthCheck 的状态码判定口径。
        return Ok(());
    }
    // 按 Content-Length 读完请求体(请求头可能已携带部分 body 字节)
    let content_length = head
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|v| v.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    while buf.len().saturating_sub(header_end) < content_length {
        let n = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut tmp))
            .await
            .unwrap_or(Ok(0))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 65536 + content_length {
            break;
        }
    }
    let req_body = String::from_utf8_lossy(
        &buf[header_end..header_end + content_length.min(buf.len() - header_end)],
    )
    .to_string();
    // body 非空时回显(供 MCP 转发断言),空 body 保持历史格式不变
    let body = if req_body.is_empty() {
        format!("echo-{}", tag)
    } else {
        format!("echo-{}|{}", tag, req_body)
    };
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    sock.write_all(resp.as_bytes()).await?;
    Ok(())
}

// ---- 极简 HTTP/1.1 客户端 ----

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

async fn http_get(url: &str) -> Result<Resp> {
    let (host, port, path) = parse_url(url)?;
    let mut stream = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect((host, port)),
    )
    .await
    .context("连接网关超时")??;
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\n\r\n",
        path, host, port
    );
    stream.write_all(req.as_bytes()).await?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut tmp))
            .await
            .unwrap_or(Ok(0))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 1024 * 1024 {
            break;
        }
    }
    parse_resp(&buf)
}

async fn http_post(url: &str, body: &str) -> Result<Resp> {
    let (host, port, path) = parse_url(url)?;
    let mut stream = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect((host, port)),
    )
    .await
    .context("连接网关超时")??;
    let req = format!(
        "POST {} HTTP/1.1\r\nHost: {}:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        path,
        host,
        port,
        body.len(),
        body
    );
    stream.write_all(req.as_bytes()).await?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut tmp))
            .await
            .unwrap_or(Ok(0))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 1024 * 1024 {
            break;
        }
    }
    parse_resp(&buf)
}

fn parse_url(url: &str) -> Result<(&str, u16, String)> {
    let rest = url
        .strip_prefix("http://")
        .context("url 需以 http:// 开头")?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = authority.rsplit_once(':').context("url 需含 host:port")?;
    Ok((host, port.parse()?, format!("/{}", path)))
}

fn parse_resp(buf: &[u8]) -> Result<Resp> {
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("响应缺少头体分隔")?;
    let head = std::str::from_utf8(&buf[..split]).context("响应头非 UTF-8")?;
    let body = &buf[split + 4..];

    let mut lines = head.lines();
    let status_line = lines.next().context("缺少 status line")?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .context("缺少 status code")?
        .parse()?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(": ") {
            headers.push((k.to_ascii_lowercase(), v.to_string()));
        }
    }
    let chunked = headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"));
    let body_str = if chunked {
        decode_chunked(body)
    } else {
        String::from_utf8_lossy(body).to_string()
    };
    Ok(Resp {
        status,
        headers,
        body: body_str,
    })
}

/// 极简 chunked 解码:仅处理本测试遇到的「单/多 chunk + 结束 chunk」形态。
fn decode_chunked(body: &[u8]) -> String {
    let mut result = Vec::new();
    let mut pos = 0;
    while pos < body.len() {
        let line_end = match body[pos..].iter().position(|&b| b == b'\n') {
            Some(p) => pos + p,
            None => break,
        };
        let size_line = std::str::from_utf8(&body[pos..line_end])
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_line, 16).unwrap_or(0);
        pos = line_end + 1;
        if size == 0 {
            break;
        }
        if pos + size > body.len() {
            break;
        }
        result.extend_from_slice(&body[pos..pos + size]);
        pos += size;
        if pos + 2 <= body.len() {
            pos += 2; // 跳过 chunk 尾的 \r\n
        }
    }
    String::from_utf8_lossy(&result).to_string()
}

// ---- 轮询等待热更新生效 ----

async fn wait_for<F, Fut>(desc: &str, timeout: Duration, mut check: F) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<bool>>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if check().await.unwrap_or(false) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("等待 [{}] 超时({:?})", desc, timeout);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// 读取 `/health` 快照的 JSON 字段(route_count / rebuild_failures)。
async fn health_field(env: &TestEnv, field: &str) -> Result<i64> {
    let r = http_get(&env.health_url).await?;
    let v: serde_json::Value = serde_json::from_str(&r.body).context("解析 /health 失败")?;
    Ok(v.get(field).and_then(|x| x.as_i64()).unwrap_or(-1))
}

/// 等待 route_count 达到预期(反映路由树热更新重建结果)。
async fn wait_route_count(env: &TestEnv, expected: i64, desc: &str) -> Result<()> {
    wait_for(desc, Duration::from_secs(10), || {
        let url = env.health_url.clone();
        async move {
            let r = http_get(&url).await?;
            let v: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
            Ok(v["route_count"].as_i64() == Some(expected))
        }
    })
    .await
}

/// 等待指定路径的转发状态码等于预期。
async fn wait_status(
    env: &TestEnv,
    path: &str,
    expected: u16,
    timeout: Duration,
    desc: &str,
) -> Result<()> {
    let base = env.gateway_base.clone();
    let path = path.to_string();
    wait_for(desc, timeout, move || {
        let base = base.clone();
        let path = path.clone();
        async move { Ok(http_get(&format!("{}{}", base, path)).await?.status == expected) }
    })
    .await
}

/// 等待转发响应含指定响应头(名忽略大小写,值精确匹配)。
async fn wait_header(env: &TestEnv, path: &str, name: &str, value: &str, desc: &str) -> Result<()> {
    let base = env.gateway_base.clone();
    let path = path.to_string();
    let name = name.to_ascii_lowercase();
    let value = value.to_string();
    wait_for(desc, Duration::from_secs(10), move || {
        let base = base.clone();
        let path = path.clone();
        let name = name.clone();
        let value = value.clone();
        async move {
            let r = http_get(&format!("{}{}", base, path)).await?;
            Ok(r.headers.iter().any(|(k, v)| *k == name && *v == value))
        }
    })
    .await
}

/// 等待转发响应**不含**指定响应头。
async fn wait_no_header(env: &TestEnv, path: &str, name: &str, desc: &str) -> Result<()> {
    let base = env.gateway_base.clone();
    let path = path.to_string();
    let name = name.to_ascii_lowercase();
    wait_for(desc, Duration::from_secs(10), move || {
        let base = base.clone();
        let path = path.clone();
        let name = name.clone();
        async move {
            let r = http_get(&format!("{}{}", base, path)).await?;
            Ok(!r.headers.iter().any(|(k, _)| *k == name))
        }
    })
    .await
}

/// 等待 galax 子进程日志中出现指定关键词(验证增量重建日志格式)。
async fn wait_log_contains(env: &TestEnv, keyword: &str, desc: &str) -> Result<()> {
    let keyword = keyword.to_string();
    wait_for(desc, Duration::from_secs(10), || {
        let path = env.tmp_dir.join("galax.log");
        let keyword = keyword.clone();
        async move {
            let log = tokio::fs::read_to_string(&path).await.unwrap_or_default();
            Ok(log.contains(&keyword))
        }
    })
    .await
}

/// 构造一条指向 echo-svc 的显式路由,断言 `/echo/**` 转发 200,作为后续测试的基线。
async fn ensure_echo_route(env: &TestEnv) -> Result<()> {
    let mut route = RouteDefinition::new("echo-route", "lb://echo-svc");
    route.predicates = Predicates {
        path: Some(vec!["/echo/**".into()]),
        ..Default::default()
    };
    route.strip_prefix = Some(1);
    env.store.upsert_route(route).await?;
    wait_route_count(env, 1, "基线路由 route_count==1").await?;
    wait_status(
        env,
        "/echo/1",
        200,
        Duration::from_secs(10),
        "基线路由转发 200",
    )
    .await?;
    Ok(())
}

// ============================ 夹具启动 ============================

async fn setup() -> Result<TestEnv> {
    let pid = std::process::id();
    let tmp_dir = std::env::temp_dir().join(format!("galax-e2e-{}", pid));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir)?;

    // 端口分配:galax/管理口用 free_port(释放后子进程 bind);echo 保持 listener
    let gw_port = free_port()?;
    let obs_port = free_port()?;
    let echo_a_listener = TcpListener::bind("127.0.0.1:0").await?;
    let echo_b_listener = TcpListener::bind("127.0.0.1:0").await?;
    let echo_a_port = echo_a_listener.local_addr()?.port();
    let echo_b_port = echo_b_listener.local_addr()?.port();

    // MCP OpenAPI 规范文件
    let openapi_path = tmp_dir.join("echo-openapi.yaml");
    std::fs::write(&openapi_path, MINIMAL_OPENAPI)?;

    // 动态配置文件(空起步)
    let dynamic_path = tmp_dir.join("dynamic.yaml");
    std::fs::write(
        &dynamic_path,
        "routes: []\nglobal_plugins: []\nservices: {}\n",
    )?;

    // 静态启动配置
    let gateway_yaml_path = tmp_dir.join("gateway.yaml");
    // format! 要求格式串为字面量,这里用逐占位符 replace 填充端口与路径。
    let gateway_yaml = GATEWAY_YAML_TEMPLATE
        .replace("{0}", &gw_port.to_string())
        .replace("{1}", &obs_port.to_string())
        .replace("{2}", &echo_a_port.to_string())
        .replace("{3}", &echo_b_port.to_string())
        .replace("{4}", &dynamic_path.to_string_lossy().replace('\\', "/"));
    std::fs::write(&gateway_yaml_path, &gateway_yaml)?;

    // 启动两个 echo 上游
    spawn_echo(echo_a_listener, "a");
    spawn_echo(echo_b_listener, "b");

    // 启动 galax 子进程
    let galax_bin = env!("CARGO_BIN_EXE_galax");
    let log_path = tmp_dir.join("galax.log");
    let log_file = std::fs::File::create(&log_path)?;
    let stderr = log_file.try_clone()?;
    let child = Command::new(galax_bin)
        .arg("-c")
        .arg(&gateway_yaml_path)
        // Local OpenAPI 默认 Fail-Closed，测试显式将沙箱根目录限定在临时用例目录
        .env("GALAX_OPENAPI_BASE_DIR", &tmp_dir)
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(stderr))
        .spawn()
        .context("启动 galax 子进程失败")?;

    // 测试侧持同一 FileConfigStore:CRUD 写文件 -> 网关 watcher 热更新
    let store = FileConfigStore::new(&dynamic_path)?;

    let env = TestEnv {
        store,
        gateway_base: format!("http://127.0.0.1:{}", gw_port),
        health_url: format!("http://127.0.0.1:{}/health", obs_port),
        child: Some(child),
        tmp_dir,
    };

    // 等待网关就绪(初始空配置 apply 后 /health 返回 200)
    let health_url = env.health_url.clone();
    let ready = wait_for("galax 启动就绪", Duration::from_secs(30), || {
        let url = health_url.clone();
        async move {
            Ok(http_get(&url)
                .await
                .map(|r| r.status == 200)
                .unwrap_or(false))
        }
    })
    .await;
    if let Err(e) = ready {
        let log = std::fs::read_to_string(env.galax_log_path()).unwrap_or_default();
        bail!("galax 启动失败({}),galax 日志:\n{}", e, log);
    }

    Ok(env)
}

mod scenarios;
