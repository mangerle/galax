use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use galax_model::SecretString;
use http::HeaderMap;
use http::header::{HeaderName, TRANSFER_ENCODING};
use pingora::proxy::Session;

use crate::body_collector::BodyCollectStep;
use crate::context::PluginCtx;
use crate::headers::{X_APP_KEY, X_SIGNATURE, X_TIMESTAMP};
use crate::runtime::{BodyMemoryBudget, PluginBuildContext};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};

pub use galax_plugin_schema::api_signature::*;

mod replay;
mod verifier;

use replay::{REPLAY_CACHE_LIMIT, ReplayGuard};
pub(crate) use verifier::BodyDigestState;
use verifier::{ApiSignatureVerifier, SigningParts};

fn require_header<'a>(
    headers: &'a HeaderMap,
    name: &HeaderName,
    missing_msg: &str,
) -> Result<&'a str, PluginAction> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            log::debug!("ApiSignature 插件拦截: 缺少 [{}] 请求头", name.as_str());
            PluginAction::reject(401, "Unauthorized", missing_msg)
        })
}

fn extract_signature_headers(headers: &HeaderMap) -> Result<(&str, &str, &str), PluginAction> {
    let app_key = require_header(headers, &X_APP_KEY, "缺少 X-App-Key 标识")?;
    let signature = require_header(headers, &X_SIGNATURE, "缺少 X-Signature 签名")?;
    let timestamp_str = require_header(headers, &X_TIMESTAMP, "缺少 X-Timestamp 时间戳")?;
    Ok((app_key, signature, timestamp_str))
}

fn validate_timestamp(timestamp_str: &str, clock_skew_seconds: u64) -> Result<(), PluginAction> {
    let req_timestamp = timestamp_str.parse::<u64>().map_err(|_| {
        log::debug!("ApiSignature 插件拦截: X-Timestamp 格式无效 [{timestamp_str}]");
        PluginAction::reject(400, "Bad Request", "X-Timestamp 格式无效")
    })?;
    let current_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let diff = current_time.abs_diff(req_timestamp);
    if diff > clock_skew_seconds {
        log::debug!(
            "ApiSignature 插件拦截: 签名时间戳过期，当前时间：{current_time}，请求时间：{req_timestamp}，相差：{diff}秒"
        );
        return Err(PluginAction::reject(
            401,
            "Unauthorized",
            "请求时间戳超出时钟偏差窗口，已被视为重放攻击",
        ));
    }
    Ok(())
}

/// 在栈上按十六进制字符逐字节比较摘要与声明值，避免每请求分配 hex String。
fn digest_matches_hex(digest: &[u8; 32], declared_hex: &str) -> bool {
    let declared = declared_hex.as_bytes();
    if declared.len() != 64 {
        return false;
    }
    const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
    for (idx, byte) in digest.iter().enumerate() {
        let hi = HEX_UPPER[(byte >> 4) as usize];
        let lo = HEX_UPPER[(byte & 0x0F) as usize];
        if !declared[idx * 2].eq_ignore_ascii_case(&hi)
            || !declared[idx * 2 + 1].eq_ignore_ascii_case(&lo)
        {
            return false;
        }
    }
    true
}

pub struct ApiSignaturePlugin {
    clock_skew_seconds: u64,
    verifier: ApiSignatureVerifier,
    require_body_sha256: bool,
    replay_guard: ReplayGuard,
    body_buffer_limit: usize,
    body_budget: BodyMemoryBudget,
}

impl ApiSignaturePlugin {
    /// 供单元测试直接构造 HMAC-SHA256 模式插件实例。
    pub fn new(
        clock_skew_seconds: u64,
        app_secrets: HashMap<String, String>,
        require_body_sha256: bool,
        body_buffer_limit: usize,
    ) -> Self {
        Self::with_replay_capacity(
            clock_skew_seconds,
            app_secrets,
            require_body_sha256,
            body_buffer_limit,
            REPLAY_CACHE_LIMIT,
        )
    }

    /// 按指定防重放缓存容量构造 HMAC-SHA256 插件实例（供高密度容量与并发测试复用）。
    pub(crate) fn with_replay_capacity(
        clock_skew_seconds: u64,
        app_secrets: HashMap<String, String>,
        require_body_sha256: bool,
        body_buffer_limit: usize,
        replay_capacity: u64,
    ) -> Self {
        let replay_ttl = Duration::from_secs(clock_skew_seconds.max(1));
        let secrets = app_secrets
            .into_iter()
            .map(|(k, v)| (k, SecretString::new(v)))
            .collect();
        Self {
            clock_skew_seconds,
            verifier: ApiSignatureVerifier::HmacSha256(secrets),
            require_body_sha256,
            replay_guard: ReplayGuard::new(replay_capacity, replay_ttl),
            body_buffer_limit,
            body_budget: BodyMemoryBudget::default(),
        }
    }

    /// 测试兼容入口：按 `(app_key, timestamp, signature)` 计算摘要并原子查重。
    #[cfg(test)]
    fn check_and_record_replay(&self, app_key: &str, timestamp_str: &str, signature: &str) -> bool {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(app_key.as_bytes());
        hasher.update(b"\n");
        hasher.update(timestamp_str.as_bytes());
        hasher.update(b"\n");
        hasher.update(signature.as_bytes());
        let key: [u8; 32] = hasher.finalize().into();
        self.replay_guard.check_and_record(key)
    }

    fn authenticate_request(&self, session: &Session, ctx: &mut PluginCtx) -> PluginAction {
        let req_header = session.req_header();
        let headers = &req_header.headers;

        let (app_key, signature, timestamp_str) = match extract_signature_headers(headers) {
            Ok(v) => v,
            Err(action) => return action,
        };
        if let Err(action) = validate_timestamp(timestamp_str, self.clock_skew_seconds) {
            return action;
        }
        let body_digest = self.verifier.body_digest_header(headers);
        let parts = SigningParts::build(session, ctx, app_key, timestamp_str, body_digest);

        let replay_key = match self.verifier.verify(&parts, app_key, signature) {
            Ok(key) => key,
            Err(action) => return action,
        };
        if self.replay_guard.check_and_record(replay_key) {
            log::debug!("ApiSignature 插件拦截: 检测到窗口内重放请求 [app_key={app_key}]");
            return PluginAction::reject(
                401,
                "Unauthorized",
                "检测到请求重放,请重新计算时间戳与签名后重试",
            );
        }

        super::mark_custom_auth_credentials(ctx);

        if self.require_body_sha256 && body_digest.is_none() {
            let method = req_header.method.as_str();
            let declares_body = crate::parse_content_length(headers)
                .is_some_and(|length| length > 0)
                || headers.contains_key(TRANSFER_ENCODING);
            if declares_body || matches!(method, "POST" | "PUT" | "PATCH" | "DELETE") {
                let header_name = self.verifier.digest_header_name().as_str();
                log::debug!(
                    "ApiSignature 插件拦截: require_body_sha256 开启但缺少 [{header_name}] [app_key={app_key}]"
                );
                return PluginAction::reject(
                    401,
                    "Unauthorized",
                    "require_body_sha256 开启时,携带请求体的请求必须提供对应摘要头",
                );
            }
        }

        if body_digest.is_some() {
            if let Some(hint) = crate::parse_content_length(headers) {
                super::body_pipeline::hint_request_body_capacity(ctx, hint);
            }
            ctx.set_state(self.verifier.new_body_digest_state());
        }

        PluginAction::Continue
    }
}

impl GatewayPlugin for ApiSignaturePlugin {
    fn name(&self) -> &'static str {
        META.name
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::REQUEST_BODY_FILTER
    }

    fn needs_original_path(&self) -> bool {
        true
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready(Ok(self.authenticate_request(session, ctx)))
    }

    fn request_body_filter<'a>(
        &'a self,
        session: &'a mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            if !ctx.has_state::<BodyDigestState>() {
                if self.require_body_sha256
                    && body.as_ref().is_some_and(|chunk| !chunk.is_empty())
                    && self
                        .verifier
                        .body_digest_header(&session.req_header().headers)
                        .is_none()
                {
                    let header_name = self.verifier.digest_header_name().as_str();
                    log::warn!("ApiSignature 插件拦截: 检测到未声明 [{header_name}] 的真实请求体");
                    return Ok(PluginAction::reject(
                        401,
                        "Unauthorized",
                        "require_body_sha256 开启时,携带请求体的请求必须提供对应摘要头",
                    ));
                }
                return Ok(PluginAction::Continue);
            }
            let Some(state) = ctx.get_state_mut::<BodyDigestState>() else {
                return Ok(PluginAction::Continue);
            };
            if let Some(b) = body.as_ref() {
                state.update(b.as_ref());
            }
            let collected = match super::body_pipeline::drive_shared_request_body(
                ctx,
                self.body_buffer_limit,
                self.body_budget.clone(),
                body,
                end_of_stream,
            ) {
                BodyCollectStep::Buffering => return Ok(PluginAction::Continue),
                BodyCollectStep::ShortCircuit(action) => {
                    let _ = ctx.take_state::<BodyDigestState>();
                    return Ok(action);
                }
                BodyCollectStep::Completed(buf) => buf,
            };
            let Some(state) = ctx.take_state::<BodyDigestState>() else {
                log::warn!("ApiSignature 插件: 请求结束时请求体哈希器缺失,跳过摘要校验");
                return Ok(PluginAction::Continue);
            };
            let digest = state.finalize();
            let declared = self
                .verifier
                .body_digest_header(&session.req_header().headers)
                .unwrap_or("");
            if !digest_matches_hex(&digest, declared) {
                log::warn!("ApiSignature 插件拦截: 请求体摘要不匹配 [app_key 已验签通过]");
                return Ok(PluginAction::reject(
                    401,
                    "Unauthorized",
                    "请求体摘要与声明值不一致,请求体被篡改",
                ));
            }
            if !collected.is_empty() {
                *body = Some(collected);
            }
            Ok(PluginAction::Continue)
        })())
    }
}

impl GatewayPluginWithConfig for ApiSignaturePlugin {
    type Config = ApiSignatureConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Self::create_with_config_and_context(config, &PluginBuildContext::default())
    }

    fn create_with_config_and_context(
        config: Self::Config,
        context: &PluginBuildContext,
    ) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        validate_config(&config)
            .map_err(|error| crate::PluginError::validation(META.name, error))?;
        let verifier = ApiSignatureVerifier::from_config(&config)
            .map_err(|error| crate::PluginError::construction(META.name, error))?;
        let require_body_sha256 = require_body_sha256(&config);
        let clock_skew_seconds = config.clock_skew_seconds.unwrap_or(300);
        let body_buffer_limit = config
            .max_body_buffer_bytes
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(BODY_BUFFER_LIMIT);
        Ok(Arc::new(ApiSignaturePlugin {
            clock_skew_seconds,
            verifier,
            require_body_sha256,
            replay_guard: ReplayGuard::new(
                REPLAY_CACHE_LIMIT,
                Duration::from_secs(clock_skew_seconds.max(1)),
            ),
            body_buffer_limit,
            body_budget: context.body_budget(),
        }))
    }
}

crate::register_plugin!(ApiSignaturePlugin, galax_plugin_schema::api_signature::META);

#[cfg(test)]
mod tests;
