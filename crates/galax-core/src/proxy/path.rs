use std::borrow::Cow;

/// 核心路径改写函数（根据 `strip_prefix` 和 `strip_index` 重新构造路径）。
///
/// # 设计原理（Why）
/// 高频 `strip_prefix` 场景通过单次字节扫描直接定位第 `N` 段之后的紧邻斜杠下标并返回
/// `Cow::Borrowed(&path[idx..])`，在无连续斜杠与无 `strip_index` 时实现零堆分配改写；
/// 仅当存在 `strip_index` 或需要折叠连续斜杠时才退化到单次分配拼装。
pub fn rewrite_path(
    path: &str,
    strip_prefix: Option<usize>,
    strip_index: Option<usize>,
) -> Option<Cow<'_, str>> {
    let prefix_count = strip_prefix.unwrap_or(0);
    let idx_1based = strip_index.filter(|&i| i >= 1);

    // 仅配置了 strip_prefix 时走零分配单遍字节扫描快路径
    if prefix_count > 0 && idx_1based.is_none() {
        let bytes = path.as_bytes();
        let mut i = 0usize;
        let mut consumed = 0usize;
        while i < bytes.len() && consumed < prefix_count {
            while i < bytes.len() && bytes[i] == b'/' {
                i += 1;
            }
            if i == bytes.len() {
                break;
            }
            while i < bytes.len() && bytes[i] != b'/' {
                i += 1;
            }
            consumed += 1;
        }
        if consumed == 0 {
            return None;
        }

        let mut next = i;
        while next < bytes.len() && bytes[next] == b'/' {
            next += 1;
        }
        if next == bytes.len() {
            return Some(Cow::Borrowed("/"));
        }

        let tail = &bytes[next..];
        let has_double_slash = tail.windows(2).any(|w| w == b"//");
        if !has_double_slash && next > 0 && bytes[next - 1] == b'/' {
            return Some(Cow::Borrowed(&path[next - 1..]));
        }
    }

    let mut new_path_changed = false;
    let mut segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    // 1. 处理 strip_prefix (裁剪前 N 个前缀)
    //    段数不足时按可用段裁剪(与 Spring StripPrefix 裁空行为一致,不静默跳过);
    //    strip_prefix=0 视为未配置,不触发改写。
    if prefix_count > 0 {
        let n = prefix_count.min(segments.len());
        if n > 0 {
            segments.drain(..n);
            new_path_changed = true;
        }
    }

    // 2. 处理 strip_index (裁剪第 N 个前缀，1-indexed)
    if let Some(idx) = idx_1based.filter(|&i| segments.len() >= i) {
        segments.remove(idx - 1);
        new_path_changed = true;
    }

    if !new_path_changed {
        return None;
    }

    let trailing_slash = path.len() > 1 && path.ends_with('/');
    let capacity = 1 + segments.iter().map(|s| s.len() + 1).sum::<usize>();
    let mut rewritten = String::with_capacity(capacity);
    if segments.is_empty() {
        rewritten.push('/');
    } else {
        for seg in segments {
            rewritten.push('/');
            rewritten.push_str(seg);
        }
        if trailing_slash {
            rewritten.push('/');
        }
    }
    Some(Cow::Owned(rewritten))
}

/// 裁剪静态 `alias` 挂载语义匹配到的路径前缀段数。
///
/// 规则：跳过前 `segments` 个非空路径段后返回剩余路径（始终以 `/` 开头）；
/// 裁剪后无剩余段时归一为根路径 `/`；`segments == 0` 或请求路径段数不足时返回 `None`
/// （表示无需裁剪）。
pub(crate) fn strip_alias_mount_prefix(path: &str, segments: usize) -> Option<Cow<'_, str>> {
    if segments == 0 {
        return None;
    }
    let bytes = path.as_bytes();
    let mut index = 0usize;
    let mut consumed = 0usize;
    while consumed < segments {
        while index < bytes.len() && bytes[index] == b'/' {
            index += 1;
        }
        if index == bytes.len() {
            return None;
        }
        while index < bytes.len() && bytes[index] != b'/' {
            index += 1;
        }
        consumed += 1;
    }
    if index == bytes.len() {
        return Some(Cow::Borrowed("/"));
    }
    Some(Cow::Borrowed(&path[index..]))
}

/// 按“静态 alias 挂载前缀裁剪 -> 路由显式 `strip_prefix`/`strip_index`”顺序计算静态解析路径。
///
/// 在 `Static` 执行器内部零拷贝消费（常见场景仅返回 `Cow::Borrowed`），不再就地改写
/// `Session` 请求 URI，确保前置插件与访问日志始终观测到客户端原始请求路径。
pub(crate) fn rewrite_static_resolve_path<'a>(
    raw_path: &'a str,
    static_alias_segments: Option<usize>,
    strip_prefix: Option<usize>,
    strip_index: Option<usize>,
) -> Cow<'a, str> {
    let after_alias = static_alias_segments
        .and_then(|segments| strip_alias_mount_prefix(raw_path, segments))
        .unwrap_or(Cow::Borrowed(raw_path));
    match after_alias {
        Cow::Borrowed(path) => {
            rewrite_path(path, strip_prefix, strip_index).unwrap_or(Cow::Borrowed(path))
        }
        Cow::Owned(path) => match rewrite_path(&path, strip_prefix, strip_index) {
            Some(rewritten) => Cow::Owned(rewritten.into_owned()),
            None => Cow::Owned(path),
        },
    }
}

/// 替换 URI 路径部分（保留原有 Query 与可选 Scheme/Authority），避免 `uri.clone()` 与额外 `String` 分配。
pub(super) fn rebuild_uri_with_path(
    uri: &http::Uri,
    new_path: &str,
) -> Result<http::Uri, http::Error> {
    let pq: http::uri::PathAndQuery = if let Some(query) = uri.query() {
        let mut buf = String::with_capacity(new_path.len() + 1 + query.len());
        buf.push_str(new_path);
        buf.push('?');
        buf.push_str(query);
        buf.parse()?
    } else if new_path == "/" {
        http::uri::PathAndQuery::from_static("/")
    } else {
        new_path.parse()?
    };

    let mut parts = http::uri::Parts::default();
    if uri.scheme().is_some() || uri.authority().is_some() {
        parts.scheme = uri.scheme().cloned();
        parts.authority = uri.authority().cloned();
    }
    parts.path_and_query = Some(pq);
    Ok(http::Uri::from_parts(parts)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rewrite_path_preserves_trailing_slash() {
        assert_eq!(
            rewrite_path("/api/v1/users/", Some(2), None).as_deref(),
            Some("/users/")
        );
        assert!(matches!(
            rewrite_path("/api/v1/users/", Some(2), None),
            Some(Cow::Borrowed("/users/"))
        ));
        assert_eq!(
            rewrite_path("/api/v1/users", Some(2), None).as_deref(),
            Some("/users")
        );
        assert_eq!(
            rewrite_path("/api/v1/", Some(2), None).as_deref(),
            Some("/")
        );
        assert_eq!(rewrite_path("/api/v1", Some(2), None).as_deref(), Some("/"));
        assert_eq!(
            rewrite_path("/api//v1///users//orders/", Some(2), None).as_deref(),
            Some("/users/orders/")
        );
        assert_eq!(rewrite_path("/", Some(2), None), None);
        assert_eq!(
            rewrite_path("/api/v1/orders/", None, Some(1)).as_deref(),
            Some("/v1/orders/")
        );
    }

    #[test]
    fn test_strip_alias_mount_prefix_boundaries() {
        assert_eq!(strip_alias_mount_prefix("/test", 1).as_deref(), Some("/"));
        assert_eq!(strip_alias_mount_prefix("/test/", 1).as_deref(), Some("/"));
        assert_eq!(
            strip_alias_mount_prefix("/test/a.js", 1).as_deref(),
            Some("/a.js")
        );
        assert_eq!(
            strip_alias_mount_prefix("/test/assets/app.js", 1).as_deref(),
            Some("/assets/app.js")
        );
        assert_eq!(
            strip_alias_mount_prefix("/test/a/", 1).as_deref(),
            Some("/a/")
        );
        assert_eq!(
            strip_alias_mount_prefix("/orgs/42/teams/x", 2).as_deref(),
            Some("/teams/x")
        );
        assert_eq!(strip_alias_mount_prefix("/test/a", 0), None);
        assert_eq!(strip_alias_mount_prefix("/test", 2), None);
    }

    #[test]
    fn test_rewrite_static_resolve_path_orders_alias_before_strip() {
        let rewritten = rewrite_static_resolve_path("/test/a/b", Some(1), Some(1), None);
        assert_eq!(rewritten.as_ref(), "/b");
        assert!(matches!(rewritten, Cow::Borrowed("/b")));

        assert_eq!(
            rewrite_static_resolve_path("/test", Some(1), None, None).as_ref(),
            "/"
        );
        assert_eq!(
            rewrite_static_resolve_path("/test/a.js", None, None, None).as_ref(),
            "/test/a.js"
        );
        assert_eq!(
            rewrite_static_resolve_path("/test/a.js", Some(0), None, None).as_ref(),
            "/test/a.js"
        );
    }

    #[test]
    fn test_rebuild_uri_with_path_preserves_query_and_authority() {
        let origin_uri: http::Uri = "/api/v1/users?active=1".parse().expect("合法 URI");
        let rewritten = rebuild_uri_with_path(&origin_uri, "/users").expect("重建应成功");
        assert_eq!(rewritten.to_string(), "/users?active=1");

        let root_uri: http::Uri = "/api/v1".parse().expect("合法 URI");
        let rewritten_root = rebuild_uri_with_path(&root_uri, "/").expect("重建应成功");
        assert_eq!(rewritten_root.to_string(), "/");

        let abs_uri: http::Uri = "https://example.com:8443/api/v1/items?k=v"
            .parse()
            .expect("合法绝对 URI");
        let rewritten_abs = rebuild_uri_with_path(&abs_uri, "/items").expect("重建应成功");
        assert_eq!(
            rewritten_abs.to_string(),
            "https://example.com:8443/items?k=v"
        );
    }
}
