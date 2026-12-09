use galax_common::ServiceInstance;
use std::net::{IpAddr, SocketAddr};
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
    pub ip_addr: Option<IpAddr>,
    /// 内联在途请求计数（直接嵌入节点内存，省去额外 `Arc` 间接寻址）
    active_conns: AtomicUsize,
}

impl LbNode {
    /// 基于纯服务实例构造初始连接数为 0 的负载均衡节点。
    pub fn new(instance: Arc<ServiceInstance>) -> Self {
        Self::with_active_conns(instance, 0)
    }

    /// 构造负载均衡节点并继承旧节点的在途连接数（用于实例权重/元数据热更新时无缝迁移计数）。
    pub fn with_active_conns(instance: Arc<ServiceInstance>, conns: usize) -> Self {
        let ip_addr = instance.ip.parse::<IpAddr>().ok();
        Self {
            instance,
            ip_addr,
            active_conns: AtomicUsize::new(conns),
        }
    }

    /// 读取当前在途连接数。
    #[inline]
    pub fn active_conns(&self) -> usize {
        self.active_conns.load(Ordering::Relaxed)
    }

    /// 获取一个在途连接 RAII 守卫，构造时原子递增，析构时饱和递减。
    pub fn acquire_in_flight(self: &Arc<Self>) -> InFlightGuard {
        self.active_conns.fetch_add(1, Ordering::Relaxed);
        InFlightGuard { node: self.clone() }
    }

    /// 使用预解析 IP 与有效端口直接构造 [`SocketAddr`]（零字符串分配与解析）。
    #[inline]
    pub fn socket_addr(&self, is_tls: bool) -> Option<SocketAddr> {
        self.ip_addr
            .map(|ip| SocketAddr::new(ip, self.instance.effective_port(is_tls)))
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
        galax_common::atomic_saturating_dec(&self.node.active_conns, Ordering::Relaxed);
    }
}
