//! 原生 L4 TCP / TLS SNI 透传代理引擎（基于 Pingora `ServerApp` + `ArcSwap<L4Snapshot>`）。
//!
//! # 设计原理（Why）
//! - 通过实现 Pingora 原生 [`ServerApp`] 直接接管底层 TCP `Stream`，无需绕行 HTTP 解析器；
//! - 端口内 SNI 路由表托管于 `ArcSwap<L4Snapshot>`，支持动态配置毫秒级无锁热更新；
//! - 负载均衡型上游（`lb://service`）直接复用现有 [`LoadBalancerRegistry`] 选点、
//!   主动健康检查与 RAII 在途连接守卫，保证 L4 与 L7 共享同一套服务发现与健康视图。

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use galax_lb::{InFlightGuard, LbNode, LoadBalancerRegistry, ServiceLoadBalancer};
use pingora::apps::ServerApp;
use pingora::protocols::Stream;
use pingora::server::ShutdownWatch;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

use crate::engine::CompiledDirectTarget;
use crate::proxy::dns::DnsResolver;

pub mod snapshot;
pub mod sni;

pub use snapshot::{CompiledL4Route, CompiledL4Upstream, L4Snapshot};

use sni::{SniParseResult, extract_sni_from_client_hello};

/// TLS ClientHello 预读缓冲最大字节数（16 KiB，覆盖 RFC 8446 单个 TLS Record 上限）。
const MAX_SNI_PEEK_BYTES: usize = 16 * 1024;
/// TLS ClientHello 预读超时（防止慢速空连接占满文件描述符）。
const SNI_PEEK_TIMEOUT: Duration = Duration::from_secs(3);
/// L4 收到停机信号后等待活跃双向转发自然排水的宽限期。
const L4_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// 单次 L4 建连成功后的上游连接及被动健康上报句柄。
struct ConnectedUpstream {
    stream: TcpStream,
    _in_flight_guard: Option<InFlightGuard>,
}

/// 多端口共享的 Pingora 原生 L4 代理应用（直读独立 `ArcSwap<L4Snapshot>`，与 L7 代际解耦）。
///
/// # 设计原理（Why）
/// Pingora 会为每个注册到 `Server` 的 `Service` 独立创建一套工作线程池与 Tokio Runtime。
/// 若为每个 L4 端口单独注册 `Service`，多端口部署会导致线程数线性膨胀；因此本应用不绑定固定端口，
/// 而是在 `ServerApp::process_new` 接管连接时从底层 `SocketDigest::local_addr()` 动态读取本地监听端口，
/// 使所有 L4 监听器合并注册至单一 `GalaxL4ProxyService`，共享同一套线程池。
pub struct L4ProxyApp {
    snapshot: Arc<ArcSwap<L4Snapshot>>,
    lb_registry: Arc<LoadBalancerRegistry>,
    dns: Arc<DnsResolver>,
}

impl L4ProxyApp {
    /// 构造直读独立 `ArcSwap<L4Snapshot>` 与共享 `DnsResolver` 的多端口 L4 代理应用。
    pub(crate) fn with_shared_runtime(
        snapshot: Arc<ArcSwap<L4Snapshot>>,
        lb_registry: Arc<LoadBalancerRegistry>,
        dns: Arc<DnsResolver>,
    ) -> Self {
        Self {
            snapshot,
            lb_registry,
            dns,
        }
    }

    /// 供单元测试直接注入独立 `L4Snapshot` 的构造器。
    #[cfg(test)]
    pub fn new(snapshot: Arc<ArcSwap<L4Snapshot>>, lb_registry: Arc<LoadBalancerRegistry>) -> Self {
        Self {
            snapshot,
            lb_registry,
            dns: Arc::new(DnsResolver::new()),
        }
    }

    /// 拨号连接 L4 上游：直连域名与 LB 域名实例统一复用共享 [`DnsResolver`]，
    /// 负载均衡目标优先走代际预绑定 LB 零查表路径，并支持最多 2 次建连重试与被动健康上报。
    async fn dial_upstream(
        &self,
        route: &CompiledL4Route,
        connect_timeout: Duration,
    ) -> Option<ConnectedUpstream> {
        match &route.upstream {
            CompiledL4Upstream::Direct(target) => {
                let addr = match target {
                    CompiledDirectTarget::SocketAddr { addr, .. } => *addr,
                    CompiledDirectTarget::Domain {
                        domain,
                        port,
                        cache_key,
                    } => match self
                        .dns
                        .resolve_keyed(domain, cache_key.clone(), *port)
                        .await
                    {
                        Ok(addr) => addr,
                        Err(err) => {
                            log::warn!(
                                "L4 路由 [{}] 解析直连上游域名 [{cache_key}] 失败: {err}",
                                route.id
                            );
                            return None;
                        }
                    },
                    CompiledDirectTarget::Invalid(code) => {
                        log::warn!("L4 路由 [{}] 直连上游地址配置非法: {code}", route.id);
                        return None;
                    }
                };
                match tokio::time::timeout(connect_timeout, TcpStream::connect(addr)).await {
                    Ok(Ok(stream)) => {
                        let _ = stream.set_nodelay(true);
                        Some(ConnectedUpstream {
                            stream,
                            _in_flight_guard: None,
                        })
                    }
                    Ok(Err(err)) => {
                        log::warn!("L4 路由 [{}] 连接直连上游 [{addr}] 失败: {err}", route.id);
                        None
                    }
                    Err(_) => {
                        log::warn!("L4 路由 [{}] 连接直连上游 [{addr}] 超时", route.id);
                        None
                    }
                }
            }
            CompiledL4Upstream::LoadBalanced { service, lb: cell } => {
                if let Some(prebound) = cell.get()
                    && !prebound.is_watch_closed()
                {
                    return self
                        .dial_lb_with_retry(&route.id, prebound, connect_timeout)
                        .await;
                }
                let lb = self
                    .lb_registry
                    .get_or_create_load_balancer(service)
                    .await
                    .ok()?;
                let _ = cell.get_or_init(|| Arc::clone(&lb));
                self.dial_lb_with_retry(&route.id, &lb, connect_timeout)
                    .await
            }
        }
    }

    async fn dial_lb_with_retry(
        &self,
        route_id: &str,
        lb: &ServiceLoadBalancer,
        connect_timeout: Duration,
    ) -> Option<ConnectedUpstream> {
        const MAX_CONNECT_ATTEMPTS: usize = 2;
        let mut failed_id: Option<String> = None;

        for attempt in 0..MAX_CONNECT_ATTEMPTS {
            let Some((node, track_conns)) = pick_l4_candidate(lb, failed_id.as_deref()) else {
                break;
            };

            let inst_id = node.instance.instance_id.clone();
            let guard = track_conns.then(|| LbNode::acquire_in_flight_owned(Arc::clone(&node)));
            let addr = match node.instance.ip.parse::<IpAddr>() {
                Ok(ip) => SocketAddr::new(ip, node.instance.port),
                Err(_) => match self
                    .dns
                    .resolve_host_port(&node.instance.ip, node.instance.port)
                    .await
                {
                    Ok(addr) => addr,
                    Err(err) => {
                        lb.record_passive_outcome(&inst_id, false);
                        log::warn!(
                            "L4 路由 [{route_id}] 第 {} 次解析上游域名 [{}:{}] 失败: {err}",
                            attempt + 1,
                            node.instance.ip,
                            node.instance.port
                        );
                        failed_id = Some(inst_id);
                        continue;
                    }
                },
            };
            let connect_res = tokio::time::timeout(connect_timeout, TcpStream::connect(addr)).await;

            match connect_res {
                Ok(Ok(stream)) => {
                    let _ = stream.set_nodelay(true);
                    lb.record_passive_outcome(&inst_id, true);
                    return Some(ConnectedUpstream {
                        stream,
                        _in_flight_guard: guard,
                    });
                }
                Ok(Err(err)) => {
                    lb.record_passive_outcome(&inst_id, false);
                    log::warn!(
                        "L4 路由 [{route_id}] 第 {} 次连接上游 [{}:{}] 失败: {err}",
                        attempt + 1,
                        node.instance.ip,
                        node.instance.port
                    );
                    failed_id = Some(inst_id);
                }
                Err(_) => {
                    lb.record_passive_outcome(&inst_id, false);
                    log::warn!(
                        "L4 路由 [{route_id}] 第 {} 次连接上游 [{}:{}] 超时",
                        attempt + 1,
                        node.instance.ip,
                        node.instance.port
                    );
                    failed_id = Some(inst_id);
                }
            }
        }
        None
    }

    /// 核心双向透传处理（独立抽离为泛型 `AsyncRead + AsyncWrite`，便于端到端单测覆盖）。
    async fn handle_stream<S>(&self, listen_port: u16, mut downstream: S, shutdown: &ShutdownWatch)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
    {
        let snap = self.snapshot.load_full();
        let mut peek_buf = Vec::new();
        let mut detected_sni: Option<String> = None;

        if snap.port_needs_sni_sniff(listen_port) {
            peek_buf.reserve(1024);
            let mut tmp = [0u8; 2048];
            let deadline = tokio::time::Instant::now() + SNI_PEEK_TIMEOUT;
            loop {
                let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remain.is_zero() {
                    log::debug!("L4 端口 [{}] 等待 TLS ClientHello 超时", listen_port);
                    break;
                }
                match tokio::time::timeout(remain, downstream.read(&mut tmp)).await {
                    Ok(Ok(0)) => return,
                    Ok(Ok(n)) => {
                        let take = n.min(MAX_SNI_PEEK_BYTES.saturating_sub(peek_buf.len()));
                        peek_buf.extend_from_slice(&tmp[..take]);
                        match extract_sni_from_client_hello(&peek_buf) {
                            SniParseResult::Found(host) => {
                                detected_sni = Some(host);
                                break;
                            }
                            SniParseResult::Incomplete if peek_buf.len() < MAX_SNI_PEEK_BYTES => {
                                continue;
                            }
                            SniParseResult::NotTls
                            | SniParseResult::NoSni
                            | SniParseResult::Incomplete => break,
                        }
                    }
                    Ok(Err(_)) | Err(_) => return,
                }
            }
        }

        let Some(route) = snap.match_route(listen_port, detected_sni.as_deref()) else {
            log::debug!(
                "L4 端口 [{}] 未匹配任何路由 (sni={:?})，关闭连接",
                listen_port,
                detected_sni
            );
            return;
        };

        let Some(mut connected) = self.dial_upstream(&route, snap.connect_timeout()).await else {
            return;
        };

        // 先将窥探 SNI 时预读的 ClientHello 原始字节一字不差地发送给上游
        if !peek_buf.is_empty() && connected.stream.write_all(&peek_buf).await.is_err() {
            return;
        }

        let mut shutdown_rx = shutdown.clone();
        let activity_seen = AtomicBool::new(false);
        let mut tracked_downstream = ActivityTrackedStream {
            inner: downstream,
            activity_seen: &activity_seen,
        };
        let copy_fut =
            tokio::io::copy_bidirectional(&mut tracked_downstream, &mut connected.stream);
        tokio::pin!(copy_fut);
        let idle_fut = wait_for_idle_timeout(&activity_seen, route.idle_timeout);
        tokio::pin!(idle_fut);
        loop {
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        // 收到真实停机信号后给予短暂排水窗口，避免硬切断在途短事务
                        let _ = tokio::time::timeout(L4_SHUTDOWN_DRAIN_TIMEOUT, &mut copy_fut).await;
                        break;
                    }
                }
                _ = &mut idle_fut => {
                    log::debug!("L4 路由 [{}] 连接达到读写空闲超时 ({:?})，关闭会话", route.id, route.idle_timeout);
                    break;
                }
                _ = &mut copy_fut => break,
            }
        }
    }
}

/// 从已编译后端集合中排除指定失败实例 ID；无其他候选时返回 `None`，严禁重复拨号同一故障节点。
/// 常见小规模后端（<= 64 个实例）直接使用栈数组，避免每次重试产生堆分配。
fn select_excluding_id(
    set: &galax_lb::CompiledBackendSet,
    excluded_id: &str,
) -> Option<(Arc<LbNode>, bool)> {
    const STACK_CAP: usize = 64;
    if set.nodes.len() <= STACK_CAP {
        let mut stack_indices = [0usize; STACK_CAP];
        let mut len = 0usize;
        for (idx, node) in set.nodes.iter().enumerate() {
            if node.instance.instance_id != excluded_id {
                stack_indices[len] = idx;
                len += 1;
            }
        }
        if len == 0 {
            return None;
        }
        return set
            .choose_by_indices(&stack_indices[..len], None)
            .map(|n| (n, set.track_conns));
    }

    let mut indices = Vec::with_capacity(set.nodes.len());
    for (idx, node) in set.nodes.iter().enumerate() {
        if node.instance.instance_id != excluded_id {
            indices.push(idx);
        }
    }
    if indices.is_empty() {
        return None;
    }
    set.choose_by_indices(&indices, None)
        .map(|n| (n, set.track_conns))
}

/// 为 L4 建连选取候选节点：若传入已失败实例 ID 且无其他健康节点，返回 `None` 避免重复拨打同一故障节点。
fn pick_l4_candidate(
    lb: &ServiceLoadBalancer,
    excluded_id: Option<&str>,
) -> Option<(Arc<LbNode>, bool)> {
    let Some(excluded) = excluded_id else {
        return lb.select_primary(None);
    };
    let set = lb.healthy_nodes_for_policy(lb.policy());
    select_excluding_id(&set, excluded)
}

/// 包装底层双向流：任一方向发生实际字节读写即以 `Relaxed` 原子布尔标脏，
/// 消除高频读写路径上的 `clock_gettime` 系统调用；直接借用栈上 `AtomicBool`，零额外堆分配。
struct ActivityTrackedStream<'a, S> {
    inner: S,
    activity_seen: &'a AtomicBool,
}

impl<S> ActivityTrackedStream<'_, S> {
    #[inline]
    fn touch(&self) {
        if !self.activity_seen.load(Ordering::Relaxed) {
            self.activity_seen.store(true, Ordering::Relaxed);
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for ActivityTrackedStream<'_, S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(poll, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            self.touch();
        }
        poll
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ActivityTrackedStream<'_, S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = poll
            && n > 0
        {
            self.touch();
        }
        poll
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// 基于周期检查的空闲超时等待器：将 `clock_gettime` 频率从“每次读写”降为低频检查，
/// 活跃连接持续置位不会被掐断，连续静默达到 `idle_timeout` 后及时触发。
async fn wait_for_idle_timeout(activity_seen: &AtomicBool, idle_timeout: Duration) {
    let check_interval =
        (idle_timeout / 4).clamp(Duration::from_millis(20), Duration::from_secs(1));
    let mut last_active = Instant::now();
    loop {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(last_active);
        if elapsed >= idle_timeout {
            if activity_seen.swap(false, Ordering::Relaxed) {
                last_active = now;
                continue;
            }
            return;
        }
        let remain = idle_timeout.saturating_sub(elapsed);
        tokio::time::sleep(remain.min(check_interval)).await;
        if activity_seen.swap(false, Ordering::Relaxed) {
            last_active = Instant::now();
        }
    }
}

#[async_trait]
impl ServerApp for L4ProxyApp {
    async fn process_new(self: &Arc<Self>, io: Stream, shutdown: &ShutdownWatch) -> Option<Stream> {
        let Some(listen_port) = io.get_socket_digest().and_then(|digest| {
            digest
                .local_addr()
                .and_then(|addr| addr.as_inet())
                .map(|inet| inet.port())
        }) else {
            log::warn!("L4 连接无法解析本地监听端口，已拒绝关闭");
            return None;
        };
        self.handle_stream(listen_port, io, shutdown).await;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::l4::sni::build_test_client_hello;
    use galax_model::{L4Protocol, L4RouteDefinition};
    use std::collections::HashMap;
    use tokio::net::TcpListener;

    async fn spawn_echo_tcp_server() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定测试 TCP 回显端口失败");
        let addr = listener.local_addr().unwrap().to_string();
        let handle = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    if let Ok(n) = sock.read(&mut buf).await
                        && n > 0
                    {
                        let _ = sock.write_all(&buf[..n]).await;
                    }
                    let _ = sock.shutdown().await;
                });
            }
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn l4_tls_sni_passthrough_preserves_raw_client_hello_bytes() {
        let (upstream_a, h_a) = spawn_echo_tcp_server().await;
        let (upstream_b, h_b) = spawn_echo_tcp_server().await;

        let snap = Arc::new(ArcSwap::from_pointee(L4Snapshot::compile(&[
            L4RouteDefinition {
                id: "sni-a".to_string(),
                listen_port: 8443,
                protocol: L4Protocol::TlsPassthrough,
                sni_hosts: vec!["db.example.com".to_string()],
                upstream: upstream_a,
                idle_timeout_secs: Some(10),
            },
            L4RouteDefinition {
                id: "sni-wild".to_string(),
                listen_port: 8443,
                protocol: L4Protocol::TlsPassthrough,
                sni_hosts: vec!["*.internal.local".to_string()],
                upstream: upstream_b,
                idle_timeout_secs: Some(10),
            },
        ])));

        let lb_registry = Arc::new(LoadBalancerRegistry::new(HashMap::new()));
        let app = Arc::new(L4ProxyApp::new(snap, lb_registry));
        let (_tx, shutdown) = tokio::sync::watch::channel(false);

        let (mut client, server_side) = tokio::io::duplex(4096);
        let app_bg = Arc::clone(&app);
        let task = tokio::spawn(async move {
            app_bg.handle_stream(8443, server_side, &shutdown).await;
        });

        let hello = build_test_client_hello(Some("pg.internal.local"));
        client
            .write_all(&hello)
            .await
            .expect("写入 ClientHello 失败");
        let mut echoed = vec![0u8; hello.len()];
        client
            .read_exact(&mut echoed)
            .await
            .expect("读取上游透传回显失败");
        assert_eq!(
            echoed, hello,
            "预读的 ClientHello 原始字节必须一字不差地转发给上游"
        );

        drop(client);
        let _ = task.await;
        h_a.abort();
        h_b.abort();
    }

    #[tokio::test]
    async fn wait_for_idle_timeout_resets_on_activity() {
        let activity_seen = Arc::new(AtomicBool::new(false));
        let idle_timeout = Duration::from_millis(80);

        let touch_ref = Arc::clone(&activity_seen);
        let writer = tokio::spawn(async move {
            for _ in 0..3 {
                tokio::time::sleep(Duration::from_millis(40)).await;
                touch_ref.store(true, Ordering::Relaxed);
            }
        });

        let wait_start = Instant::now();
        wait_for_idle_timeout(&activity_seen, idle_timeout).await;
        let elapsed = wait_start.elapsed();
        let _ = writer.await;

        assert!(
            elapsed >= Duration::from_millis(160),
            "持续活跃期间空闲超时必须被刷新，实际等待仅 {elapsed:?}"
        );
    }

    #[test]
    fn select_excluding_id_does_not_redial_only_failed_instance() {
        let inst = Arc::new(galax_model::ServiceInstance {
            instance_id: "only-1".to_string(),
            service_name: "pg".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 15432,
            weight: 100,
            metadata: HashMap::new(),
            sni_host: None,
        });
        let single = galax_lb::CompiledBackendSet::compile(
            vec![Arc::new(LbNode::new(inst))],
            galax_model::LbPolicy::RoundRobin,
        );
        assert!(
            select_excluding_id(&single, "only-1").is_none(),
            "单实例失败后必须返回 None，严禁重复拨号同一故障节点"
        );

        let inst1 = Arc::new(galax_model::ServiceInstance {
            instance_id: "node-1".to_string(),
            service_name: "pg".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 15432,
            weight: 100,
            metadata: HashMap::new(),
            sni_host: None,
        });
        let inst2 = Arc::new(galax_model::ServiceInstance {
            instance_id: "node-2".to_string(),
            service_name: "pg".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 15433,
            weight: 100,
            metadata: HashMap::new(),
            sni_host: None,
        });
        let multi = galax_lb::CompiledBackendSet::compile(
            vec![Arc::new(LbNode::new(inst1)), Arc::new(LbNode::new(inst2))],
            galax_model::LbPolicy::RoundRobin,
        );
        let picked = select_excluding_id(&multi, "node-1").expect("多实例应切换到其他健康节点");
        assert_eq!(picked.0.instance.instance_id, "node-2");
    }

    #[tokio::test]
    async fn single_l4_app_dispatches_multiple_listen_ports_independently() {
        let (upstream_a, h_a) = spawn_echo_tcp_server().await;
        let (upstream_b, h_b) = spawn_echo_tcp_server().await;

        let snap = Arc::new(ArcSwap::from_pointee(L4Snapshot::compile(&[
            L4RouteDefinition {
                id: "tcp-9001".to_string(),
                listen_port: 9001,
                protocol: L4Protocol::Tcp,
                sni_hosts: Vec::new(),
                upstream: upstream_a,
                idle_timeout_secs: Some(5),
            },
            L4RouteDefinition {
                id: "tcp-9002".to_string(),
                listen_port: 9002,
                protocol: L4Protocol::Tcp,
                sni_hosts: Vec::new(),
                upstream: upstream_b,
                idle_timeout_secs: Some(5),
            },
        ])));

        let lb_registry = Arc::new(LoadBalancerRegistry::new(HashMap::new()));
        let app = Arc::new(L4ProxyApp::new(snap, lb_registry));
        let (_tx, shutdown) = tokio::sync::watch::channel(false);

        for (port, payload) in [(9001u16, b"hello-9001".as_slice()), (9002, b"hello-9002")] {
            let (mut client, server_side) = tokio::io::duplex(1024);
            let app_bg = Arc::clone(&app);
            let shutdown_bg = shutdown.clone();
            let task = tokio::spawn(async move {
                app_bg.handle_stream(port, server_side, &shutdown_bg).await;
            });
            client.write_all(payload).await.expect("写入请求负载失败");
            let mut echoed = vec![0u8; payload.len()];
            client
                .read_exact(&mut echoed)
                .await
                .expect("读取回显负载失败");
            assert_eq!(echoed, payload);
            drop(client);
            let _ = task.await;
        }

        h_a.abort();
        h_b.abort();
    }
}
