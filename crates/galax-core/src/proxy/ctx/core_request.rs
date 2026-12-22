//! 网关核心引擎拥有的请求热路径元数据。

use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Instant;

use galax_model::ServiceInstance;
use galax_plugin::{ClientIpDisplay, RequestCoreView, RequestIdView};
use galax_router::RouteEntry;
use uuid::Uuid;

use super::ColdCtx;
use crate::engine::CompiledRoute;

/// 请求 ID 栈上紧凑表示：自动生成 UUID 时直接栈上存储 16 字节 `Uuid`，
/// 访问日志与错误日志格式化时零堆分配；仅在客户端显式传入 `X-Request-Id` 时使用 `Box<str>`。
#[derive(Default)]
enum RequestId {
    #[default]
    None,
    Generated(Uuid),
    External(Box<str>),
}

/// 请求 ID 零堆分配格式化视图。
#[derive(Clone, Copy)]
pub(crate) struct RequestIdDisplay<'a>(&'a RequestId);

impl fmt::Display for RequestIdDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            RequestId::None => f.write_str("-"),
            RequestId::Generated(id) => write!(f, "{id}"),
            RequestId::External(id) => f.write_str(id),
        }
    }
}

/// 网关核心引擎拥有的请求热路径元数据。
///
/// # 设计原理（Why）
/// 路由 ID、插件名摘要与 WebSocket 标记直接从锚定的 `matched_entry` 派生，不每请求克隆
/// `Arc<str>` 写入上下文；时间戳、上游状态码、目标实例与客户端 IP 由核心独占更新，
/// 插件只能通过 [`RequestCoreView`] 只读读取，彻底消除核心元数据寄存于插件上下文导致的
/// 所有权倒置。低频字符串（原始路径、非标准 XFF IP）统一收敛进 [`ColdCtx`]，消除双重冷盒堆分配。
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
    /// 全局唯一请求 ID（访问日志启用时惰性生成栈上 `Uuid`，零堆分配）
    request_id: RequestId,
}

impl CoreRequest {
    #[inline]
    pub(super) fn request_id_display(&self) -> RequestIdDisplay<'_> {
        RequestIdDisplay(&self.request_id)
    }

    #[inline]
    pub(super) fn request_id_view(&self) -> RequestIdView<'_> {
        match &self.request_id {
            RequestId::None => RequestIdView::None,
            RequestId::Generated(id) => RequestIdView::Generated(*id),
            RequestId::External(id) => RequestIdView::External(id.as_ref()),
        }
    }

    #[inline]
    pub(super) fn set_request_id(&mut self, id: &str) {
        self.request_id = RequestId::External(Box::<str>::from(id));
    }

    #[inline]
    pub(super) fn ensure_request_id(&mut self) -> RequestIdDisplay<'_> {
        if matches!(self.request_id, RequestId::None) {
            self.request_id = RequestId::Generated(Uuid::new_v4());
        }
        RequestIdDisplay(&self.request_id)
    }

    #[inline]
    pub(super) fn client_ip_display<'a>(&self, cold: Option<&'a ColdCtx>) -> ClientIpDisplay<'a> {
        let raw = cold.and_then(|c| c.client_ip_raw.as_deref());
        ClientIpDisplay::new(self.client_ip_addr, raw)
    }

    pub(super) fn client_ip_hash_bytes<'a>(
        &'a self,
        cold: Option<&'a ColdCtx>,
        buf: &'a mut [u8; 16],
    ) -> Option<&'a [u8]> {
        match self.client_ip_addr {
            Some(IpAddr::V4(v4)) => {
                buf[..4].copy_from_slice(&v4.octets());
                Some(&buf[..4])
            }
            Some(IpAddr::V6(v6)) => {
                *buf = v6.octets();
                Some(buf)
            }
            None => cold
                .and_then(|c| c.client_ip_raw.as_deref())
                .map(str::as_bytes),
        }
    }

    /// 构造当前请求的插件只读视图（基于核心元数据、冷路径扩展与已锚定路由）。
    #[inline]
    pub(super) fn build_view<'a>(
        &'a self,
        matched_entry: Option<&'a Arc<RouteEntry<CompiledRoute>>>,
        cold: Option<&'a ColdCtx>,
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
            request_id: self.request_id_view(),
            is_websocket: route.is_some_and(|route| route.target.is_ws()),
            original_path: cold.and_then(|c| c.original_path.as_deref()),
            direct_client_ip: self.direct_client_ip,
            client_ip_addr: self.client_ip_addr,
            client_ip_raw: cold.and_then(|c| c.client_ip_raw.as_deref()),
            client_cert: cold.and_then(|c| c.client_cert.as_ref()),
        }
    }
}
