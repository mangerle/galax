//! 管理端存储的内存实现，仅用于单元测试与路由测试。

use std::collections::HashMap;

use async_trait::async_trait;
use parking_lot::Mutex;

use super::{
    AdminError, AdminResult, AuditLogEntry, AuditLogFilter, AuditLogStore, AuditStatusFilter,
    IP_MAX_FAILURES, LOGIN_WINDOW_SECS, LoginLimitStore, NODE_ONLINE_TTL_SECS, NewAuditLog,
    NodeRecord, NodeRegistration, NodeRegistryStore, USERNAME_MAX_FAILURES, UserStore,
    audit_action_matches, normalize_username,
};
use crate::models::{INITIAL_TOKEN_VERSION, UserDefinition, UserRole};

#[derive(Default)]
struct MemoryState {
    users: Vec<UserDefinition>,
    failures: Vec<(String, i64)>,
    audit_logs: Vec<AuditLogEntry>,
    next_audit_id: i64,
    nodes: HashMap<String, StoredNode>,
}

struct StoredNode {
    registration: NodeRegistration,
    last_heartbeat_at: i64,
}

pub(crate) struct MemoryAdminStore {
    state: Mutex<MemoryState>,
}

impl MemoryAdminStore {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(MemoryState::default()),
        }
    }
}

#[async_trait]
impl UserStore for MemoryAdminStore {
    async fn setup_initialized(&self) -> AdminResult<bool> {
        Ok(!self.state.lock().users.is_empty())
    }
    async fn list_users(&self) -> AdminResult<Vec<UserDefinition>> {
        let mut users = self.state.lock().users.clone();
        users.sort_by(|left, right| left.username.cmp(&right.username));
        Ok(users)
    }
    async fn find_user(&self, username: &str) -> AdminResult<Option<UserDefinition>> {
        Ok(self
            .state
            .lock()
            .users
            .iter()
            .find(|user| user.username.eq_ignore_ascii_case(username))
            .cloned())
    }
    async fn create_user(
        &self,
        username: &str,
        role: UserRole,
        password_hash: &str,
        now: i64,
    ) -> AdminResult<()> {
        let mut state = self.state.lock();
        if state
            .users
            .iter()
            .any(|user| user.username.eq_ignore_ascii_case(username))
        {
            return Err(AdminError::Conflict(format!("用户 [{username}] 已存在")));
        }
        state.users.push(UserDefinition {
            username: username.to_string(),
            role,
            password_hash: password_hash.to_string(),
            token_version: INITIAL_TOKEN_VERSION,
            created_at: now,
            updated_at: now,
        });
        Ok(())
    }
    async fn update_user(
        &self,
        username: &str,
        password_hash: Option<&str>,
        role: Option<UserRole>,
        now: i64,
    ) -> AdminResult<()> {
        let mut state = self.state.lock();
        let admin_count = state
            .users
            .iter()
            .filter(|user| user.role == UserRole::Admin)
            .count();
        let Some(index) = state
            .users
            .iter()
            .position(|user| user.username.eq_ignore_ascii_case(username))
        else {
            return Err(AdminError::NotFound(format!("用户 [{username}] 不存在")));
        };
        if role == Some(UserRole::User)
            && state.users[index].role == UserRole::Admin
            && admin_count <= 1
        {
            return Err(AdminError::Conflict(
                "至少保留一个 admin 角色用户".to_string(),
            ));
        }
        if let Some(hash) = password_hash {
            state.users[index].password_hash = hash.to_string();
        }
        if let Some(role) = role {
            state.users[index].role = role;
        }
        state.users[index].token_version = state.users[index].token_version.saturating_add(1);
        state.users[index].updated_at = now;
        Ok(())
    }
    async fn delete_user(&self, username: &str) -> AdminResult<()> {
        let mut state = self.state.lock();
        let admin_count = state
            .users
            .iter()
            .filter(|user| user.role == UserRole::Admin)
            .count();
        let Some(index) = state
            .users
            .iter()
            .position(|user| user.username.eq_ignore_ascii_case(username))
        else {
            return Err(AdminError::NotFound(format!("用户 [{username}] 不存在")));
        };
        if state.users[index].role == UserRole::Admin && admin_count <= 1 {
            return Err(AdminError::Conflict(
                "至少保留一个 admin 角色用户".to_string(),
            ));
        }
        state.users.remove(index);
        Ok(())
    }
    async fn initialize_admin(
        &self,
        username: &str,
        password_hash: &str,
        now: i64,
    ) -> AdminResult<()> {
        let mut state = self.state.lock();
        if !state.users.is_empty() {
            return Err(AdminError::Conflict(
                "控制台已初始化,请使用登录接口".to_string(),
            ));
        }
        state.users.push(UserDefinition {
            username: username.to_string(),
            role: UserRole::Admin,
            password_hash: password_hash.to_string(),
            token_version: INITIAL_TOKEN_VERSION,
            created_at: now,
            updated_at: now,
        });
        Ok(())
    }
    async fn change_own_password(
        &self,
        username: &str,
        password_hash: &str,
        now: i64,
    ) -> AdminResult<()> {
        let mut state = self.state.lock();
        let Some(user) = state
            .users
            .iter_mut()
            .find(|user| user.username.eq_ignore_ascii_case(username))
        else {
            return Err(AdminError::NotFound(format!("用户 [{username}] 不存在")));
        };
        user.password_hash = password_hash.to_string();
        user.token_version = user.token_version.saturating_add(1);
        user.updated_at = now;
        Ok(())
    }
    async fn revoke_tokens(&self, username: &str, now: i64) -> AdminResult<()> {
        let mut state = self.state.lock();
        let Some(user) = state
            .users
            .iter_mut()
            .find(|user| user.username.eq_ignore_ascii_case(username))
        else {
            return Err(AdminError::NotFound(format!("用户 [{username}] 不存在")));
        };
        user.token_version = user.token_version.saturating_add(1);
        user.updated_at = now;
        Ok(())
    }
}

#[async_trait]
impl LoginLimitStore for MemoryAdminStore {
    async fn is_login_limited(
        &self,
        username: &str,
        ip: Option<&str>,
        now: i64,
    ) -> AdminResult<bool> {
        let cutoff = now.saturating_sub(LOGIN_WINDOW_SECS);
        let state = self.state.lock();
        if let Some(ip) = ip {
            let count = state
                .failures
                .iter()
                .filter(|(key, at)| key == &ip_key(ip) && *at > cutoff)
                .count();
            if count >= IP_MAX_FAILURES as usize {
                return Ok(true);
            }
        }
        let count = state
            .failures
            .iter()
            .filter(|(key, at)| key == &user_key(username) && *at > cutoff)
            .count();
        Ok(count >= USERNAME_MAX_FAILURES as usize)
    }
    async fn record_login_failure(
        &self,
        username: &str,
        ip: Option<&str>,
        now: i64,
    ) -> AdminResult<()> {
        let cutoff = now.saturating_sub(LOGIN_WINDOW_SECS);
        let mut state = self.state.lock();
        state.failures.retain(|(_, at)| *at > cutoff);
        for key in failure_keys(username, ip) {
            state.failures.push((key, now));
        }
        Ok(())
    }
    async fn clear_username_login_failures(&self, username: &str) -> AdminResult<()> {
        let key = user_key(username);
        let mut state = self.state.lock();
        state.failures.retain(|(existing, _)| existing != &key);
        Ok(())
    }
}

#[async_trait]
impl AuditLogStore for MemoryAdminStore {
    async fn record_audit(&self, entry: NewAuditLog) -> AdminResult<()> {
        let mut state = self.state.lock();
        state.next_audit_id += 1;
        let id = state.next_audit_id;
        state.audit_logs.push(AuditLogEntry {
            id,
            username: entry.username,
            action: entry.action,
            method: entry.method,
            path: entry.path,
            status_code: entry.status_code,
            detail: entry.detail,
            created_at: entry.created_at,
        });
        Ok(())
    }
    async fn list_audit_logs(&self, filter: &AuditLogFilter) -> AdminResult<Vec<AuditLogEntry>> {
        let limit = filter.limit.clamp(1, 500) as usize;
        let username = filter
            .username
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let action = filter
            .action
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let method = filter
            .method
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let state = self.state.lock();
        let mut logs: Vec<AuditLogEntry> = state
            .audit_logs
            .iter()
            .filter(|entry| filter.before_id.is_none_or(|cursor| entry.id < cursor))
            .filter(|entry| {
                filter
                    .start_at
                    .is_none_or(|start| entry.created_at >= start)
            })
            .filter(|entry| filter.end_at.is_none_or(|end| entry.created_at <= end))
            .filter(|entry| username.is_none_or(|name| entry.username.eq_ignore_ascii_case(name)))
            .filter(|entry| action.is_none_or(|act| audit_action_matches(&entry.action, act)))
            .filter(|entry| method.is_none_or(|m| entry.method.eq_ignore_ascii_case(m)))
            .filter(|entry| match filter.status {
                Some(AuditStatusFilter::Success) => entry.status_code < 400,
                Some(AuditStatusFilter::Failed) => entry.status_code >= 400,
                None => true,
            })
            .cloned()
            .collect();
        logs.sort_by_key(|left| std::cmp::Reverse(left.id));
        logs.truncate(limit);
        Ok(logs)
    }

    async fn prune_audit_logs(&self, cutoff: i64) -> AdminResult<u64> {
        let mut state = self.state.lock();
        let before = state.audit_logs.len();
        state.audit_logs.retain(|entry| entry.created_at >= cutoff);
        Ok((before - state.audit_logs.len()) as u64)
    }
}

#[async_trait]
impl NodeRegistryStore for MemoryAdminStore {
    async fn upsert_node_heartbeat(
        &self,
        registration: NodeRegistration,
        now: i64,
    ) -> AdminResult<()> {
        let mut state = self.state.lock();
        state.nodes.insert(
            registration.node_id.clone(),
            StoredNode {
                registration,
                last_heartbeat_at: now,
            },
        );
        Ok(())
    }
    async fn list_nodes(&self, now: i64) -> AdminResult<Vec<NodeRecord>> {
        let state = self.state.lock();
        let mut nodes: Vec<NodeRecord> = state
            .nodes
            .values()
            .map(|node| NodeRecord {
                node_id: node.registration.node_id.clone(),
                api_url: node.registration.api_url.clone(),
                version: node.registration.version.clone(),
                started_at: node.registration.started_at,
                last_heartbeat_at: node.last_heartbeat_at,
                metadata: node.registration.metadata.clone(),
                online: now.saturating_sub(node.last_heartbeat_at) <= NODE_ONLINE_TTL_SECS,
            })
            .collect();
        nodes.sort_by_key(|left| std::cmp::Reverse(left.last_heartbeat_at));
        Ok(nodes)
    }
    async fn prune_expired_nodes(&self, cutoff: i64) -> AdminResult<u64> {
        let mut state = self.state.lock();
        let before = state.nodes.len();
        state
            .nodes
            .retain(|_, node| node.last_heartbeat_at >= cutoff);
        Ok((before - state.nodes.len()) as u64)
    }
}

fn user_key(username: &str) -> String {
    format!("user:{}", normalize_username(username))
}

fn ip_key(ip: &str) -> String {
    format!("ip:{ip}")
}

fn failure_keys(username: &str, ip: Option<&str>) -> Vec<String> {
    let mut keys = Vec::with_capacity(2);
    keys.push(user_key(username));
    if let Some(ip) = ip {
        keys.push(ip_key(ip));
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn initialize_admin_is_atomic_and_last_admin_is_protected() {
        let store = MemoryAdminStore::new();
        assert!(!store.setup_initialized().await.unwrap());
        store.initialize_admin("admin", "hash", 100).await.unwrap();
        assert!(store.setup_initialized().await.unwrap());
        assert!(matches!(
            store.initialize_admin("other", "hash", 101).await,
            Err(AdminError::Conflict(_))
        ));
        assert!(matches!(
            store
                .update_user("admin", None, Some(UserRole::User), 102)
                .await,
            Err(AdminError::Conflict(_))
        ));
        assert!(matches!(
            store.delete_user("admin").await,
            Err(AdminError::Conflict(_))
        ));
    }

    #[tokio::test]
    async fn login_limiter_is_case_insensitive_shared_and_window_sliding() {
        let store = MemoryAdminStore::new();
        let now = 10_000;
        for _ in 0..USERNAME_MAX_FAILURES {
            store
                .record_login_failure("Admin", Some("1.1.1.1"), now)
                .await
                .unwrap();
        }
        assert!(
            store
                .is_login_limited("admin", Some("2.2.2.2"), now)
                .await
                .unwrap()
        );
        // 窗口滑动后旧记录失效
        assert!(
            !store
                .is_login_limited("admin", Some("2.2.2.2"), now + 301)
                .await
                .unwrap()
        );
        store.clear_username_login_failures("ADMIN").await.unwrap();
        assert!(!store.is_login_limited("admin", None, now).await.unwrap());

        for i in 0..IP_MAX_FAILURES {
            store
                .record_login_failure(&format!("user-{i}"), Some("9.9.9.9"), now)
                .await
                .unwrap();
        }
        assert!(
            store
                .is_login_limited("other", Some("9.9.9.9"), now)
                .await
                .unwrap()
        );
        store.clear_username_login_failures("user-0").await.unwrap();
        assert!(
            store
                .is_login_limited("other", Some("9.9.9.9"), now)
                .await
                .unwrap(),
            "成功登录只清理用户名维度计数，不得重置 IP 维度失败计数"
        );
    }

    #[tokio::test]
    async fn audit_and_node_registry_semantics() {
        let store = MemoryAdminStore::new();
        store
            .record_audit(NewAuditLog {
                username: "admin".to_string(),
                action: "config_change:POST".to_string(),
                method: "POST".to_string(),
                path: "/api/routes".to_string(),
                status_code: 201,
                detail: String::new(),
                created_at: 10,
            })
            .await
            .unwrap();
        store
            .record_audit(NewAuditLog {
                username: "alice".to_string(),
                action: "login_success".to_string(),
                method: "POST".to_string(),
                path: "/api/session/login".to_string(),
                status_code: 200,
                detail: String::new(),
                created_at: 11,
            })
            .await
            .unwrap();
        let latest = store
            .list_audit_logs(&AuditLogFilter {
                limit: 1,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(latest.len(), 1);
        assert_eq!(latest[0].username, "alice");
        let filtered = store
            .list_audit_logs(&AuditLogFilter {
                limit: 10,
                username: Some("ADMIN".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].path, "/api/routes");
        let older = store
            .list_audit_logs(&AuditLogFilter {
                limit: 10,
                before_id: Some(latest[0].id),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(older.len(), 1, "游标分页应只返回更早的日志记录");
        assert_eq!(older[0].username, "admin");
        let by_category = store
            .list_audit_logs(&AuditLogFilter {
                limit: 10,
                action: Some("config_change".to_string()),
                method: Some("post".to_string()),
                status: Some(AuditStatusFilter::Success),
                start_at: Some(10),
                end_at: Some(10),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(by_category.len(), 1, "分类前缀与方法/状态/时间组合应命中");
        assert_eq!(by_category[0].action, "config_change:POST");
        assert!(
            store
                .list_audit_logs(&AuditLogFilter {
                    limit: 10,
                    action: Some("config".to_string()),
                    ..Default::default()
                })
                .await
                .unwrap()
                .is_empty(),
            "非白名单动作前缀应按精确匹配，不得意外模糊命中"
        );
        store
            .record_audit(NewAuditLog {
                username: "bob".to_string(),
                action: "login_failed".to_string(),
                method: "POST".to_string(),
                path: "/api/session/login".to_string(),
                status_code: 401,
                detail: "密码错误".to_string(),
                created_at: 12,
            })
            .await
            .unwrap();
        let failed_only = store
            .list_audit_logs(&AuditLogFilter {
                limit: 10,
                status: Some(AuditStatusFilter::Failed),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(failed_only.len(), 1);
        assert_eq!(failed_only[0].action, "login_failed");
        let pruned = store.prune_audit_logs(11).await.unwrap();
        assert_eq!(pruned, 1, "应仅清理创建时间早于 cutoff 的审计日志");
        assert_eq!(
            store
                .list_audit_logs(&AuditLogFilter {
                    limit: 10,
                    ..Default::default()
                })
                .await
                .unwrap()
                .len(),
            2,
            "保留期内审计日志不得被误删"
        );

        store
            .upsert_node_heartbeat(
                NodeRegistration {
                    node_id: "node-1".to_string(),
                    api_url: "http://127.0.0.1:9000".to_string(),
                    version: "1.0.0".to_string(),
                    started_at: 1,
                    metadata: String::new(),
                },
                100,
            )
            .await
            .unwrap();
        let nodes = store.list_nodes(110).await.unwrap();
        assert!(nodes[0].online);
        let nodes = store.list_nodes(200).await.unwrap();
        assert!(!nodes[0].online);

        // 过期清理：cutoff 之后保留、之前删除
        store
            .upsert_node_heartbeat(
                NodeRegistration {
                    node_id: "node-fresh".to_string(),
                    api_url: "http://127.0.0.1:9001".to_string(),
                    version: "1.0.0".to_string(),
                    started_at: 1,
                    metadata: String::new(),
                },
                500,
            )
            .await
            .unwrap();
        let removed = store.prune_expired_nodes(300).await.unwrap();
        assert_eq!(removed, 1, "仅应清理心跳早于 cutoff 的节点");
        let nodes = store.list_nodes(510).await.unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].node_id, "node-fresh");
    }
}
