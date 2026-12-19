//! 插件流水线布局骨架与按生命周期分桶的编译期流水线。

use std::sync::Arc;

use crate::traits::phase::{PluginPhase, PluginPhases};
use crate::traits::plugin::GatewayPlugin;

/// 可跨路由复用的插件流水线布局骨架。
///
/// # 设计原理（Why）
/// 同一组插件定义在各路由上持有各自独立的插件实例（保证限流/熔断等运行状态按路由隔离），
/// 但各阶段的分桶顺序、槽位索引、插件名摘要与原始路径能力完全由插件配置决定。将这部分
/// 布局拆为可共享骨架后，路由编译期只需按唯一配置组合编译一次布局，其余路由仅分配有序
/// 插件实例数组并复用共享布局，避免每条路由重复分配 8 个阶段切片与名称字符串。
#[derive(Debug)]
pub struct PluginPipelineLayout {
    plugin_names_header: Arc<str>,
    request_filters: Arc<[u32]>,
    upstream_peer_filters: Arc<[u32]>,
    request_body_filters: Arc<[u32]>,
    response_filters: Arc<[u32]>,
    local_response_filters: Arc<[u32]>,
    response_body_filters: Arc<[u32]>,
    on_proxy_error_filters: Arc<[u32]>,
    logging_filters: Arc<[u32]>,
    needs_original_path: bool,
}

impl PluginPipelineLayout {
    /// 根据已排序的插件实例编译各阶段槽位布局（为每个插件分配唯一 `slot`）。
    pub fn compile(plugins: &[Arc<dyn GatewayPlugin>]) -> Self {
        let forward_by = |phase: PluginPhases| -> Arc<[u32]> {
            plugins
                .iter()
                .enumerate()
                .filter(|(_, p)| p.phases().contains(phase))
                .map(|(slot, _)| slot as u32)
                .collect::<Vec<_>>()
                .into()
        };
        let reverse_by = |phase: PluginPhases| -> Arc<[u32]> {
            plugins
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, p)| p.phases().contains(phase))
                .map(|(slot, _)| slot as u32)
                .collect::<Vec<_>>()
                .into()
        };
        let local_response_filters: Arc<[u32]> = plugins
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, p)| {
                p.phases().contains(PluginPhases::RESPONSE_FILTER)
                    && p.supports_local_response_filter()
            })
            .map(|(slot, _)| slot as u32)
            .collect::<Vec<_>>()
            .into();
        let needs_original_path = plugins.iter().any(|p| p.needs_original_path());
        let plugin_names_header: Arc<str> = plugins
            .iter()
            .map(|p| p.name())
            .collect::<Vec<_>>()
            .join(", ")
            .into();
        Self {
            plugin_names_header,
            request_filters: forward_by(PluginPhases::REQUEST_FILTER),
            upstream_peer_filters: forward_by(PluginPhases::UPSTREAM_PEER_FILTER),
            request_body_filters: forward_by(PluginPhases::REQUEST_BODY_FILTER),
            response_filters: reverse_by(PluginPhases::RESPONSE_FILTER),
            local_response_filters,
            response_body_filters: reverse_by(PluginPhases::RESPONSE_BODY_FILTER),
            on_proxy_error_filters: reverse_by(PluginPhases::ON_PROXY_ERROR),
            logging_filters: reverse_by(PluginPhases::LOGGING),
            needs_original_path,
        }
    }

    /// 返回指定阶段的有序槽位索引切片。
    #[inline]
    fn slots_for(&self, phase: PluginPhase) -> &[u32] {
        match phase {
            PluginPhase::RequestFilter => &self.request_filters,
            PluginPhase::UpstreamPeerFilter => &self.upstream_peer_filters,
            PluginPhase::RequestBodyFilter => &self.request_body_filters,
            PluginPhase::ResponseFilter => &self.response_filters,
            PluginPhase::ResponseBodyFilter => &self.response_body_filters,
            PluginPhase::OnProxyError => &self.on_proxy_error_filters,
            PluginPhase::Logging => &self.logging_filters,
        }
    }

    /// 预编译的逗号分隔插件名列表（零分配供调试插件使用）。
    #[inline]
    pub fn plugin_names_header(&self) -> &Arc<str> {
        &self.plugin_names_header
    }

    /// 布局是否包含声明 [`GatewayPlugin::needs_original_path`] 的插件。
    #[inline]
    pub fn needs_original_path(&self) -> bool {
        self.needs_original_path
    }
}

/// 按生命周期阶段预分桶的只读插件执行流水线。
///
/// 请求侧阶段按 `order` 升序（正序）执行，响应/错误/日志阶段按 `order` 降序（洋葱模型退栈）执行，
/// 且每个插件绑定独立 `slot` 索引，实现 O(1) 隔离扩展状态访问。阶段分桶顺序与元信息由
/// 可共享的 [`PluginPipelineLayout`] 承载，流水线本体仅持有本路由独立的插件实例数组。
#[derive(Clone)]
pub struct CompiledPluginPipeline {
    plugins: Arc<[Arc<dyn GatewayPlugin>]>,
    layout: Arc<PluginPipelineLayout>,
}

impl CompiledPluginPipeline {
    /// 根据已排序的插件列表编译完整流水线（布局独立编译）。
    pub fn from_plugins(plugins: Vec<Arc<dyn GatewayPlugin>>) -> Self {
        let layout = Arc::new(PluginPipelineLayout::compile(&plugins));
        Self::from_layout(plugins, layout)
    }

    /// 复用已编译布局骨架构造流水线，仅分配本路由独立的插件实例数组。
    pub fn from_layout(
        plugins: Vec<Arc<dyn GatewayPlugin>>,
        layout: Arc<PluginPipelineLayout>,
    ) -> Self {
        Self {
            plugins: plugins.into(),
            layout,
        }
    }

    /// 返回指定阶段按执行顺序排列的 `(槽位索引, 插件)` 迭代器。
    #[inline]
    pub fn phase_plugins(
        &self,
        phase: PluginPhase,
    ) -> impl Iterator<Item = (usize, &Arc<dyn GatewayPlugin>)> + '_ {
        self.layout
            .slots_for(phase)
            .iter()
            .filter_map(move |&slot| {
                let slot = slot as usize;
                self.plugins.get(slot).map(|plugin| (slot, plugin))
            })
    }

    /// 返回可安全作用于本地静态资源响应的 `response_filter` 插件迭代器（按响应退栈降序）。
    #[inline]
    pub fn local_response_plugins(
        &self,
    ) -> impl Iterator<Item = (usize, &Arc<dyn GatewayPlugin>)> + '_ {
        self.layout
            .local_response_filters
            .iter()
            .filter_map(move |&slot| {
                let slot = slot as usize;
                self.plugins.get(slot).map(|plugin| (slot, plugin))
            })
    }

    /// 按阶段内序号返回对应插件（越界时返回 `None`）。
    #[inline]
    pub fn phase_plugin(
        &self,
        phase: PluginPhase,
        index: usize,
    ) -> Option<&Arc<dyn GatewayPlugin>> {
        let slot = *self.layout.slots_for(phase).get(index)? as usize;
        self.plugins.get(slot)
    }

    /// 判断当前流水线是否包含任意 `upstream_peer_filter` 插件。
    #[inline]
    pub fn has_upstream_peer_filters(&self) -> bool {
        !self
            .layout
            .slots_for(PluginPhase::UpstreamPeerFilter)
            .is_empty()
    }

    /// 预编译的逗号分隔插件名列表。
    #[inline]
    pub fn plugin_names_header(&self) -> &Arc<str> {
        self.layout.plugin_names_header()
    }

    /// 当前流水线是否包含声明 [`GatewayPlugin::needs_original_path`] 的插件。
    #[inline]
    pub fn needs_original_path(&self) -> bool {
        self.layout.needs_original_path()
    }

    /// 流水线是否未包含任何插件。
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    /// 流水线包含的插件总数。
    #[inline]
    pub fn len(&self) -> usize {
        self.plugins.len()
    }

    /// 返回按执行顺序排列的完整插件实例切片（供调试与测试内省使用）。
    #[inline]
    pub fn plugins(&self) -> &[Arc<dyn GatewayPlugin>] {
        &self.plugins
    }
}
