//! 插件请求级私有运行状态（由核心 `ProxyCtx` 持有所有权）。

use std::any::Any;
use std::time::Duration;

use crate::context::extensions::ExtensionStore;

/// 上游请求头剥离指令（1 字节内联位标志，避免热路径装箱进 `ExtensionStore`）。
///
/// # 设计原理（Why）
/// 请求体解压与 JSON 转换插件不能在 `request_filter` 阶段直接移除下游 `Content-Length`，
/// 否则会破坏 Pingora 下游 `BodyReader` 的长度解析；将该固定协议指令以 1 字节位标志
/// 内联保存在 [`PluginState`] 中，既保留显式契约，又消除 `Box<dyn Any>` 堆分配与
/// `ExtensionStore` 线性扫描。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UpstreamHeaderDirectives(u8);

impl UpstreamHeaderDirectives {
    const STRIP_CONTENT_LENGTH: u8 = 1 << 0;
    const STRIP_CONTENT_ENCODING: u8 = 1 << 1;

    /// 标记发往上游前需要移除 `Content-Length`。
    #[inline]
    pub fn mark_strip_content_length(&mut self) {
        self.0 |= Self::STRIP_CONTENT_LENGTH;
    }

    /// 标记发往上游前需要移除 `Content-Encoding`。
    #[inline]
    pub fn mark_strip_content_encoding(&mut self) {
        self.0 |= Self::STRIP_CONTENT_ENCODING;
    }

    /// 发往上游前是否需要移除 `Content-Length`。
    #[inline]
    pub const fn strip_content_length(self) -> bool {
        (self.0 & Self::STRIP_CONTENT_LENGTH) != 0
    }

    /// 发往上游前是否需要移除 `Content-Encoding`。
    #[inline]
    pub const fn strip_content_encoding(self) -> bool {
        (self.0 & Self::STRIP_CONTENT_ENCODING) != 0
    }
}

/// 协议无关的结构化 RPC 状态记录（如 gRPC `grpc-status`/`grpc-message`），
/// 供核心访问日志只读消费，避免核心代理层反向依赖具体插件类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolStatusRecord {
    /// 协议状态码（如 gRPC 状态码 0..=16）
    pub code: u32,
    /// 可选状态描述文本
    pub message: Option<String>,
}

/// 单次请求的插件运行时私有状态。
///
/// # 设计原理（Why）
/// 与核心拥有的只读请求元数据分离后，本结构只承载插件框架自身需要跨钩子保存的状态：
/// 当前活跃插件槽位、按槽位隔离的插件私有状态、类型化跨插件扩展与少量通用协议标志。
/// 槽位状态采用安全装箱存储，移除历史 unsafe 内联对象与线程本地缓冲池，避免跨线程析构
/// 漂移与手写 `drop_in_place` 的维护风险；无状态插件的热路径仍保持 `Vec` 空容量零分配。
#[derive(Default)]
pub struct PluginState {
    /// 当前正在执行钩子的插件在流水线中的编译期槽位索引。
    active_slot: Option<usize>,
    /// 按插件实例槽位隔离的请求级私有状态。
    slot_states: Vec<Option<Box<dyn Any + Send + Sync>>>,
    /// 跨插件共享的请求级类型化扩展。
    extensions: ExtensionStore,
    /// 请求是否携带身份认证凭据。
    has_auth_credentials: bool,
    /// 请求是否携带非标准认证凭据或已剥离凭据（供响应缓存 Fail-Closed 判定）。
    custom_auth_credentials: bool,
    /// 发往上游前的请求头剥离指令（1 字节内联位标志）。
    upstream_headers: UpstreamHeaderDirectives,
    /// 插件请求头阶段声明的上游读超时上限（如 gRPC `grpc-timeout`）。
    upstream_read_timeout: Option<Duration>,
    /// 协议无关的结构化 RPC 状态记录（供访问日志消费，仅在相关协议响应时按需堆分配）。
    protocol_status: Option<Box<ProtocolStatusRecord>>,
}

impl PluginState {
    /// 创建已绑定活跃槽位的测试/初始化状态。
    #[cfg(test)]
    pub(crate) fn with_active_slot(slot: usize) -> Self {
        Self {
            active_slot: Some(slot),
            ..Self::default()
        }
    }

    /// 切换当前活跃的插件槽位索引。
    #[inline]
    pub(crate) fn set_active_slot(&mut self, slot: usize) {
        self.active_slot = Some(slot);
    }

    /// 清除活跃槽位索引，避免后续误用上一次钩子遗留的槽位。
    #[inline]
    pub fn clear_active_slot(&mut self) {
        self.active_slot = None;
    }

    /// 存入当前插件槽位对应的扩展状态；未设置活跃槽位时拒绝写入。
    pub(crate) fn set_state<T: Any + Send + Sync>(&mut self, state: T) -> bool {
        let Some(slot) = self.active_slot else {
            log::error!("插件状态写入失败: 当前未设置活跃插件槽位");
            return false;
        };
        if self.slot_states.len() <= slot {
            self.slot_states.resize_with(slot + 1, || None);
        }
        self.slot_states[slot] = Some(Box::new(state));
        true
    }

    /// 获取当前插件槽位扩展状态的不可变引用。
    #[inline]
    pub(crate) fn get_state<T: Any>(&self) -> Option<&T> {
        let slot = self.active_slot?;
        self.slot_states.get(slot)?.as_deref()?.downcast_ref::<T>()
    }

    /// 获取当前插件槽位扩展状态的可变引用。
    #[inline]
    pub(crate) fn get_state_mut<T: Any>(&mut self) -> Option<&mut T> {
        let slot = self.active_slot?;
        self.slot_states
            .get_mut(slot)?
            .as_mut()?
            .downcast_mut::<T>()
    }

    /// 取出并移除当前插件槽位的扩展状态。
    #[inline]
    pub(crate) fn take_state<T: Any>(&mut self) -> Option<T> {
        let slot = self.active_slot?;
        let entry = self.slot_states.get_mut(slot)?.take()?;
        entry.downcast::<T>().ok().map(|boxed| *boxed)
    }

    /// 写入或覆盖指定类型的请求级扩展。
    #[inline]
    pub fn set_extension<T: Any + Send + Sync>(&mut self, value: T) {
        self.extensions.set(value);
    }

    /// 读取指定类型的请求级扩展。
    #[inline]
    pub fn extension<T: Any>(&self) -> Option<&T> {
        self.extensions.get::<T>()
    }

    /// 读取指定类型的请求级扩展可变引用。
    #[inline]
    pub fn extension_mut<T: Any>(&mut self) -> Option<&mut T> {
        self.extensions.get_mut::<T>()
    }

    /// 若扩展不存在则初始化后返回可变引用。
    #[inline]
    pub fn extension_or_insert_with<T: Any + Send + Sync>(
        &mut self,
        init: impl FnOnce() -> T,
    ) -> &mut T {
        self.extensions.get_or_insert_with(init)
    }

    /// 取出并移除指定类型的请求级扩展。
    #[inline]
    pub fn take_extension<T: Any>(&mut self) -> Option<T> {
        self.extensions.take::<T>()
    }

    /// 记录请求是否携带身份认证凭据。
    #[inline]
    pub fn set_has_auth_credentials(&mut self, has_auth_credentials: bool) {
        self.has_auth_credentials = has_auth_credentials;
    }

    /// 返回当前请求是否携带身份认证凭据。
    #[inline]
    pub fn has_auth_credentials(&self) -> bool {
        self.has_auth_credentials
    }

    /// 标记当前请求携带非标准认证凭据或已剥离凭据。
    ///
    /// # 设计原理（Why）
    /// 热路径只需要一个布尔标志，使用内联字段而非 `ExtensionStore` 的 `Box<dyn Any>` 与
    /// `Vec` 扩容，避免每个携带认证头的请求额外产生一次扩展表堆分配。
    #[inline]
    pub(crate) fn set_custom_auth_credentials(&mut self) {
        self.custom_auth_credentials = true;
    }

    /// 当前请求是否携带非标准认证凭据或已剥离凭据。
    #[inline]
    pub fn has_custom_auth_credentials(&self) -> bool {
        self.custom_auth_credentials
    }

    /// 记录插件声明的上游读超时上限。
    #[inline]
    pub(crate) fn set_upstream_read_timeout(&mut self, timeout: Duration) {
        self.upstream_read_timeout = Some(timeout);
    }

    /// 返回插件声明的上游读超时上限。
    #[inline]
    pub fn upstream_read_timeout(&self) -> Option<Duration> {
        self.upstream_read_timeout
    }

    /// 返回上游请求头剥离指令快照。
    #[inline]
    pub fn upstream_header_directives(&self) -> UpstreamHeaderDirectives {
        self.upstream_headers
    }

    /// 返回上游请求头剥离指令可变引用。
    #[inline]
    pub fn upstream_header_directives_mut(&mut self) -> &mut UpstreamHeaderDirectives {
        &mut self.upstream_headers
    }

    /// 记录协议无关的结构化 RPC 状态，供核心访问日志只读消费。
    #[inline]
    pub fn set_protocol_status(&mut self, code: u32, message: Option<String>) {
        self.protocol_status = Some(Box::new(ProtocolStatusRecord { code, message }));
    }

    /// 读取协议无关的结构化 RPC 状态。
    #[inline]
    pub fn protocol_status(&self) -> Option<&ProtocolStatusRecord> {
        self.protocol_status.as_deref()
    }
}
