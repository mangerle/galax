use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::Gateway;
use galax_mcp::openapi;
use galax_model::OpenapiLocation;

/// 在途标记守卫:进入即持有,任务结束(含所有提前 return 路径)自动移除。
struct InflightGuard<'a>(&'a Mutex<HashSet<String>>, &'a str);

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.0.lock().remove(self.1);
    }
}

/// 拉取/解析失败后的重试调度:把下次到期时刻设为 `now + min(refresh_interval, 60s)`。
fn record_failure_retry(shared: &RefreshSharedState, service_id: &str, interval: Duration) {
    let retry_delay = interval.min(Duration::from_secs(60));
    let due = Instant::now() + retry_delay;
    shared
        .next_due_times
        .lock()
        .insert(service_id.to_string(), due);
}

#[derive(Clone)]
struct RefreshSharedState {
    inflight: Arc<Mutex<HashSet<String>>>,
    next_due_times: Arc<Mutex<HashMap<String, Instant>>>,
}

/// 定时刷新任务解析时依据的 MCP 服务 OpenAPI 配置快照，用于锁内二次校验。
#[derive(Debug, Clone)]
pub(crate) struct McpRefreshExpectation {
    pub(crate) url: String,
    pub(crate) include: Vec<String>,
    pub(crate) exclude: Vec<String>,
}

impl McpRefreshExpectation {
    /// 判断当前服务配置是否仍与刷新期间依据的配置一致。
    pub(crate) fn matches_service(&self, service: &galax_model::McpServiceConfig) -> bool {
        matches!(
            &service.openapi.source,
            OpenapiLocation::Remote { url, .. } if url == &self.url
        ) && service.openapi.include == self.include
            && service.openapi.exclude == self.exclude
    }
}

struct RefreshOneParams {
    runtime: Arc<Gateway>,
    shared: RefreshSharedState,
    service_id: String,
    url: String,
    include: Vec<String>,
    exclude: Vec<String>,
    refresh_interval: u64,
}

async fn refresh_one_service(params: RefreshOneParams) {
    let RefreshOneParams {
        runtime,
        shared,
        service_id,
        url,
        include,
        exclude,
        refresh_interval,
    } = params;
    log::info!(
        "开始定时拉取远程 MCP 服务 [{}] OpenAPI 规范: {}",
        service_id,
        url
    );
    let _inflight_guard = InflightGuard(&shared.inflight, &service_id);
    let interval = Duration::from_secs(refresh_interval);

    let content = match openapi::fetch_remote_openapi(&url).await {
        Ok(c) => c,
        Err(e) => {
            log::error!(
                "定时拉取远程 MCP 服务 [{}] OpenAPI 规范失败: {:?}",
                service_id,
                e
            );
            record_failure_retry(&shared, &service_id, interval);
            return;
        }
    };

    let include_for_parse = include.clone();
    let exclude_for_parse = exclude.clone();
    let parsed = tokio::task::spawn_blocking(move || {
        openapi::parse_openapi(&content, &include_for_parse, &exclude_for_parse)
    })
    .await;

    let tools = match parsed {
        Ok(Ok(tools)) => tools,
        Ok(Err(e)) => {
            log::error!(
                "定时刷新解析 MCP 服务 [{}] OpenAPI 失败: {:?}",
                service_id,
                e
            );
            record_failure_retry(&shared, &service_id, interval);
            return;
        }
        Err(e) => {
            log::error!("定时刷新解析任务异常 [{}]: {:?}", service_id, e);
            record_failure_retry(&shared, &service_id, interval);
            return;
        }
    };

    let expectation = McpRefreshExpectation {
        url: url.clone(),
        include: include.clone(),
        exclude: exclude.clone(),
    };
    let current = runtime.control_meta();
    let still_current = current
        .mcp_services
        .iter()
        .find(|service| service.id == service_id)
        .is_some_and(|service| expectation.matches_service(service));
    drop(current);

    if !still_current {
        log::info!(
            "MCP 服务 [{}] 的 OpenAPI 配置在刷新期间已变更,丢弃旧内容解析结果",
            service_id
        );
        shared.next_due_times.lock().remove(&service_id);
        return;
    }

    log::info!("拉取并成功解析远程 MCP 服务 [{}] OpenAPI 规范", service_id);
    if runtime.update_mcp_service_tools(&service_id, &expectation, tools) {
        shared
            .next_due_times
            .lock()
            .insert(service_id.clone(), Instant::now() + interval);
    }
}

/// MCP 远程 OpenAPI 定时刷新后台循环：由控制面 `JoinSet` 托管并监听全局停机令牌。
pub(crate) async fn run_mcp_refresh_loop(runtime: Arc<Gateway>) {
    log::info!("MCP 远程 OpenAPI 定时刷新后台任务已启动");

    let shared = RefreshSharedState {
        inflight: Arc::new(Mutex::new(HashSet::new())),
        next_due_times: Arc::new(Mutex::new(HashMap::new())),
    };
    let shutdown = runtime.shutdown_token();
    let mut refresh_tasks = tokio::task::JoinSet::new();

    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(5)) => {
                while let Some(result) = refresh_tasks.try_join_next() {
                    match result {
                        Ok(()) => {}
                        Err(error) if error.is_panic() => {
                            log::error!("MCP 远程 OpenAPI 刷新子任务发生 panic: {:?}", error);
                        }
                        Err(error) => {
                            log::warn!("MCP 远程 OpenAPI 刷新子任务异常退出: {:?}", error);
                        }
                    }
                }

                let base = runtime.control_meta();
                {
                    let mut times = shared.next_due_times.lock();
                    let live: HashSet<&str> = base
                        .mcp_services
                        .iter()
                        .filter(|service| service.enabled)
                        .map(|service| service.id.as_str())
                        .collect();
                    times.retain(|key, _| live.contains(key.as_str()));
                }
                for service in base.mcp_services.iter() {
                    if !service.enabled {
                        continue;
                    }
                    if let OpenapiLocation::Remote {
                        url,
                        refresh_interval,
                    } = &service.openapi.source
                    {
                        if *refresh_interval == 0 {
                            continue;
                        }
                        let now = Instant::now();
                        let is_due = shared
                            .next_due_times
                            .lock()
                            .get(&service.id)
                            .is_none_or(|due| now >= *due);

                        if is_due && shared.inflight.lock().insert(service.id.clone()) {
                            let params = RefreshOneParams {
                                runtime: runtime.clone(),
                                shared: shared.clone(),
                                service_id: service.id.clone(),
                                url: url.clone(),
                                include: service.openapi.include.clone(),
                                exclude: service.openapi.exclude.clone(),
                                refresh_interval: *refresh_interval,
                            };
                            let token = shutdown.clone();
                            refresh_tasks.spawn(async move {
                                tokio::select! {
                                    _ = refresh_one_service(params) => {}
                                    _ = token.cancelled() => {}
                                }
                            });
                        }
                    }
                }
            }
            _ = shutdown.cancelled() => {
                log::info!("MCP 远程 OpenAPI 定时刷新任务收到优雅停机信号,等待在途任务退出");
                refresh_tasks.abort_all();
                while refresh_tasks.join_next().await.is_some() {}
                break;
            }
        }
    }
}
