//! Kubernetes Gateway API 声明式配置控制器（`GatewayClass` / `Gateway` / `HTTPRoute` / `GRPCRoute` / `TLSRoute`）。

mod compiler;
mod compiler_filters;
mod compiler_matching;
mod lease;
mod model;
mod reference_grant;
mod status;
mod store;
#[cfg(test)]
mod tests;
mod tls_compile;
mod watch;

use std::sync::Arc;

use galax_config::{
    CachedConfigStore, ConfigRuntime, ConfigStoreResult, DynamicConfigSpec, PollPolicy,
};

pub use store::{KubernetesGatewayParams, KubernetesGatewayStore};
pub use watch::KubernetesWatchSource;

/// 统一动态配置仓库构建入口：对 [`DynamicConfigSpec::Kubernetes`] 装配 K8s Gateway API
/// 控制器与流式 Watch 变更源，其余配置后端委托 [`DynamicConfigSpec::build`]。
pub async fn build_config_runtime(
    spec: &DynamicConfigSpec,
) -> ConfigStoreResult<Arc<dyn ConfigRuntime>> {
    match spec {
        DynamicConfigSpec::Kubernetes {
            namespace,
            gateway_class_name,
            gateway_name,
            api_server,
            bearer_token,
            ca_cert_path,
            insecure_skip_tls_verify,
            auto_register_discovery,
            poll,
        } => {
            log::info!(
                "正在初始化 Kubernetes Gateway API 动态配置 [namespace={:?}, class={}, gateway={:?}, auto_discovery={}, poll={:?}]",
                namespace,
                gateway_class_name,
                gateway_name,
                auto_register_discovery,
                poll
            );
            let backend = Arc::new(
                KubernetesGatewayStore::new(KubernetesGatewayParams {
                    namespace: namespace.clone(),
                    gateway_class_name: gateway_class_name.clone(),
                    gateway_name: gateway_name.clone(),
                    api_server: api_server.clone(),
                    bearer_token: bearer_token.clone(),
                    ca_cert_path: ca_cert_path.clone(),
                    insecure_skip_tls_verify: *insecure_skip_tls_verify,
                    auto_register_discovery: *auto_register_discovery,
                })
                .await?,
            );
            let poll_policy = PollPolicy::from(poll);
            let source = Arc::new(KubernetesWatchSource::new(
                Arc::clone(&backend),
                poll_policy.interval,
            ));
            let store = CachedConfigStore::new(backend, source).await?;
            Ok(store)
        }
        other => other.build().await,
    }
}
