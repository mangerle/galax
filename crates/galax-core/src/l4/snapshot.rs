//! 无锁热更新 L4 路由快照（按监听端口索引精确/通配 SNI 与纯 TCP 路由）。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use galax_model::{L4Protocol, L4RouteDefinition, matches_wildcard_suffix};

/// 默认 L4 双向转发空闲超时（秒）。
const DEFAULT_L4_IDLE_TIMEOUT_SECS: u64 = 300;

/// 编译期预解析的 L4 上游目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompiledL4Upstream {
    /// 通过 `galax-lb` 负载均衡与主动健康检查解析服务实例。
    LoadBalanced(String),
    /// 直接连接 `host:port`。
    Direct(String),
}

/// 单条编译后的 L4 路由条目。
#[derive(Debug, Clone)]
pub struct CompiledL4Route {
    pub id: Arc<str>,
    pub upstream: CompiledL4Upstream,
    pub idle_timeout: Duration,
}

#[derive(Debug, Default)]
struct PortTable {
    /// 纯 TCP 模式下的默认路由。
    tcp_default: Option<Arc<CompiledL4Route>>,
    /// TLS 透传模式下的精确 SNI 映射（小写域名 -> 路由）。
    tls_exact: HashMap<String, Arc<CompiledL4Route>>,
    /// TLS 透传模式下的通配符 SNI 列表（如 `*.example.com`）。
    tls_wildcards: Vec<(String, Arc<CompiledL4Route>)>,
    /// TLS 透传模式下的兜底路由（未声明 `sni_hosts`）。
    tls_fallback: Option<Arc<CompiledL4Route>>,
}

impl PortTable {
    #[inline]
    fn needs_sni_sniff(&self) -> bool {
        !self.tls_exact.is_empty() || !self.tls_wildcards.is_empty() || self.tls_fallback.is_some()
    }
}

/// 全量不可变 L4 路由快照（通过 `ArcSwap<L4Snapshot>` 在数据面零锁热替换）。
#[derive(Debug, Default)]
pub struct L4Snapshot {
    ports: HashMap<u16, PortTable>,
    /// 本快照全部 `lb://` 路由引用的服务名集合，供代际提交期 LB 回收 O(1) 保活判定。
    lb_services: HashSet<String>,
}

impl L4Snapshot {
    /// 从动态配置 `l4_routes` 编译不可变 L4 路由快照。
    pub fn compile(routes: &[L4RouteDefinition]) -> Self {
        let mut ports: HashMap<u16, PortTable> = HashMap::new();
        let mut lb_services = HashSet::new();
        for def in routes {
            if def.listen_port == 0 || def.upstream.trim().is_empty() {
                continue;
            }
            let upstream = parse_l4_upstream(&def.upstream);
            if let CompiledL4Upstream::LoadBalanced(ref service) = upstream {
                lb_services.insert(service.clone());
            }
            let compiled = Arc::new(CompiledL4Route {
                id: Arc::from(def.id.as_str()),
                upstream,
                idle_timeout: Duration::from_secs(
                    def.idle_timeout_secs
                        .filter(|&s| s > 0)
                        .unwrap_or(DEFAULT_L4_IDLE_TIMEOUT_SECS),
                ),
            });
            let table = ports.entry(def.listen_port).or_default();
            match def.protocol {
                L4Protocol::Tcp => {
                    if table.tcp_default.is_none() {
                        table.tcp_default = Some(compiled);
                    }
                }
                L4Protocol::TlsPassthrough => {
                    if def.sni_hosts.is_empty() {
                        if table.tls_fallback.is_none() {
                            table.tls_fallback = Some(compiled);
                        }
                    } else {
                        for host in &def.sni_hosts {
                            let lower = host.trim().to_ascii_lowercase();
                            if lower.is_empty() {
                                continue;
                            }
                            if lower.contains('*') {
                                table.tls_wildcards.push((lower, Arc::clone(&compiled)));
                            } else {
                                table
                                    .tls_exact
                                    .entry(lower)
                                    .or_insert_with(|| Arc::clone(&compiled));
                            }
                        }
                    }
                }
            }
        }
        Self { ports, lb_services }
    }

    /// O(1) 判定指定负载均衡服务是否仍被本代际任一 L4 路由引用（防止配置提交误回收）。
    #[inline]
    pub fn contains_lb_service(&self, service: &str) -> bool {
        self.lb_services.contains(service)
    }

    /// 判断指定监听端口是否配置了 TLS SNI 透传路由（需要预读 ClientHello）。
    #[inline]
    pub fn port_needs_sni_sniff(&self, port: u16) -> bool {
        self.ports
            .get(&port)
            .is_some_and(PortTable::needs_sni_sniff)
    }

    /// 按监听端口与可选 SNI 域名匹配 L4 路由（精确 SNI > 最长通配 SNI > TLS 兜底 > 纯 TCP 默认）。
    pub fn match_route(&self, port: u16, sni: Option<&str>) -> Option<Arc<CompiledL4Route>> {
        let table = self.ports.get(&port)?;
        if let Some(host) = sni {
            let lower = host.to_ascii_lowercase();
            if let Some(route) = table.tls_exact.get(&lower) {
                return Some(Arc::clone(route));
            }
            let mut best: Option<(usize, &Arc<CompiledL4Route>)> = None;
            for (pattern, route) in &table.tls_wildcards {
                if matches_wildcard_suffix(pattern, &lower) {
                    let spec = pattern.len();
                    if best.is_none_or(|(best_len, _)| spec > best_len) {
                        best = Some((spec, route));
                    }
                }
            }
            if let Some((_, route)) = best {
                return Some(Arc::clone(route));
            }
            if let Some(fallback) = &table.tls_fallback {
                return Some(Arc::clone(fallback));
            }
        }
        table
            .tcp_default
            .as_ref()
            .or(table.tls_fallback.as_ref())
            .map(Arc::clone)
    }
}

fn parse_l4_upstream(raw: &str) -> CompiledL4Upstream {
    let trimmed = raw.trim();
    if let Some(svc) = trimmed
        .strip_prefix("lb://")
        .or_else(|| trimmed.strip_prefix("lbs://"))
    {
        CompiledL4Upstream::LoadBalanced(svc.trim().to_string())
    } else {
        CompiledL4Upstream::Direct(trimmed.to_string())
    }
}
