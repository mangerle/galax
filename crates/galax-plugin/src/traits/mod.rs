//! 插件执行契约：生命周期阶段、动作类型、插件特质与流水线编译。
//!
//! 按职责拆分为 [`phase`]（阶段与错误策略）、[`action`]（钩子返回值与动作）、
//! [`plugin`]（插件特质与创建器/注册宏）与 [`pipeline`]（布局骨架与编译期流水线）四个子模块，
//! 对外统一由本模块重导出，保持原有引用路径不变。

pub mod action;
pub mod phase;
pub mod pipeline;
pub mod plugin;

pub use action::{
    BoxHookFuture, HookOutput, PluginAction, ResponseBodyAction, ShortCircuitHeader,
    ShortCircuitHeaders,
};
pub use phase::{PluginErrorPolicy, PluginPhase, PluginPhases};
pub use pipeline::{CompiledPluginPipeline, PluginPipelineLayout};
pub use plugin::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginCreator, parse_plugin_config,
};

pub use crate::peer_candidates::{PeerCandidateIter, PeerCandidateSelection, PeerCandidates};
pub use crate::plugin_error::{PluginError, PluginResult};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PluginCtx, PluginState, RequestCoreView};
    use std::sync::Arc;

    struct OrderedTestPlugin(&'static str);

    impl GatewayPlugin for OrderedTestPlugin {
        fn name(&self) -> &'static str {
            self.0
        }

        fn phases(&self) -> PluginPhases {
            PluginPhases::REQUEST_FILTER | PluginPhases::RESPONSE_FILTER | PluginPhases::LOGGING
        }
    }

    struct OriginalPathTestPlugin;

    impl GatewayPlugin for OriginalPathTestPlugin {
        fn name(&self) -> &'static str {
            "OriginalPath"
        }

        fn needs_original_path(&self) -> bool {
            true
        }
    }

    #[test]
    fn test_plugin_error_policy_defaults_follow_phase_boundaries() {
        assert_eq!(
            PluginPhase::RequestFilter.default_error_policy(),
            PluginErrorPolicy::FailClosed
        );
        assert_eq!(
            PluginPhase::RequestBodyFilter.default_error_policy(),
            PluginErrorPolicy::FailClosed
        );
        assert_eq!(
            PluginPhase::UpstreamPeerFilter.default_error_policy(),
            PluginErrorPolicy::FailClosed
        );
        assert_eq!(
            PluginPhase::ResponseFilter.default_error_policy(),
            PluginErrorPolicy::FailClosed
        );
        assert_eq!(
            PluginPhase::ResponseBodyFilter.default_error_policy(),
            PluginErrorPolicy::FailOpen
        );
        assert_eq!(
            PluginPhase::OnProxyError.default_error_policy(),
            PluginErrorPolicy::FailOpen
        );
        assert_eq!(
            PluginPhase::Logging.default_error_policy(),
            PluginErrorPolicy::FailOpen
        );
    }

    struct DeclaredButUnimplementedPlugin;

    impl GatewayPlugin for DeclaredButUnimplementedPlugin {
        fn name(&self) -> &'static str {
            "DeclaredButUnimplemented"
        }

        fn phases(&self) -> PluginPhases {
            PluginPhases::REQUEST_FILTER
        }
    }

    #[test]
    fn test_phase_bits_are_unique_and_cover_all_mask() {
        let mut combined = PluginPhases::EMPTY;
        for phase in PluginPhase::ALL {
            let bit = phase.bit();
            assert!(!combined.contains(bit), "阶段位必须互不重复: {phase:?}");
            assert!(bit.contains_phase(phase));
            combined = combined.union(bit);
        }
        assert_eq!(combined, PluginPhases::ALL, "阶段位并集必须覆盖 ALL");
    }

    #[test]
    #[should_panic(expected = "未覆写对应钩子")]
    fn test_default_hook_rejects_declared_but_unimplemented_phase() {
        let plugin = DeclaredButUnimplementedPlugin;
        let mut session = crate::impls::test_support::mock_empty_session();
        let mut state = PluginState::with_active_slot(0);
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut state);
        let _ = plugin.request_filter(&mut session, &mut ctx);
    }

    #[test]
    fn test_compiled_pipeline_onion_order_and_slots() {
        let plugins: Vec<Arc<dyn GatewayPlugin>> = vec![
            Arc::new(OrderedTestPlugin("p0")),
            Arc::new(OrderedTestPlugin("p1")),
            Arc::new(OrderedTestPlugin("p2")),
        ];
        let pipeline = CompiledPluginPipeline::from_plugins(plugins);

        let req_names: Vec<(&str, usize)> = pipeline
            .phase_plugins(PluginPhase::RequestFilter)
            .map(|(slot, plugin)| (plugin.name(), slot))
            .collect();
        assert_eq!(req_names, vec![("p0", 0), ("p1", 1), ("p2", 2)]);

        let resp_names: Vec<(&str, usize)> = pipeline
            .phase_plugins(PluginPhase::ResponseFilter)
            .map(|(slot, plugin)| (plugin.name(), slot))
            .collect();
        assert_eq!(resp_names, vec![("p2", 2), ("p1", 1), ("p0", 0)]);

        let log_names: Vec<(&str, usize)> = pipeline
            .phase_plugins(PluginPhase::Logging)
            .map(|(slot, plugin)| (plugin.name(), slot))
            .collect();
        assert_eq!(log_names, vec![("p2", 2), ("p1", 1), ("p0", 0)]);
        assert!(
            !pipeline.needs_original_path(),
            "未声明原始路径能力的插件不得触发原始路径快照"
        );
    }

    #[test]
    fn test_compiled_pipeline_reads_original_path_capability() {
        let plugins: Vec<Arc<dyn GatewayPlugin>> = vec![
            Arc::new(OrderedTestPlugin("p0")),
            Arc::new(OriginalPathTestPlugin),
        ];
        let pipeline = CompiledPluginPipeline::from_plugins(plugins);
        assert!(
            pipeline.needs_original_path(),
            "流水线应汇总插件声明的原始路径能力"
        );
    }
}
