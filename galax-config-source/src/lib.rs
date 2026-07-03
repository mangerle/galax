//! galax-config-source 动态配置源抽象层。
//!
//! 该 crate 定义了动态配置的核心 trait [`ConfigSource`] 与共享数据模型
//! [`DynamicConfig`]，并给出基于本地文件系统的第一份具体实现 [`FileConfigSource`]。
//! 网关运行时（数据面）与未来的管理端（控制面）都应通过此处的抽象访问动态配置，
//! 从而屏蔽不同后端（文件 / Nacos / etcd 等）的差异。
//!
//! ## 命名说明
//!
//! 数据类型命名为 [`DynamicConfig`] 而非 `DynamicSnapshot`——本类型表达的是
//! 「要应用的配置内容」,而非「某一时刻系统状态的副本」。命名刻意区别于
//! snapshot,以免与监控系统中的「状态快照」概念混淆。

pub mod traits;
pub mod config;
pub mod models;
pub mod source;

pub use traits::ConfigSource;
pub use config::DynamicConfig;
pub use models::ServiceConfig;
pub use source::file::FileConfigSource;
pub use source::nacos::NacosConfigSource;
