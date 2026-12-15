use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use http::header::{AUTHORIZATION, HeaderName};
use jsonwebtoken::{DecodingKey, Validation, decode, errors::ErrorKind};
use pingora::proxy::Session;
use serde_json::Value;
use std::sync::Arc;

use super::{parse_header_name, query_values, strip_prefix_ignore_case, strip_query_credentials};

pub use galax_plugin_schema::jwt::*;

pub struct JwtPlugin {
    decoding_key: DecodingKey,
    validation: Validation,
    header_name: HeaderName,
    token_prefix: String,
    query_name: Option<String>,
    /// (claim 名, 下游 header 名),header 名已预解析
    inject_claims: Vec<(String, HeaderName)>,
    hide_credentials: bool,
}

/// token 提取来源,凭证剥离按来源执行(Header 移除头,Query 剔除参数)。
/// 单次请求允许提取的 JWT 候选令牌最大数量：
/// 正常请求最多仅存在 1 个 Header 令牌或 1~2 个 Query 兜底令牌；限制上限可防止攻击者
/// 构造海量同名 Query 参数（如 `?token=a&token=b...`）触发数百次非对称验签造成 CPU DoS。
const MAX_TOKEN_CANDIDATES: usize = 3;

enum TokenSource {
    Header,
    Query,
}

impl JwtPlugin {
    pub fn new(config: JwtConfig) -> anyhow::Result<Self> {
        let algorithm = parse_algorithm(&config.algorithm)?;
        let decoding_key = build_decoding_key(algorithm, &config)?;

        let mut validation = Validation::new(algorithm);
        validation.leeway = config.leeway_seconds.unwrap_or(60);
        // require_exp=false 时同时放宽 validate_exp 与 required_spec_claims:
        // 二者任一保留都会拒绝无 exp 的 token(validate_exp 校验 exp 数值,
        // required_spec_claims 校验 exp 存在性)。
        validation.validate_exp = config.require_exp;
        validation.validate_nbf = true;
        if !config.require_exp {
            validation.set_required_spec_claims(&[] as &[&str]);
        }
        validation.validate_aud = config.audience.is_some();
        if let Some(iss) = &config.issuer {
            validation.set_issuer(&[iss.as_str()]);
        }
        if let Some(aud) = &config.audience {
            validation.set_audience(&[aud.as_str()]);
        }

        // 预解析 inject_claims 的 header 名,运行期零解析
        let inject_claims = match config.inject_claims {
            Some(m) => m
                .iter()
                .map(|(claim, header)| {
                    Ok((claim.clone(), parse_header_name(header, "注入 header 名")?))
                })
                .collect::<anyhow::Result<Vec<_>>>()?,
            None => Vec::new(),
        };

        let header_name = match config.header_name {
            Some(ref raw) => parse_header_name(raw, "JWT 提取 header 名")?,
            None => AUTHORIZATION,
        };

        Ok(Self {
            decoding_key,
            validation,
            header_name,
            token_prefix: config.token_prefix.unwrap_or_else(|| "Bearer ".to_string()),
            query_name: config.query_name,
            inject_claims,
            hide_credentials: config.hide_credentials,
        })
    }

    /// 验证通过后按配置剥离凭证(默认剥离):Header 来源移除凭证头,
    /// Query 来源从 URI 剔除 token 参数。剥离只发生在验签通过之后。
    fn strip_credentials(&self, session: &mut Session, ctx: &mut PluginCtx, source: &TokenSource) {
        if !self.hide_credentials {
            return;
        }
        match source {
            TokenSource::Header => {
                // 走 pingora wrapper 同步 CaseMap,避免序列化断言 panic
                let _ = session.req_header_mut().remove_header(&self.header_name);
            }
            TokenSource::Query => {
                if let Some(name) = &self.query_name {
                    strip_query_credentials(session, ctx, std::slice::from_ref(name));
                }
            }
        }
    }
}
impl GatewayPlugin for JwtPlugin {
    fn name(&self) -> &'static str {
        "Jwt"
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
            // 1. 提取 token 候选(header 优先,叠加 query 全部同名取值)
            let candidates = extract_token(
                session,
                &self.header_name,
                &self.token_prefix,
                &self.query_name,
            );
            if candidates.is_empty() {
                log::warn!("Jwt 插件拦截: 未提供 JWT 凭证");
                return Ok(PluginAction::reject(401, "Unauthorized", "缺少 JWT 凭证"));
            }
            ctx.has_auth_credentials = true;

            // 2. 逐个候选解码:任一通过即放行(重复参数/多来源下首个失效不再误拒)。
            //    快路径: 无 inject_claims 时用 IgnoredAny 零 JSON AST 堆内存分配验证;
            //    慢路径: 有 inject_claims 才反序列化 Payload。全部失败取最后一次错误。
            let mut last_msg: Option<String> = None;
            for (token, source) in &candidates {
                if self.inject_claims.is_empty() {
                    match decode::<serde::de::IgnoredAny>(
                        token,
                        &self.decoding_key,
                        &self.validation,
                    ) {
                        Ok(_) => {
                            self.strip_credentials(session, ctx, source);
                            return Ok(PluginAction::Continue);
                        }
                        Err(err) => last_msg = Some(jwt_error_message(err.kind())),
                    }
                } else {
                    match decode::<Value>(token, &self.decoding_key, &self.validation) {
                        Ok(data) => {
                            let claims = data.claims;
                            self.strip_credentials(session, ctx, source);

                            // 3. 注入 claims 到下游请求头(先清除客户端伪造的同名头,防下游被欺骗)
                            for (claim_name, header_name) in &self.inject_claims {
                                let Some(value) = claims.get(claim_name).and_then(claim_to_string)
                                else {
                                    continue;
                                };

                                // 检查是否全为安全可见 ASCII 字符(0x20..=0x7E)。若含非 ASCII、中文或控制字符则安全百分号编码(问题 10, 11)
                                let final_val = if value.bytes().all(|b| (0x20..=0x7E).contains(&b))
                                {
                                    value
                                } else {
                                    let mut encoded = String::with_capacity(value.len() * 2);
                                    for b in value.bytes() {
                                        if b.is_ascii_alphanumeric()
                                            || b == b'-'
                                            || b == b'_'
                                            || b == b'.'
                                            || b == b'~'
                                        {
                                            encoded.push(b as char);
                                        } else {
                                            use std::fmt::Write;
                                            let _ = write!(&mut encoded, "%{:02X}", b);
                                        }
                                    }
                                    encoded
                                };

                                super::inject_header_safely(
                                    session,
                                    header_name,
                                    &final_val,
                                    "Jwt",
                                );
                            }
                            return Ok(PluginAction::Continue);
                        }
                        Err(err) => last_msg = Some(jwt_error_message(err.kind())),
                    }
                }
            }

            let msg = last_msg.unwrap_or_else(|| "JWT 验证失败".to_string());
            log::warn!("Jwt 插件拦截: {}", msg);
            Ok(PluginAction::reject(401, "Unauthorized", &msg))
        })())
    }
}

impl GatewayPluginWithConfig for JwtPlugin {
    type Config = JwtConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        galax_plugin_schema::jwt::validate_jwt_config(&config).map_err(crate::PluginError::from)
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(JwtPlugin::new(config)?))
    }
}

crate::register_plugin!(JwtPlugin, galax_plugin_schema::jwt::META);

/// 从请求头(优先)或 query 参数提取 JWT。header 取值时剥离指定前缀(如 `Bearer `)。
/// 返回全部候选 (token, 来源):header 至多一个 + query 的**所有同名取值**,
/// 供验签阶段逐个尝试——旧实现只取第一个 query 值,重复参数(?token=stale&
/// token=valid)时首个失效即误判 401,合法客户端或被复写 query 的代理被拒绝。
fn extract_token(
    session: &Session,
    header_name: &HeaderName,
    token_prefix: &str,
    query_name: &Option<String>,
) -> Vec<(String, TokenSource)> {
    let mut candidates = Vec::new();
    // header 优先
    if let Some(raw) = session
        .req_header()
        .headers
        .get(header_name)
        .and_then(|v| v.to_str().ok())
    {
        let token = raw
            .strip_prefix(token_prefix)
            .or_else(|| strip_prefix_ignore_case(raw, token_prefix));
        if let Some(token) = token {
            let token = token.trim();
            if !token.is_empty() {
                candidates.push((token.to_string(), TokenSource::Header));
            }
        }
    }
    // query 兜底(仅当配置了 query_name):限制最大候选数防验签 CPU 放大
    if let Some(name) = query_name
        && let Some(q) = session.req_header().uri.query()
    {
        for v in query_values(q, name, false) {
            if candidates.len() >= MAX_TOKEN_CANDIDATES {
                log::debug!(
                    "Jwt 插件: 候选令牌数量达到上限 {}，已截断多余 query 令牌",
                    MAX_TOKEN_CANDIDATES
                );
                break;
            }
            candidates.push((v.into_owned(), TokenSource::Query));
        }
    }
    candidates
}

#[cfg(test)]
fn parse_query_value(query: &str, name: &str) -> Option<String> {
    query_values(query, name, false)
        .next()
        .map(std::borrow::Cow::into_owned)
}

/// 将 claim 值转为可注入 header 的字符串。数组取字符串元素逗号拼接(常用于 groups/roles),
/// 对象序列化为 JSON 字符串,null 不注入。
fn claim_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Null => None,
        Value::Array(arr) => {
            let parts: Vec<&str> = arr.iter().filter_map(|x| x.as_str()).collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join(","))
            }
        }
        Value::Object(_) => Some(v.to_string()),
    }
}

/// 将 jsonwebtoken 的错误类型映射为面向客户端的中文提示,避免暴露内部细节。
fn jwt_error_message(kind: &ErrorKind) -> String {
    match kind {
        ErrorKind::InvalidSignature => "JWT 签名验证不通过".to_string(),
        ErrorKind::ExpiredSignature => "JWT 已过期".to_string(),
        ErrorKind::InvalidIssuer => "JWT 签发者(iss)不匹配".to_string(),
        ErrorKind::InvalidAudience => "JWT 受众(aud)不匹配".to_string(),
        ErrorKind::ImmatureSignature => "JWT 尚未生效(nbf)".to_string(),
        ErrorKind::InvalidAlgorithm => "JWT 签名算法不匹配".to_string(),
        ErrorKind::InvalidClaimFormat(_) => "JWT 声明格式无效".to_string(),
        ErrorKind::MissingRequiredClaim(_) => "JWT 缺少必需声明".to_string(),
        ErrorKind::InvalidToken => "JWT 格式无效".to_string(),
        // 其余错误类型不向客户端回显 Debug 串(可能泄露内部细节,如缺失的 claim 名)
        _ => "JWT 验证失败".to_string(),
    }
}

#[cfg(test)]
mod tests;
