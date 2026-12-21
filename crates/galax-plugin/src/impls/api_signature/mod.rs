use crate::body_collector::BodyCollectStep;
use crate::context::{PluginCtx, RequestInfo};
use crate::headers::{X_APP_KEY, X_BODY_SHA256, X_SIGNATURE, X_TIMESTAMP};
use crate::runtime::{BodyMemoryBudget, PluginBuildContext};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use galax_model::url_util::hex_val;
use hmac::{Hmac, KeyInit, Mac};
use http::header::HeaderName;
use mini_moka::sync::Cache;
use parking_lot::Mutex;
use pingora::proxy::Session;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use galax_plugin_schema::api_signature::*;

type HmacSha256 = Hmac<Sha256>;

/// 请求级流式摘要校验状态（由请求级共享缓冲器统一纳入全局 `BodyMemoryBudget` 管控）
pub(crate) struct BodyDigestState {
    hasher: Sha256,
}

/// 防重放缓存条目上限:通过 `mini_moka` 有界 TTL 缓存实现 O(1) 驱逐与过期淘汰,
/// 避免缓存满载时扫描全表导致 CPU DoS。
const REPLAY_CACHE_LIMIT: u64 = 100_000;

/// 防重放原子查重与写入的分片锁数量（2 的幂，按 SHA-256 首字节位与路由）。
const REPLAY_SHARD_COUNT: usize = 64;

/// 原子防重放守护器：结合 `mini_moka` 有界 TTL 缓存与 64 分片轻量互斥锁，
/// 保证同一签名摘要的「查重 -> 写入」严格线性化，杜绝高并发 TOCTOU 重放穿透。
struct ReplayGuard {
    cache: Cache<[u8; 32], ()>,
    shards: [Mutex<()>; REPLAY_SHARD_COUNT],
}

impl ReplayGuard {
    fn new(capacity: u64, ttl: Duration) -> Self {
        let cache = Cache::builder()
            .max_capacity(capacity)
            .time_to_live(ttl)
            .build();
        let shards = std::array::from_fn(|_| Mutex::new(()));
        Self { cache, shards }
    }

    /// 原子检查并登记签名摘要；返回 `true` 表示窗口内已存在（重放）。
    fn check_and_record(&self, key: [u8; 32]) -> bool {
        let shard = &self.shards[(key[0] as usize) & (REPLAY_SHARD_COUNT - 1)];
        let _guard = shard.lock();
        if self.cache.get(&key).is_some() {
            return true;
        }
        self.cache.insert(key, ());
        false
    }
}

fn require_header<'a>(
    headers: &'a http::HeaderMap,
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

/// 提取并校验三个必填签名头:AppKey、签名、时间戳。缺失则返回 401 拦截动作。
fn extract_signature_headers(
    headers: &http::HeaderMap,
) -> Result<(&str, &str, &str), PluginAction> {
    let app_key = require_header(headers, &X_APP_KEY, "缺少 X-App-Key 标识")?;
    let signature = require_header(headers, &X_SIGNATURE, "缺少 X-Signature 签名")?;
    let timestamp_str = require_header(headers, &X_TIMESTAMP, "缺少 X-Timestamp 时间戳")?;
    Ok((app_key, signature, timestamp_str))
}

/// 校验时间戳:格式合法且在时钟偏差窗口内,防止**窗口外**的重放。
///
/// 注意:单靠时间戳无法阻止窗口内(默认 300s)的任意重放——完整签名随
/// 请求一起被捕获后,在时间戳窗口内重复发送仍会通过校验。真正的防重放
/// 需要服务端 nonce/一次性使用记录(短期去重缓存须有界)。本插件只承诺
/// 新鲜度校验,不宣称防重放。非法或过期则返回拦截动作。
fn validate_timestamp(timestamp_str: &str, clock_skew_seconds: u64) -> Result<(), PluginAction> {
    let req_timestamp = timestamp_str.parse::<u64>().map_err(|_| {
        log::debug!(
            "ApiSignature 插件拦截: X-Timestamp 格式无效 [{}]",
            timestamp_str
        );
        PluginAction::reject(400, "Bad Request", "X-Timestamp 格式无效")
    })?;
    let current_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let diff = current_time.abs_diff(req_timestamp);
    if diff > clock_skew_seconds {
        log::debug!(
            "ApiSignature 插件拦截: 签名时间戳过期，当前时间：{}，请求时间：{}，相差：{}秒",
            current_time,
            req_timestamp,
            diff
        );
        return Err(PluginAction::reject(
            401,
            "Unauthorized",
            "请求时间戳超出时钟偏差窗口，已被视为重放攻击",
        ));
    }
    Ok(())
}

/// 将客户端 hex 签名解码为 32 字节。长度或字符非法则返回拦截动作。
/// HMAC-SHA256 输出 32 字节,hex 编码后固定 64 个字符,栈上解码无堆分配。
fn decode_signature(signature: &str, app_key: &str) -> Result<[u8; 32], PluginAction> {
    let sig_bytes = signature.as_bytes();
    if sig_bytes.len() != 64 {
        log::debug!(
            "ApiSignature 插件拦截: X-Signature 长度无效，AppKey=[{}]",
            app_key
        );
        return Err(PluginAction::reject(
            401,
            "Unauthorized",
            "API 签名格式无效",
        ));
    }
    let mut decoded_sig = [0u8; 32];
    for i in 0..32 {
        match (hex_val(sig_bytes[i * 2]), hex_val(sig_bytes[i * 2 + 1])) {
            (Some(hi), Some(lo)) => decoded_sig[i] = (hi << 4) | lo,
            _ => {
                log::debug!(
                    "ApiSignature 插件拦截: X-Signature 包含非法 hex 字符，AppKey=[{}]",
                    app_key
                );
                return Err(PluginAction::reject(
                    401,
                    "Unauthorized",
                    "API 签名格式无效",
                ));
            }
        }
    }
    Ok(decoded_sig)
}

pub struct ApiSignaturePlugin {
    // 允许的时间偏差窗口（秒），例如 300 秒（5分钟）
    clock_skew_seconds: u64,
    // AppKey 到 AppSecret 的映射表
    app_secrets: HashMap<String, String>,
    // 是否强制带 body 的方法必须声明 X-Body-Sha256(默认 false,见配置注释)
    require_body_sha256: bool,
    // 防重放守护器:SHA-256(app_key|timestamp|signature) 定长 32 字节摘要 -> 原子查重与登记。
    // 使用定长 `[u8; 32]` 替代动态 `String` 键，彻底消除每请求 `format!` 堆分配。
    replay_guard: ReplayGuard,
    // 声明 X-Body-Sha256 时请求体的缓冲上限(见配置 max_body_buffer_bytes)
    body_buffer_limit: usize,
    // 全局请求体内存预算单元格（防止高并发 X-Body-Sha256 缓冲绕过全局内存水位引发 OOM）
    body_budget: BodyMemoryBudget,
}

impl ApiSignaturePlugin {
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

    fn with_replay_capacity(
        clock_skew_seconds: u64,
        app_secrets: HashMap<String, String>,
        require_body_sha256: bool,
        body_buffer_limit: usize,
        replay_capacity: u64,
    ) -> Self {
        let replay_ttl = Duration::from_secs(clock_skew_seconds.max(1));
        let replay_guard = ReplayGuard::new(replay_capacity, replay_ttl);
        Self {
            clock_skew_seconds,
            app_secrets,
            require_body_sha256,
            replay_guard,
            body_buffer_limit,
            body_budget: BodyMemoryBudget::default(),
        }
    }

    /// 以已验签通过的签名字节摘要作为防重放键执行原子查重登记。
    /// 返回 `true` 表示命中窗口内重放，调用方应拒绝。
    fn check_and_record_replay_digest(&self, digest: [u8; 32]) -> bool {
        self.replay_guard.check_and_record(digest)
    }

    /// 测试兼容入口：按 `(app_key, timestamp, signature)` 计算摘要并查重。
    #[cfg(test)]
    fn check_and_record_replay(&self, app_key: &str, timestamp_str: &str, signature: &str) -> bool {
        let mut hasher = Sha256::new();
        hasher.update(app_key.as_bytes());
        hasher.update(b"\n");
        hasher.update(timestamp_str.as_bytes());
        hasher.update(b"\n");
        hasher.update(signature.as_bytes());
        let key: [u8; 32] = hasher.finalize().into();
        self.check_and_record_replay_digest(key)
    }

    /// 构造请求头签名的 HMAC-SHA256 计算器（覆盖原始路径、原始 Query 与可选请求体摘要）。
    fn build_request_hmac(
        &self,
        session: &Session,
        ctx: &PluginCtx,
        app_key: &str,
        timestamp_str: &str,
        body_sha256: Option<&str>,
    ) -> Result<HmacSha256, PluginAction> {
        let secret = self.app_secrets.get(app_key).ok_or_else(|| {
            log::debug!(
                "ApiSignature 插件拦截: 未识别的 AppKey [app_key={}]",
                app_key
            );
            PluginAction::reject(401, "Unauthorized", "未识别的 AppKey")
        })?;
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).map_err(|e| {
            log::error!("ApiSignature 插件内部错误: 构造 HMAC 失败: {:?}", e);
            PluginAction::reject(500, "Internal Server Error", "网关签名校验初始化失败")
        })?;
        let req_header = session.req_header();
        let req_uri = &req_header.uri;
        let sign_path = ctx.original_path().unwrap_or(req_uri.path());
        let sign_query = crate::impls::original_query(ctx).unwrap_or(req_uri.query().unwrap_or(""));

        mac.update(app_key.as_bytes());
        mac.update(b"\n");
        mac.update(timestamp_str.as_bytes());
        mac.update(b"\n");
        mac.update(req_header.method.as_str().as_bytes());
        mac.update(b"\n");
        mac.update(
            req_header
                .headers
                .get(http::header::HOST)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .as_bytes(),
        );
        mac.update(b"\n");
        mac.update(sign_path.as_bytes());
        mac.update(b"\n");
        mac.update(sign_query.as_bytes());
        if let Some(h) = body_sha256 {
            mac.update(b"\n");
            mac.update(h.as_bytes());
        }
        Ok(mac)
    }

    /// 完整执行请求阶段签名校验、防重放检查与可选请求体摘要初始化。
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
        let body_sha256 = headers
            .get(&X_BODY_SHA256)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mac = match self.build_request_hmac(session, ctx, app_key, timestamp_str, body_sha256) {
            Ok(mac) => mac,
            Err(action) => return action,
        };
        let decoded_sig = match decode_signature(signature, app_key) {
            Ok(b) => b,
            Err(action) => return action,
        };
        if mac.verify_slice(&decoded_sig).is_err() {
            log::debug!("ApiSignature 插件拦截: 签名不匹配 [app_key={}]", app_key);
            return PluginAction::reject(401, "Unauthorized", "API 签名验证不通过");
        }
        if self.check_and_record_replay_digest(decoded_sig) {
            log::debug!(
                "ApiSignature 插件拦截: 检测到窗口内重放请求 [app_key={}]",
                app_key
            );
            return PluginAction::reject(
                401,
                "Unauthorized",
                "检测到请求重放,请重新计算时间戳与签名后重试",
            );
        }

        super::mark_custom_auth_credentials(ctx);

        if self.require_body_sha256 && body_sha256.is_none() {
            let method = req_header.method.as_str();
            let declares_body = crate::parse_content_length(&req_header.headers)
                .is_some_and(|length| length > 0)
                || req_header
                    .headers
                    .contains_key(http::header::TRANSFER_ENCODING);
            if declares_body || matches!(method, "POST" | "PUT" | "PATCH" | "DELETE") {
                log::debug!(
                    "ApiSignature 插件拦截: require_body_sha256 开启但请求缺少 X-Body-Sha256 [app_key={}]",
                    app_key
                );
                return PluginAction::reject(
                    401,
                    "Unauthorized",
                    "require_body_sha256 开启时,携带请求体的请求必须提供 X-Body-Sha256",
                );
            }
        }

        if body_sha256.is_some() {
            if let Some(hint) = crate::parse_content_length(headers) {
                super::body_pipeline::hint_request_body_capacity(ctx, hint);
            }
            ctx.set_state(BodyDigestState {
                hasher: Sha256::new(),
            });
        }

        PluginAction::Continue
    }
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
            use sha2::Digest;

            if !ctx.has_state::<BodyDigestState>() {
                // 声明方式之外的真实请求体（如 GET/HEAD 携带 chunked 或 HTTP/2 DATA）
                // 同样不得绕过摘要强制校验。
                if self.require_body_sha256 && body.as_ref().is_some_and(|chunk| !chunk.is_empty())
                {
                    log::debug!("ApiSignature 插件拦截: 未声明 X-Body-Sha256 的请求实际携带请求体");
                    *body = None;
                    return Ok(PluginAction::reject(
                        401,
                        "Unauthorized",
                        "携带请求体的请求必须提供 X-Body-Sha256",
                    ));
                }
                return Ok(PluginAction::Continue);
            }
            let Some(state) = ctx.get_state_mut::<BodyDigestState>() else {
                return Ok(PluginAction::Continue);
            };
            if let Some(b) = body.as_ref() {
                state.hasher.update(b.as_ref());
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
                BodyCollectStep::Completed(bytes) => bytes,
            };
            let Some(state) = ctx.take_state::<BodyDigestState>() else {
                log::warn!("ApiSignature 插件: 请求结束时请求体哈希器缺失,跳过摘要校验");
                return Ok(PluginAction::Continue);
            };
            let digest: [u8; 32] = state.hasher.finalize().into();
            let declared = session
                .req_header()
                .headers
                .get(&X_BODY_SHA256)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .unwrap_or("");
            if !digest_matches_hex(&digest, declared) {
                log::warn!("ApiSignature 插件拦截: 请求体摘要不匹配 [app_key 已验签通过]");
                return Ok(PluginAction::reject(
                    401,
                    "Unauthorized",
                    "请求体摘要与 X-Body-Sha256 不一致,请求体被篡改",
                ));
            }
            // 无 body 请求(GET 等,end_of_stream 即到)不得注入空 body 块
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
        let require_body_sha256 = require_body_sha256(&config);
        let mut plugin = ApiSignaturePlugin::new(
            config.clock_skew_seconds.unwrap_or(300),
            config.app_secrets,
            require_body_sha256,
            config
                .max_body_buffer_bytes
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(BODY_BUFFER_LIMIT),
        );
        plugin.body_budget = context.body_budget();
        Ok(Arc::new(plugin))
    }
}

crate::register_plugin!(ApiSignaturePlugin, galax_plugin_schema::api_signature::META);

#[cfg(test)]
mod tests;
