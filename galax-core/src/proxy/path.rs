/// 核心路径改写函数（根据 strip_prefix 和 strip_index 重新构造路径）
pub fn rewrite_path(
    path: &str,
    strip_prefix: Option<usize>,
    strip_index: Option<usize>,
) -> Option<String> {
    let mut new_path_changed = false;
    let mut segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    // 1. 处理 strip_prefix (裁剪前 N 个前缀)
    //    段数不足时按可用段裁剪(与 Spring StripPrefix 裁空行为一致,不静默跳过);
    //    strip_prefix=0 视为未配置,不触发改写。
    if let Some(count) = strip_prefix.filter(|&c| c > 0) {
        let n = count.min(segments.len());
        if n > 0 {
            segments.drain(..n);
            new_path_changed = true;
        }
    }

    // 2. 处理 strip_index (裁剪第 N 个前缀，1-indexed)
    if let Some(idx) = strip_index.filter(|&i| i >= 1 && segments.len() >= i) {
        segments.remove(idx - 1);
        new_path_changed = true;
    }

    if new_path_changed {
        let mut rewritten = "/".to_string() + &segments.join("/");
        if path.len() > 1 && path.ends_with('/') && !rewritten.ends_with('/') {
            rewritten.push('/');
        }
        Some(rewritten)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rewrite_path_preserves_trailing_slash() {
        assert_eq!(
            rewrite_path("/api/v1/users/", Some(2), None),
            Some("/users/".to_string())
        );
        assert_eq!(
            rewrite_path("/api/v1/users", Some(2), None),
            Some("/users".to_string())
        );
        assert_eq!(
            rewrite_path("/api/v1/", Some(2), None),
            Some("/".to_string())
        );
        assert_eq!(
            rewrite_path("/api/v1", Some(2), None),
            Some("/".to_string())
        );
        assert_eq!(
            rewrite_path("/api/v1/orders/", None, Some(1)),
            Some("/v1/orders/".to_string())
        );
    }
}
