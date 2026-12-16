use std::collections::HashMap;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;

use super::client::EurekaDiscoveryClient;
use crate::core::PullBackend;
use crate::{DiscoveryError, DiscoveryResult, ServiceInstance};

/// Eureka 客户端 HTTP/1 最大响应头数量上限，防范畸形超大响应头攻击。
const MAX_EUREKA_HTTP1_HEADERS: usize = 256;

/// 全局复用的异步 HTTP 客户端，充分利用连接池、Keep-Alive 与本地 DNS 缓存。
fn shared_eureka_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .http1_max_headers(MAX_EUREKA_HTTP1_HEADERS)
                .build()
                .map_err(|error| format!("{error:#}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Eureka 拉取型后端。
///
/// 只负责 HTTP 拉取与多 URL 故障漂移；快照缓存、全字段实例比对、周期调度与 watch 广播
/// 由 [`SourceCore`](crate::core::SourceCore) 统一承担。
///
/// 注意：严禁使用 Eureka `apps_hashcode` 短路跳过刷新，因为该字段仅编码各状态实例计数
/// （如 `UP_2_`），滚动发布或实例 IP/端口/权重/元数据变更时计数不变会导致流量持续打向
/// 已下线节点。
pub(super) struct EurekaPullBackend {
    id: String,
    client: reqwest::Client,
    formatted_urls: Vec<String>,
    username: Option<String>,
    password: Option<String>,
    active_url_index: Arc<AtomicUsize>,
}

impl EurekaPullBackend {
    /// 构造 Eureka 拉取后端。
    ///
    /// # Errors
    /// 全局 HTTP 客户端初始化失败时返回领域错误。
    pub(super) fn new(
        id: String,
        service_urls: Vec<String>,
        username: Option<String>,
        password: Option<String>,
    ) -> DiscoveryResult<Self> {
        let formatted_urls = service_urls
            .iter()
            .map(|url| format!("{}/apps", url.trim_end_matches('/')))
            .collect();
        let client = shared_eureka_client().map_err(|details| {
            DiscoveryError::unavailable(id.clone(), "初始化 Eureka HTTP 客户端", details)
        })?;
        Ok(Self {
            id,
            client: client.clone(),
            formatted_urls,
            username,
            password,
            active_url_index: Arc::new(AtomicUsize::new(0)),
        })
    }
}

#[async_trait]
impl PullBackend for EurekaPullBackend {
    async fn pull(&self) -> DiscoveryResult<HashMap<String, Vec<ServiceInstance>>> {
        let (_hashcode, instances) = EurekaDiscoveryClient::fetch_eureka_apps(
            &self.client,
            &self.formatted_urls,
            &self.username,
            &self.password,
            &self.active_url_index,
        )
        .await
        .map_err(|error| DiscoveryError::OperationFailed {
            source_id: self.id.clone(),
            operation: "拉取 Eureka 应用列表".to_string(),
            kind: error.kind(),
            details: error.to_string(),
        })?;

        Ok(instances)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_client_reuses_same_instance() {
        let first = shared_eureka_client().expect("共享客户端应初始化成功");
        let second = shared_eureka_client().expect("共享客户端应可重复获取");
        assert!(std::ptr::eq(first, second), "必须复用同一连接池实例");
    }

    #[test]
    fn formatted_urls_trim_trailing_slash_once() {
        let backend = EurekaPullBackend::new(
            "e1".to_string(),
            vec!["http://127.0.0.1:8761/eureka/".to_string()],
            None,
            None,
        )
        .expect("构造后端应成功");
        assert_eq!(
            backend.formatted_urls,
            vec!["http://127.0.0.1:8761/eureka/apps".to_string()]
        );
    }
}
