use serde::{Deserialize, Serialize};

/// 单个监听端口的启用状态与端口号,用于系统信息只读展示。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortInfo {
    pub enabled: bool,
    pub port: u16,
}

/// 网关运行时系统信息快照。
///
/// 由 `galax` 入口在启动期一次性构造(版本号、启动时间、静态配置关键字段),
/// 经 [`ConsoleService`] 注入 [`AppState`],供系统设置页面只读展示。
/// 全部字段均为静态快照,运行期不变;运行时长由前端基于 `started_at_ms` 自行计算刷新。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemInfo {
    /// 网关版本号,取自 `galax` crate 的 `CARGO_PKG_VERSION`
    pub version: String,
    /// 编译模式, "debug" 或 "release"
    pub build_profile: String,
    /// 进程启动时间(Unix 毫秒时间戳)
    pub started_at_ms: i64,
    /// 明文 HTTP 监听
    pub http: PortInfo,
    /// 下游 TLS(HTTPS) 监听
    pub tls: PortInfo,
    /// 可观测性管理端口
    pub observability: PortInfo,
    /// 控制台监听端口
    pub console_port: u16,
    /// Pingora 工作线程数
    pub pingora_threads: Option<usize>,
    /// 全局建连超时(秒)
    pub connect_timeout_secs: Option<u64>,
    /// 全局读超时(秒)
    pub read_timeout_secs: Option<u64>,
    /// 全局写超时(秒)
    pub write_timeout_secs: Option<u64>,
    /// 全局空闲超时(秒)
    pub idle_timeout_secs: Option<u64>,
    /// 全局上游 TCP Keepalive 空闲探测时间(秒)
    pub tcp_keepalive_idle_secs: Option<u64>,
    /// 全局上游 TCP Keepalive 探测间隔(秒)
    pub tcp_keepalive_interval_secs: Option<u64>,
    /// 全局上游 TCP Keepalive 最大失败次数
    pub tcp_keepalive_count: Option<u64>,
    /// 是否启用服务发现兜底路由自动同步
    pub dynamic_route: bool,
    /// 动态配置源类型:"File" / "Mysql" / "Nacos" / "Etcd"
    pub dynamic_config_type: String,
    /// 动态配置源详情:按后端类型展示不含凭据的定位信息
    pub dynamic_config_detail: String,
    /// 已配置的服务发现源类型列表
    pub discovery_types: Vec<String>,
    /// 日志级别过滤器(配置值,未配置时显示默认 info)
    pub log_level: String,
    /// 日志输出格式
    pub log_format: String,
}

impl SystemInfo {
    /// 网关数据面监听协议与端口:HTTP 启用优先,否则 TLS(HTTPS)。
    pub fn gateway_listen_info(&self) -> (&str, u16) {
        if self.http.enabled {
            ("http", self.http.port)
        } else {
            ("https", self.tls.port)
        }
    }
}
