//! 协议合成路由生成器：将 gRPC 自动转码绑定与 MCP 入口展开为标准 [`RouteDefinition`]。
//!
//! # 设计原理（Why）
//! 将协议特定的路由定义合成从通用增量路由编译器 [`super::route_compiler`] 中抽离，
//! 使通用编译器仅关注差异比对、插件流水线装配与直连目标预解析，降低变更耦合。

use std::collections::HashMap;

use galax_grpc_transcode::{CompiledTranscodeBinding, GrpcTranscodeRegistry, to_router_pattern};
use galax_model::{Predicates, RouteDefinition, RuntimeConfig};

use super::super::MCP_ROUTE_ID;
use super::super::generation::GRPC_ROUTE_ID_PREFIX;

/// 将已编译的 gRPC 转码绑定展开为标准 `RouteDefinition` 与预编译绑定映射，
/// 使用稳定语义键（服务名 + HTTP 方法 + 路径模板）作为合成路由 ID，避免增删中间条目导致全体 ID 漂移。
pub(super) fn build_grpc_transcode_routes(
    registry: Option<&GrpcTranscodeRegistry>,
) -> (
    Vec<RouteDefinition>,
    HashMap<String, CompiledTranscodeBinding>,
) {
    let Some(reg) = registry else {
        return (Vec::new(), HashMap::new());
    };
    if reg.is_empty() {
        return (Vec::new(), HashMap::new());
    }
    let mut defs = Vec::with_capacity(reg.len());
    let mut bindings = HashMap::with_capacity(reg.len());
    for compiled in reg.iter_compiled() {
        let b = compiled.binding.as_ref();
        let id = format!(
            "{GRPC_ROUTE_ID_PREFIX}{}:{}:{}",
            b.service_id, b.http_method, b.path_template
        );
        defs.push(RouteDefinition {
            id: id.clone(),
            uri: b.upstream.clone(),
            order: 0,
            predicates: Predicates {
                method: Some(vec![b.http_method.clone()]),
                path: Some(vec![to_router_pattern(&b.path_template)]),
                ..Default::default()
            },
            plugins: Vec::new(),
            strip_prefix: None,
            strip_index: None,
            timeout: None,
            retry: None,
            static_mount: None,
            grpc_web: false,
        });
        bindings.insert(id, compiled.clone());
    }
    (defs, bindings)
}

/// 构造唯一的一条 MCP catch-all 路由定义（仅当启用了至少一个 `mcp_services` 时）。
pub(crate) fn build_mcp_catchall_route(base: &RuntimeConfig) -> Option<RouteDefinition> {
    if base.mcp_services.is_empty() {
        return None;
    }
    let mut paths = vec![format!("{}/**", base.mcp.path_prefix)];
    for svc in &base.mcp_services {
        if let Some(ref bp) = svc.base_path {
            let bp_trimmed = bp.trim_end_matches('/');
            if !bp_trimmed.is_empty() {
                paths.push(format!("{}/**", bp_trimmed));
            }
        }
    }
    Some(RouteDefinition {
        id: MCP_ROUTE_ID.to_string(),
        uri: "mcp://".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(paths),
            ..Default::default()
        },
        plugins: base.mcp.plugins.clone(),
        strip_prefix: None,
        strip_index: None,
        timeout: None,
        retry: None,
        static_mount: None,
        grpc_web: false,
    })
}
