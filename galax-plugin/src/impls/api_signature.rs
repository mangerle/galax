use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};
use async_trait::async_trait;
use hmac::{Hmac, Mac};
use pingora::proxy::Session;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

type HmacSha256 = Hmac<Sha256>;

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

/// 将单个 ASCII hex 字符解码为 nibble（0–15）。
/// 大小写均支持，非法字符返回 None。
#[inline]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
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

/// 校验时间戳:格式合法且在时钟偏差窗口内,防重放。非法或过期则返回拦截动作。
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
}

impl ApiSignaturePlugin {
    pub fn new(clock_skew_seconds: u64, app_secrets: HashMap<String, String>) -> Self {
        Self {
            clock_skew_seconds,
            app_secrets,
        }
    }
}

#[async_trait]
impl GatewayPlugin for ApiSignaturePlugin {
    fn name(&self) -> &str {
        "ApiSignature"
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

        // 2. 校验时间戳防重放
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

        // 7. 客户端声明了 X-Body-Sha256:初始化流式哈希器,
        //    在 request_body_filter 结束块时校验实际请求体摘要一致。
        if body_sha256.is_some() {
            ctx.request_body_hasher = Some(sha2::Sha256::new());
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

        let Some(hasher) = ctx.request_body_hasher.as_mut() else {
            return Ok(PluginAction::Continue);
        };
        if let Some(b) = body.as_ref() {
            hasher.update(b.as_ref());
        }
        if end_of_stream {
            // 正常情况下 hasher 在签名校验通过且声明了 X-Body-Sha256 时初始化,
            // 此处若缺失(如未来重构改变了初始化点)不 panic,记录 warn 后跳过校验
            let Some(hasher) = ctx.request_body_hasher.take() else {
                log::warn!("ApiSignature 插件: 请求结束时请求体哈希器缺失,跳过摘要校验");
                return Ok(PluginAction::Continue);
            };
            let digest = hasher.finalize();
            let actual = digest
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>();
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
        }
        Ok(PluginAction::Continue)
    }
}

#[derive(Deserialize)]
pub struct ApiSignatureConfig {
    pub clock_skew_seconds: Option<u64>,
    pub app_secrets: HashMap<String, String>,
}

impl GatewayPluginWithConfig for ApiSignaturePlugin {
    type Config = ApiSignatureConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(ApiSignaturePlugin::new(
            config.clock_skew_seconds.unwrap_or(300),
            config.app_secrets,
        )))
    }
}

inventory::submit! {
    &AutoPluginCreator::<ApiSignaturePlugin>::new("ApiSignature") as &'static dyn PluginCreator
}
