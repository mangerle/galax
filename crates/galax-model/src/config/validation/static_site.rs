use std::collections::HashSet;

use http::{HeaderName, HeaderValue};

use super::{ConfigValidationResult, validation_err};
use crate::static_site::StaticSiteConfig;

/// 由静态资源响应框架统一控制的响应头，禁止通过站点 `headers` 覆盖。
///
/// 这些头的取值与请求协商、文件元数据或流式写出强绑定，用户覆盖会导致
/// Content-Length 与实际字节数不一致、条件缓存失效或压缩协商错乱。
pub const RESERVED_STATIC_RESPONSE_HEADERS: &[&str] = &[
    "content-length",
    "transfer-encoding",
    "content-type",
    "content-encoding",
    "etag",
    "last-modified",
    "cache-control",
    "accept-ranges",
    "vary",
    "content-range",
];

/// 校验站点内相对文件路径（index / not_found）：非空、非绝对路径、无逃逸或空段。
fn validate_relative_file_path(
    field: &str,
    site_id: &str,
    value: &str,
) -> ConfigValidationResult<()> {
    if value.trim().is_empty() {
        return Err(validation_err(format!(
            "静态站点 [{}] 的 {} 不能为空",
            site_id, field
        )));
    }
    if value.contains('\0') || value.contains('\\') || value.starts_with('/') {
        return Err(validation_err(format!(
            "静态站点 [{}] 的 {} [{}] 必须是相对站点根目录的路径，且不得包含反斜杠或空字节",
            site_id, field, value
        )));
    }
    for segment in value.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(validation_err(format!(
                "静态站点 [{}] 的 {} [{}] 包含非法路径段 [{segment}]，不得包含空段、. 或 ..",
                site_id, field, value
            )));
        }
    }
    Ok(())
}

/// 校验站点 ID：非空且仅允许字母、数字、下划线、中划线与点，避免在 `static://` URI 与路由中产生歧义。
fn validate_site_id(id: &str) -> ConfigValidationResult<()> {
    if id.trim().is_empty() {
        return Err(validation_err("静态站点 id 不能为空"));
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        return Err(validation_err(format!(
            "静态站点 id [{}] 包含非法字符，仅支持字母、数字、下划线、中划线和点",
            id
        )));
    }
    Ok(())
}

/// 校验站点 root 字段：非空、不含空字节，且拒绝直接指向文件系统根目录。
fn validate_root(root: &str, site_id: &str) -> ConfigValidationResult<()> {
    if root.trim().is_empty() {
        return Err(validation_err(format!(
            "静态站点 [{}] 的 root 不能为空",
            site_id
        )));
    }
    if root.contains('\0') {
        return Err(validation_err(format!(
            "静态站点 [{}] 的 root 不能包含空字节",
            site_id
        )));
    }
    if root.trim() == "/" {
        return Err(validation_err(format!(
            "静态站点 [{}] 的 root 不能是文件系统根目录 /，请指向具体的静态资源目录",
            site_id
        )));
    }
    Ok(())
}

/// 校验并编译缓存规则为 `(前缀, HeaderValue)` 列表（单一事实源，避免模型与运行期重复解析）。
///
/// # Errors
/// 当 `value` 为空或非合法 HTTP 头值，或 `prefix` 以 `/` 开头或包含 `.` / `..` / `\` / `\0` 时返回校验错误。
fn compile_static_cache_rules(
    site: &StaticSiteConfig,
) -> ConfigValidationResult<Vec<(String, HeaderValue)>> {
    let mut compiled = Vec::with_capacity(site.cache_control.len());
    for (index, rule) in site.cache_control.iter().enumerate() {
        if rule.value.trim().is_empty() {
            return Err(validation_err(format!(
                "静态站点 [{}] 的第 {} 条 cache_control 规则 value 不能为空",
                site.id,
                index + 1
            )));
        }
        let value = HeaderValue::from_str(&rule.value).map_err(|error| {
            validation_err(format!(
                "静态站点 [{}] 的第 {} 条 cache_control 规则 value [{}] 不是合法响应头值: {error}",
                site.id,
                index + 1,
                rule.value
            ))
        })?;
        if rule.prefix.starts_with('/')
            || rule.prefix.contains('\\')
            || rule.prefix.contains('\0')
            || rule
                .prefix
                .split('/')
                .any(|segment| segment == "." || segment == "..")
        {
            return Err(validation_err(format!(
                "静态站点 [{}] 的第 {} 条 cache_control 规则前缀 [{}] 非法：必须是相对路径前缀，不得以 / 开头或包含点段",
                site.id,
                index + 1,
                rule.prefix
            )));
        }
        compiled.push((rule.prefix.clone(), value));
    }
    Ok(compiled)
}

/// 校验预压缩配置：不允许重复编码。
fn validate_precompressed(site: &StaticSiteConfig) -> ConfigValidationResult<()> {
    let mut seen = HashSet::with_capacity(site.precompressed.len());
    for encoding in &site.precompressed {
        if !seen.insert(*encoding) {
            return Err(validation_err(format!(
                "静态站点 [{}] 的 precompressed 中编码 [{}] 重复配置",
                site.id,
                encoding.http_token()
            )));
        }
    }
    Ok(())
}

/// 校验并编译附加响应头为 `(HeaderName, HeaderValue)` 列表（禁止覆盖框架保留头）。
///
/// # Errors
/// 当头名非法、头值非法或试图覆盖 [`RESERVED_STATIC_RESPONSE_HEADERS`] 时返回校验错误。
fn compile_static_headers(
    site: &StaticSiteConfig,
) -> ConfigValidationResult<Vec<(HeaderName, HeaderValue)>> {
    let mut compiled = Vec::with_capacity(site.headers.len());
    for (name, value) in &site.headers {
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
            validation_err(format!(
                "静态站点 [{}] 的 headers 头名 [{}] 非法: {error}",
                site.id, name
            ))
        })?;
        if RESERVED_STATIC_RESPONSE_HEADERS.contains(&header_name.as_str()) {
            return Err(validation_err(format!(
                "静态站点 [{}] 的 headers 不得覆盖框架保留头 [{}]",
                site.id, header_name
            )));
        }
        let header_value = HeaderValue::from_str(value).map_err(|error| {
            validation_err(format!(
                "静态站点 [{}] 的 headers 头 [{}] 的值 [{}] 非法: {error}",
                site.id, name, value
            ))
        })?;
        compiled.push((header_name, header_value));
    }
    Ok(compiled)
}

/// 预编译后的静态站点 HTTP 规则（供运行期直接复用，避免二次解析）。
#[derive(Debug, Clone)]
pub struct CompiledStaticRules {
    /// 预解析的 Cache-Control 前缀规则（保持声明顺序，首个命中生效）。
    pub cache_control: Vec<(String, HeaderValue)>,
    /// 预解析的附加响应头（已校验非保留头）。
    pub headers: Vec<(HeaderName, HeaderValue)>,
}

/// 校验除 `root == "/"` 外的静态站点非目录实体字段并返回编译后的缓存与响应头规则。
///
/// # Errors
/// 当站点 ID、index、not_found、预压缩、缓存规则或附加响应头任一项非法时返回校验错误。
pub fn compile_static_site_rules(
    site: &StaticSiteConfig,
) -> ConfigValidationResult<CompiledStaticRules> {
    validate_site_id(&site.id)?;
    if site.root.trim().is_empty() {
        return Err(validation_err(format!(
            "静态站点 [{}] 的 root 不能为空",
            site.id
        )));
    }
    if site.root.contains('\0') {
        return Err(validation_err(format!(
            "静态站点 [{}] 的 root 不能包含空字节",
            site.id
        )));
    }
    validate_relative_file_path("index", &site.id, &site.index)?;
    if let Some(not_found) = &site.not_found {
        validate_relative_file_path("not_found", &site.id, not_found)?;
    }
    validate_precompressed(site)?;
    Ok(CompiledStaticRules {
        cache_control: compile_static_cache_rules(site)?,
        headers: compile_static_headers(site)?,
    })
}

/// 静态站点实体级校验（不依赖其他实体，可供控制台创建/更新预检复用）。
///
/// # Errors
/// 当站点 ID、root、index、not_found、预压缩、缓存规则或附加响应头任一项非法时
/// 返回 [`crate::config::ConfigValidationError`]。
pub fn validate_static_site_entity(site: &StaticSiteConfig) -> ConfigValidationResult<()> {
    validate_root(&site.root, &site.id)?;
    compile_static_site_rules(site).map(|_| ())
}

/// 跨实体：逐站点实体校验 + id 唯一性，返回站点 ID 集合供路由引用完整性校验。
///
/// # Errors
/// 当任一站点实体非法或存在重复 ID 时返回 [`crate::config::ConfigValidationError`]。
pub fn validate_static_sites(sites: &[StaticSiteConfig]) -> ConfigValidationResult<HashSet<&str>> {
    let mut seen: HashSet<&str> = HashSet::with_capacity(sites.len());
    for site in sites {
        validate_static_site_entity(site)?;
        if !seen.insert(site.id.as_str()) {
            return Err(validation_err(format!("静态站点 id 重复: {}", site.id)));
        }
    }
    Ok(seen)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::validation::validate_static_sites;
    use crate::static_site::{PrecompressedEncoding, StaticCacheRule};
    use std::collections::BTreeMap;

    fn valid_site() -> StaticSiteConfig {
        StaticSiteConfig {
            id: "web".to_string(),
            root: "./dist".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn test_valid_static_site_passes() {
        let mut site = valid_site();
        site.spa_fallback = true;
        site.precompressed = vec![PrecompressedEncoding::Br, PrecompressedEncoding::Gzip];
        site.cache_control.push(StaticCacheRule {
            prefix: "assets/".to_string(),
            value: "public, max-age=31536000, immutable".to_string(),
        });
        site.headers
            .insert("X-Content-Type-Options".to_string(), "nosniff".to_string());
        site.not_found = Some("404.html".to_string());
        assert!(validate_static_site_entity(&site).is_ok());
    }

    #[test]
    fn test_rejects_invalid_id_root_and_paths() {
        let mut site = valid_site();
        site.id = "bad/id".to_string();
        assert!(validate_static_site_entity(&site).is_err());

        let mut site = valid_site();
        site.root = "  ".to_string();
        assert!(validate_static_site_entity(&site).is_err());

        let mut site = valid_site();
        site.root = "/".to_string();
        assert!(validate_static_site_entity(&site).is_err());

        for bad_path in ["", "/index.html", "../index.html", "a//b", "a\\b", "a/./b"] {
            let mut site = valid_site();
            site.index = bad_path.to_string();
            assert!(
                validate_static_site_entity(&site).is_err(),
                "非法 index [{}] 应被拒绝",
                bad_path
            );
        }
    }

    #[test]
    fn test_rejects_duplicate_precompressed_and_reserved_headers() {
        let mut site = valid_site();
        site.precompressed = vec![PrecompressedEncoding::Gzip, PrecompressedEncoding::Gzip];
        assert!(validate_static_site_entity(&site).is_err());

        for reserved in [
            "Content-Length",
            "content-type",
            "etag",
            "cache-control",
            "vary",
        ] {
            let mut site = valid_site();
            site.headers.insert(reserved.to_string(), "x".to_string());
            assert!(
                validate_static_site_entity(&site).is_err(),
                "保留头 [{}] 应被拒绝",
                reserved
            );
        }

        let mut site = valid_site();
        site.headers
            .insert("X-Bad".to_string(), "bad\r\nvalue".to_string());
        assert!(validate_static_site_entity(&site).is_err());
    }

    #[test]
    fn test_rejects_invalid_cache_rules_and_duplicate_ids() {
        let mut site = valid_site();
        site.cache_control.push(StaticCacheRule {
            prefix: "/assets".to_string(),
            value: "no-cache".to_string(),
        });
        assert!(validate_static_site_entity(&site).is_err());

        let mut site = valid_site();
        site.cache_control.push(StaticCacheRule {
            prefix: String::new(),
            value: "no-cache\r\nX:1".to_string(),
        });
        assert!(validate_static_site_entity(&site).is_err());

        let sites = vec![valid_site(), valid_site()];
        assert!(validate_static_sites(&sites).is_err());

        let mut headers = BTreeMap::new();
        headers.insert("X-Custom".to_string(), "1".to_string());
        let mut site = valid_site();
        site.headers = headers;
        assert!(validate_static_sites(&[site]).is_ok());
    }

    #[test]
    fn reserved_headers_match_frontend_form_contract() {
        use std::collections::HashSet;

        // 前端表单保留头清单需与后端权威清单保持一致，防止任一侧新增头名后静默漂移。
        const FRONTEND_FORM: &str = include_str!(
            "../../../../../apps/galax-console/frontend/src/views/static-site/components/staticSiteForm.ts"
        );
        let start = FRONTEND_FORM
            .find("export const RESERVED_STATIC_RESPONSE_HEADERS")
            .expect("前端应导出保留响应头清单");
        let block = &FRONTEND_FORM[start..];
        let block = &block[..block.find("]);").expect("前端清单应以 Set 结束")];
        let frontend: HashSet<&str> = block
            .split('\'')
            .enumerate()
            .filter_map(|(index, part)| (index % 2 == 1).then_some(part))
            .collect();
        let backend: HashSet<&str> = RESERVED_STATIC_RESPONSE_HEADERS.iter().copied().collect();
        assert_eq!(
            frontend, backend,
            "前后端静态保留响应头清单必须一致，避免前端放行后端拒绝或反之"
        );
    }
}
