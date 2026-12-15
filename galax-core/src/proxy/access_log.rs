use std::borrow::Cow;

use galax_common::access_log::access_log_uri as format_access_log_uri;

pub use galax_common::access_log::set_access_log_query_policy;

/// 按启动配置策略转换访问日志中的路径与 Query。
pub(super) fn access_log_uri(path_and_query: &str) -> Cow<'_, str> {
    format_access_log_uri(path_and_query)
}
