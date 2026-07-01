//! galax-core 模块实现了 Pingora 的 `ProxyHttp` trait，是整个网关的运行时执行引擎。
//! 它负责路由分发、过滤器链式驱动、服务实例挑选，并彻底规避了 Host/SNI 不匹配、死连接残留等工业级隐患。

pub mod context;
pub mod engine;
pub mod syncer;

pub use context::GatewayCtx;
pub use engine::{Gateway, build_plugin_cache};
pub use syncer::RouteSyncer;

use async_trait::async_trait;
use log::{debug, error, info, warn};
use pingora::http::ResponseHeader;
use pingora::proxy::{ProxyHttp, Session};
use pingora::upstreams::peer::HttpPeer;
use std::collections::HashMap;
use std::net::ToSocketAddrs;
use std::time::Duration;
use std::str::FromStr;

#[async_trait]
impl ProxyHttp for Gateway {
    type CTX = GatewayCtx;

    fn new_ctx(&self) -> Self::CTX {
        GatewayCtx {
            matched_route: None,
            path_params: HashMap::new(),
            target_instance: None,
            plugins: None,
        }
    }

    /// 2. 目标主机 IP 挑选与 HttpPeer 构建阶段。
    async fn upstream_peer(&self, session: &mut Session, ctx: &mut Self::CTX) -> pingora::Result<Box<HttpPeer>> {
        let route = ctx.matched_route.as_ref().ok_or_else(|| {
            pingora::Error::new_str("RouteMissing")
        })?;

        let uri_str = &route.uri;
        let is_lb = uri_str.starts_with("lb://");
        let is_tls = uri_str.starts_with("https://") || uri_str.starts_with("lbs://");

        let (ip, port, sni_domain) = if is_lb {
            // 负载均衡模式：从微服务名称中解析
            let service_name = uri_str.trim_start_matches("lb://").trim_start_matches("lbs://");

            // 懒加载负载均衡器（SingleFlight 防惊群机制）
            let lb = self
                .lb_registry
                .get_or_create_load_balancer(service_name)
                .await
                .map_err(|_| {
                    pingora::Error::new_str("LoadBalancerError")
                })?;

            // 1. 获取当前所有可用的物理服务实例
            let mut instances = lb.get_all_instances();

            // 2. 驱动负载均衡器实例过滤器，允许插件在此阶段筛选/排序实例
            if let Some(plugins) = &ctx.plugins {
                for plugin in plugins {
                    if let Err(e) = plugin.upstream_peer_filter(session, &mut instances).await {
                        error!("负载均衡插件 [{}] 执行失败: {:?}", plugin.name(), e);
                    }
                }
            }

            if instances.is_empty() {
                return Err(pingora::Error::new_str("NoAvailableInstance"));
            }

            // 3. 对过滤筛选后的列表进行无锁轮询选择
            let idx = lb.next_index();
            let instance = &instances[idx % instances.len()];

            info!("成功挑选微服务 [{}] 后端实例: {}:{}", service_name, instance.ip, instance.port);
            let sni = if is_tls { service_name.to_string() } else { "".to_string() };
            ctx.target_instance = Some((*instance).clone());

            (instance.ip.clone(), instance.port, sni)
        } else {
            // 静态直连模式
            let clean_uri = uri_str.trim_start_matches("http://").trim_start_matches("https://");
            let parts: Vec<&str> = clean_uri.split(':').collect();
            let host = parts[0];
            let port = if parts.len() > 1 {
                parts[1].parse::<u16>().unwrap_or(if is_tls { 443 } else { 80 })
            } else if is_tls {
                443
            } else {
                80
            };

            // 解析域名为 IP 地址
            let socket_addr = format!("{}:{}", host, port)
                .to_socket_addrs()
                .map_err(|_| pingora::Error::new_str("DNSResolveFailed"))?
                .next()
                .ok_or_else(|| {
                    pingora::Error::new_str("DNSResolveFailed")
                })?;

            (socket_addr.ip().to_string(), socket_addr.port(), host.to_string())
        };

        // 规避方案 1：强制重写 Host 头与 TLS SNI 域名对齐，避免下游 Nginx 返回 400 Mismatch
        let peer_addr = (ip.as_str(), port);
        let host_header_value = if sni_domain.is_empty() {
            format!("{}:{}", ip, port)
        } else {
            sni_domain.clone()
        };
        session
            .req_header_mut()
            .insert_header("Host", &host_header_value)
            .map_err(|_| {
                pingora::Error::new_str("HeaderWriteError")
            })?;

        debug!("构建连接 Peer: 地址={:?}, TLS={}, SNI={:?}", peer_addr, is_tls, sni_domain);
        let mut peer = HttpPeer::new(peer_addr, is_tls, sni_domain);

        // 开启空闲检测，加速失效连接的清理
        peer.options.idle_timeout = Some(Duration::from_secs(30));

        Ok(Box::new(peer))
    }

    /// 1. 路由检索与过滤器链驱动阶段。
    async fn request_filter(&self, session: &mut Session, ctx: &mut Self::CTX) -> pingora::Result<bool> {
        let req_header = session.req_header();
        let path = req_header.uri.path();
        let method = req_header.method.as_str();

        // 提取请求头用于路由匹配断言
        let mut headers = HashMap::new();
        for (k, v) in req_header.headers.iter() {
            if let Ok(val_str) = v.to_str() {
                headers.insert(k.to_string(), val_str.to_string());
            }
        }

        // 检索匹配的路由规则
        let registry_guard = self.route_registry.load();
        let match_result = registry_guard.match_route(path, method, &headers);

        if match_result.is_none() {
            warn!("请求匹配失败 uri: {}", req_header.uri);
            let err_json = format!(
                "{{\"error\": \"Not Found\", \"message\": \"请求匹配失败 uri: {}\"}}",
                req_header.uri
            );
            let _ = respond_short_circuit(session, 404, &err_json, None).await;
            return Ok(true); // 返回 Ok(true) 表示请求短路，Pingora 不再转发
        }

        let (route, path_params) = match_result.unwrap();
        ctx.matched_route = Some(route.clone());
        ctx.path_params = path_params;

        debug!("请求已成功匹配到路由 [{}] (目标 URI: {})", route.id, route.uri);

        // == 内置路径改写逻辑（strip_prefix 与 strip_index）==
        let uri = session.req_header().uri.clone();
        if let Some(new_path) = rewrite_path(uri.path(), route.strip_prefix, route.strip_index) {
            let new_uri_str = if let Some(query) = uri.query() {
                format!("{}?{}", new_path, query)
            } else {
                new_path
            };
            let new_uri: http::Uri = new_uri_str.parse().map_err(|e| {
                error!("解析内置改写后的 URI 失败: {:?}", e);
                pingora::Error::new_str("UriParseError")
            })?;
            session.req_header_mut().set_uri(new_uri);
            info!("路由 [{}] 内置改写请求 URI 路径成功，当前路径为: {}", route.id, session.req_header().uri.path());
        }

        // 核心性能点：获取合并后的插件链并暂存在上下文里，供后续阶段直接使用
        let cache_guard = self.plugin_cache.load();
        if let Some(plugins) = cache_guard.get(&route.id) {
            ctx.plugins = Some(plugins.clone());
        }

        // 串联执行前置插件
        if let Some(plugins) = &ctx.plugins {
            for plugin in plugins {
                match plugin.request_filter(session).await {
                    Ok(galax_plugin::PluginAction::Continue) => {
                        // 插件允许继续
                    }
                    Ok(galax_plugin::PluginAction::ShortCircuit { status, body, headers }) => {
                        info!("前置插件 [{}] 拦截了请求并触发了短路", plugin.name());
                        let _ = respond_short_circuit(session, status, &body, headers).await;
                        return Ok(true); // 中断后续流程
                    }
                    Err(e) => {
                        error!("前置插件 [{}] 执行异常: {:?}", plugin.name(), e);
                        let err_json = format!("{{\"error\": \"Internal Server Error\", \"message\": \"网关内部插件执行失败: {}\"}}", e);
                        let _ = respond_short_circuit(session, 500, &err_json, None).await;
                        return Ok(true);
                    }
                }
            }
        }

        Ok(false) // 返回 Ok(false)，通知 Pingora 继续向后走，进入 upstream_peer 挑选目标主机
    }

    /// 4. 响应过滤阶段：执行配置的后置插件，支持改写响应头部。
    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()> {
        if let Some(plugins) = &ctx.plugins {
            for plugin in plugins {
                if let Err(e) = plugin.response_filter(session, upstream_response).await {
                    error!("后置插件 [{}] 执行失败: {:?}", plugin.name(), e);
                }
            }
        }
        Ok(())
    }

    /// 5. 请求日志阶段：在请求生命周期完全结束时，执行配置的日志监控插件
    async fn logging(
        &self,
        session: &mut Session,
        e: Option<&pingora::Error>,
        ctx: &mut Self::CTX,
    ) {
        let _ = e;
        if let Some(plugins) = &ctx.plugins {
            for plugin in plugins {
                plugin.logging(session).await;
            }
        }
    }

    /// 6. 统一错误代理阶段：捕获网关遇到的一切致命错误（如连不上上游、无可用实例等），并向客户端输出友好的 JSON 错误体。
    async fn fail_to_proxy(
        &self,
        session: &mut Session,
        e: &pingora::Error,
        ctx: &mut Self::CTX,
    ) -> pingora::proxy::FailToProxy
    where
        Self::CTX: Send + Sync,
    {
        let target_service = ctx.matched_route.as_ref()
            .map(|r| {
                if r.uri.starts_with("lb://") || r.uri.starts_with("lbs://") {
                    r.uri.trim_start_matches("lb://").trim_start_matches("lbs://").to_string()
                } else {
                    r.uri.clone()
                }
            })
            .unwrap_or_else(|| "未知服务".to_string());

        let (status_code, err_code, err_msg) = match e.esource() {
            pingora::ErrorSource::Upstream => (
                502,
                "CONNECT_UPSTREAM_FAILED",
                format!("连接上游服务 [{}] 失败，目标服务可能已下线或网络不可达", target_service)
            ),
            _ => {
                if e.to_string().contains("NoAvailableInstance") {
                    (
                        503,
                        "NO_AVAILABLE_INSTANCE",
                        format!("微服务 [{}] 当前在注册中心没有可用的健康节点实例", target_service)
                    )
                } else {
                    (
                        500,
                        "GATEWAY_INTERNAL_ERROR",
                        format!("网关代理服务 [{}] 过程中遭遇内部异常", target_service)
                    )
                }
            }
        };

        let err_json = format!(
            "{{\"error\": \"Gateway Error\", \"code\": \"{}\", \"message\": \"{}\"}}",
            err_code,
            err_msg
        );

        // 使用我们自带的短路逻辑向客户端输出头部和内容，确保客户端绝不悬挂，且能收到中文报错 JSON
        let _ = respond_short_circuit(session, status_code, &err_json, None).await;

        pingora::proxy::FailToProxy {
            error_code: status_code,
            can_reuse_downstream: false,
        }
    }
}

/// 核心路径改写函数（根据 strip_prefix 和 strip_index 重新构造路径）
pub fn rewrite_path(
    path: &str,
    strip_prefix: Option<usize>,
    strip_index: Option<usize>,
) -> Option<String> {
    let mut new_path_changed = false;
    let mut segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    // 1. 处理 strip_prefix (裁剪前 N 个前缀)
    if let Some(count) = strip_prefix.filter(|&c| segments.len() >= c) {
        segments = segments[count..].to_vec();
        new_path_changed = true;
    }

    // 2. 处理 strip_index (裁剪第 N 个前缀，1-indexed)
    if let Some(idx) = strip_index.filter(|&i| i >= 1 && segments.len() >= i) {
        segments.remove(idx - 1);
        new_path_changed = true;
    }

    if new_path_changed {
        Some("/".to_string() + &segments.join("/"))
    } else {
        None
    }
}

/// 统一的短路响应函数，支持携带自定义响应头，确保连接安全关闭。
pub async fn respond_short_circuit(
    session: &mut Session,
    status: u16,
    msg: &str,
    headers: Option<HashMap<String, String>>,
) -> anyhow::Result<()> {
    let mut resp = ResponseHeader::build(status, None)
        .map_err(|e| anyhow::anyhow!("构建响应头失败: {:?}", e))?;

    resp.insert_header("Content-Type", "application/json")
        .map_err(|e| anyhow::anyhow!("插入 Content-Type 失败: {:?}", e))?;
    resp.insert_header("Content-Length", msg.len().to_string())
        .map_err(|e| anyhow::anyhow!("插入 Content-Length 失败: {:?}", e))?;

    if let Some(h_map) = headers {
        for (k, v) in h_map {
            if let Ok(h_name) = http::header::HeaderName::from_str(&k) {
                if let Ok(h_val) = http::header::HeaderValue::from_str(&v) {
                    resp.insert_header(h_name, h_val)
                        .map_err(|e| anyhow::anyhow!("插入自定义响应头失败: {:?}", e))?;
                }
            }
        }
    }

    session
        .write_response_header(Box::new(resp), false)
        .await
        .map_err(|e| anyhow::anyhow!("写入响应头失败: {:?}", e))?;

    let body_bytes = bytes::Bytes::copy_from_slice(msg.as_bytes());
    session
        .write_response_body(Some(body_bytes), true)
        .await
        .map_err(|e| anyhow::anyhow!("写入响应体失败: {:?}", e))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rewrite_path() {
        // 1. 仅 strip_prefix
        assert_eq!(rewrite_path("/api/v1/user/info", Some(1), None), Some("/v1/user/info".to_string()));
        assert_eq!(rewrite_path("/api/v1/user/info", Some(2), None), Some("/user/info".to_string()));
        assert_eq!(rewrite_path("/api/v1/user/info", Some(4), None), Some("/".to_string()));
        assert_eq!(rewrite_path("/api/v1/user/info", Some(5), None), None); // 超出范围不改写

        // 2. 仅 strip_index (1-indexed)
        assert_eq!(rewrite_path("/api/v1/user/info", None, Some(1)), Some("/v1/user/info".to_string())); // 裁掉 api
        assert_eq!(rewrite_path("/api/v1/user/info", None, Some(2)), Some("/api/user/info".to_string())); // 裁掉 v1
        assert_eq!(rewrite_path("/api/v1/user/info", None, Some(4)), Some("/api/v1/user".to_string()));   // 裁掉 info
        assert_eq!(rewrite_path("/api/v1/user/info", None, Some(5)), None); // 超出范围不改写

        // 3. 同时配置
        // 先裁剪前 1 个 -> ["v1", "user", "info"]，再裁第 2 个 (此时第 2 个是 user) -> ["v1", "info"]
        assert_eq!(rewrite_path("/api/v1/user/info", Some(1), Some(2)), Some("/v1/info".to_string()));

        // 4. 不配置任何参数
        assert_eq!(rewrite_path("/api/v1/user/info", None, None), None);
    }
}
