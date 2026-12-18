use super::*;
use crate::admin::NodeRegistration;
use crate::admin::memory::MemoryAdminStore;
use async_trait::async_trait;
use axum::extract::Query;
use axum::http::HeaderMap;
use axum::routing::get;
use std::collections::HashMap;

#[tokio::test]
pub(crate) async fn remote_runtime_client_uses_registered_node_and_token() {
    let app = axum::Router::new()
        .route(
            paths::SERVICE_NAMES,
            get(|headers: HeaderMap| async move {
                if headers
                    .get(paths::NODE_TOKEN_HEADER)
                    .and_then(|value| value.to_str().ok())
                    != Some("node-token")
                {
                    return (
                        axum::http::StatusCode::UNAUTHORIZED,
                        axum::Json(serde_json::json!({"error": "unauthorized"})),
                    );
                }
                (
                    axum::http::StatusCode::OK,
                    axum::Json(serde_json::json!([
                        {"name": "demo", "serviceType": "Static"}
                    ])),
                )
            }),
        )
        .route(
            paths::DISCOVERY_ACTIVE,
            get(|| async { axum::Json(serde_json::json!(["static-1"])) }),
        )
        .route(
            paths::MCP_TOOLS,
            get(|Query(query): Query<HashMap<String, String>>| async move {
                assert_eq!(query.get("id").map(String::as_str), Some("svc"));
                axum::Json(serde_json::json!([{"name": "tool-a"}]))
            }),
        )
        .route(
            paths::CONFIG_APPLY_STATUS,
            get(|| async {
                axum::Json(serde_json::json!({
                    "state": "failed",
                    "lifecycle": "ready",
                    "activeGeneration": 2,
                    "activeRevision": 1,
                    "desiredRevision": 3,
                    "activeRoutesCount": 1,
                    "activeStaticSites": [],
                    "lastAttemptRevision": 3,
                    "lastSuccessRevision": 1,
                    "lastSuccessGeneration": 2,
                    "lastSuccessAtMs": 1_700_000_000_000_i64,
                    "failureCount": 1,
                    "pendingDimensions": ["StaticSites"],
                    "lastFailure": {
                        "category": "static_site_root_not_found",
                        "message": "root 不存在",
                        "attemptedRevision": 3,
                        "occurredAtMs": 1_700_000_001_000_i64,
                        "entities": [{
                            "entityType": "static_site",
                            "entityId": "web",
                            "reason": "root 不存在",
                            "detail": "/data/missing"
                        }]
                    }
                }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("测试节点端口应绑定成功");
    let addr = listener.local_addr().expect("应能读取监听地址");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let admin_store = Arc::new(MemoryAdminStore::new());
    let now = now_secs_i64();
    admin_store
        .upsert_node_heartbeat(
            NodeRegistration {
                node_id: "node-1".to_string(),
                api_url: format!("http://{addr}"),
                version: "1.0.0".to_string(),
                started_at: 1,
                metadata: String::new(),
            },
            now,
        )
        .await
        .expect("写入节点心跳应成功");
    let view = NodeRuntimeClient::new(admin_store, "node-token".to_string().into())
        .expect("构造远程视图应成功");

    let names = view
        .service_names(&NodeSelector::Latest)
        .await
        .expect("查询服务名称应成功");
    assert_eq!(names.len(), 1);
    assert_eq!(names[0].name, "demo");
    let active = view
        .discovery_active_ids(&NodeSelector::Node("node-1".to_string()))
        .await
        .expect("查询发现源应成功");
    assert!(active.contains("static-1"));
    let tools = view
        .mcp_tools(&NodeSelector::Cluster, "svc")
        .await
        .expect("查询 MCP 工具应成功");
    assert_eq!(tools[0]["name"], "tool-a");
    let statuses = view
        .config_apply_status(&NodeSelector::Latest)
        .await
        .expect("查询节点配置生效状态应成功");
    assert_eq!(statuses.len(), 1);
    let status = statuses[0].status.as_ref().expect("节点配置状态应解析成功");
    assert_eq!(status.state, galax_common::ConfigApplyState::Failed);
    assert_eq!(status.active_generation, 2);
    assert_eq!(
        status
            .last_failure
            .as_ref()
            .map(|failure| failure.category.as_str()),
        Some("static_site_root_not_found")
    );

    server.abort();
}

#[tokio::test]
pub(crate) async fn remote_runtime_client_reports_when_no_node_online() {
    let view = NodeRuntimeClient::new(Arc::new(MemoryAdminStore::new()), String::new().into())
        .expect("构造远程视图应成功");
    let error = view
        .service_names(&NodeSelector::Latest)
        .await
        .expect_err("无在线节点应返回错误");
    assert!(error.to_string().contains("没有在线"));
}
#[tokio::test]
pub(crate) async fn remote_runtime_client_caches_metrics_per_selector() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let hits = Arc::new(AtomicUsize::new(0));
    let route_hits = hits.clone();
    let app = axum::Router::new().route(
        paths::METRICS,
        get(move || {
            let hits = route_hits.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                axum::Json(SystemMetrics::default())
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("测试节点端口应绑定成功");
    let addr = listener.local_addr().expect("应能读取监听地址");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let admin_store = Arc::new(MemoryAdminStore::new());
    admin_store
        .upsert_node_heartbeat(
            NodeRegistration {
                node_id: "node-1".to_string(),
                api_url: format!("http://{addr}"),
                version: "1.0.0".to_string(),
                started_at: 1,
                metadata: String::new(),
            },
            now_secs_i64(),
        )
        .await
        .expect("写入节点心跳应成功");
    let view =
        NodeRuntimeClient::new(admin_store, String::new().into()).expect("构造远程视图应成功");

    view.metrics(&NodeSelector::Cluster)
        .await
        .expect("首次集群指标查询应成功");
    view.metrics(&NodeSelector::Cluster)
        .await
        .expect("缓存命中集群指标查询应成功");
    assert_eq!(hits.load(Ordering::SeqCst), 1, "集群指标扇出应命中短时缓存");

    view.metrics(&NodeSelector::Latest)
        .await
        .expect("首次最近节点指标查询应成功");
    view.metrics(&NodeSelector::Latest)
        .await
        .expect("缓存命中最近节点指标查询应成功");
    assert_eq!(hits.load(Ordering::SeqCst), 2, "不同节点选择维度应独立缓存");

    server.abort();
}

struct CountingNodeStore {
    inner: MemoryAdminStore,
    list_calls: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl NodeRegistryStore for CountingNodeStore {
    async fn upsert_node_heartbeat(
        &self,
        registration: NodeRegistration,
        now: i64,
    ) -> crate::admin::AdminResult<()> {
        self.inner.upsert_node_heartbeat(registration, now).await
    }

    async fn list_nodes(&self, now: i64) -> crate::admin::AdminResult<Vec<NodeRecord>> {
        self.list_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.list_nodes(now).await
    }

    async fn prune_expired_nodes(&self, cutoff: i64) -> crate::admin::AdminResult<u64> {
        self.inner.prune_expired_nodes(cutoff).await
    }
}

#[tokio::test]
pub(crate) async fn remote_runtime_client_caches_node_list() {
    use std::sync::atomic::Ordering;

    let store = Arc::new(CountingNodeStore {
        inner: MemoryAdminStore::new(),
        list_calls: std::sync::atomic::AtomicUsize::new(0),
    });
    store
        .upsert_node_heartbeat(
            NodeRegistration {
                node_id: "node-1".to_string(),
                api_url: "http://127.0.0.1:9000".to_string(),
                version: "1.0.0".to_string(),
                started_at: 1,
                metadata: String::new(),
            },
            now_secs_i64(),
        )
        .await
        .expect("写入节点心跳应成功");
    let view =
        NodeRuntimeClient::new(store.clone(), String::new().into()).expect("构造远程视图应成功");
    view.list_online_nodes()
        .await
        .expect("首次在线节点查询应成功");
    view.list_online_nodes()
        .await
        .expect("缓存命中在线节点查询应成功");
    assert_eq!(
        store.list_calls.load(Ordering::SeqCst),
        1,
        "短时内节点列表查询应复用缓存"
    );
}

fn minimal_status_json() -> serde_json::Value {
    serde_json::json!({
        "state": "applied",
        "lifecycle": "ready",
        "activeGeneration": 1,
        "activeRevision": 0,
        "activeRoutesCount": 0,
        "failureCount": 0
    })
}

async fn register_node(store: &MemoryAdminStore, node_id: &str, port: u16) {
    store
        .upsert_node_heartbeat(
            NodeRegistration {
                node_id: node_id.to_string(),
                api_url: format!("http://127.0.0.1:{port}"),
                version: "1.0.0".to_string(),
                started_at: 1,
                metadata: String::new(),
            },
            now_secs_i64(),
        )
        .await
        .expect("写入节点心跳应成功");
}

#[tokio::test]
pub(crate) async fn config_apply_status_preserves_per_node_errors() {
    let ok_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("测试节点端口应绑定成功");
    let ok_addr = ok_listener.local_addr().expect("应能读取监听地址");
    let ok_server = tokio::spawn(async move {
        let app = axum::Router::new().route(
            paths::CONFIG_APPLY_STATUS,
            get(|| async { axum::Json(minimal_status_json()) }),
        );
        let _ = axum::serve(ok_listener, app).await;
    });

    let bad_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("失败节点端口应绑定成功");
    let bad_addr = bad_listener.local_addr().expect("应能读取监听地址");
    let bad_server = tokio::spawn(async move {
        let app = axum::Router::new().route(
            paths::CONFIG_APPLY_STATUS,
            get(|| async {
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(serde_json::json!({"error": "node broken"})),
                )
            }),
        );
        let _ = axum::serve(bad_listener, app).await;
    });

    let admin_store = Arc::new(MemoryAdminStore::new());
    register_node(&admin_store, "node-a", ok_addr.port()).await;
    register_node(&admin_store, "node-b", bad_addr.port()).await;
    let view =
        NodeRuntimeClient::new(admin_store, String::new().into()).expect("构造远程视图应成功");

    let statuses = view
        .config_apply_status(&NodeSelector::Cluster)
        .await
        .expect("集群状态查询应成功");
    assert_eq!(statuses.len(), 2, "每个目标节点都必须产出一条状态结果");
    assert_eq!(statuses[0].node_id, "node-a");
    assert!(statuses[0].status.is_some());
    assert!(statuses[0].error.is_none());
    assert_eq!(statuses[1].node_id, "node-b");
    assert!(statuses[1].status.is_none());
    assert!(
        statuses[1]
            .error
            .as_deref()
            .is_some_and(|message| message.contains("node broken")),
        "失败节点应保留可读错误原因"
    );

    ok_server.abort();
    bad_server.abort();
}

#[tokio::test]
pub(crate) async fn config_apply_status_bounds_cluster_fanout() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let route_active = active.clone();
    let route_peak = peak.clone();
    let app = axum::Router::new().route(
        paths::CONFIG_APPLY_STATUS,
        get(move || {
            let active = route_active.clone();
            let peak = route_peak.clone();
            async move {
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(current, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(15)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                axum::Json(minimal_status_json())
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("测试节点端口应绑定成功");
    let addr = listener.local_addr().expect("应能读取监听地址");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let admin_store = Arc::new(MemoryAdminStore::new());
    for index in 0..24 {
        register_node(&admin_store, &format!("node-{index:02}"), addr.port()).await;
    }
    let view =
        NodeRuntimeClient::new(admin_store, String::new().into()).expect("构造远程视图应成功");
    let statuses = view
        .config_apply_status(&NodeSelector::Cluster)
        .await
        .expect("集群状态查询应成功");
    assert_eq!(statuses.len(), 24);
    assert!(statuses.iter().all(|node| node.status.is_some()));
    assert!(
        peak.load(Ordering::SeqCst) <= MAX_CONCURRENT_NODE_QUERIES,
        "集群扇出并发不得超过上限 {}，实际 {}",
        MAX_CONCURRENT_NODE_QUERIES,
        peak.load(Ordering::SeqCst)
    );

    server.abort();
}

#[tokio::test]
pub(crate) async fn config_apply_status_caches_and_singleflights_per_selector() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let hits = Arc::new(AtomicUsize::new(0));
    let route_hits = hits.clone();
    let app = axum::Router::new().route(
        paths::CONFIG_APPLY_STATUS,
        get(move || {
            let hits = route_hits.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
                axum::Json(minimal_status_json())
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("测试节点端口应绑定成功");
    let addr = listener.local_addr().expect("应能读取监听地址");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let admin_store = Arc::new(MemoryAdminStore::new());
    register_node(&admin_store, "node-1", addr.port()).await;
    let view =
        NodeRuntimeClient::new(admin_store, String::new().into()).expect("构造远程视图应成功");

    let (first, second) = tokio::join!(
        view.config_apply_status(&NodeSelector::Latest),
        view.config_apply_status(&NodeSelector::Latest)
    );
    assert_eq!(first.expect("并发查询应成功").len(), 1);
    assert_eq!(second.expect("并发查询应成功").len(), 1);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "同选择器并发查询必须由 Singleflight 合并为一次节点扇出"
    );
    view.config_apply_status(&NodeSelector::Latest)
        .await
        .expect("缓存命中查询应成功");
    assert_eq!(hits.load(Ordering::SeqCst), 1, "TTL 内应命中短时状态缓存");

    view.config_apply_status(&NodeSelector::Node("node-1".to_string()))
        .await
        .expect("指定节点查询应成功");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "不同节点选择维度应独立缓存与查询"
    );

    server.abort();
}

#[tokio::test]
async fn join_error_maps_back_to_target_node_id() {
    let mut tasks = JoinSet::new();
    let handle = tasks.spawn(async {
        std::future::pending::<(String, anyhow::Result<serde_json::Value>)>().await
    });
    let task_id = handle.id();
    let mut task_nodes = HashMap::with_capacity(1);
    task_nodes.insert(task_id, "node-cancelled".to_string());
    tasks.abort_all();
    let joined = tasks
        .join_next_with_id()
        .await
        .expect("应取得被取消任务的结果");
    assert!(
        matches!(&joined, Err(error) if error.is_cancelled()),
        "被取消任务必须产出 JoinError"
    );

    let mut results = Vec::with_capacity(1);
    record_join_outcome::<serde_json::Value>(joined, &mut task_nodes, &mut results);
    assert_eq!(results.len(), 1, "任务异常也必须产出对应节点结果");
    assert_eq!(results[0].0, "node-cancelled");
    let error = results[0]
        .1
        .as_ref()
        .expect_err("JoinError 必须映射为节点级错误");
    assert!(error.to_string().contains("节点运行态查询任务异常退出"));
    assert!(task_nodes.is_empty(), "任务 ID 映射应及时清理");
}
