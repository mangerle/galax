use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
    ShortCircuitHeaders,
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use bytes::Bytes;
use http::HeaderValue;
use http::header::{AUTHORIZATION, HeaderName, WWW_AUTHENTICATE};
use pingora::proxy::Session;
use sha2::Digest;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use super::parse_header_name;
pub use galax_plugin_schema::basic_auth::*;

pub struct BasicAuthPlugin {
    /// Map of username -> (预计算密码 SHA-256 摘要, client_id)
    user_map: HashMap<String, ([u8; 32], Option<String>)>,
    /// 预构建 401 短路响应体与 WWW-Authenticate 响应头（热路径零分配）
    reject_body: Bytes,
    reject_headers: ShortCircuitHeaders,
    inject_user_header: Option<HeaderName>,
    inject_client_header: Option<HeaderName>,
    hide_credentials: bool,
}

impl BasicAuthPlugin {
    pub fn new(config: BasicAuthConfig) -> anyhow::Result<Self> {
        validate_config_fields(&config)?;

        let mut user_map = HashMap::with_capacity(config.users.len());
        for user in config.users {
            // 构造期预计算静态密码 SHA-256 摘要，请求热路径仅对客户端输入做 1 次 SHA-256
            let pass_hash: [u8; 32] = sha2::Sha256::digest(user.password.as_bytes()).into();
            user_map.insert(
                user.username.trim().to_string(),
                (pass_hash, user.client_id),
            );
        }

        let www_authenticate_value = format!("Basic realm=\"{}\"", config.realm);
        let www_authenticate_hv = HeaderValue::from_str(&www_authenticate_value)
            .map_err(|e| anyhow::anyhow!("无效的 BasicAuth realm [{}]: {}", config.realm, e))?;
        let reject_headers: ShortCircuitHeaders =
            vec![(WWW_AUTHENTICATE, www_authenticate_hv)].into();
        let reject_body =
            PluginAction::reject_json_bytes("UNAUTHORIZED", "Basic Authentication Required");

        let inject_user_header = config
            .inject_user_header
            .as_deref()
            .map(|h_name| parse_header_name(h_name, "注入 Header 名称"))
            .transpose()?;
        let inject_client_header = config
            .inject_client_header
            .as_deref()
            .map(|h_name| parse_header_name(h_name, "注入 Header 名称"))
            .transpose()?;

        Ok(Self {
            user_map,
            reject_body,
            reject_headers,
            inject_user_header,
            inject_client_header,
            hide_credentials: config.hide_credentials,
        })
    }

    /// 从 Session 提取并校验 Base64 账密，返回 (可选拥有型 username, client_id)。
    ///
    /// 未配置任何注入头时无需复制用户名，成功路径零额外分配。
    fn authenticate<'a>(
        &'a self,
        session: &Session,
        need_username: bool,
    ) -> Option<(Option<String>, Option<&'a str>)> {
        let auth_val = session
            .req_header()
            .headers
            .get(AUTHORIZATION)?
            .to_str()
            .ok()?;

        // "Basic " 前缀大小写不敏感剥离。用 get 做字节切片而非直接索引 auth_val[..6]:
        // 虽经 to_str() 过滤后值为可见 ASCII(单字节,字节切片恒安全),但 get 在
        // 不满足边界时返回 None 而非 panic,避免隐式依赖「值必为 ASCII」的前置条件。
        let b64_payload = match auth_val.get(..6) {
            Some(prefix) if prefix.eq_ignore_ascii_case("Basic ") => {
                auth_val.get(6..).map(str::trim).unwrap_or("")
            }
            _ => return None,
        };

        let mut stack_buf = [0u8; 512];
        let heap_buf: Vec<u8>;
        let decoded_bytes: &[u8] = match BASE64_STANDARD.decode_slice(b64_payload, &mut stack_buf) {
            Ok(len) => &stack_buf[..len],
            Err(base64::DecodeSliceError::OutputSliceTooSmall) => {
                heap_buf = BASE64_STANDARD.decode(b64_payload).ok()?;
                &heap_buf
            }
            Err(_) => return None,
        };
        let decoded_str = std::str::from_utf8(decoded_bytes).ok()?;

        let (username, password) = decoded_str.split_once(':')?;

        let Some((expected_hash, client_id)) = self.user_map.get(username) else {
            // 未知用户名:同样执行一次恒等代价的摘要计算与恒定时间比较，关闭存在性时序通道。
            let _ = constant_time_eq_hash(dummy_password_hash(), password);
            return None;
        };

        if constant_time_eq_hash(expected_hash, password) {
            return Some((
                need_username.then(|| username.to_string()),
                client_id.as_deref(),
            ));
        }

        None
    }

    /// 构建带 WWW-Authenticate 头部的 401 短路响应（复用构造期预构建缓冲，零序列化）
    fn reject_unauthorized(&self) -> PluginAction {
        PluginAction::ShortCircuit {
            status: 401,
            body: self.reject_body.clone(),
            headers: Some(self.reject_headers.clone()),
            reason: Some(Cow::Borrowed("Basic Auth 认证失败或凭据无效")),
        }
    }
}

/// 未知用户名路径的预计算哑元摘要:与该摘要做恒定时间比较,使「用户名不存在」与
/// 「密码错误」两条路径的工作量完全一致,关闭用户名存在性时序通道。
fn dummy_password_hash() -> &'static [u8; 32] {
    static HASH: OnceLock<[u8; 32]> = OnceLock::new();
    HASH.get_or_init(|| sha2::Sha256::digest(b"galax-basic-auth-dummy-4f7a9c2e8b1d").into())
}

fn constant_time_eq_hash(expected_hash: &[u8; 32], candidate: &str) -> bool {
    let candidate_hash = sha2::Sha256::digest(candidate.as_bytes());
    expected_hash
        .iter()
        .zip(candidate_hash.iter())
        .fold(0u8, |acc, (&x, &y)| acc | (x ^ y))
        == 0
}
impl GatewayPlugin for BasicAuthPlugin {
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
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            let need_username =
                self.inject_user_header.is_some() || self.inject_client_header.is_some();
            let (username, client_id) = match self.authenticate(session, need_username) {
                Some(res) => {
                    ctx.set_has_auth_credentials(true);
                    res
                }
                None => {
                    // short_circuited 由 core 的 run_request_plugins 统一置位,
                    // 插件侧无需(也不应)自行设置(见该处注释)。
                    return Ok(self.reject_unauthorized());
                }
            };

            // 若配置了剥离 Authorization 头
            if self.hide_credentials {
                super::mark_custom_auth_credentials(ctx);
                // 必须走 pingora 的 remove_header wrapper:直接操作底层 http::HeaderMap
                // 会绕过 header_name_map(CaseMap)同步,序列化上游请求时触发
                // "header iter mismatch" 断言 panic(详见 e2e 回归)；循环清理防止多值头残留。
                super::remove_all_req_headers(session.req_header_mut(), &AUTHORIZATION);
            }

            // 若配置了注入用户名 / Client ID Header，清除客户端可能伪造的同名头并安全注入
            if let Some(ref hn) = self.inject_user_header
                && let Some(username) = username.as_deref()
            {
                super::inject_header_safely(session, hn, username, "BasicAuth");
            }
            if let Some(ref hn) = self.inject_client_header {
                let id_str = client_id.or(username.as_deref()).unwrap_or("");
                super::inject_header_safely(session, hn, id_str, "BasicAuth");
            }

            Ok(PluginAction::Continue)
        })())
    }
}

impl GatewayPluginWithConfig for BasicAuthPlugin {
    type Config = BasicAuthConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config).map_err(|error| {
            crate::PluginError::construction(META.name, error)
        })?))
    }
}

crate::register_plugin!(BasicAuthPlugin, galax_plugin_schema::basic_auth::META);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_basic_auth_plugin_creation() {
        let config = BasicAuthConfig {
            users: vec![BasicAuthUser {
                username: "admin".to_string(),
                password: "password123".to_string(),
                client_id: Some("user-1".to_string()),
            }],
            realm: "Protected Area".to_string(),
            inject_user_header: Some("X-Consumer-Username".to_string()),
            inject_client_header: Some("X-Consumer-Id".to_string()),
            hide_credentials: true,
        };

        let plugin = BasicAuthPlugin::new(config).unwrap();
        assert_eq!(plugin.reject_headers[0].1, "Basic realm=\"Protected Area\"");
        let user = plugin.user_map.get("admin").unwrap();
        assert!(constant_time_eq_hash(&user.0, "password123"));
        assert!(!constant_time_eq_hash(&user.0, "wrongpass"));
    }

    /// 回归:空密码(携带 `user:` 即可通过认证)必须构建期拒绝;
    /// username 带首尾空白时按 trim 后的名字建 map。
    #[test]
    fn test_creation_rejects_empty_password_and_trims_username() {
        let config = |users: Vec<BasicAuthUser>| BasicAuthConfig {
            users,
            realm: "r".to_string(),
            inject_user_header: None,
            inject_client_header: None,
            hide_credentials: false,
        };

        let err = BasicAuthPlugin::new(config(vec![BasicAuthUser {
            username: "admin".to_string(),
            password: String::new(),
            client_id: None,
        }]))
        .err()
        .expect("空密码应拒绝");
        assert!(
            format!("{err}").contains("password"),
            "错误信息应指明 password"
        );

        let plugin = BasicAuthPlugin::new(config(vec![BasicAuthUser {
            username: "  admin  ".to_string(),
            password: "secret".to_string(),
            client_id: None,
        }]))
        .unwrap();
        assert!(
            plugin.user_map.contains_key("admin"),
            "username 应 trim 后建 map"
        );
    }
}
