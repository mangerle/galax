//! 静态文件测试共享夹具：真实 Gateway、HTTP/1.1 Duplex Session 请求与响应解析。

use std::path::Path;

use galax_model::{
    PluginDefinition, Predicates, RouteDefinition, RuntimeConfig, StaticMountMode,
    StaticSiteConfig, TimeoutConfig,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::super::*;
use crate::engine::Gateway;

/// 测试响应解析结果。
pub(super) struct TestResponse {
    pub(super) status: u16,
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: Vec<u8>,
}

impl TestResponse {
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

pub(super) fn write_file(root: &Path, relative: &str, content: &[u8]) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("创建测试目录失败");
    }
    std::fs::write(&path, content).expect("写入测试文件失败");
}

pub(super) fn static_site_config(root: &Path) -> StaticSiteConfig {
    StaticSiteConfig {
        id: "web".to_string(),
        root: root.to_string_lossy().into_owned(),
        ..Default::default()
    }
}

pub(super) fn runtime_config(site: StaticSiteConfig) -> RuntimeConfig {
    runtime_config_with_route(site, static_route(Vec::new()))
}

pub(super) fn runtime_config_with_route(
    site: StaticSiteConfig,
    route: RouteDefinition,
) -> RuntimeConfig {
    RuntimeConfig {
        routes: vec![route],
        static_sites: vec![site],
        ..Default::default()
    }
}

pub(super) fn static_route_with(
    paths: Vec<&str>,
    static_mount: Option<StaticMountMode>,
    strip_prefix: Option<usize>,
) -> RouteDefinition {
    RouteDefinition {
        id: "static-web".to_string(),
        uri: "static://web".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(paths.into_iter().map(str::to_string).collect()),
            ..Default::default()
        },
        plugins: vec![],
        strip_prefix,
        strip_index: None,
        static_mount,
        timeout: None,
        retry: None,
        grpc_web: false,
    }
}

pub(super) fn static_route(plugins: Vec<PluginDefinition>) -> RouteDefinition {
    RouteDefinition {
        id: "static-web".to_string(),
        uri: "static://web".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/**".to_string()]),
            ..Default::default()
        },
        plugins,
        strip_prefix: None,
        strip_index: None,
        static_mount: None,
        timeout: None,
        retry: None,
        grpc_web: false,
    }
}

pub(super) fn gateway_for(config: RuntimeConfig) -> Gateway {
    let gateway =
        Gateway::new(config, TimeoutConfig::default(), None).expect("创建静态站点网关失败");
    gateway.mark_ready();
    gateway
}

pub(super) fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

pub(super) async fn read_response(
    client: &mut tokio::io::DuplexStream,
    method: &str,
) -> TestResponse {
    let mut buf = Vec::with_capacity(4096);
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        let mut chunk = [0u8; 1024];
        let read = client.read(&mut chunk).await.expect("读取响应头失败");
        assert!(read > 0, "响应在响应头结束前提前关闭");
        buf.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("响应缺少状态行");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .expect("状态行缺少数字状态码");
    let mut headers = Vec::with_capacity(16);
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    let no_body =
        method == "HEAD" || status == 304 || status == 204 || (100..200).contains(&status);
    let expected = if no_body {
        0
    } else {
        headers
            .iter()
            .find(|(key, _)| key == "content-length")
            .and_then(|(_, value)| value.parse::<usize>().ok())
            .unwrap_or(0)
    };
    let mut body = buf[header_end + 4..].to_vec();
    body.truncate(expected);
    while body.len() < expected {
        let mut chunk = vec![0u8; (expected - body.len()).min(64 * 1024)];
        let read = client.read(&mut chunk).await.expect("读取响应体失败");
        assert!(read > 0, "响应体不完整即关闭连接");
        body.extend_from_slice(&chunk[..read]);
    }
    TestResponse {
        status,
        headers,
        body,
    }
}

pub(super) async fn send_request(
    gateway: &Gateway,
    method: &str,
    target: &str,
    extra_headers: &[(&str, &str)],
) -> (TestResponse, ProxyCtx) {
    let (mut client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let stream: pingora::protocols::Stream = Box::new(server);
    let mut session = Session::new_h1(stream);
    let mut request =
        format!("{method} {target} HTTP/1.1\r\nHost: test.local\r\nConnection: close\r\n");
    for (name, value) in extra_headers {
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    client
        .write_all(request.as_bytes())
        .await
        .expect("写入测试请求失败");
    session.read_request().await.expect("读取测试请求失败");
    let mut ctx = ProxyCtx::default();
    let handled = gateway
        .proxy_engine()
        .handle_request_filter(&mut session, &mut ctx)
        .await
        .expect("静态资源请求处理不应返回内部错误");
    assert!(handled, "静态路由必须在请求过滤阶段完成响应");
    let response = read_response(&mut client, method).await;
    (response, ctx)
}
