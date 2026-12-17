//! 静态资源站点运行期编译与不可变视图。
//!
//! # 设计原理（Why）
//! 在路由代际编译阶段将 [`galax_model::StaticSiteConfig`] 一次性编译为不可变
//! [`StaticSiteRuntime`]：完成 root 目录 canonicalize 与安全校验、响应头预解析，使数据面
//! 热路径不再做配置解析或每次请求重复解析响应头值。编译失败（目录不存在、非目录、响应头
//! 非法等）会阻止本次配置提交并保留旧代际，遵循 Fail-Closed 热更新语义；错误以强类型
//! 携带站点 ID、root 与失败分类，供发布状态契约向控制台/运维暴露结构化失败原因。
//!
//! 模块按职责拆分为编译错误定义（error）、代际编译与校验（compile）、运行期视图（runtime）。

mod compile;
mod error;
mod runtime;

#[cfg(test)]
mod tests;

pub(crate) use compile::compile_static_sites;
pub(crate) use error::{StaticSiteBatchError, StaticSiteCompileError};
pub(crate) use runtime::StaticSiteRuntime;
