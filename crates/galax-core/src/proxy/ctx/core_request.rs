//! 网关核心引擎拥有的请求元数据（热/冷路径分离）。

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Instant;

use galax_model::ServiceInstance;
use galax_plugin::{ClientIpDisplay, RequestCoreView};
use galax_router::RouteEntry;

use crate::engine::CompiledRoute;

/// 核心请求元数据冷路径字段（仅在非标准 IP 或路径改写快照时按需堆分配）。
///
/// # 设计原理（Why）
/// 仅将真正低频的两个 `Option<String>`（合计 48 字节）收敛到
/// `Option<Box<ColdCoreRequest>>`（8 字节），避免常规请求在访问日志阶段生成请求 ID 时
/// 也被迫分配冷结构体；同时保持 `CoreRequest` 独立构造 [`RequestCoreView`] 的清晰边界。
#[derive(Default)]
struct ColdCoreRequest {
    /// 非标准 IP 格式的 `X-Forwarded-For` 回落原始文本
    client_ip_raw: Option<String>,
    /// 路由内置 URI 改写前的原始路径
    original_path: Option<String>,
}

/// 网关核心引擎拥有的请求元数据。
///
/// # 设计原理（Why）
/// 路由 ID、插件名摘要与 WebSocket 标记直接从锚定的 `matched_entry` 派生，不每请求克隆
/// `Arc<str>` 写入上下文；时间戳、上游状态码、目标实例与客户端 IP 由核心独占更新，
/// 插件只能通过 [`RequestCoreView`] 只读读取，彻底消除核心元数据寄存于插件上下文导致的
/// 所有权倒置。
#[derive(Default)]
pub(crate) struct CoreRequest {
    /// 请求进入时间，在 `early_request_filter` 记录
    pub(super) request_start: Option<Instant>,
    /// 请求体已全部读取、即将发往上游的时刻
    pub(super) upstream_start: Option<Instant>,
    /// 上游响应状态码，在 `response_filter` 捕获
    pub(super) upstream_status: Option<u16>,
    /// 最终挑选出的物理服务后端实例
    pub(super) target_instance: Option<Arc<ServiceInstance>>,
    /// 客户端真实 IP 地址（栈上 `IpAddr` 零堆分配存储）
    pub(super) client_ip_addr: Option<IpAddr>,
    /// TCP 直连对端 IP（仅来自内核套接字对端地址，不受未受信任代理头影响）
    pub(super) direct_client_ip: Option<IpAddr>,
    /// 全局唯一请求 ID（访问日志启用时常规请求会惰性生成，使用 Box<str> 紧凑内联）
    request_id: Option<Box<str>>,
    /// 低频字符串元数据冷路径扩展
    cold: Option<Box<ColdCoreRequest>>,
}

impl CoreRequest {
    #[inline]
    fn cold_mut(&mut self) -> &mut ColdCoreRequest {
        self.cold.get_or_insert_with(Box::default)
    }

    #[inline]
    pub(super) fn request_id_str(&self) -> &str {
        self.request_id.as_deref().unwrap_or("-")
    }

    #[inline]
    pub(super) fn set_request_id(&mut self, id: String) {
        self.request_id = Some(id.into_boxed_str());
    }

    pub(super) fn ensure_request_id(&mut self) -> &str {
        if self.request_id.is_none() {
            self.request_id = Some(uuid::Uuid::new_v4().to_string().into_boxed_str());
        }
        self.request_id.as_deref().unwrap_or("-")
    }

    #[inline]
    pub(super) fn set_client_ip_raw(&mut self, raw: String) {
        self.cold_mut().client_ip_raw = Some(raw);
    }

    #[inline]
    pub(super) fn client_ip_raw(&self) -> Option<&str> {
        self.cold
            .as_deref()
            .and_then(|c| c.client_ip_raw.as_deref())
    }

    #[inline]
    pub(super) fn set_original_path(&mut self, original_path: String) {
        self.cold_mut().original_path = Some(original_path);
    }

    #[inline]
    pub(super) fn original_path(&self) -> Option<&str> {
        self.cold
            .as_deref()
            .and_then(|c| c.original_path.as_deref())
    }

    #[inline]
    pub(super) fn client_ip_display(&self) -> ClientIpDisplay<'_> {
        ClientIpDisplay::new(self.client_ip_addr, self.client_ip_raw())
    }

    pub(super) fn client_ip_hash_bytes<'a>(&'a self, buf: &'a mut [u8; 16]) -> Option<&'a [u8]> {
        match self.client_ip_addr {
            Some(IpAddr::V4(v4)) => {
                buf[..4].copy_from_slice(&v4.octets());
                Some(&buf[..4])
            }
            Some(IpAddr::V6(v6)) => {
                *buf = v6.octets();
                Some(buf)
            }
            None => self.client_ip_raw().map(str::as_bytes),
        }
    }

    /// 构造当前请求的插件只读视图（基于核心元数据与已锚定路由）。
    #[inline]
    pub(super) fn build_view<'a>(
        &'a self,
        matched_entry: Option<&'a Arc<RouteEntry<CompiledRoute>>>,
    ) -> RequestCoreView<'a> {
        let route = matched_entry.map(|entry| entry.route.as_ref());
        RequestCoreView {
            route_id: route.map_or("unmatched", |route| route.id.as_ref()),
            plugin_names_header: matched_entry.and_then(|entry| {
                let pipeline = &entry.payload.plugins;
                if pipeline.is_empty() {
                    None
                } else {
                    Some(pipeline.plugin_names_header().as_ref())
                }
            }),
            request_start: self.request_start,
            upstream_start: self.upstream_start,
            upstream_status: self.upstream_status,
            target_instance: self.target_instance.as_deref(),
            request_id: self.request_id_str(),
            is_websocket: route.is_some_and(|route| route.target.is_ws()),
            original_path: self.original_path(),
            direct_client_ip: self.direct_client_ip,
            client_ip_addr: self.client_ip_addr,
            client_ip_raw: self.client_ip_raw(),
        }
    }
}
