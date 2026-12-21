//! ExtAuthz 外部 HTTP 鉴权插件数据面实现。
//!
//! # 设计原理（Why）
//! - 面向企业私有鉴权中心提供零侵入、语言无关的 HTTP 回调扩展点，不引入 gRPC/Protobuf 等额外重型依赖；
//! - 通过编译期预解析白名单头、全局单例 HTTP 连接池、严格超时与 Fail-Closed 默认策略，
//!   保障外部鉴权调用不破坏数据面稳定性；
//! - 短时决策缓存采用 `mini_moka::sync::Cache` 严格 TTL 过期策略，并以 SHA-256 哈希为键，
//!   既避免在内存中明文留存认证凭据，又防止高基数 Token 导致内存无限增长。

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use mini_moka::sync::Cache;
use pingora::proxy::Session;
use sha2::{Digest, Sha256};

use crate::context::{PluginCtx, RequestInfo};
use crate::impls::{mark_custom_auth_credentials, remove_all_req_headers};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};

pub use galax_plugin_schema::ext_authz::*;

mod client;

#[cfg(test)]
mod tests;

use client::{AuthzDecision, AuthzRequestSnapshot, invoke_http_authz};

/// 逐跳（Hop-by-Hop）请求头清单：透传给外部鉴权服务时自动剔除。
fn is_hop_by_hop_header(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
    )
}

/// ExtAuthz 外部 HTTP 鉴权插件运行时实例。
pub struct ExtAuthzPlugin {
    spec: CompiledExtAuthzSpec,
    /// 基于 `mini_moka` 严格 TTL 过期的有界鉴权决策缓存（按 SHA-256 哈希索引，防凭据明文驻留）。
    cache: Option<Cache<[u8; 32], Arc<AuthzDecision>>>,
}

impl ExtAuthzPlugin {
    /// 从配置构建预编译的 ExtAuthz 插件实例。
    ///
    /// # Errors
    /// 配置未通过 [`compile_ext_authz_config`] 校验时返回错误。
    pub fn from_config(config: &ExtAuthzConfig) -> anyhow::Result<Self> {
        let spec = compile_ext_authz_config(config)?;
        let cache = if spec.cache_ttl_secs > 0 {
            Some(
                Cache::builder()
                    .max_capacity(spec.cache_max_entries)
                    .time_to_live(Duration::from_secs(spec.cache_ttl_secs))
                    .build(),
            )
        } else {
            None
        };
        Ok(Self { spec, cache })
    }

    /// 提取发送给外部鉴权服务的请求快照。
    fn build_snapshot(&self, session: &Session, ctx: &PluginCtx) -> AuthzRequestSnapshot {
        let req = session.req_header();
        let method = req.method.as_str().to_string();
        let path = req
            .uri
            .path_and_query()
            .map(|pq| pq.as_str().to_string())
            .unwrap_or_else(|| req.uri.path().to_string());
        let host = req
            .headers
            .get(http::header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let client_ip = ctx.client_ip_str().into_owned();
        let headers = self.extract_forwarded_headers(req);
        AuthzRequestSnapshot {
            method,
            path,
            host,
            client_ip,
            headers,
        }
    }

    fn extract_forwarded_headers(
        &self,
        req: &pingora::http::RequestHeader,
    ) -> Vec<(String, String)> {
        if !self.spec.include_request_headers.is_empty() {
            let mut out = Vec::with_capacity(self.spec.include_request_headers.len());
            for name in &self.spec.include_request_headers {
                if let Some(val) = req.headers.get(name)
                    && let Ok(text) = val.to_str()
                {
                    out.push((name.as_str().to_string(), text.to_string()));
                }
            }
            return out;
        }

        let mut out = Vec::with_capacity(req.headers.len());
        for (name, val) in &req.headers {
            let lower = name.as_str();
            if is_hop_by_hop_header(lower) {
                continue;
            }
            if let Ok(text) = val.to_str() {
                out.push((lower.to_string(), text.to_string()));
            }
        }
        out
    }

    /// 计算缓存键 SHA-256 摘要（纳入 Host、方法、路径与查询串防跨租户/跨资源误命中放行）。
    fn compute_cache_key(&self, session: &Session) -> [u8; 32] {
        let req = session.req_header();
        let mut hasher = Sha256::new();
        if self.spec.cache_include_method_path {
            if let Some(host) = req
                .headers
                .get(http::header::HOST)
                .and_then(|v| v.to_str().ok())
                .or_else(|| req.uri.authority().map(|a| a.as_str()))
            {
                hasher.update(host.to_ascii_lowercase().as_bytes());
            }
            hasher.update([0u8]);
            hasher.update(req.method.as_str().as_bytes());
            hasher.update([0u8]);
            hasher.update(req.uri.path().as_bytes());
            hasher.update([0u8]);
            if let Some(query) = req.uri.query() {
                hasher.update(query.as_bytes());
            }
            hasher.update([0u8]);
        }
        for header_name in &self.spec.cache_key_headers {
            hasher.update(header_name.as_str().as_bytes());
            hasher.update(b"=");
            if let Some(val) = req.headers.get(header_name) {
                hasher.update(val.as_bytes());
            }
            hasher.update([0u8]);
        }
        hasher.finalize().into()
    }

    /// 将鉴权决策应用到当前会话（放行直接注入已校验 HeaderValue，拒绝零分配复用透传头切片）。
    fn apply_decision(
        &self,
        session: &mut Session,
        ctx: &mut PluginCtx,
        decision: &AuthzDecision,
    ) -> PluginAction {
        match decision {
            AuthzDecision::Allow { inject_headers } => {
                mark_custom_auth_credentials(ctx);
                let req = session.req_header_mut();
                for (name, val) in inject_headers {
                    remove_all_req_headers(req, name);
                    let _ = req.insert_header(name.clone(), val.clone());
                }
                PluginAction::Continue
            }
            AuthzDecision::Deny {
                status,
                headers,
                body,
            } => {
                let final_body = if body.is_empty() {
                    bytes::Bytes::from_static(b"Forbidden by ExtAuthz")
                } else {
                    body.clone()
                };
                PluginAction::ShortCircuit {
                    status: *status,
                    body: final_body,
                    headers: headers.clone(),
                    reason: Some(Cow::Borrowed("外部鉴权服务拒绝访问")),
                }
            }
        }
    }
}

impl GatewayPlugin for ExtAuthzPlugin {
    fn name(&self) -> &'static str {
        META.name
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        let cache_key = self.cache.as_ref().map(|_| self.compute_cache_key(session));
        if let (Some(cache), Some(key)) = (&self.cache, cache_key)
            && let Some(cached) = cache.get(&key)
        {
            return HookOutput::Ready(Ok(self.apply_decision(session, ctx, &cached)));
        }

        let snapshot = self.build_snapshot(session, ctx);
        HookOutput::Pending(Box::pin(async move {
            let call_res = invoke_http_authz(
                &self.spec.endpoint,
                self.spec.timeout_ms,
                &snapshot,
                &self.spec.allowed_upstream_headers,
                &self.spec.allowed_client_headers_on_deny,
                self.spec.max_response_body_bytes,
            )
            .await;

            match call_res {
                Ok(decision) => {
                    let decision = Arc::new(decision);
                    if let (Some(cache), Some(key)) = (&self.cache, cache_key) {
                        cache.insert(key, Arc::clone(&decision));
                    }
                    Ok(self.apply_decision(session, ctx, &decision))
                }
                Err(err) => {
                    // 仅在最终消费处记录告警，不向上抛出（遵守禁止双重记录与故障降级原则）
                    log::warn!(
                        "ExtAuthz 外部鉴权调用异常，执行降级策略 [failure_mode_allow={}]: {err}",
                        self.spec.failure_mode_allow
                    );
                    if self.spec.failure_mode_allow {
                        Ok(PluginAction::Continue)
                    } else {
                        Ok(PluginAction::ShortCircuit {
                            status: self.spec.status_on_error,
                            body: bytes::Bytes::from_static(b"External authorization unavailable"),
                            headers: None,
                            reason: Some(Cow::Borrowed("外部鉴权服务不可用或超时")),
                        })
                    }
                }
            }
        }))
    }
}

impl GatewayPluginWithConfig for ExtAuthzPlugin {
    type Config = ExtAuthzConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        let plugin = ExtAuthzPlugin::from_config(&config)
            .map_err(|error| crate::PluginError::validation(META.name, error))?;
        Ok(Arc::new(plugin))
    }
}

crate::register_plugin!(ExtAuthzPlugin, galax_plugin_schema::ext_authz::META);
