use serde::{Deserialize, Serialize};

/// 服务级配置模型。
///
/// 对应动态配置 YAML `services` 字段中以服务名为键的单个对象,
/// 键值即为该服务在服务发现中的注册名。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceConfig {
    /// 负载均衡策略名称，例如 `round_robin` / `random` / `weighted_random`
    /// / `ip_hash` / `rendezvous_hash`。
    ///
    /// 未指定时回落到 `round_robin`。变更后由
    /// [`LoadBalancerRegistry::apply_policies`](../../galax_lb/registry/struct.LoadBalancerRegistry.html#method.apply_policies)
    /// 驱逐旧实例，实现即时生效。
    #[serde(default = "default_lb_policy")]
    pub lb_policy: String,
}

fn default_lb_policy() -> String {
    "round_robin".to_string()
}
