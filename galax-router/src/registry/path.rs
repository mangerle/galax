/// 遍历路径中的非空分段（跳过前导斜杠与连续斜杠）。
#[inline]
pub(crate) fn non_empty_segments(path: &str) -> impl Iterator<Item = &str> + '_ {
    path.split('/').filter(|segment| !segment.is_empty())
}

/// 提取路径中的首个非空分段，空路径返回 `None`。
#[inline]
pub(crate) fn first_non_empty_segment(path: &str) -> Option<&str> {
    non_empty_segments(path).next()
}
