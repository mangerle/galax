//! 控制台管理端审计动作分类辅助。

/// 将受保护写请求映射为审计动作分类（不记录请求体，避免敏感信息落库）。
pub(crate) fn audit_action_for_mutation(method: &str, path: &str) -> String {
    let category = if path.starts_with("/users") {
        "user_management"
    } else if path.starts_with("/user/") {
        "user_self_service"
    } else if path.starts_with("/session") {
        "session"
    } else {
        "config_change"
    };
    format!("{category}:{method}")
}
