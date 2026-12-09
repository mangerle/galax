use galax_common::ServiceInstance;
use std::any::Any;
use std::borrow::Cow;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Instant;

/// gRPC 响应状态扩展状态（显式强类型字段存放于 [`PluginCtx::grpc_status`]）。
#[derive(Debug, Clone)]
pub struct GrpcStatusState {
    pub status: u32,
    pub message: Option<String>,
}

/// 插件执行上下文，在 Pingora 代理生命周期各插件钩子间传递最小必要的请求级状态。
///
/// 通过将 `PluginCtx` 与网关引擎私有上下文 `ProxyCtx` 彻底隔离，消除插件层对路由树和
/// 服务发现的反向依赖；同时采用编译期槽位索引 `slot_states` 替代 `TypeId` 哈希表，
/// 彻底杜绝全局插件与路由插件挂载同类插件时互踩状态的高危缺陷并消灭每请求 `HashMap` 分配。
/// 客户端 IP 的轻量 Display 包装器，避免访问日志为每个请求分配临时 String。
pub struct ClientIpDisplay<'a> {
    parsed: Option<IpAddr>,
    raw: Option<&'a str>,
}

impl std::fmt::Display for ClientIpDisplay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(ip) = self.parsed {
            write!(f, "{ip}")
        } else {
            f.write_str(self.raw.unwrap_or("-"))
        }
    }
}

#[derive(Default)]
pub struct PluginCtx {
    /// 当前命中路由 ID（由引擎在匹配完成后写入预构建 `Arc<str>`，热路径零堆分配）
    pub route_id: Option<Arc<str>>,
    /// 预编译的逗号分隔插件名称列表（供 `DebugHeaders` 等只读内省插件零分配使用）
    pub plugin_names_header: Option<Arc<str>>,
    /// 最终挑选出的物理服务后端实例
    pub target_instance: Option<Arc<ServiceInstance>>,
    /// 请求进入时间，在 `early_request_filter` 记录
    pub request_start: Option<Instant>,
    /// 请求体已全部读取、即将发往上游的时刻
    pub upstream_start: Option<Instant>,
    /// 上游响应状态码，在 `response_filter` 捕获
    pub upstream_status: Option<u16>,
    /// 是否已被插件短路
    pub short_circuited: bool,
    /// 全局唯一请求 ID（若已由客户端携带或生成）
    request_id: Option<String>,
    /// 客户端真实 IP 地址（栈上 `IpAddr` 零堆分配存储）
    client_ip_addr: Option<IpAddr>,
    /// 非标准 IP 格式的 `X-Forwarded-For` 回落原始文本
    client_ip_raw: Option<String>,
    /// 实际发往上游后端的 URI
    pub upstream_uri: Option<String>,
    /// 触发短路的插件名称
    pub short_circuit_plugin: Option<String>,
    /// 触发短路的具体原因
    pub short_circuit_reason: Option<String>,
    /// 响应体是否在中途中断/截断
    pub response_body_truncated: bool,
    /// 是否为 WebSocket 请求
    pub is_websocket: bool,
    /// 是否为长连接请求（如 SSE）
    pub is_long_connection: bool,
    /// WS 连接是否已计入活跃指标
    pub has_incremented_ws_active: bool,
    /// gRPC 响应状态
    pub grpc_status: Option<GrpcStatusState>,
    /// 路由内置 URI 改写前的原始路径
    pub original_path: Option<String>,
    /// query 凭证剥离前的原始 query 串
    pub original_query: Option<String>,
    /// 请求是否携带身份认证凭据
    pub has_auth_credentials: bool,
    /// 当前正在执行钩子的插件在流水线中的编译期槽位索引
    current_slot: usize,
    /// 按插件实例槽位隔离的请求级私有状态（O(1) 存取，消除 TypeId 同类互踩与 HashMap 分配）
    slot_states: Vec<Option<Box<dyn Any + Send + Sync>>>,
}

impl PluginCtx {
    /// 切换当前活跃的插件槽位索引（由核心引擎在调用插件钩子前设置）。
    #[inline]
    pub fn set_active_slot(&mut self, slot: usize) {
        self.current_slot = slot;
    }

    /// 存入当前插件槽位对应的扩展状态（按槽位隔离，全局与路由同类插件互不覆盖）。
    pub fn set_state<T: Any + Send + Sync>(&mut self, state: T) {
        if self.slot_states.len() <= self.current_slot {
            self.slot_states.resize_with(self.current_slot + 1, || None);
        }
        self.slot_states[self.current_slot] = Some(Box::new(state));
    }

    /// 获取当前插件槽位扩展状态的不可变引用。
    pub fn get_state<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.slot_states
            .get(self.current_slot)
            .and_then(|opt| opt.as_ref())
            .and_then(|b| b.downcast_ref::<T>())
    }

    /// 获取当前插件槽位扩展状态的可变引用。
    pub fn get_state_mut<T: Any + Send + Sync>(&mut self) -> Option<&mut T> {
        self.slot_states
            .get_mut(self.current_slot)
            .and_then(|opt| opt.as_mut())
            .and_then(|b| b.downcast_mut::<T>())
    }

    /// 取出并移除当前插件槽位的扩展状态。
    pub fn take_state<T: Any + Send + Sync>(&mut self) -> Option<T> {
        let slot = self.slot_states.get_mut(self.current_slot)?;
        let boxed = slot.take()?;
        boxed.downcast::<T>().ok().map(|b| *b)
    }

    /// 检查当前插件槽位是否存在指定类型的扩展状态。
    pub fn has_state<T: Any + Send + Sync>(&self) -> bool {
        self.get_state::<T>().is_some()
    }

    /// 设置全链路请求 ID。
    #[inline]
    pub fn set_request_id(&mut self, id: String) {
        self.request_id = Some(id);
    }

    /// 获取全链路请求 ID，若尚未生成则惰性生成 UUID v4。
    pub fn ensure_request_id(&mut self) -> &str {
        self.request_id
            .get_or_insert_with(|| uuid::Uuid::new_v4().to_string())
            .as_str()
    }

    /// 只读获取当前请求 ID（若尚未生成则返回 `"-"`）。
    #[inline]
    pub fn request_id_str(&self) -> &str {
        self.request_id.as_deref().unwrap_or("-")
    }

    /// 记录解析后的标准客户端 IP 地址（零堆分配）。
    #[inline]
    pub fn set_client_ip_addr(&mut self, ip: IpAddr) {
        self.client_ip_addr = Some(ip);
    }

    /// 记录非标准 IP 文本形式的客户端地址回落值。
    #[inline]
    pub fn set_client_ip_raw(&mut self, raw: String) {
        self.client_ip_raw = Some(raw);
    }

    /// 返回零分配的客户端 IP Display 包装器，供访问日志直接写入格式化器。
    pub fn client_ip_display(&self) -> ClientIpDisplay<'_> {
        ClientIpDisplay {
            parsed: self.client_ip_addr,
            raw: self.client_ip_raw.as_deref(),
        }
    }

    /// 按需格式化客户端 IP 字符串。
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

    /// 返回当前请求的路由 ID，未匹配路由时返回 `"unmatched"`。
    #[inline]
    pub fn route_id(&self) -> &str {
        self.route_id.as_deref().unwrap_or("unmatched")
    }

    /// 统一标记当前请求已被网关或插件短路拦截。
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
        let mut ctx = PluginCtx::default();
        ctx.mark_short_circuit(413, Some("BodySizeLimit"), Some("请求体超限".to_string()));
        assert!(ctx.short_circuited);
        assert_eq!(ctx.upstream_status, Some(413));
        assert_eq!(ctx.short_circuit_plugin.as_deref(), Some("BodySizeLimit"));
        assert_eq!(ctx.short_circuit_reason.as_deref(), Some("请求体超限"));
    }

    #[test]
    fn test_slot_state_isolation_prevents_same_type_overwrite() {
        #[derive(Debug, PartialEq)]
        struct GuardState(&'static str);

        let mut ctx = PluginCtx::default();
        ctx.set_active_slot(0);
        ctx.set_state(GuardState("global"));

        ctx.set_active_slot(1);
        assert!(
            ctx.get_state::<GuardState>().is_none(),
            "不同槽位的同类插件状态必须完全隔离"
        );
        ctx.set_state(GuardState("route"));

        ctx.set_active_slot(0);
        assert_eq!(ctx.get_state::<GuardState>(), Some(&GuardState("global")));
        ctx.set_active_slot(1);
        assert_eq!(ctx.get_state::<GuardState>(), Some(&GuardState("route")));
    }
}
