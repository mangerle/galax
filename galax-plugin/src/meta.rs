//! 内置插件元数据单一事实来源。
//!
//! 统一在此维护插件的名称、展示标题、说明与分类，供控制台管理接口与路由插件校验共用，
//! 彻底消除控制面与插件层双源声明导致的清单漂移。

/// 内置插件静态描述元数据。
#[derive(Debug, Clone, Copy)]
pub struct PluginMeta {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub category: &'static str,
}

/// 返回系统内置全部插件元数据切片。
pub fn all_plugin_metas() -> &'static [PluginMeta] {
    BUILT_IN_PLUGIN_METAS
}

const BUILT_IN_PLUGIN_METAS: &[PluginMeta] = &[
    PluginMeta {
        name: "Header",
        title: "Header 头修饰 (Header)",
        description: "在请求或响应的不同阶段，进行追加、设置、覆盖或删除 HTTP 头操作。",
        category: "traffic",
    },
    PluginMeta {
        name: "ApiSignature",
        title: "API 签名校验 (ApiSignature)",
        description: "针对客户端请求携带的签名及时间戳进行完整性与合法性校验。",
        category: "auth",
    },
    PluginMeta {
        name: "CircuitBreaker",
        title: "熔断降级 (CircuitBreaker)",
        description: "对异常或响应过慢的路由服务进行主动拦截熔断，避免级联故障雪崩。",
        category: "security",
    },
    PluginMeta {
        name: "Cors",
        title: "跨域配置 (Cors)",
        description: "为特定的路由或全局服务统一配置跨域资源共享 (CORS) 头访问规则。",
        category: "security",
    },
    PluginMeta {
        name: "GrayRelease",
        title: "灰度发布 (GrayRelease)",
        description: "通过特定的请求头参数将部分流量智能分流路由到灰度版本物理上游。",
        category: "traffic",
    },
    PluginMeta {
        name: "IPRestriction",
        title: "IP 访问控制 (IPRestriction)",
        description: "配置基于单个 IP 或子网 CIDR 的白名单或黑名单访问安全规则拦截。",
        category: "security",
    },
    PluginMeta {
        name: "RateLimit",
        title: "限流保护 (RateLimit)",
        description: "基于令牌桶与滑动窗口算法限流，支持客户端 IP 或请求头细粒度频次限流。",
        category: "traffic",
    },
    PluginMeta {
        name: "Redirect",
        title: "协议重定向 (Redirect)",
        description: "对特定的 HTTP 请求执行包含指定状态码的 URI 协议重定向跳转。",
        category: "traffic",
    },
    PluginMeta {
        name: "RequestId",
        title: "链路唯一标识 (RequestId)",
        description: "网关自动为每个传入的 HTTP 请求生成并注入链路唯一跟踪的 Request-ID 头。",
        category: "security",
    },
    PluginMeta {
        name: "BodySizeLimit",
        title: "Body 大小限制 (BodySizeLimit)",
        description: "流式累计请求体与响应体字节数，超出限额即截断。支持 chunked 请求体，防大 body 滥用与 OOM。",
        category: "security",
    },
    PluginMeta {
        name: "Mock",
        title: "Mock 固定响应 (Mock)",
        description: "命中路由即短路返回固定状态码、响应体与响应头的模拟响应，支持固定或随机延迟，用于联调占位与容错测试。",
        category: "traffic",
    },
    PluginMeta {
        name: "Jwt",
        title: "JWT 鉴权 (Jwt)",
        description: "校验 JWT 签名与 exp/nbf/iss/aud 声明，支持 HMAC/RSA/ECDSA/EdDSA 全算法，并可将指定 claims 注入下游请求头。",
        category: "auth",
    },
    PluginMeta {
        name: "ApiKey",
        title: "API Key 鉴权 (ApiKey)",
        description: "校验请求头或 Query 参数中的 API Key 凭证，通过 $O(1)$ 常数时间哈希比对，支持 Client ID 注入与凭证自动剥离。",
        category: "auth",
    },
    PluginMeta {
        name: "BasicAuth",
        title: "Basic Auth 账密鉴权 (BasicAuth)",
        description: "解析 HTTP 标准 Basic Base64 账密凭证，验证失败返回 401 提示框 Header，支持用户名注入与凭证自动剥离。",
        category: "auth",
    },
    PluginMeta {
        name: "FaultInjection",
        title: "故障注入 (FaultInjection)",
        description: "为微服务容错性测试与混沌工程提供按概率注入响应延迟 (Delay) 与 HTTP 错误码短路 (Abort) 的能力。",
        category: "traffic",
    },
    PluginMeta {
        name: "TrafficColoration",
        title: "全链路流量染色 (TrafficColoration)",
        description: "基于请求特征或 Header 提取染色标签，进行微服务物理节点软匹配、全链路 Header 透传与无匹配自动降级回退。",
        category: "traffic",
    },
    PluginMeta {
        name: "CanarySplit",
        title: "金丝雀按比例切流 (CanarySplit)",
        description: "零 Header 依赖，纯粹按权重百分比进行新老物理节点的概率切流，包含目标节点全灭自动无缝降级与极值短路优化。",
        category: "traffic",
    },
    PluginMeta {
        name: "TrafficMirror",
        title: "流量镜像 (TrafficMirror)",
        description: "将线上真实请求异步复制一份发送给影子测试服务，支持采样率与请求体镜像，主链路零阻塞。",
        category: "traffic",
    },
    PluginMeta {
        name: "RequestValidator",
        title: "请求体 Schema 校验 (RequestValidator)",
        description: "根据配置的 JSON Schema 严格校验下游请求体，拦截非法数据并返回详细的错误路径与信息。",
        category: "security",
    },
    PluginMeta {
        name: "WafLite",
        title: "轻量应用防火墙 (WafLite)",
        description: "深度扫描 URI 路径、参数、请求头与请求体，高效拦截 SQL 注入、XSS、目录穿越、命令注入等常见攻击。",
        category: "security",
    },
    PluginMeta {
        name: "ResponseCache",
        title: "响应缓存 (ResponseCache)",
        description: "在网关层对可缓存的 HTTP 响应进行 LRU 缓存，支持 Cache-Control、ETag 协商与 Query 排序区分。",
        category: "traffic",
    },
    PluginMeta {
        name: "Compression",
        title: "响应动态压缩 (Compression)",
        description: "根据客户端 Accept-Encoding 请求头，对上游文本响应体动态执行 Gzip/Brotli/Zstd 压缩，节省网络带宽。",
        category: "traffic",
    },
    PluginMeta {
        name: "RequestTransform",
        title: "请求体转换 (RequestTransform)",
        description: "对下游 JSON 请求体执行字段级的增删修改与重命名，实现接口协议适配与参数映射。",
        category: "traffic",
    },
    PluginMeta {
        name: "ResponseTransform",
        title: "响应体转换 (ResponseTransform)",
        description: "对上游 JSON 响应体执行字段级脱敏、重构、增删与重命名，实现统一响应结构与敏感数据擦除。",
        category: "traffic",
    },
    PluginMeta {
        name: "TimeBasedAccess",
        title: "时段访问控制 (TimeBasedAccess)",
        description: "按指定时区和星期几控制路由的时间访问窗口，实现业务维护期阻断或仅在工作时间开放接口。",
        category: "security",
    },
    PluginMeta {
        name: "DebugHeaders",
        title: "调试响应头注入 (DebugHeaders)",
        description: "当请求携带指定的调试请求头时，在响应头注入网关路由 ID、命中插件、处理耗时与上游等调试诊断元数据。",
        category: "traffic",
    },
    PluginMeta {
        name: "ConcurrencyLimit",
        title: "并发限制 (ConcurrencyLimit)",
        description: "限制同一时刻网关处理中的在途并发请求数，支持全局和客户端 IP 两种维度，超限快速失败保护后端。",
        category: "traffic",
    },
    PluginMeta {
        name: "RequestDecompression",
        title: "请求体解压 (RequestDecompression)",
        description: "自动解压客户端压缩上传的 Gzip/Brotli/Zstd 请求体，内嵌解压大小与膨胀比例校验以防御 Zip Bomb 拒绝服务攻击。",
        category: "traffic",
    },
    PluginMeta {
        name: "AdaptiveConcurrency",
        title: "自适应过载保护 (AdaptiveConcurrency)",
        description: "基于 BBR 延迟梯度与 CPU 硬件水位动态调整在途并发上限，过载时依据优先级自动丢弃次要流量保护核心业务。",
        category: "traffic",
    },
    PluginMeta {
        name: "TrafficLane",
        title: "全链路流量泳道 (TrafficLane)",
        description: "基于多维业务规则动态计算目标泳道、自动注入 W3C Baggage 透传头，并提供多级级联降级无损回退能力。",
        category: "traffic",
    },
    PluginMeta {
        name: "GrpcGovernance",
        title: "gRPC 治理与状态感知 (GrpcGovernance)",
        description: "感知 gRPC 5 字节消息帧、自动提取响应 Headers 与 Trailers 中的真实业务状态码并支持错误码映射与超时解析。",
        category: "traffic",
    },
];
