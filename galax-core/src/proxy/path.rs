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
