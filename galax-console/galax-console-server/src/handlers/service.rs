use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
};
use std::sync::Arc;

use crate::models::{ServiceConfigPayload, protocol_to_scheme};
use crate::service::{ApiResponse, AppState};
use galax_discovery::DiscoveryClient;

// 获取服务列表(通过服务发现客户端查询实时实例)
pub async fn get_services(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    // discovery_client 由后台 Service 延迟注入,未注入窗口期返回空列表
    let discovery_client = match state.lb_registry.discovery_client() {
        Some(c) => c,
        None => {
            return Json(ApiResponse::success(Vec::<serde_json::Value>::new())).into_response();
        }
    };

    // 通过 discovery client 查询实时服务列表与来源类型(服务名 -> 来源客户端名称)
    let services_with_source = match discovery_client.get_services_with_source().await {
        Ok(list) => list,
        Err(e) => {
            log::error!("查询服务列表失败: {:?}", e);
            return Json(ApiResponse::success(Vec::<serde_json::Value>::new())).into_response();
        }
    };

    // 体验与性能优化：提前将服务列表转换为 Vec 并按服务名升序排序，避免无序迭代并省去循环内排序开销
    let mut services_list: Vec<(String, String)> = services_with_source.into_iter().collect();
    services_list.sort_by(|a, b| a.0.cmp(&b.0));

    // 获取内存中活跃的负载均衡器快照，用以查询真实的实例健康状态
    let active_balancers = state.gateway.lb_registry.active_balancers();

    let dynamic_config = load_config_or_err!(state);

    // 并发查询各服务实例:原实现逐个 await(N+1 串行),服务多时总时延线性放大;
    // JoinSet 限并发窗口(满窗先回收一个已完成任务),同时进行中的查询不超过上限,
    // 结果按服务名排序恢复原顺序(与上方 services_list 升序一致)。
    const MAX_CONCURRENT_INSTANCE_QUERIES: usize = 16;
    let mut tasks = tokio::task::JoinSet::new();
    let mut query_results: Vec<(String, String, Vec<galax_discovery::ServiceInstance>)> =
        Vec::new();
    for (svc_name, source_type) in services_list {
        while tasks.len() >= MAX_CONCURRENT_INSTANCE_QUERIES {
            if let Some(res) = tasks.join_next().await
                && let Ok(item) = res
            {
                query_results.push(item);
            }
        }
        let client = discovery_client.clone();
        tasks.spawn(async move {
            let instances = match client.get_instances(&svc_name).await {
                Ok(list) => list,
                Err(e) => {
                    log::warn!("查询服务 [{}] 实例失败: {:?}", svc_name, e);
                    vec![]
                }
            };
            (svc_name, source_type, instances)
        });
    }
    // 收尾:回收剩余任务
    while let Some(res) = tasks.join_next().await {
        if let Ok(item) = res {
            query_results.push(item);
        }
    }
    // JoinSet 按完成顺序产出,按服务名重排恢复原顺序
    query_results.sort_by(|a, b| a.0.cmp(&b.0));

    let mut services_response = Vec::new();
    for (svc_name, source_type, instances) in query_results {
        // 从内存中的负载均衡器中提取健康的节点
        let healthy_instance_ids: std::collections::HashSet<String> = active_balancers
            .get(&svc_name)
            .map(|lb| {
                lb.healthy_instances()
                    .iter()
                    .map(|i| i.instance_id.clone())
                    .collect()
            })
            .unwrap_or_default();
        let has_lb = active_balancers.contains_key(&svc_name);

        let endpoints: Vec<String> = instances
            .iter()
            .map(|i| format!("{}:{}", i.ip, i.port))
            .collect();
        let instance_json: Vec<serde_json::Value> = instances
            .iter()
            .map(|i| {
                // 如果已激活 LB，以 LB 内存里的健康检查结果为准；未激活则默认为 true
                let is_healthy = if has_lb {
                    healthy_instance_ids.contains(&i.instance_id)
                } else {
                    true
                };
                serde_json::json!({
                    "ip": i.ip,
                    "port": i.port,
                    "weight": i.weight,
                    "healthy": is_healthy,
                    "protocol": "HTTP",
                    "metadata": i.metadata
                })
            })
            .collect();

        let (lb_policy, protocol, tls, health_check, timeout) =
            if let Some(svc_conf) = dynamic_config.services.get(&svc_name) {
                let s_str = protocol_to_scheme(svc_conf.protocol);
                (
                    svc_conf.lb_policy,
                    s_str.to_string(),
                    svc_conf.tls,
                    svc_conf.health_check.clone(),
                    svc_conf.timeout.clone(),
                )
            } else {
                (
                    galax_common::LbPolicy::RoundRobin,
                    "http".to_string(),
                    false,
                    None,
                    None,
                )
            };

        services_response.push(serde_json::json!({
            "name": svc_name,
            "port": instances.first().map(|i| i.port).unwrap_or(80),
            "namespace": "default",
            "type": source_type,
            "endpoints": endpoints,
            "instances": instance_json,
            "lbPolicy": lb_policy,
            "protocol": protocol,
            "tls": tls,
            "healthCheck": health_check,
            "timeout": timeout
        }));
    }

    Json(ApiResponse::success(services_response)).into_response()
}

pub async fn update_service_config(
    State(state): State<Arc<AppState>>,
    AxumPath(service_name): AxumPath<String>,
    Json(payload): Json<ServiceConfigPayload>,
) -> impl IntoResponse {
    // 未知协议串显式拒绝(与路由 handler 的 frontend_to_route_def 同口径):
    // 旧实现把所有未知串静默映射为 Http,前端/API 传参错误(拼写/新枚举)
    // 保存后协议被静默降级为 HTTP,运行行为与配置不符且无任何提示。
    let protocol = match payload.protocol.as_deref() {
        None | Some("http") => galax_config::UpstreamProtocol::Http,
        Some("h2") => galax_config::UpstreamProtocol::Http2,
        Some("websocket") => galax_config::UpstreamProtocol::WebSocket,
        Some(other) => return bad_request(format!("未知的协议类型: {other}")),
    };

    let service = galax_config::ServiceConfig {
        lb_policy: payload.lb_policy,
        protocol,
        tls: payload.tls.unwrap_or(false),
        health_check: payload.health_check.clone(),
        timeout: payload.timeout.clone(),
    };

    let svc_key = service_name.clone();
    match state
        .config_store
        .modify_all(Box::new(move |config| {
            config.services.insert(svc_key, service);
            Ok(())
        }))
        .await
    {
        Ok(_) => {
            // 配置快照缓存失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            log::info!(
                "成功更新服务 [{}] 的负载均衡配置，已存入配置仓库",
                service_name
            );
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}
