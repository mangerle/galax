//! 内置插件元数据与注册描述符单一事实来源。
//!
//! 各插件通过 [`crate::register_plugin!`] 宏在编译期向 `inventory` 统一提交
//! [`PluginDescriptor`]，同时注册创建器与展示元数据，彻底消除清单双源维护与漂移。

use std::sync::OnceLock;

use crate::traits::PluginCreator;

/// 内置插件静态描述元数据。
#[derive(Debug, Clone, Copy)]
pub struct PluginMeta {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub category: &'static str,
}

/// 统一插件注册描述符（单一事实源：展示元数据 + 创建器）。
pub struct PluginDescriptor {
    pub meta: PluginMeta,
    pub creator: &'static dyn PluginCreator,
}

inventory::collect!(PluginDescriptor);

/// 返回系统内置全部插件元数据切片（由 `inventory` 在首次访问时收集并按名称排序）。
pub fn all_plugin_metas() -> &'static [PluginMeta] {
    static METAS: OnceLock<Vec<PluginMeta>> = OnceLock::new();
    METAS.get_or_init(|| {
        let mut metas: Vec<PluginMeta> = inventory::iter::<PluginDescriptor>()
            .map(|d| d.meta)
            .collect();
        metas.sort_by_key(|m| m.name);
        metas
    })
}
