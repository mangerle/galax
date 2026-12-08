use crate::context::GatewayCtx;
use crate::traits::{GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginPhases};
use async_trait::async_trait;
use galax_common::url_util::hex_val;
use hmac::{Hmac, Mac};
use mini_moka::sync::Cache;
use pingora::proxy::Session;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type HmacSha256 = Hmac<Sha256>;

/// 请求级流式摘要校验状态（存放于 `GatewayCtx::protocol_states`，避免污染公共上下文）
struct BodyDigestState {
    hasher: Sha256,
    buffer: Vec<u8>,
}

/// 声明 `X-Body-Sha256` 时请求体的默认缓冲上限（10MiB）：摘要校验通过前不转发任何块,
/// 请求体需整体驻留内存,必须设上限防高并发 OOM(超限直接 413 拒绝;路由侧
/// BodySizeLimit 插件可在本插件之前按需限制更小的总大小,或通过 `max_body_buffer_bytes` 调整)。
const BODY_BUFFER_LIMIT: usize = 10 * 1024 * 1024;

/// 防重放缓存条目上限:通过 `mini_moka` 有界 TTL 缓存实现 O(1) 驱逐与过期淘汰,
/// 避免缓存满载时扫描全表导致 CPU DoS。
const REPLAY_CACHE_LIMIT: u64 = 100_000;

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
    // 防重放缓存:(app_key|timestamp|signature) -> 首次验签时刻。
    // 基于 mini_moka 有界 TTL 缓存的防重放表:
    // 仅已验签通过的请求会入缓存;窗口内(clock_skew)重复发送即拒绝,
    // 到期自动惰性过期,超限由 TinyLFU O(1) 淘汰,避免全表扫描排序导致 CPU DoS。
    replay_cache: Cache<String, ()>,
    // 声明 X-Body-Sha256 时请求体的缓冲上限(见配置 max_body_buffer_bytes)
    body_buffer_limit: usize,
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
        let replay_cache = Cache::builder()
            .max_capacity(replay_capacity)
            .time_to_live(replay_ttl)
            .build();
        Self {
            clock_skew_seconds,
            app_secrets,
            require_body_sha256,
            replay_cache,
            body_buffer_limit,
        }
    }

    /// 防重放检查 + 记录(单次调用内完成「查重 → 拒绝或记录」)。
    /// 返回 `true` 表示命中窗口内重放,调用方应拒绝。
    ///
    /// 缓存键含完整签名,只有验签通过的请求才会到达此处,攻击者无法用伪造
    /// 请求预填缓存。
    fn check_and_record_replay(&self, key: String) -> bool {
        if self.replay_cache.get(&key).is_some() {
            return true;
        }
        self.replay_cache.insert(key, ());
        false
    }
}

#[async_trait]
impl GatewayPlugin for ApiSignaturePlugin {
    fn name(&self) -> &str {
        "ApiSignature"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::REQUEST_BODY_FILTER
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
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
        // 网关快照(见 GatewayCtx::original_path),无改写时保持 None 回落当前路径。
        let req_header = session.req_header();
        let req_uri = &req_header.uri;
        let sign_path = ctx.original_path.as_deref().unwrap_or(req_uri.path());
        let body_sha256 = req_header
            .headers
            .get("X-Body-Sha256")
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
        // 动手前快照原始 query 到 ctx.original_query(见 GatewayCtx)。
        let sign_query = ctx
            .original_query
            .as_deref()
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
        // 一次。旧实现只做时间戳新鲜度校验,捕获一次有效签名请求即可在窗口内
        // 任意重放(对写接口等于重复执行同一笔操作)。缓存键含完整签名——只有
        // 验签通过的请求才入缓存,攻击者无法用伪造请求预填;客户端重试须换新
        // 时间戳重新签名(与常见云厂商签名协议一致)。
        let replay_key = format!("{app_key}\n{timestamp_str}\n{signature}");
        if self.check_and_record_replay(replay_key) {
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

        ctx.has_auth_credentials = true;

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
            ctx.set_state(BodyDigestState {
                hasher: Sha256::new(),
                buffer: Vec::new(),
            });
        }

        Ok(PluginAction::Continue)
    }

    async fn request_body_filter(
        &self,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        use sha2::Digest;

        let Some(state) = ctx.get_state_mut::<BodyDigestState>() else {
            return Ok(PluginAction::Continue);
        };
        if let Some(b) = body.as_ref() {
            state.hasher.update(b.as_ref());
            // 缓冲模式:校验通过前扣住全部请求块,不向转发管道放行——
            // pingora 边读边发,若逐块转发,摘要校验只在最后一帧才来得及,
            // 篡改内容已到达上游并可能已被执行(如 POST /transfer),「防篡改」
            // 承诺不成立。校验通过后由结束块一次性注入完整缓冲体。
            // 先检查再扩展(饱和加法防溢出):超限时立即释放已缓冲内存并拒绝。
            if state.buffer.len().saturating_add(b.len()) > self.body_buffer_limit {
                let _ = ctx.take_state::<BodyDigestState>();
                log::warn!(
                    "ApiSignature 插件拦截: 请求体超过摘要校验缓冲上限({})",
                    self.body_buffer_limit
                );
                return Ok(PluginAction::reject(
                    413,
                    "Payload Too Large",
                    "请求体超过 X-Body-Sha256 校验的缓冲上限",
                ));
            }
            state.buffer.extend_from_slice(b.as_ref());
        }
        if end_of_stream {
            // 正常情况下状态在签名校验通过且声明了 X-Body-Sha256 时初始化,
            // 此处若缺失(如未来重构改变了初始化点)不 panic,记录 warn 后跳过校验
            let Some(state) = ctx.take_state::<BodyDigestState>() else {
                log::warn!("ApiSignature 插件: 请求结束时请求体哈希器缺失,跳过摘要校验");
                return Ok(PluginAction::Continue);
            };
            let digest = state.hasher.finalize();
            // 单次预分配缓冲编码,替代逐字节 format! 的 32 次独立堆分配
            let actual = galax_common::url_util::bytes_to_hex(&digest);
            let declared = session
                .req_header()
                .headers
                .get("X-Body-Sha256")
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
            // 校验通过:一次性注入完整缓冲体(此前所有块均未转发),
            // 上游只收到这一个完整的、经摘要验证的请求体。
            // 无 body 请求(GET 等,end_of_stream 即到)不得注入空 body 块:
            // 把「无 body」改写成「空 body 块」对 chunked 请求会多发终止块,
            // 属于无必要的语义改动;仅当确实缓冲了内容才注入。
            if !state.buffer.is_empty() {
                *body = Some(bytes::Bytes::from(state.buffer));
            }
        } else {
            // 中间块:扣住不转发,等待结束块校验
            *body = None;
        }
        Ok(PluginAction::Continue)
    }
}

#[derive(Deserialize)]
pub struct ApiSignatureConfig {
    pub clock_skew_seconds: Option<u64>,
    pub app_secrets: HashMap<String, String>,
    /// 是否强制带 body 的方法(POST/PUT/PATCH/DELETE)必须携带 `X-Body-Sha256`。
    /// 默认 `false`:请求体摘要是可选的签名材料,客户端不声明时 body 不在签名覆盖
    /// 范围内,可被篡改后重放。对写接口建议开启,使请求体纳入完整性保护。
    pub require_body_sha256: Option<bool>,
    /// 声明 `X-Body-Sha256` 时请求体的缓冲上限(字节),默认 10MiB。摘要校验
    /// 通过前请求体需整体驻留内存,按部署内存预算调小可收紧该占用面。
    pub max_body_buffer_bytes: Option<u64>,
}

impl GatewayPluginWithConfig for ApiSignaturePlugin {
    type Config = ApiSignatureConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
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

crate::register_plugin!(ApiSignaturePlugin, "ApiSignature");

#[cfg(test)]
mod tests {
    use super::*;
    use mini_moka::sync::ConcurrentCacheExt;

    #[test]
    fn test_replay_cache_detects_replay_and_expires_by_ttl() {
        let plugin = ApiSignaturePlugin::with_replay_capacity(
            1,
            HashMap::new(),
            false,
            BODY_BUFFER_LIMIT,
            100,
        );
        let key = "app1\n1700000000\nsig1".to_string();
        assert!(!plugin.check_and_record_replay(key.clone()));
        assert!(plugin.check_and_record_replay(key.clone()));

        std::thread::sleep(Duration::from_millis(1150));
        assert!(
            !plugin.check_and_record_replay(key),
            "超过 TTL 后同 key 应已过期淘汰"
        );
    }

    #[test]
    fn test_replay_cache_bounded_capacity_no_panic() {
        let plugin = ApiSignaturePlugin::with_replay_capacity(
            60,
            HashMap::new(),
            false,
            BODY_BUFFER_LIMIT,
            16,
        );
        for i in 0..200 {
            let key = format!("app\n1700000000\nsig-{i}");
            assert!(!plugin.check_and_record_replay(key));
        }
        plugin.replay_cache.sync();
        assert!(
            plugin.replay_cache.entry_count() <= 16,
            "有界防重放缓存应受 max_capacity 约束，实际 {}",
            plugin.replay_cache.entry_count()
        );
    }
}
