use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;

use super::client::EurekaDiscoveryClient;
use crate::core::{PullBackend, PullOutcome};
use crate::{DiscoveryError, DiscoveryResult};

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
/// 只负责 HTTP 拉取、多 URL 故障漂移与 `apps_hashcode` 短路；快照缓存、周期
/// 调度、实例比较与 watch 广播由 [`SourceCore`](crate::core::SourceCore) 统一承担。
pub(super) struct EurekaPullBackend {
    id: String,
    client: reqwest::Client,
    formatted_urls: Vec<String>,
    username: Option<String>,
    password: Option<String>,
    active_url_index: Arc<AtomicUsize>,
    last_hashcode: Mutex<Option<String>>,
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
            last_hashcode: Mutex::new(None),
        })
    }
}

#[async_trait]
impl PullBackend for EurekaPullBackend {
    async fn pull(&self) -> DiscoveryResult<PullOutcome> {
        let (hashcode, instances) = EurekaDiscoveryClient::fetch_eureka_apps(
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

        let mut last_hashcode = self.last_hashcode.lock();
        if should_skip_hashcode(&hashcode, &last_hashcode) {
            return Ok(PullOutcome::Unchanged);
        }
        *last_hashcode = hashcode;
        Ok(PullOutcome::Updated(instances))
    }
}

/// 协议层 hashcode 未变化时跳过快照重建；无 hashcode 时必须按全量处理。
fn should_skip_hashcode(hashcode: &Option<String>, last_hashcode: &Option<String>) -> bool {
    hashcode.is_some() && hashcode == last_hashcode
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashcode_short_circuit_requires_some_and_equal_value() {
        assert!(should_skip_hashcode(
            &Some("UP_1".to_string()),
            &Some("UP_1".to_string())
        ));
        assert!(!should_skip_hashcode(
            &Some("UP_2".to_string()),
            &Some("UP_1".to_string())
        ));
        assert!(!should_skip_hashcode(&None, &None));
        assert!(!should_skip_hashcode(&Some("UP_1".to_string()), &None));
    }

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
