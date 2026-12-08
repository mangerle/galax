use crate::traits::CompiledPluginPipeline;
use galax_discovery::{InFlightGuard, ServiceInstance};
use galax_router::Route;
use std::any::{Any, TypeId};
use std::borrow::Cow;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Instant;

/// gRPC 响应状态扩展状态（存放于 `GatewayCtx::protocol_states` 按 `TypeId` 隔离）。
#[derive(Debug, Clone)]
pub struct GrpcStatusState {
    pub status: u32,
    pub message: Option<String>,
}

/// 请求处理上下文，用于在 Pingora 代理周期的不同阶段传递路由与负载均衡状态。
///
/// 本类型定义在 `galax-plugin` crate(而非 `galax-core`),使 [`GatewayPlugin`](GatewayPlugin)
/// trait 的回调方法可直接以 `&mut GatewayCtx` 入参,在阶段间共享请求级状态(如请求起始时刻、
/// 上游响应码),无需借助请求头等带外通道传递。`galax-core` 通过 re-export 复用本类型
/// 作为其 `ProxyHttp::CTX`。
#[derive(Default)]
pub struct GatewayCtx {
    /// 匹配到的运行时路由定义。以 Arc 共享注册中心内的不可变 Route，避免每请求深拷贝。
    pub matched_route: Option<Arc<Route>>,
    /// 匹配过程中解析出的路径参数（例如路径中的通配符）
    pub path_params: Vec<(String, String)>,
    /// 最终挑选出的物理服务后端实例
    pub target_instance: Option<Arc<ServiceInstance>>,
    /// 在途连接数 RAII 守卫：随重试替换或请求上下文析构自动归还 `active_conns`
    in_flight_guard: Option<InFlightGuard>,
    /// 本请求内连接失败并已记录避让的实例 ID 列表（正常路径零分配）
    pub failed_instances: Vec<String>,
    /// 上游建连阶段自动重试次数
    pub upstream_retry_count: u8,
    /// 预编译的按阶段分桶插件流水线，零堆分配传递
    pub plugins: Option<Arc<CompiledPluginPipeline>>,
    /// 上游连接是否来自连接池复用（由 Pingora `connected_to_upstream` 填充）
    pub upstream_reused: Option<bool>,
    /// 请求进入时间，在 `early_request_filter` 记录，`logging` 阶段计算端到端耗时。
    /// 插件(如熔断器)亦可直接读取本字段计算代理耗时,无需再用请求头传递起始时刻。
    pub request_start: Option<Instant>,
    /// 请求体已全部读取、即将发往上游的时刻。
    ///
    /// 在 `request_body_filter` 的 `end_of_stream` 记录——`upstream_request_filter`
    /// 在 pingora 读取客户端 body **之前**调用,在那打点会混入上传耗时,
    /// 慢客户端大 body 上传会被误判为"慢调用"(见 filter.rs 对应注释)。
    /// 插件(如熔断器)计算"慢调用"耗时以此为准。
    pub upstream_start: Option<Instant>,
    /// 上游响应状态码，在 `response_filter` 捕获，供 `logging` 提交 `REQUESTS` 指标。
    pub upstream_status: Option<u16>,
    /// 是否已被插件短路。用于 `logging` 阶段去重:短路请求已在 `request_filter` 计过
    /// `REQUESTS`，不再重复计数。
    pub short_circuited: bool,
    /// 全局唯一请求 ID，延后至实际消费（如日志打印或错误追踪）时按需惰性生成，
    /// 仅当请求头已携带 `x-request-id` / `x-trace-id` 时在 `early_request_filter` 直接记录。
    request_id: Option<String>,
    /// 客户端真实 IP 地址（栈上 `IpAddr` 零堆分配存储）
    client_ip_addr: Option<IpAddr>,
    /// 非标准 IP 格式的 `X-Forwarded-For` 回落原始文本（仅解析失败时使用）
    client_ip_raw: Option<String>,
    /// 实际发往上游后端的 URI（包含内置改写 strip_prefix 等之后的路径及 Query）。
    pub upstream_uri: Option<String>,
    /// 触发短路的插件名称（如 "RateLimit"）。
    pub short_circuit_plugin: Option<String>,
    /// 触发短路的具体原因（如 "客户端 IP 192.168.1.50 触发限流"）。
    pub short_circuit_reason: Option<String>,
    /// 响应体是否在中途中断/截断。若在 response_body_filter 阶段短路截断，下游已接收到部分损坏流，
    /// 必须在 fail_to_proxy 中强制 `can_reuse_downstream: false`，防止长连接串流错位。
    pub response_body_truncated: bool,
    /// 是否为 WebSocket 请求。WS 不记 `REQUEST_DURATION`(连接时长语义不符)，仅记 `REQUESTS`。
    pub is_websocket: bool,
    /// 是否为长连接请求(如 SSE GET,生命周期可达 30 分钟)。
    /// 与 WS 同理不记 `REQUEST_DURATION`:连接时长(最坏 1800s)会全部落进
    /// 上限仅 10s 的直方图 +Inf 桶,完全扭曲请求耗时统计。
    pub is_long_connection: bool,

    /// WS 连接是否已计入 `WS_ACTIVE_CONNECTIONS`。
    /// 在 `response_filter` 收到 `101` 后置 true,`logging` 阶段据此 dec,保证 inc/dec 精确配对。
    pub has_incremented_ws_active: bool,

    /// 通用协议/流式插件扩展状态(如 MCP 传输状态、gRPC 状态、WafLite 缓冲、Compression 压缩器等)。
    /// 基于 TypeId 隔离各插件的私有上下文，支持多流式插件在同一请求链条中安全共存，彻底解决单槽覆盖缺陷。
    pub protocol_states: HashMap<TypeId, Box<dyn Any + Send + Sync>>,

    /// 路由内置 URI 改写(strip_prefix/strip_index)前的原始路径。
    /// 客户端签名/摘要类插件必须基于**客户端实际发送的路径**验签——网关内部
    /// 改写发生在插件链之前,若不快照,签名校验将基于改写后的路径,strip 路由
    /// 上签名必验失败(见 ApiSignature 插件)。仅当路由声明了改写时填充,其余
    /// 请求保持 None(零额外分配),插件侧回落到当前路径。
    pub original_path: Option<String>,

    /// query 凭证剥离(ApiKey/Jwt 的 hide_credentials)发生前的原始 query 串。
    /// 签名类插件(ApiSignature)的验签材料必须基于**客户端实际发送的 query**——
    /// 剥离发生在插件链内部且顺序不定,ApiSignature 排在剥离插件之后时,
    /// 当前 query 已缺失凭证参数,验签必失败。剥离插件在动手前快照一次,
    /// 签名插件优先使用快照。仅剥离发生时填充,其余请求保持 None。
    pub original_query: Option<String>,

    /// 请求是否携带了身份认证凭据（如 Authorization、Cookie 或各鉴权插件提取的 API Key / JWT 等）。
    /// 在早期网关过滤阶段快照或各鉴权插件提取时置位，使 ResponseCache 等后续插件完全不受凭据剥离与插件链执行顺序影响。
    pub has_auth_credentials: bool,
}

impl GatewayCtx {
    /// 存入指定类型的扩展状态(按 TypeId 隔离,互不覆盖)
    pub fn set_state<T: Any + Send + Sync>(&mut self, state: T) {
        self.protocol_states
            .insert(TypeId::of::<T>(), Box::new(state));
    }

    /// 获取指定类型的扩展状态不可变引用
    pub fn get_state<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.protocol_states
            .get(&TypeId::of::<T>())
            .and_then(|b| b.downcast_ref::<T>())
    }

    /// 获取指定类型的扩展状态可变引用
    pub fn get_state_mut<T: Any + Send + Sync>(&mut self) -> Option<&mut T> {
        self.protocol_states
            .get_mut(&TypeId::of::<T>())
            .and_then(|b| b.downcast_mut::<T>())
    }

    /// 取出并移除指定类型的扩展状态
    pub fn take_state<T: Any + Send + Sync>(&mut self) -> Option<T> {
        self.protocol_states
            .remove(&TypeId::of::<T>())
            .and_then(|b| b.downcast::<T>().ok())
            .map(|b| *b)
    }

    /// 检查是否存在指定类型的扩展状态
    pub fn has_state<T: Any + Send + Sync>(&self) -> bool {
        self.protocol_states.contains_key(&TypeId::of::<T>())
    }

    /// 绑定当前请求选中的目标实例。
    ///
    /// 仅当 `track_conns` 为 `true`（如 `LeastConnections` / `P2c` 策略）时才创建
    /// [`InFlightGuard`] 递增 `active_conns`，其余策略仅记录 `target_instance`
    /// 供访问日志与建连失败重试排除使用，避免热点实例原子写竞争。
    pub fn bind_target_instance(&mut self, instance: Arc<ServiceInstance>, track_conns: bool) {
        self.in_flight_guard = if track_conns {
            Some(InFlightGuard::acquire(instance.clone()))
        } else {
            None
        };
        self.target_instance = Some(instance);
    }

    /// 获取或替换当前请求的物理服务后端实例，并由 RAII 守卫托管 `active_conns`。
    ///
    /// 若此前已绑定旧实例（例如重试切换节点），旧守卫会在替换瞬间自动析构并归还计数。
    pub fn acquire_target_instance(&mut self, instance: Arc<ServiceInstance>) {
        self.bind_target_instance(instance, true);
    }

    /// 显式释放当前请求的在途连接守卫（幂等）。
    ///
    /// 释放后 `target_instance` 仍保留供访问日志读取，但 `active_conns` 仅归还一次。
    pub fn release_target_instance(&mut self) {
        self.in_flight_guard = None;
    }

    /// 设置全链路请求 ID（如从客户端 `x-request-id` 请求头透传）。
    #[inline]
    pub fn set_request_id(&mut self, id: String) {
        self.request_id = Some(id);
    }

    /// 只读获取当前请求 ID（若尚未生成则返回 `"-"`，零堆分配）。
    #[inline]
    pub fn request_id_str(&self) -> &str {
        self.request_id.as_deref().unwrap_or("-")
    }

    /// 获取或按需惰性生成全链路请求 ID（首次调用时生成 `req-{uuid}` 并缓存）。
    pub fn ensure_request_id(&mut self) -> &str {
        self.request_id
            .get_or_insert_with(|| format!("req-{}", uuid::Uuid::new_v4().simple()))
            .as_str()
    }

    /// 记录解析后的客户端 IP 地址（纯栈上 `Copy`，零堆分配）。
    #[inline]
    pub fn set_client_ip_addr(&mut self, ip: IpAddr) {
        self.client_ip_addr = Some(ip);
    }

    /// 记录非标准 IP 文本形式的客户端地址回落值。
    #[inline]
    pub fn set_client_ip_raw(&mut self, raw: String) {
        self.client_ip_raw = Some(raw);
    }

    /// 按需格式化客户端 IP 字符串（仅日志或非 IP 文本回落时触发格式化）。
    pub fn client_ip_str(&self) -> Cow<'_, str> {
        if let Some(ip) = self.client_ip_addr {
            Cow::Owned(ip.to_string())
        } else if let Some(raw) = &self.client_ip_raw {
            Cow::Borrowed(raw.as_str())
        } else {
            Cow::Borrowed("-")
        }
    }

    /// 零堆分配获取客户端 IP 原始字节序列（用于一致性哈希算子）。
    pub fn client_ip_hash_bytes<'a>(&'a self, buf: &'a mut [u8; 16]) -> Option<&'a [u8]> {
        match self.client_ip_addr {
            Some(IpAddr::V4(v4)) => {
                let octets = v4.octets();
                buf[..4].copy_from_slice(&octets);
                Some(&buf[..4])
            }
            Some(IpAddr::V6(v6)) => {
                *buf = v6.octets();
                Some(buf)
            }
            None => self.client_ip_raw.as_deref().map(str::as_bytes),
        }
    }

    /// 返回当前请求的路由 ID,未匹配路由时返回 `"unmatched"`。
    /// 供指标标签统一提取,避免多处重复 `matched_route.as_ref().map(...)` 样板。
    pub fn route_id(&self) -> &str {
        self.matched_route
            .as_ref()
            .map(|r| r.id.as_str())
            .unwrap_or("unmatched")
    }

    /// 统一标记当前请求已被网关或插件短路拦截，并同步记录响应状态码、
    /// 拦截来源插件名与拦截原因。
    ///
    /// 提取为集中方法是为了从接口层面杜绝各短路或异常分支遗漏 `upstream_status`
    /// 赋值，导致访问日志回退记录为 `200` 的口径失真问题。
    pub fn mark_short_circuit(
        &mut self,
        status: u16,
        plugin: Option<&str>,
        reason: Option<String>,
    ) {
        self.short_circuited = true;
        self.upstream_status = Some(status);
        self.short_circuit_plugin = plugin.map(str::to_string);
        self.short_circuit_reason = reason;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mark_short_circuit_sets_all_fields() {
        let mut ctx = GatewayCtx::default();
        ctx.mark_short_circuit(413, Some("BodySizeLimit"), Some("请求体超限".to_string()));
        assert!(ctx.short_circuited);
        assert_eq!(ctx.upstream_status, Some(413));
        assert_eq!(ctx.short_circuit_plugin.as_deref(), Some("BodySizeLimit"));
        assert_eq!(ctx.short_circuit_reason.as_deref(), Some("请求体超限"));
    }
}
