//! galax-core 模块实现了 Pingora 的 `ProxyHttp` trait，是整个网关的运行时执行引擎。
//! 它负责路由分发、过滤器链式驱动、服务实例挑选，并彻底规避了 Host/SNI 不匹配、死连接残留等工业级隐患。

pub mod context;
pub mod engine;
pub mod syncer;

pub use context::GatewayCtx;
pub use engine::{Gateway, build_filter_cache};
pub use syncer::RouteSyncer;

use async_trait::async_trait;
use log::{debug, error, info, warn};
use pingora::http::ResponseHeader;
use pingora::proxy::{ProxyHttp, Session};
use pingora::upstreams::peer::HttpPeer;
use std::collections::HashMap;
use std::net::ToSocketAddrs;
use std::time::Duration;

#[async_trait]
impl ProxyHttp for Gateway {
    type CTX = GatewayCtx;

    fn new_ctx(&self) -> Self::CTX {
        GatewayCtx {
            matched_route: None,
            path_params: HashMap::new(),
            target_instance: None,
            gray_tag: None,
            filters: None,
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
            if let Some(filters) = &ctx.filters {
                for filter in filters {
                    if let Err(e) = filter.upstream_peer_filter(session, &mut instances).await {
                        error!("负载均衡过滤器 [{}] 执行失败: {:?}", filter.name(), e);
                    }
                }
            }

            // 3. 依据灰度标签进行过滤筛选
            let filtered: Vec<&galax_discovery::ServiceInstance> = if let Some(tag) = ctx.gray_tag.as_deref() {
                instances.iter().filter(|inst| inst.tags.contains(&tag.to_string())).collect()
            } else {
                instances.iter().collect()
            };

            if filtered.is_empty() {
                return Err(pingora::Error::new_str("NoAvailableInstance"));
            }

            // 4. 对筛选后的列表进行无锁轮询选择
            let idx = lb.next_index();
            let instance = filtered[idx % filtered.len()];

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

        // 支持通过请求头 X-Gray-Tag 动态识别灰度流量
        if let Some(tag) = headers.get("X-Gray-Tag") {
            ctx.gray_tag = Some(tag.clone());
        }

        // 检索匹配的路由规则
        let registry_guard = self.route_registry.load();
        let match_result = registry_guard.match_route(path, method, &headers);

        if match_result.is_none() {
            warn!("无法为请求找到路由规则: {} {}，返回 404", method, path);
            // 路由未找到，触发短路响应
            let _ = galax_filter::respond_short_circuit(session, 404, "{\"error\": \"Not Found\", \"message\": \"没有找到匹配的路由\"}").await;
            return Ok(true); // 返回 Ok(true) 表示请求短路，Pingora 不再转发
        }

        let (route, path_params) = match_result.unwrap();
        ctx.matched_route = Some(route.clone());
        ctx.path_params = path_params;

        debug!("请求已成功匹配到路由 [{}] (目标 URI: {})", route.id, route.uri);

        // 核心性能点：获取合并后的过滤器链并暂存在上下文里，供后续阶段直接使用
        let cache_guard = self.filter_cache.load();
        if let Some(filters) = cache_guard.get(&route.id) {
            ctx.filters = Some(filters.clone());
        }

        // 串联执行前置过滤器
        if let Some(filters) = &ctx.filters {
            for filter in filters {
                match filter.request_filter(session).await {
                    Ok(true) => {
                        // 过滤器允许继续
                    }
                    Ok(false) => {
                        info!("前置过滤器 [{}] 拦截了请求并触发了短路", filter.name());
                        return Ok(true); // 中断后续流程
                    }
                    Err(e) => {
                        error!("前置过滤器 [{}] 执行异常: {:?}", filter.name(), e);
                        let _ = galax_filter::respond_short_circuit(session, 500, "{\"error\": \"Internal Server Error\", \"message\": \"网关内部过滤器执行失败\"}").await;
                        return Ok(true);
                    }
                }
            }
        }

        Ok(false) // 返回 Ok(false)，通知 Pingora 继续向后走，进入 upstream_peer 挑选目标主机
    }

    /// 4. 响应过滤阶段：执行配置的后置过滤器，支持改写响应头部。
    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()> {
        if let Some(filters) = &ctx.filters {
            for filter in filters {
                if let Err(e) = filter.response_filter(session, upstream_response).await {
                    error!("后置过滤器 [{}] 执行失败: {:?}", filter.name(), e);
                }
            }
        }
        Ok(())
    }

    /// 5. 请求日志阶段：在请求生命周期完全结束时，执行配置的日志监控过滤器
    async fn logging(
        &self,
        session: &mut Session,
        e: Option<&pingora::Error>,
        ctx: &mut Self::CTX,
    ) {
        let _ = e;
        if let Some(filters) = &ctx.filters {
            for filter in filters {
                filter.logging(session).await;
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
        let _ = galax_filter::respond_short_circuit(session, status_code, &err_json).await;

        pingora::proxy::FailToProxy {
            error_code: status_code,
            can_reuse_downstream: false,
        }
    }
}
