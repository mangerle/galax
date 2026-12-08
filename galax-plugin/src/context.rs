use crate::traits::GatewayPlugin;
use galax_discovery::ServiceInstance;
use galax_router::Route;
use sha2::Sha256;
use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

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
    /// 缓存的插件链，零堆分配传递
    pub plugins: Option<Arc<[Arc<dyn GatewayPlugin>]>>,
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
    /// 全局唯一请求 ID，在 `early_request_filter` 初始化（从 Header 读取或自动生成）。
    pub request_id: String,
    /// 客户端真实 IP 地址。
    pub client_ip: Option<String>,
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

    /// gRPC 业务状态码（由 GrpcGovernance 插件从 Response Trailers/Headers 中提取）
    pub grpc_status: Option<u32>,
    /// gRPC 业务错误描述文本（从 grpc-message 提取）
    pub grpc_message: Option<String>,

    /// 通用协议/流式插件扩展状态(如 MCP 传输状态、WafLite 缓冲、Compression 压缩器等)。
    /// 基于 TypeId 隔离各插件的私有上下文，支持多流式插件在同一请求链条中安全共存，彻底解决单槽覆盖缺陷。
    pub protocol_states: HashMap<TypeId, Box<dyn Any + Send + Sync>>,
    /// 已读取的下游请求体字节数(请求级),供 body 大小限制插件在
    /// [`request_body_filter`](GatewayPlugin::request_body_filter) 流式累计。
    pub request_body_bytes: u64,
    /// ApiSignature 等插件的流式请求体哈希器:声明了 `X-Body-Sha256` 时在
    /// `request_filter` 初始化,`request_body_filter` 逐块更新,结束块时校验摘要。
    pub request_body_hasher: Option<Sha256>,
    /// ApiSignature 摘要校验的请求体缓冲:声明 `X-Body-Sha256` 时初始化,
    /// 校验通过前扣住全部请求块(不转发),结束块校验通过后一次性注入完整
    /// 缓冲体——流式转发边读边发,摘要校验只赶得上最后一帧,篡改内容在
    /// 验签前已到达上游,「防篡改」承诺不成立。仅声明摘要时填充,其余请求
    /// 保持 None(零额外分配)。
    pub request_body_buffer: Option<Vec<u8>>,
    /// 已读取的上游响应体字节数(请求级),供 body 大小限制插件在
    /// [`response_body_filter`](GatewayPlugin::response_body_filter) 流式累计。
    pub response_body_bytes: u64,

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

    /// 本请求是否被熔断器作为 HalfOpen 探测请求放行(CircuitBreaker 插件使用)。
    ///
    /// 响应不携带请求身份,探测请求与 Closed 时期遗留的慢请求无法从响应侧
    /// 区分——遗留请求的响应在 HalfOpen 期间到达时,若被误当作探测结果记账,
    /// 会错误释放探测槽/计入探测成功/重新打开熔断器。request_filter 放行探测
    /// 时置位,response_filter / on_proxy_error 据此判定响应归属,非探测请求
    /// 的响应在 HalfOpen 分支直接忽略。仅熔断器启用时置位,其余请求保持 false。
    pub breaker_probe: bool,

    /// 本请求作为探测放行时,熔断器在途探测的发起时刻快照(CircuitBreaker 插件使用)。
    ///
    /// `breaker_probe` 只标记「放行时处于 HalfOpen」,无法区分**本轮在途探测**
    /// 与**上一轮已超时探测的迟到响应**——探测 A 超时回退 Open、冷却后新探测 B
    /// 放行,若 A 的响应此刻到达,`breaker_probe=true` 会让 A 的结果被当成 B 的
    /// 探测结果记账(释放 B 的槽位、按过期信息重开熔断器)。request_filter 放行
    /// 探测时在同一把锁内快照 `probe_started_at`,response_filter / on_proxy_error
    /// 先与熔断器当前在途探测的发起时刻比对,一致才记账。仅探测请求填充,
    /// 其余请求保持 None。
    pub breaker_probe_started_at: Option<Instant>,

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
