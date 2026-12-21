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

/// 未设置活跃插件槽位时的哨兵值（与 3 个单字节标志对齐，将 `PluginState` 压至 16 字节）。
const NO_ACTIVE_SLOT: u32 = u32::MAX;

/// 单次请求的插件冷路径状态（仅在有状态插件写入槽位/扩展、设置读超时或记录 RPC 状态时按需堆分配）。
#[derive(Default)]
struct PluginColdState {
    /// 按插件实例槽位隔离的请求级私有状态。
    slot_states: Vec<Option<Box<dyn Any + Send + Sync>>>,
    /// 跨插件共享的请求级类型化扩展。
    extensions: ExtensionStore,
    /// 插件请求头阶段声明的上游读超时上限（如 gRPC `grpc-timeout`）。
    upstream_read_timeout: Option<Duration>,
    /// 协议无关的结构化 RPC 状态记录（供访问日志消费）。
    protocol_status: Option<ProtocolStatusRecord>,
}

/// 单次请求的插件运行时私有状态（16 字节热路径紧凑布局）。
///
/// # 设计原理（Why）
/// 与核心拥有的只读请求元数据分离后，热路径仅内联活跃槽位索引与 3 字节协议/认证位标志，
/// 将 `slot_states`、`extensions`、`upstream_read_timeout`、`protocol_status` 统一收入
/// 单一冷盒 `Option<Box<PluginColdState>>`：
/// - 无插件或纯无状态插件请求热路径零堆分配，且每请求 `ProxyCtx` 栈占用直降 80 字节；
/// - 槽位状态继续采用安全装箱存储，杜绝 unsafe 内联对象跨线程析构风险。
pub struct PluginState {
    /// 当前正在执行钩子的插件在流水线中的编译期槽位索引（`NO_ACTIVE_SLOT` 表示未设置）。
    active_slot: u32,
    /// 请求是否携带身份认证凭据。
    has_auth_credentials: bool,
    /// 请求是否携带非标准认证凭据或已剥离凭据（供响应缓存 Fail-Closed 判定）。
    custom_auth_credentials: bool,
    /// 发往上游前的请求头剥离指令（1 字节内联位标志）。
    upstream_headers: UpstreamHeaderDirectives,
    /// 按需堆分配的插件冷态容器。
    cold: Option<Box<PluginColdState>>,
}

impl Default for PluginState {
    #[inline]
    fn default() -> Self {
        Self {
            active_slot: NO_ACTIVE_SLOT,
            has_auth_credentials: false,
            custom_auth_credentials: false,
            upstream_headers: UpstreamHeaderDirectives::default(),
            cold: None,
        }
    }
}

impl PluginState {
    /// 创建已绑定活跃槽位的测试/初始化状态。
    #[cfg(test)]
    pub(crate) fn with_active_slot(slot: usize) -> Self {
        let mut state = Self::default();
        state.set_active_slot(slot);
        state
    }

    #[inline]
    fn active_slot_index(&self) -> Option<usize> {
        (self.active_slot != NO_ACTIVE_SLOT).then_some(self.active_slot as usize)
    }

    #[inline]
    fn cold_mut(&mut self) -> &mut PluginColdState {
        self.cold.get_or_insert_with(Default::default)
    }

    /// 切换当前活跃的插件槽位索引。
    #[inline]
    pub(crate) fn set_active_slot(&mut self, slot: usize) {
        self.active_slot = u32::try_from(slot).unwrap_or(NO_ACTIVE_SLOT);
    }

    /// 清除活跃槽位索引，避免后续误用上一次钩子遗留的槽位。
    #[inline]
    pub fn clear_active_slot(&mut self) {
        self.active_slot = NO_ACTIVE_SLOT;
    }

    /// 存入当前插件槽位对应的扩展状态；未设置活跃槽位时拒绝写入。
    pub(crate) fn set_state<T: Any + Send + Sync>(&mut self, state: T) -> bool {
        let Some(slot) = self.active_slot_index() else {
            log::error!("插件状态写入失败: 当前未设置活跃插件槽位");
            return false;
        };
        let slot_states = &mut self.cold_mut().slot_states;
        if slot_states.len() <= slot {
            slot_states.resize_with(slot + 1, || None);
        }
        slot_states[slot] = Some(Box::new(state));
        true
    }

    /// 获取当前插件槽位扩展状态的不可变引用。
    #[inline]
    pub(crate) fn get_state<T: Any>(&self) -> Option<&T> {
        let slot = self.active_slot_index()?;
        self.cold
            .as_deref()?
            .slot_states
            .get(slot)?
            .as_deref()?
            .downcast_ref::<T>()
    }

    /// 获取当前插件槽位扩展状态的可变引用。
    #[inline]
    pub(crate) fn get_state_mut<T: Any>(&mut self) -> Option<&mut T> {
        let slot = self.active_slot_index()?;
        self.cold
            .as_deref_mut()?
            .slot_states
            .get_mut(slot)?
            .as_mut()?
            .downcast_mut::<T>()
    }

    /// 取出并移除当前插件槽位的扩展状态。
    ///
    /// 先校验动态类型 `is::<T>()` 再执行 `take()`，避免类型不匹配时静默销毁槽位中的既有状态。
    #[inline]
    pub(crate) fn take_state<T: Any>(&mut self) -> Option<T> {
        let slot = self.active_slot_index()?;
        let slot_entry = self.cold.as_deref_mut()?.slot_states.get_mut(slot)?;
        if !slot_entry.as_deref()?.is::<T>() {
            return None;
        }
        let entry = slot_entry.take()?;
        entry.downcast::<T>().ok().map(|boxed| *boxed)
    }

    /// 写入或覆盖指定类型的请求级扩展。
    #[inline]
    pub fn set_extension<T: Any + Send + Sync>(&mut self, value: T) {
        self.cold_mut().extensions.set(value);
    }

    /// 读取指定类型的请求级扩展。
    #[inline]
    pub fn extension<T: Any>(&self) -> Option<&T> {
        self.cold.as_deref()?.extensions.get::<T>()
    }

    /// 读取指定类型的请求级扩展可变引用。
    #[inline]
    pub fn extension_mut<T: Any>(&mut self) -> Option<&mut T> {
        self.cold.as_deref_mut()?.extensions.get_mut::<T>()
    }

    /// 若扩展不存在则初始化后返回可变引用。
    #[inline]
    pub fn extension_or_insert_with<T: Any + Send + Sync>(
        &mut self,
        init: impl FnOnce() -> T,
    ) -> &mut T {
        self.cold_mut().extensions.get_or_insert_with(init)
    }

    /// 取出并移除指定类型的请求级扩展。
    #[inline]
    pub fn take_extension<T: Any>(&mut self) -> Option<T> {
        self.cold.as_deref_mut()?.extensions.take::<T>()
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
        self.cold_mut().upstream_read_timeout = Some(timeout);
    }

    /// 返回插件声明的上游读超时上限。
    #[inline]
    pub fn upstream_read_timeout(&self) -> Option<Duration> {
        self.cold.as_deref()?.upstream_read_timeout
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
        self.cold_mut().protocol_status = Some(ProtocolStatusRecord { code, message });
    }

    /// 读取协议无关的结构化 RPC 状态。
    #[inline]
    pub fn protocol_status(&self) -> Option<&ProtocolStatusRecord> {
        self.cold.as_deref()?.protocol_status.as_ref()
    }
}
