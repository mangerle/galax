use crate::body_collector::BodyCollectStep;
use crate::context::PluginCtx;
use crate::headers::X_BODY_SHA256;
use crate::runtime::{BodyBudgetCell, PluginBuildContext};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use galax_model::url_util::hex_val;
use hmac::{Hmac, KeyInit, Mac};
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
    name: &str,
    missing_msg: &str,
) -> Result<&'a str, PluginAction> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            log::warn!("ApiSignature 插件拦截: 缺少 [{}] 请求头", name);
            PluginAction::reject(401, "Unauthorized", missing_msg)
        })
}

/// 提取并校验三个必填签名头:AppKey、签名、时间戳。缺失则返回 401 拦截动作。
fn extract_signature_headers(
    headers: &http::HeaderMap,
) -> Result<(&str, &str, &str), PluginAction> {
    let app_key = require_header(headers, "X-App-Key", "缺少 X-App-Key 标识")?;
    let signature = require_header(headers, "X-Signature", "缺少 X-Signature 签名")?;
    let timestamp_str = require_header(headers, "X-Timestamp", "缺少 X-Timestamp 时间戳")?;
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
        log::warn!(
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
        log::warn!(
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
        log::warn!(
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
                log::warn!(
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
    body_budget: BodyBudgetCell,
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
            body_budget: BodyBudgetCell::default(),
        }
    }

    /// 防重放检查 + 记录(分片锁保护单次原子「查重 → 拒绝或记录」)。
    /// 返回 `true` 表示命中窗口内重放,调用方应拒绝。
    ///
    /// 使用 SHA-256 摘要作为定长 32 字节缓存键，零堆分配。
    fn check_and_record_replay(&self, app_key: &str, timestamp_str: &str, signature: &str) -> bool {
        let mut hasher = Sha256::new();
        hasher.update(app_key.as_bytes());
        hasher.update(b"\n");
        hasher.update(timestamp_str.as_bytes());
        hasher.update(b"\n");
        hasher.update(signature.as_bytes());
        let key: [u8; 32] = hasher.finalize().into();
        self.replay_guard.check_and_record(key)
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

    fn attach_build_context(&self, context: &PluginBuildContext) {
        self.body_budget.set(context.body_budget());
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            let headers = &session.req_header().headers;

            // 1. 提取必填头:AppKey、签名、时间戳
            let (app_key, signature, timestamp_str) = match extract_signature_headers(headers) {
                Ok(v) => v,
                Err(action) => return Ok(action),
            };

            // 2. 校验时间戳新鲜度(防窗口外重放;窗口内重放需 nonce,见
            //    validate_timestamp 注释)
            if let Err(action) = validate_timestamp(timestamp_str, self.clock_skew_seconds) {
                return Ok(action);
            }

            // 3. 获取对应的 AppSecret
            let secret = match self.app_secrets.get(app_key) {
                Some(s) => s,
                None => {
                    log::warn!(
                        "ApiSignature 插件拦截: 未识别的 AppKey [app_key={}]",
                        app_key
                    );
                    return Ok(PluginAction::reject(401, "Unauthorized", "未识别的 AppKey"));
                }
            };

            // 4. 零分配材料拼接：逐段 update 代替 format! 的临时堆分配
            // 签名材料拼装规则(v2,见 docs/plugin_usage.md):
            //   AppKey + "\n" + Timestamp + "\n" + Method + "\n" + Host + "\n"
            //   + Path + "\n" + QueryString(若有) + [ "\n" + X-Body-Sha256(若有) ]
            // 覆盖 HTTP 方法 / Host / 请求体摘要,防止换方法重放、跨域重放与篡改 body。
            //
            // 路径必须用客户端**实际发送**的原始路径:路由内置 strip_prefix/strip_index
            // 改写发生在插件链之前,此时 session URI 已是改写后的路径,直接用它验签
            // 会使 strip 路由上的所有签名请求 401。ctx.original_path 在改写前由
            // 网关快照(见 PluginCtx::original_path),无改写时保持 None 回落当前路径。
            let req_header = session.req_header();
            let req_uri = &req_header.uri;
            let sign_path = ctx.original_path().unwrap_or(req_uri.path());
            let body_sha256 = req_header
                .headers
                .get(&X_BODY_SHA256)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut mac = match HmacSha256::new_from_slice(secret.as_bytes()) {
                Ok(m) => m,
                Err(e) => {
                    log::error!("ApiSignature 插件内部错误: 构造 HMAC 失败: {:?}", e);
                    return Ok(PluginAction::reject(
                        500,
                        "Internal Server Error",
                        "网关签名校验初始化失败",
                    ));
                }
            };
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
            // query 同样以客户端实际发送的原始值为准:ApiKey/Jwt 的凭证剥离
            // (hide_credentials)会移除 query 中的凭证参数,若本插件排在其后,
            // 当前 query 已与客户端签名时的材料不一致,必现 401。剥离插件在
            // 动手前快照原始 query 到 ctx.original_query(见 PluginCtx)。
            let sign_query = ctx
                .original_query()
                .unwrap_or(req_uri.query().unwrap_or(""));
            mac.update(sign_query.as_bytes());
            if let Some(h) = body_sha256 {
                mac.update(b"\n");
                mac.update(h.as_bytes());
            }

            // 5. hex 解码客户端签名到栈上 [u8; 32]
            let decoded_sig = match decode_signature(signature, app_key) {
                Ok(b) => b,
                Err(action) => return Ok(action),
            };

            // 6. 恒定时间（constant-time）签名比对，防御时序攻击
            // verify_slice 内部使用 subtle crate 的 ConstantTimeEq，无论字节差异在何处耗时均相同
            if mac.verify_slice(&decoded_sig).is_err() {
                // 日志不记录正确签名，防止签名信息泄露给有日志访问权限的人
                log::warn!("ApiSignature 插件拦截: 签名不匹配 [app_key={}]", app_key);
                return Ok(PluginAction::reject(
                    401,
                    "Unauthorized",
                    "API 签名验证不通过",
                ));
            }

            // 6.5 防重放:同一 (app_key, timestamp, signature) 在时钟偏差窗口内只放行
            // 一次。若只做时间戳新鲜度校验,捕获一次有效签名请求即可在窗口内
            // 任意重放(对写接口等于重复执行同一笔操作)。缓存键含完整签名——只有
            // 验签通过的请求才入缓存,攻击者无法用伪造请求预填;客户端重试须换新
            // 时间戳重新签名(与常见云厂商签名协议一致)。
            if self.check_and_record_replay(app_key, timestamp_str, signature) {
                log::warn!(
                    "ApiSignature 插件拦截: 检测到窗口内重放请求 [app_key={}]",
                    app_key
                );
                return Ok(PluginAction::reject(
                    401,
                    "Unauthorized",
                    "检测到请求重放,请重新计算时间戳与签名后重试",
                ));
            }

            ctx.mark_custom_auth_credentials();

            // 7. require_body_sha256 开启时:带 body 的方法必须声明 X-Body-Sha256。
            //    默认关闭(兼容既有客户端——body 摘要本就是可选的签名材料);开启后
            //    POST/PUT/PATCH/DELETE 未声明摘要即拒绝,保证请求体落在签名覆盖内,
            //    否则 body 可被篡改后重放而签名仍通过(校验在 8 步的 body 过滤器完成)。
            if self.require_body_sha256 && body_sha256.is_none() {
                let method = req_header.method.as_str();
                if matches!(method, "POST" | "PUT" | "PATCH" | "DELETE") {
                    log::warn!(
                        "ApiSignature 插件拦截: require_body_sha256 开启但请求缺少 X-Body-Sha256 [app_key={}]",
                        app_key
                    );
                    return Ok(PluginAction::reject(
                        401,
                        "Unauthorized",
                        "require_body_sha256 开启时,带请求体的方法必须携带 X-Body-Sha256",
                    ));
                }
            }

            // 8. 客户端声明了 X-Body-Sha256:初始化流式哈希器,
            //    在 request_body_filter 结束块时校验实际请求体摘要一致。
            if body_sha256.is_some() {
                if let Some(hint) = crate::parse_content_length(&req_header.headers) {
                    ctx.hint_request_body_capacity(hint);
                }
                ctx.set_state(BodyDigestState {
                    hasher: Sha256::new(),
                });
            }

            Ok(PluginAction::Continue)
        })())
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

            let Some(state) = ctx.get_state_mut::<BodyDigestState>() else {
                return Ok(PluginAction::Continue);
            };
            if let Some(b) = body.as_ref() {
                state.hasher.update(b.as_ref());
            }
            let collected = match ctx.drive_shared_request_body(
                "ApiSignature",
                self.body_buffer_limit,
                self.body_budget.get(),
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
            let digest = state.hasher.finalize();
            let actual = galax_model::url_util::bytes_to_hex(&digest);
            let declared = session
                .req_header()
                .headers
                .get(&X_BODY_SHA256)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .unwrap_or("");
            if !actual.eq_ignore_ascii_case(declared) {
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
        validate_config(&config)
            .map_err(|error| crate::PluginError::validation(META.name, error))?;
        Ok(Arc::new(ApiSignaturePlugin::new(
            config.clock_skew_seconds.unwrap_or(300),
            config.app_secrets,
            config.require_body_sha256.unwrap_or(false),
            config
                .max_body_buffer_bytes
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(BODY_BUFFER_LIMIT),
        )))
    }
}

crate::register_plugin!(ApiSignaturePlugin, galax_plugin_schema::api_signature::META);

#[cfg(test)]
mod tests;
