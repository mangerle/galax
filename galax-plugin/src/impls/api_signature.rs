use crate::context::GatewayCtx;
use crate::traits::{GatewayPlugin, PluginAction};
use async_trait::async_trait;
use hmac::{Hmac, Mac};
use pingora::proxy::Session;
use serde::Deserialize;
use sha2::Sha256;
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
            log::warn!("ApiSignature 插件拦截: 缺少 {} 头", name);
            PluginAction::reject(401, "Unauthorized", missing_msg)
        })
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
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let headers = &session.req_header().headers;

        // 1. 提取必填头
        let app_key = match require_header(headers, "X-App-Key", "缺少 X-App-Key 标识") {
            Ok(v) => v,
            Err(action) => return Ok(action),
        };

        let signature = match require_header(headers, "X-Signature", "缺少 X-Signature 签名") {
            Ok(v) => v,
            Err(action) => return Ok(action),
        };

        let timestamp_str = match require_header(headers, "X-Timestamp", "缺少 X-Timestamp 时间戳")
        {
            Ok(v) => v,
            Err(action) => return Ok(action),
        };

        // 2. 校验时间戳防重放
        let req_timestamp = match timestamp_str.parse::<u64>() {
            Ok(t) => t,
            Err(_) => {
                log::warn!(
                    "ApiSignature 插件拦截: X-Timestamp 格式无效 [{}]",
                    timestamp_str
                );
                return Ok(PluginAction::reject(
                    400,
                    "Bad Request",
                    "X-Timestamp 格式无效",
                ));
            }
        };

        let current_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let diff = current_time.abs_diff(req_timestamp);

        if diff > self.clock_skew_seconds {
            log::warn!(
                "ApiSignature 插件拦截: 签名时间戳过期，当前时间：{}，请求时间：{}，相差：{}秒",
                current_time,
                req_timestamp,
                diff
            );
            return Ok(PluginAction::reject(
                401,
                "Unauthorized",
                "请求时间戳超出时钟偏差窗口，已被视为重放攻击",
            ));
        }

        // 3. 获取对应的 AppSecret
        let secret = match self.app_secrets.get(app_key) {
            Some(s) => s,
            None => {
                log::warn!("ApiSignature 插件拦截: 未识别的 AppKey [{}]", app_key);
                return Ok(PluginAction::reject(401, "Unauthorized", "未识别的 AppKey"));
            }
        };

        // 4. 构造待签名字符串
        // 签名材料拼装规则：AppKey + "\n" + Timestamp + "\n" + Path + "\n" + QueryString(若有)
        let req_uri = &session.req_header().uri;
        let path = req_uri.path();
        let query = req_uri.query().unwrap_or("");
        let sign_material = format!("{}\n{}\n{}\n{}", app_key, timestamp_str, path, query);

        // 5. 计算 HMAC-SHA256
        let mut mac = match HmacSha256::new_from_slice(secret.as_bytes()) {
            Ok(m) => m,
            Err(e) => {
                log::error!("ApiSignature 插件内部错误: 构造 HMAC 失败 {:?}", e);
                return Ok(PluginAction::reject(
                    500,
                    "Internal Server Error",
                    "网关签名校验初始化失败",
                ));
            }
        };
        mac.update(sign_material.as_bytes());
        let result = mac.finalize();
        // 零依赖转换 hex
        let expected_signature: String = result
            .into_bytes()
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect();

        // 6. 验证签名
        if !expected_signature.eq_ignore_ascii_case(signature) {
            log::warn!(
                "ApiSignature 插件拦截: 签名不匹配! 期望值: {}, 实际值: {}",
                expected_signature,
                signature
            );
            return Ok(PluginAction::reject(
                401,
                "Unauthorized",
                "API 签名验证不通过",
            ));
        }

        Ok(PluginAction::Continue)
    }
}

use crate::traits::{AutoPluginCreator, GatewayPluginWithConfig, PluginCreator};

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
