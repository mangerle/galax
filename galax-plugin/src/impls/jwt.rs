use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};
use async_trait::async_trait;
use galax_common::url_util::percent_decode;
use http::HeaderValue;
use http::header::HeaderName;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, errors::ErrorKind};
use pingora::proxy::Session;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

use super::rebuild_uri_with_query;

/// JWT 插件配置。
///
/// 从请求头(默认 `Authorization: Bearer <token>`)或 query 参数提取 JWT,
/// 校验签名与标准 claims(`exp`/`nbf` 必校验,`iss`/`aud` 配置即校验),
/// 验证通过后可把指定 claims 注入下游请求头,供上游服务识别调用者身份。
#[derive(Deserialize)]
pub struct JwtConfig {
    /// 签名算法,支持 HS256/384/512、RS256/384/512、ES256/384、PS256/384/512、EdDSA
    pub algorithm: String,
    /// HMAC 算法的共享密钥(HS* 系列必填)
    #[serde(default)]
    pub secret: Option<String>,
    /// RSA/ECDSA 算法的公钥 PEM 文本(RS*/ES*/PS* 系列必填)
    #[serde(default)]
    pub public_key: Option<String>,
    /// 携带 token 的请求头名,默认 `Authorization`
    #[serde(default)]
    pub header_name: Option<String>,
    /// token 前缀,默认 `Bearer `(含末尾空格)
    #[serde(default)]
    pub token_prefix: Option<String>,
    /// 从 query 参数取 token 的参数名,配置则启用 query 取值(默认不启用)
    #[serde(default)]
    pub query_name: Option<String>,
    /// 校验签发者(iss),配置则校验
    #[serde(default)]
    pub issuer: Option<String>,
    /// 校验受众(aud),配置则校验
    #[serde(default)]
    pub audience: Option<String>,
    /// 时钟偏差容忍秒数,用于 exp/nbf 校验,默认 60
    #[serde(default)]
    pub leeway_seconds: Option<u64>,
    /// 是否强制要求 `exp` claim(默认 true,JSON Web Token 规范必填)。
    /// 内部系统间签发的无 exp token(如长期有效的内部凭证)可置 false 放宽;
    /// 对外暴露的 token 不建议关闭。
    #[serde(default = "crate::impls::default_true")]
    pub require_exp: bool,
    /// claim 到下游请求头的映射,如 `{ "sub": "X-Consumer" }`。
    /// 注入前会先清除客户端可能伪造的同名头,防下游被欺骗。
    #[serde(default)]
    pub inject_claims: Option<HashMap<String, String>>,
    /// 验证通过后是否从请求中剥离凭证(默认 `true`,与 ApiKey/BasicAuth 对齐):
    /// `Authorization: Bearer <token>` 或 query 中的 token 原样转发上游会进入
    /// 上游访问日志,且上游可能误用网关侧凭证。
    #[serde(default = "crate::impls::default_true")]
    pub hide_credentials: bool,
}

pub struct JwtPlugin {
    decoding_key: DecodingKey,
    validation: Validation,
    header_name: String,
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
                    let h = HeaderName::from_str(header)
                        .map_err(|e| anyhow::anyhow!("无效的注入 header 名 [{}]: {}", header, e))?;
                    Ok((claim.clone(), h))
                })
                .collect::<anyhow::Result<Vec<_>>>()?,
            None => Vec::new(),
        };

        Ok(Self {
            decoding_key,
            validation,
            header_name: config
                .header_name
                .unwrap_or_else(|| "Authorization".to_string()),
            token_prefix: config.token_prefix.unwrap_or_else(|| "Bearer ".to_string()),
            query_name: config.query_name,
            inject_claims,
            hide_credentials: config.hide_credentials,
        })
    }

    /// 验证通过后按配置剥离凭证(默认剥离):Header 来源移除凭证头,
    /// Query 来源从 URI 剔除 token 参数。剥离只发生在验签通过之后。
    fn strip_credentials(&self, session: &mut Session, ctx: &mut GatewayCtx, source: &TokenSource) {
        if !self.hide_credentials {
            return;
        }
        match source {
            TokenSource::Header => {
                // 走 pingora wrapper 同步 CaseMap,避免序列化断言 panic
                let _ = session.req_header_mut().remove_header(&self.header_name);
            }
            TokenSource::Query => {
                let Some(name) = &self.query_name else {
                    return;
                };
                let uri = session.req_header().uri.clone();
                if let Some(query) = uri.query() {
                    // 快照剥离前的原始 query:同路由签名类插件(ApiSignature)
                    // 的验签材料是客户端实际发送的 query(见 GatewayCtx::original_query)。
                    ctx.original_query.get_or_insert_with(|| query.to_string());
                    // std::slice::from_ref:单个 &String 直接转 &[String] 切片,零堆分配
                    if let Some(filtered) =
                        super::strip_query_keys(query, std::slice::from_ref(name))
                    {
                        if let Some(new_uri) = rebuild_uri_with_query(&uri, &filtered) {
                            session.req_header_mut().set_uri(new_uri);
                        }
                    }
                }
            }
        }
    }
}

#[async_trait]
impl GatewayPlugin for JwtPlugin {
    fn name(&self) -> &str {
        "Jwt"
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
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
                match decode::<serde::de::IgnoredAny>(token, &self.decoding_key, &self.validation) {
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
                            while session
                                .req_header_mut()
                                .remove_header(header_name)
                                .is_some()
                            {}

                            // 检查是否全为安全可见 ASCII 字符(0x20..=0x7E)。若含非 ASCII、中文或控制字符则安全百分号编码(问题 10, 11)
                            let final_val = if value.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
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

                            match HeaderValue::from_str(&final_val) {
                                Ok(hv) => {
                                    let _ = session
                                        .req_header_mut()
                                        .insert_header(header_name.clone(), hv);
                                }
                                Err(e) => {
                                    log::warn!(
                                        "Jwt 插件: claim [{}] 转 HeaderValue 失败: {}",
                                        claim_name,
                                        e
                                    );
                                }
                            }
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
    }
}

impl GatewayPluginWithConfig for JwtPlugin {
    type Config = JwtConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(JwtPlugin::new(config)?))
    }
}

inventory::submit! {
    &AutoPluginCreator::<JwtPlugin>::new("Jwt") as &'static dyn PluginCreator
}

/// 解析算法字符串为 jsonwebtoken 的 Algorithm 枚举。
fn parse_algorithm(algorithm: &str) -> anyhow::Result<Algorithm> {
    Ok(match algorithm {
        "HS256" => Algorithm::HS256,
        "HS384" => Algorithm::HS384,
        "HS512" => Algorithm::HS512,
        "RS256" => Algorithm::RS256,
        "RS384" => Algorithm::RS384,
        "RS512" => Algorithm::RS512,
        "ES256" => Algorithm::ES256,
        "ES384" => Algorithm::ES384,
        "PS256" => Algorithm::PS256,
        "PS384" => Algorithm::PS384,
        "PS512" => Algorithm::PS512,
        "EdDSA" => Algorithm::EdDSA,
        other => anyhow::bail!("不支持的 JWT 算法: {}", other),
    })
}

/// 根据算法族构建验签密钥:HMAC 用 secret,RSA/PS 用 RSA 公钥 PEM,ECDSA 用 EC 公钥 PEM。
fn build_decoding_key(algorithm: Algorithm, config: &JwtConfig) -> anyhow::Result<DecodingKey> {
    match algorithm {
        Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512 => {
            let secret = config
                .secret
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("HMAC 算法需要配置 secret"))?;
            // 最小密钥长度:HMAC 弱密钥可被离线爆破(HS256 需 ≥ 256bit 熵,保守下限 128bit)
            if secret.len() < 16 {
                anyhow::bail!("HMAC 算法 secret 长度不足 16 字节,弱密钥可被离线爆破");
            }
            Ok(DecodingKey::from_secret(secret.as_bytes()))
        }
        Algorithm::RS256
        | Algorithm::RS384
        | Algorithm::RS512
        | Algorithm::PS256
        | Algorithm::PS384
        | Algorithm::PS512 => {
            let pem = config
                .public_key
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("RSA/PS 算法需要配置 public_key (PEM)"))?;
            DecodingKey::from_rsa_pem(pem.as_bytes())
                .map_err(|e| anyhow::anyhow!("RSA 公钥 PEM 解析失败: {}", e))
        }
        Algorithm::ES256 | Algorithm::ES384 => {
            let pem = config
                .public_key
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("ECDSA 算法需要配置 public_key (PEM)"))?;
            DecodingKey::from_ec_pem(pem.as_bytes())
                .map_err(|e| anyhow::anyhow!("ECDSA 公钥 PEM 解析失败: {}", e))
        }
        Algorithm::EdDSA => {
            let pem = config
                .public_key
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("EdDSA 算法需要配置 public_key (PEM)"))?;
            DecodingKey::from_ed_pem(pem.as_bytes())
                .map_err(|e| anyhow::anyhow!("EdDSA 公钥 PEM 解析失败: {}", e))
        }
    }
}

/// 从请求头(优先)或 query 参数提取 JWT。header 取值时剥离指定前缀(如 `Bearer `)。
/// 返回全部候选 (token, 来源):header 至多一个 + query 的**所有同名取值**,
/// 供验签阶段逐个尝试——旧实现只取第一个 query 值,重复参数(?token=stale&
/// token=valid)时首个失效即误判 401,合法客户端或被复写 query 的代理被拒绝。
fn extract_token(
    session: &Session,
    header_name: &str,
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
        // 前缀剥离大小写不敏感(默认 "Bearer "):"bearer xxx" 也接受,标准客户端
        // 可能使用任意大小写组合。
        let token = raw
            .strip_prefix(token_prefix)
            .or_else(|| strip_prefix_ignore_case(raw, token_prefix));
        // 配置了前缀(默认 "Bearer ")但请求头不以该前缀开头:不加候选,不把整个
        // raw 值当 token。旧实现 unwrap_or(raw) 使前缀仅具「提示性」——依赖
        // 「只接受 Bearer 令牌」的运维假设得不到保证,裸 JWT 也会通过验签。
        // 前缀为空串时 strip_prefix("") 恒成功,不影响「未配置前缀」的兼容路径。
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
        for v in query_values(q, name) {
            if candidates.len() >= MAX_TOKEN_CANDIDATES {
                log::debug!(
                    "Jwt 插件: 候选令牌数量达到上限 {}，已截断多余 query 令牌",
                    MAX_TOKEN_CANDIDATES
                );
                break;
            }
            candidates.push((v, TokenSource::Query));
        }
    }
    candidates
}

/// 返回 query 串中指定参数名的**全部**非空取值(percent-decode + trim 后)。
fn query_values<'a>(query: &'a str, name: &'a str) -> impl Iterator<Item = String> + 'a {
    query.split('&').filter_map(move |pair| {
        let (k, v) = pair.split_once('=')?;
        if percent_decode(k) != name {
            return None;
        }
        let v = percent_decode(v);
        let v = v.trim();
        if v.is_empty() {
            None
        } else {
            Some(v.to_string())
        }
    })
}

/// 从 query 串中剔除指定参数(凭证剥离用),返回剔除后的 query 串;
/// 无匹配参数时返回 None(调用方保持原 URI 零改动)。
///
/// **按原始字节剔除,不整体重编码**(同 ApiKey 插件):Serializer 重建会改变
/// 其余参数的字节,与同路由签名类插件的验签材料不一致。
///
/// key 比较与认证侧同口径:两侧均对 key 做 percent_decode 后再比较,
/// percent-encoded 参数名(如 `?to%6Ben=xxx`)在认证与剥离两侧行为一致。
/// 从 query string 中按名取值,并对值做 URL 解码(`+` -> 空格, `%xx` -> 字节)。
/// JWT 的 base64url 字符集本身不含需编码的字符,但客户端按标准仍可能
/// percent 编码整个 query 值,不解码会导致「签名明明合法却校验必失败」。
///
/// key 同样做 percent-decode 后比较:与 `strip_query_param` 保持一致,
/// 使 percent-encoded 参数名(如 `?to%6Ben=xxx`)在认证与剥离两侧行为统一。
///
/// 认证侧已改用 [`query_values`] 扫描全部同名取值;本函数仅保留供单测验证
/// 取值口径。
#[cfg(test)]
fn parse_query_value(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if percent_decode(k) == name {
                // 先解码后 trim(与 api_key 的 form_urlencoded 实现同口径):
                // 旧实现 trim 在解码前,客户端发送 `?token=%20abc%20`(percent
                // 编码的空格)时解码结果是前后带空格的 " abc ",验签必失败。
                let v = percent_decode(v);
                let v = v.trim();
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

/// 忽略大小写的前缀剥离。
///
/// prefix 通常为 ASCII("Bearer "),但 header 值可能以多字节 UTF-8 字符紧跟其后
/// (如 "Beareré",é 占 2 字节可能横跨 prefix.len() 边界)——直接按字节切片会 panic,
/// 必须先校验 `is_char_boundary`。非边界时返回 None,由调用方回退原值(验签失败 401)。
fn strip_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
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
        ErrorKind::InvalidToken => "JWT 格式无效".to_string(),
        // 其余错误类型不向客户端回显 Debug 串(可能泄露内部细节,如缺失的 claim 名)
        _ => "JWT 验证失败".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::impls::strip_query_keys;
    use jsonwebtoken::{EncodingKey, Header, encode};
    use serde_json::json;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    /// 构造一个 HS256 + 注入 sub 的测试插件
    fn make_hs256_plugin(secret: &str) -> JwtPlugin {
        JwtPlugin::new(JwtConfig {
            algorithm: "HS256".to_string(),
            secret: Some(secret.to_string()),
            public_key: None,
            header_name: None,
            token_prefix: None,
            query_name: None,
            issuer: None,
            audience: None,
            leeway_seconds: Some(60),
            require_exp: true,
            inject_claims: Some(
                [("sub".to_string(), "X-Consumer".to_string())]
                    .into_iter()
                    .collect(),
            ),
            hide_credentials: true,
        })
        .unwrap()
    }

    fn encode_hs256(secret: &str, claims: &Value) -> String {
        encode(
            &Header::new(Algorithm::HS256),
            claims,
            &EncodingKey::from_secret(secret.as_bytes()),
        )
        .unwrap()
    }

    #[test]
    fn valid_hs256_token_decodes() {
        let plugin = make_hs256_plugin("s3cret-s3cret-s3cret");
        let claims = json!({ "sub": "alice", "exp": now_secs() + 300 });
        let token = encode_hs256("s3cret-s3cret-s3cret", &claims);
        let data = decode::<Value>(&token, &plugin.decoding_key, &plugin.validation).unwrap();
        assert_eq!(
            data.claims.get("sub").and_then(|v| v.as_str()),
            Some("alice")
        );
    }

    #[test]
    fn fast_path_ignored_any_decodes() {
        let plugin = JwtPlugin::new(JwtConfig {
            algorithm: "HS256".to_string(),
            secret: Some("s3cret-s3cret-s3cret".to_string()),
            public_key: None,
            header_name: None,
            token_prefix: None,
            query_name: None,
            issuer: None,
            audience: None,
            leeway_seconds: Some(60),
            require_exp: true,
            inject_claims: None,
            hide_credentials: true,
        })
        .unwrap();
        let claims = json!({ "sub": "bob", "exp": now_secs() + 300 });
        let token = encode_hs256("s3cret-s3cret-s3cret", &claims);
        assert!(
            decode::<serde::de::IgnoredAny>(&token, &plugin.decoding_key, &plugin.validation)
                .is_ok()
        );
    }

    #[test]
    fn expired_token_rejected() {
        let plugin = make_hs256_plugin("s3cret-s3cret-s3cret");
        // 5 分钟前过期,leeway 60s 不足以挽救
        let claims = json!({ "sub": "alice", "exp": now_secs() - 300 });
        let token = encode_hs256("s3cret-s3cret-s3cret", &claims);
        let err = decode::<Value>(&token, &plugin.decoding_key, &plugin.validation).unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::ExpiredSignature));
    }

    #[test]
    fn wrong_secret_rejected() {
        let plugin = make_hs256_plugin("correct-correct-correct");
        let claims = json!({ "sub": "alice", "exp": now_secs() + 300 });
        let token = encode_hs256("wrong", &claims);
        let err = decode::<Value>(&token, &plugin.decoding_key, &plugin.validation).unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::InvalidSignature));
    }

    #[test]
    fn claim_to_string_conversion() {
        assert_eq!(claim_to_string(&json!("x")), Some("x".to_string()));
        assert_eq!(claim_to_string(&json!(42)), Some("42".to_string()));
        assert_eq!(claim_to_string(&json!(["a", "b"])), Some("a,b".to_string()));
        assert_eq!(claim_to_string(&json!(null)), None);
    }

    #[test]
    fn parse_query_value_extracts() {
        assert_eq!(
            parse_query_value("a=1&token=xyz&b=2", "token"),
            Some("xyz".to_string())
        );
        assert_eq!(parse_query_value("a=1", "token"), None);
    }

    /// 回归:query 凭证剥离只剔除 token 参数,其余参数**按原始字节保留**
    /// (不整体重编码——重编码会改变签名类插件的验签材料)。
    #[test]
    fn test_strip_query_param() {
        assert_eq!(
            strip_query_keys("token=abc&foo=bar%20baz", &["token".to_string()]).as_deref(),
            Some("foo=bar%20baz"),
            "其余参数必须保留原始字节(不重编码)"
        );
        assert_eq!(strip_query_keys("foo=bar", &["token".to_string()]), None);
        assert_eq!(
            strip_query_keys("token=abc", &["token".to_string()]).as_deref(),
            Some("")
        );
    }

    /// 回归:query 凭证值须「先解码后 trim」(与 api_key 同口径)。
    /// 旧实现 trim 在解码前,`?token=%20abc%20`(percent 编码的空格)解码出
    /// " abc ",验签必失败;解码后 trim 应得到 "abc"。
    #[test]
    fn test_parse_query_value_decodes_then_trims() {
        assert_eq!(
            parse_query_value("token=%20abc%20&x=1", "token").as_deref(),
            Some("abc")
        );
        // 未编码空白同样 trim
        assert_eq!(
            parse_query_value("token=  abc  ", "token").as_deref(),
            Some("abc")
        );
        // 解码后为空(纯空白)不返回
        assert!(parse_query_value("token=%20%20", "token").is_none());
        // 正常值不受影响
        assert_eq!(
            parse_query_value("token=eyJhbGciOiJIUzI1NiJ9&x=1", "token").as_deref(),
            Some("eyJhbGciOiJIUzI1NiJ9")
        );
    }

    /// 回归:token 剥离后的 URI 重建保留 scheme/authority/path。
    #[test]
    fn test_rebuild_uri_with_query_keeps_authority() {
        let uri: http::Uri = "http://gw.example.com/pets?token=abc&status=ok"
            .parse()
            .unwrap();
        let rebuilt = rebuild_uri_with_query(&uri, "status=ok").unwrap();
        assert_eq!(rebuilt.to_string(), "http://gw.example.com/pets?status=ok");
        let rebuilt = rebuild_uri_with_query(&uri, "").unwrap();
        assert_eq!(rebuilt.to_string(), "http://gw.example.com/pets");
    }

    #[tokio::test]
    async fn test_jwt_inject_non_ascii_claims() {
        use jsonwebtoken::{EncodingKey, Header, encode};

        let secret = "12345678901234567890";
        let mut claims = serde_json::Map::new();
        claims.insert("sub".to_string(), json!("1001"));
        claims.insert("name".to_string(), json!("张三"));

        let token = encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(secret.as_bytes()),
        )
        .unwrap();

        let mut inject = HashMap::new();
        inject.insert("name".to_string(), "x-user-name".to_string());
        inject.insert("sub".to_string(), "x-user-id".to_string());

        let config = JwtConfig {
            secret: Some(secret.to_string()),
            public_key: None,
            algorithm: "HS256".to_string(),
            header_name: Some("Authorization".to_string()),
            token_prefix: Some("Bearer ".to_string()),
            query_name: None,
            issuer: None,
            audience: None,
            leeway_seconds: None,
            require_exp: false,
            inject_claims: Some(inject),
            hide_credentials: false,
        };

        let plugin = JwtPlugin::new(config).unwrap();

        let (mut client, server) = tokio::io::duplex(1024);
        let stream: pingora::protocols::Stream = Box::new(server);
        let mut session = Session::new_h1(stream);

        let req_str = format!(
            "GET /test HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\n\r\n",
            token
        );
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            client.write_all(req_str.as_bytes()).await.unwrap();
        });
        session.read_request().await.unwrap();

        let mut ctx = GatewayCtx::default();

        let act = plugin.request_filter(&mut session, &mut ctx).await.unwrap();
        assert_eq!(act, PluginAction::Continue);

        let headers = &session.req_header().headers;
        assert_eq!(headers.get("x-user-id").unwrap(), "1001");
        // 中文经过 percent-encode 保护注入 (BUG-4)
        assert_eq!(headers.get("x-user-name").unwrap(), "%E5%BC%A0%E4%B8%89");
    }

    #[tokio::test]
    async fn test_extract_token_caps_query_candidates_to_prevent_dos() {
        let config = JwtConfig {
            secret: Some("super-secret-key".to_string()),
            public_key: None,
            algorithm: "HS256".to_string(),
            header_name: Some("Authorization".to_string()),
            token_prefix: Some("Bearer ".to_string()),
            query_name: Some("token".to_string()),
            issuer: None,
            audience: None,
            leeway_seconds: None,
            require_exp: false,
            inject_claims: None,
            hide_credentials: false,
        };
        let plugin = JwtPlugin::new(config).unwrap();

        let params: Vec<String> = (0..50).map(|i| format!("token=invalid_{i}")).collect();
        let req_str = format!(
            "GET /test?{} HTTP/1.1\r\nHost: localhost\r\n\r\n",
            params.join("&")
        );

        let (mut client, server) = tokio::io::duplex(4096);
        let stream: pingora::protocols::Stream = Box::new(server);
        let mut session = Session::new_h1(stream);
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            client.write_all(req_str.as_bytes()).await.unwrap();
        });
        session.read_request().await.unwrap();

        let candidates = extract_token(
            &session,
            &plugin.header_name,
            &plugin.token_prefix,
            &plugin.query_name,
        );
        assert_eq!(
            candidates.len(),
            MAX_TOKEN_CANDIDATES,
            "候选令牌数应被严格截断为 MAX_TOKEN_CANDIDATES"
        );

        let mut ctx = GatewayCtx::default();
        let act = plugin.request_filter(&mut session, &mut ctx).await.unwrap();
        assert!(matches!(
            act,
            PluginAction::ShortCircuit { status: 401, .. }
        ));
    }
}
