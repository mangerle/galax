//! 内置插件运行期注册描述符。
//!
//! 展示元数据与配置校验的单一事实源位于 `galax-plugin-schema`；本模块仅收集各插件通过
//! [`crate::register_plugin!`] 在编译期提交的 [`PluginDescriptor`]（运行期创建器），
//! 不再保存第二份元数据副本。

use crate::traits::PluginCreator;

pub use galax_plugin_schema::PluginMeta;

/// 内置插件运行期创建器注册描述符。
pub struct PluginDescriptor {
    pub creator: &'static dyn PluginCreator,
}

inventory::collect!(PluginDescriptor);

/// 返回系统内置全部插件元数据切片（直接复用 `galax-plugin-schema` 的元数据注册表）。
pub fn all_plugin_metas() -> &'static [PluginMeta] {
    galax_plugin_schema::all_plugin_metas()
}

#[cfg(test)]
mod tests {
    #[test]
    fn runtime_creator_names_match_schema_registry() {
        let mut runtime_names: Vec<&str> = inventory::iter::<crate::PluginDescriptor>()
            .map(|descriptor| descriptor.creator.plugin_name())
            .collect();
        runtime_names.sort_unstable();
        let mut unique_names = runtime_names.clone();
        unique_names.dedup();
        assert_eq!(
            unique_names.len(),
            runtime_names.len(),
            "运行期插件创建器名称不得重复注册"
        );

        let mut schema_names: Vec<&str> = galax_plugin_schema::all_plugin_metas()
            .iter()
            .map(|meta| meta.name)
            .collect();
        schema_names.sort_unstable();
        assert_eq!(
            runtime_names, schema_names,
            "插件运行期创建器必须与 galax-plugin-schema 注册元数据一一对应"
        );
    }
}
