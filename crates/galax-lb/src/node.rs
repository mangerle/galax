use galax_model::ServiceInstance;
use std::net::{AddrParseError, IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// 负载均衡器内部的物理节点封装。
///
/// 将 LB 专属运行态（预解析 IP、内联在途连接数）与纯配置领域模型 [`ServiceInstance`] 分离，
/// 消除发现快照更新时的 `Arc::make_mut` 全量深拷贝与热路径 IP 字符串解析。
pub struct LbNode {
    /// 不可变服务实例值对象
    pub instance: Arc<ServiceInstance>,
    /// 构造期预解析的 IP 地址；非标准 IP 字符串为 `None`（交由兜底解析）
    ip_addr: Option<IpAddr>,
    /// 跨版本共享的在途请求计数（实例权重/元数据热更新时新旧节点共享同一原子计数器，杜绝计数漂移）
    active_conns: Arc<AtomicUsize>,
}

impl LbNode {
    /// 基于纯服务实例构造初始连接数为 0 的负载均衡节点。
    pub fn new(instance: Arc<ServiceInstance>) -> Self {
        Self::with_active_conns(instance, 0)
    }

    /// 构造指定初始连接数的负载均衡节点（用于测试或全量新建）。
    pub(crate) fn with_active_conns(instance: Arc<ServiceInstance>, conns: usize) -> Self {
        Self::with_shared_conns(instance, Arc::new(AtomicUsize::new(conns)))
    }

    /// 构造负载均衡节点并共享旧节点的在途连接数原子计数器（用于热更新时无缝继承在途连接）。
    pub(crate) fn with_shared_conns(
        instance: Arc<ServiceInstance>,
        active_conns: Arc<AtomicUsize>,
    ) -> Self {
        let ip_addr = instance.ip.parse::<IpAddr>().ok();
        Self {
            instance,
            ip_addr,
            active_conns,
        }
    }

    /// 返回共享的在途连接计数器句柄。
    #[inline]
    pub(crate) fn shared_conns(&self) -> Arc<AtomicUsize> {
        self.active_conns.clone()
    }

    /// 读取当前在途连接数。
    #[inline]
    pub fn active_conns(&self) -> usize {
        self.active_conns.load(Ordering::Relaxed)
    }

    /// 获取一个在途连接 RAII 守卫，构造时原子递增，析构时饱和递减。
    pub fn acquire_in_flight(self: &Arc<Self>) -> InFlightGuard {
        Self::acquire_in_flight_owned(Arc::clone(self))
    }

    /// 消费已持有的节点 `Arc` 句柄创建在途连接守卫，避免选点热路径额外克隆节点引用。
    pub fn acquire_in_flight_owned(self: Arc<Self>) -> InFlightGuard {
        self.active_conns.fetch_add(1, Ordering::Relaxed);
        InFlightGuard { node: self }
    }

    /// 解析节点目标地址为 [`SocketAddr`]，优先复用构造期预解析 IP。
    ///
    /// # Errors
    /// 实例 IP 字符串不是合法 IP 地址时返回 [`AddrParseError`]。
    #[inline]
    pub fn try_socket_addr(&self, is_tls: bool) -> Result<SocketAddr, AddrParseError> {
        let ip = match self.ip_addr {
            Some(ip) => ip,
            None => self.instance.ip.parse::<IpAddr>()?,
        };
        Ok(SocketAddr::new(ip, self.instance.effective_port(is_tls)))
    }

    /// 解析节点目标地址，IP 非法时返回 `None`。
    #[inline]
    pub fn socket_addr(&self, is_tls: bool) -> Option<SocketAddr> {
        self.try_socket_addr(is_tls).ok()
    }
}

/// 在途连接数 RAII 守卫：随请求结束、重试替换或上下文析构自动饱和递减 [`LbNode`] 计数。
pub struct InFlightGuard {
    node: Arc<LbNode>,
}

impl InFlightGuard {
    /// 返回关联节点引用。
    pub fn node(&self) -> &Arc<LbNode> {
        &self.node
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        galax_model::atomic_saturating_dec(&self.node.active_conns, Ordering::Relaxed);
    }
}
