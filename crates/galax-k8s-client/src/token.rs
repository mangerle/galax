//! Kubernetes ServiceAccount Token 自动轮换凭据提供器。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::IN_CLUSTER_TOKEN_PATH;

/// In-Cluster Token 内存缓存 TTL（远小于默认 1 小时有效期，避免高频读盘又及时感知 kubelet 轮换）。
const IN_CLUSTER_TOKEN_TTL: Duration = Duration::from_secs(60);

struct CachedFileToken {
    value: String,
    loaded_at: Instant,
}

enum TokenSource {
    /// 显式配置的静态 Bearer Token。
    Static(String),
    /// 从磁盘文件周期性异步刷新并在 401 时强制重载的 In-Cluster Token。
    File {
        path: PathBuf,
        cache: Mutex<Option<CachedFileToken>>,
    },
    /// 无鉴权凭据（如本地测试 Mock Server）。
    None,
}

/// 支持显式静态 Token 与 In-Cluster 磁盘自动轮换的凭据提供器。
pub struct K8sTokenProvider(TokenSource);

impl K8sTokenProvider {
    /// 根据显式配置或默认 In-Cluster Token 文件路径初始化提供器。
    pub async fn resolve(configured: Option<&str>) -> Self {
        if let Some(token) = configured.map(str::trim).filter(|s| !s.is_empty()) {
            return Self(TokenSource::Static(token.to_string()));
        }
        Self::from_file_if_exists(PathBuf::from(IN_CLUSTER_TOKEN_PATH)).await
    }

    /// 指定文件路径构造文件轮换型 Token 提供器（便于单元测试覆盖轮换场景）。
    pub async fn from_file_if_exists(path: PathBuf) -> Self {
        match tokio::fs::read_to_string(&path).await {
            Ok(raw) => {
                let trimmed = raw.trim();
                let initial = (!trimmed.is_empty()).then(|| CachedFileToken {
                    value: trimmed.to_string(),
                    loaded_at: Instant::now(),
                });
                Self(TokenSource::File {
                    path,
                    cache: Mutex::new(initial),
                })
            }
            Err(err) => {
                if err.kind() != std::io::ErrorKind::NotFound {
                    log::warn!(
                        "读取 Kubernetes ServiceAccount Token 文件 ({}) 失败: {err}",
                        path.display()
                    );
                }
                Self(TokenSource::None)
            }
        }
    }

    /// 获取当前有效的 Bearer Token（文件模式超过 TTL 时异步重读磁盘）。
    pub async fn current_token(&self) -> Option<String> {
        match &self.0 {
            TokenSource::Static(token) => Some(token.clone()),
            TokenSource::None => None,
            TokenSource::File { path, cache } => {
                {
                    let guard = cache.lock();
                    if let Some(ref cached) = *guard
                        && cached.loaded_at.elapsed() < IN_CLUSTER_TOKEN_TTL
                    {
                        return Some(cached.value.clone());
                    }
                }
                match tokio::fs::read_to_string(path).await {
                    Ok(raw) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            log::warn!(
                                "Kubernetes ServiceAccount Token 文件 ({}) 暂时为空（可能正在原子轮换），沿用旧缓存",
                                path.display()
                            );
                            return cache.lock().as_ref().map(|c| c.value.clone());
                        }
                        let token = trimmed.to_string();
                        *cache.lock() = Some(CachedFileToken {
                            value: token.clone(),
                            loaded_at: Instant::now(),
                        });
                        Some(token)
                    }
                    Err(err) => {
                        log::warn!(
                            "刷新 Kubernetes ServiceAccount Token 文件 ({}) 失败，继续回退旧缓存: {}",
                            path.display(),
                            err
                        );
                        cache.lock().as_ref().map(|c| c.value.clone())
                    }
                }
            }
        }
    }

    /// 强制失效缓存（在收到 401 Unauthorized 后立即触发重读磁盘 Token）；返回 `true` 表示支持刷新重试。
    pub fn invalidate(&self) -> bool {
        match &self.0 {
            TokenSource::File { cache, .. } => {
                *cache.lock() = None;
                true
            }
            TokenSource::Static(_) | TokenSource::None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn file_token_provider_reloads_rotated_token_after_invalidation() {
        let path =
            std::env::temp_dir().join(format!("galax-k8s-token-test-{}.txt", std::process::id()));
        tokio::fs::write(&path, "token-v1\n")
            .await
            .expect("写入初始测试 Token 失败");

        let provider = K8sTokenProvider::from_file_if_exists(path.clone()).await;
        assert_eq!(provider.current_token().await.as_deref(), Some("token-v1"));

        tokio::fs::write(&path, "token-v2\n")
            .await
            .expect("写入轮换测试 Token 失败");
        assert!(provider.invalidate(), "文件模式应支持失效刷新");
        assert_eq!(provider.current_token().await.as_deref(), Some("token-v2"));

        let _ = tokio::fs::remove_file(&path).await;
    }
}
