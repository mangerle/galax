//! 启动配置按类型域拆分的语义校验实现。

mod console;
mod dynamic_config;
mod gateway;

/// 节点内部接口与心跳共享令牌的最小长度。
pub(crate) const MIN_NODE_TOKEN_LEN: usize = 16;
