use crate::context::PluginCtx;
use crate::gm::{CompiledSm2VerifyingKey, GmJwtKey, GmJwtValidation, verify_gm_jwt};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use galax_model::SecretString;
use http::header::{AUTHORIZATION, HeaderName};
use jsonwebtoken::{DecodingKey, Validation, decode, errors::ErrorKind};
use pingora::proxy::Session;
use serde_json::Value;
use std::sync::Arc;

use super::{
    claim_to_header_value, parse_header_name, query_values, sanitize_header_value,
    strip_prefix_ignore_case, strip_query_credentials,
};

pub use galax_plugin_schema::jwt::*;

enum JwtVerifier {
    Standard {
        decoding_key: DecodingKey,
        validation: Validation,
    },
    Gm {
        alg: GmJwtAlg,
        key: GmJwtKey,
        issuer: Option<String>,
        audience: Option<String>,
        leeway_seconds: u64,
        require_exp: bool,
    },
}

pub struct JwtPlugin {
    verifier: JwtVerifier,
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

/// 根据配置构建标准或国密 JWT 验签器（SM2 公钥在构造期完成真正 PEM 解析与 `Z_A` 预计算）。
fn build_jwt_verifier(config: &JwtConfig) -> anyhow::Result<JwtVerifier> {
    if let Some(gm_alg) = GmJwtAlg::parse(&config.algorithm) {
        let key = match gm_alg {
            GmJwtAlg::HmacSm3 => {
                let secret = config
                    .secret
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("HMAC-SM3 JWT 算法需要配置 secret"))?;
                if secret.len() < 16 {
                    anyhow::bail!("HMAC-SM3 JWT secret 长度不足 16 字节");
                }
                GmJwtKey::HmacSm3(SecretString::new(secret))
            }
            GmJwtAlg::Sm2 => {
                let pem = config
                    .public_key
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("SM2 JWT 算法需要配置 public_key (PEM)"))?;
                let vk =
                    CompiledSm2VerifyingKey::from_pem(pem).map_err(|msg| anyhow::anyhow!(msg))?;
                GmJwtKey::Sm2(vk)
            }
        };
        return Ok(JwtVerifier::Gm {
            alg: gm_alg,
            key,
            issuer: config.issuer.clone(),
            audience: config.audience.clone(),
            leeway_seconds: config.leeway_seconds.unwrap_or(60),
            require_exp: config.require_exp,
        });
    }

    let algorithm = parse_algorithm(&config.algorithm)?;
    let decoding_key = build_decoding_key(algorithm, config)?;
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
    Ok(JwtVerifier::Standard {
        decoding_key,
        validation,
    })
}

enum TokenSource {
    Header,
    Query,
}

/// token 验签结果：无 claim 注入时保持零 JSON AST 分配，有注入配置时携带解析后的 claims。
enum VerifiedJwt {
    Ignored,
    Claims(Value),
}

impl JwtPlugin {
    pub fn new(config: JwtConfig) -> anyhow::Result<Self> {
        let verifier = build_jwt_verifier(&config)?;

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
            verifier,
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
                // 循环移除同名头并同步 CaseMap，防止多值凭据头残留透传上游
                super::remove_all_req_headers(session.req_header_mut(), &self.header_name);
            }
            TokenSource::Query => {
                if let Some(name) = &self.query_name {
                    strip_query_credentials(session, ctx, std::slice::from_ref(name));
                }
            }
        }
    }

    /// 记录本次请求存在认证凭据，供后续响应缓存等插件做安全隔离判定。
    #[inline]
    fn mark_auth_context(&self, ctx: &mut PluginCtx) {
        ctx.set_has_auth_credentials(true);
        if self.hide_credentials || self.header_name != AUTHORIZATION || self.query_name.is_some() {
            super::mark_custom_auth_credentials(ctx);
        }
    }

    /// 测试辅助：获取标准验签器的密钥与校验规则引用。
    #[cfg(test)]
    fn standard_key_and_validation(&self) -> (&DecodingKey, &Validation) {
        match &self.verifier {
            JwtVerifier::Standard {
                decoding_key,
                validation,
            } => (decoding_key, validation),
            JwtVerifier::Gm { .. } => panic!("预期标准 JWT 验签器"),
        }
    }

    /// 校验单个候选 token：无 claim 注入配置时走零 JSON AST 分配快路径。
    fn verify_token(&self, token: &str) -> Result<VerifiedJwt, &'static str> {
        match &self.verifier {
            JwtVerifier::Standard {
                decoding_key,
                validation,
            } => {
                if self.inject_claims.is_empty() {
                    decode::<serde::de::IgnoredAny>(token, decoding_key, validation)
                        .map(|_| VerifiedJwt::Ignored)
                        .map_err(|err| jwt_error_message(err.kind()))
                } else {
                    decode::<Value>(token, decoding_key, validation)
                        .map(|data| VerifiedJwt::Claims(data.claims))
                        .map_err(|err| jwt_error_message(err.kind()))
                }
            }
            JwtVerifier::Gm {
                alg,
                key,
                issuer,
                audience,
                leeway_seconds,
                require_exp,
            } => {
                let opts = GmJwtValidation {
                    issuer: issuer.as_deref(),
                    audience: audience.as_deref(),
                    leeway_seconds: *leeway_seconds,
                    require_exp: *require_exp,
                };
                verify_gm_jwt(token, *alg, key.as_ref(), &opts).map(|claims| {
                    if self.inject_claims.is_empty() {
                        VerifiedJwt::Ignored
                    } else {
                        VerifiedJwt::Claims(claims)
                    }
                })
            }
        }
    }

    /// 完成验签后的凭证剥离与 claims 注入，并返回继续放行动作。
    fn complete_verified(
        &self,
        session: &mut Session,
        ctx: &mut PluginCtx,
        source: &TokenSource,
        verified: VerifiedJwt,
    ) -> crate::PluginResult<PluginAction> {
        self.strip_credentials(session, ctx, source);
        if let VerifiedJwt::Claims(claims) = verified {
            // 注入 claims 到下游请求头(先清除客户端伪造的同名头,防下游被欺骗)
            for (claim_name, header_name) in &self.inject_claims {
                let Some(value) = claims.get(claim_name).and_then(claim_to_header_value) else {
                    continue;
                };
                let final_val = sanitize_header_value(&value);
                super::inject_header_safely(session, header_name, &final_val, "Jwt");
            }
        }
        Ok(PluginAction::Continue)
    }
}
impl GatewayPlugin for JwtPlugin {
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
            // 1. 常见单 Header token 零分配快路径：直接借用请求头文本验签，避免构造候选
            //    Vec<String> 与 token 拥有型 String；失败时再进入 query 兜底候选链。
            let header_attempt = {
                let raw = session
                    .req_header()
                    .headers
                    .get(&self.header_name)
                    .and_then(|value| value.to_str().ok());
                raw.and_then(|raw| {
                    let token = raw
                        .strip_prefix(&self.token_prefix)
                        .or_else(|| strip_prefix_ignore_case(raw, &self.token_prefix))?;
                    let token = token.trim();
                    (!token.is_empty()).then(|| self.verify_token(token))
                })
            };
            let mut header_err: Option<&'static str> = None;
            if let Some(result) = header_attempt {
                self.mark_auth_context(ctx);
                match result {
                    Ok(verified) => {
                        return self.complete_verified(
                            session,
                            ctx,
                            &TokenSource::Header,
                            verified,
                        );
                    }
                    Err(err) => {
                        if self.query_name.is_none() {
                            log::debug!("Jwt 插件拦截: {}", err);
                            return Ok(PluginAction::reject(401, "Unauthorized", err));
                        }
                        // 配置了 query 兜底时仅记录 header 失败原因，下方只校验 query 候选，
                        // 避免对同一无效 header 令牌重复执行密码学验签。
                        header_err = Some(err);
                    }
                }
            }

            // 2. 仅提取 query 兜底候选（header 已在快路径尝试完毕，不再重复提取与验签）
            let query_limit =
                MAX_TOKEN_CANDIDATES.saturating_sub(usize::from(header_err.is_some()));
            let query_candidates = extract_query_tokens(session, &self.query_name, query_limit);
            if query_candidates.is_empty() {
                if let Some(err) = header_err {
                    log::debug!("Jwt 插件拦截: {}", err);
                    return Ok(PluginAction::reject(401, "Unauthorized", err));
                }
                log::debug!("Jwt 插件拦截: 未提供 JWT 凭证");
                return Ok(PluginAction::reject(401, "Unauthorized", "缺少 JWT 凭证"));
            }
            if header_err.is_none() {
                self.mark_auth_context(ctx);
            }

            // 3. 逐个候选解码:任一通过即放行(重复参数/多来源下首个失效不再误拒)。
            //    全部失败取最后一次错误。
            let mut last_msg = header_err;
            for token in &query_candidates {
                match self.verify_token(token) {
                    Ok(verified) => {
                        return self.complete_verified(session, ctx, &TokenSource::Query, verified);
                    }
                    Err(err) => last_msg = Some(err),
                }
            }

            let msg = last_msg.unwrap_or("JWT 验证失败");
            log::debug!("Jwt 插件拦截: {}", msg);
            Ok(PluginAction::reject(401, "Unauthorized", msg))
        })())
    }
}

impl GatewayPluginWithConfig for JwtPlugin {
    type Config = JwtConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(JwtPlugin::new(config).map_err(|error| {
            crate::PluginError::construction(META.name, error)
        })?))
    }
}

crate::register_plugin!(JwtPlugin, galax_plugin_schema::jwt::META);

/// 提取 query 兜底 JWT 候选并按上限截断，防止多同名参数导致验签 CPU 放大。
fn extract_query_tokens(
    session: &Session,
    query_name: &Option<String>,
    max_candidates: usize,
) -> Vec<String> {
    if max_candidates == 0 {
        return Vec::new();
    }
    let Some(name) = query_name else {
        return Vec::new();
    };
    let Some(q) = session.req_header().uri.query() else {
        return Vec::new();
    };
    let mut candidates = Vec::with_capacity(max_candidates.min(2));
    for v in query_values(q, name, false) {
        if candidates.len() >= max_candidates {
            log::debug!(
                "Jwt 插件: 候选令牌数量达到上限 {}，已截断多余 query 令牌",
                MAX_TOKEN_CANDIDATES
            );
            break;
        }
        candidates.push(v.into_owned());
    }
    candidates
}

/// 从请求头(优先)或 query 参数提取 JWT。header 取值时剥离指定前缀(如 `Bearer `)。
/// 返回全部候选 (token, 来源):header 至多一个 + query 的**所有同名取值**（供单元测试校验提取与上限逻辑）。
#[cfg(test)]
fn extract_token(
    session: &Session,
    header_name: &HeaderName,
    token_prefix: &str,
    query_name: &Option<String>,
) -> Vec<(String, TokenSource)> {
    let mut candidates = Vec::with_capacity(2);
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
    let query_limit = MAX_TOKEN_CANDIDATES.saturating_sub(candidates.len());
    for token in extract_query_tokens(session, query_name, query_limit) {
        candidates.push((token, TokenSource::Query));
    }
    candidates
}

/// 将 jsonwebtoken 的错误类型映射为面向客户端的中文静态提示,避免暴露内部细节与分配 String。
fn jwt_error_message(kind: &ErrorKind) -> &'static str {
    match kind {
        ErrorKind::InvalidSignature => "JWT 签名验证不通过",
        ErrorKind::ExpiredSignature => "JWT 已过期",
        ErrorKind::InvalidIssuer => "JWT 签发者(iss)不匹配",
        ErrorKind::InvalidAudience => "JWT 受众(aud)不匹配",
        ErrorKind::ImmatureSignature => "JWT 尚未生效(nbf)",
        ErrorKind::InvalidAlgorithm => "JWT 签名算法不匹配",
        ErrorKind::InvalidClaimFormat(_) => "JWT 声明格式无效",
        ErrorKind::MissingRequiredClaim(_) => "JWT 缺少必需声明",
        ErrorKind::InvalidToken => "JWT 格式无效",
        // 其余错误类型不向客户端回显 Debug 串(可能泄露内部细节,如缺失的 claim 名)
        _ => "JWT 验证失败",
    }
}

#[cfg(test)]
mod tests;
