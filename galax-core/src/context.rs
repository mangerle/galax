use std::collections::HashMap;
use std::sync::Arc;
use galax_discovery::ServiceInstance;
use galax_router::Route;
use galax_filter::GatewayFilter;

/// 请求处理上下文，用于在 Pingora 代理周期的不同阶段传递路由与负载均衡状态。
pub struct GatewayCtx {
    /// 匹配到的运行时路由定义
    pub matched_route: Option<Route>,
    /// 匹配过程中解析出的路径参数（例如路径中的通配符）
    pub path_params: HashMap<String, String>,
    /// 最终挑选出的物理服务后端实例
    pub target_instance: Option<ServiceInstance>,
    /// 灰度发布的版本标签
    pub gray_tag: Option<String>,
    /// 当前请求命中的所有过滤器链（全局 + 局部）的堆指针拷贝，后续阶段直接读取以消除 Map 查询
    pub filters: Option<Vec<Arc<dyn GatewayFilter>>>,
}
