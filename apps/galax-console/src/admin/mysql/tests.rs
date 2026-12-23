use super::*;
use crate::admin::{
    AdminError, AuditLogFilter, AuditLogStore, AuditStatusFilter, LoginLimitStore, NewAuditLog,
    NodeRegistration, NodeRegistryStore, UserStore,
};
use crate::admin::{IP_MAX_FAILURES, USERNAME_MAX_FAILURES};
use crate::models::UserRole;
use galax_config::AdminDatabaseConfig;

#[tokio::test]
#[ignore = "需要本地 MySQL 并执行 sql/console.sql 初始化管理端库"]
async fn test_admin_mysql_live_crud_limits_audit_nodes() {
    let url = std::env::var("GALAX_TEST_ADMIN_MYSQL_URL")
        .unwrap_or_else(|_| "mysql://root:root@127.0.0.1:3306/galax_console".to_string());
    let config = AdminDatabaseConfig {
        url,
        tls_sni_servername: None,
    };
    let store = MysqlAdminStore::new(&config)
        .await
        .expect("连接管理端 MySQL 失败");
    for statement in [
        "DELETE FROM console_users",
        "DELETE FROM console_audit_logs",
        "DELETE FROM console_login_failures",
        "DELETE FROM console_nodes",
    ] {
        sqlx::query(statement)
            .execute(&store.pool)
            .await
            .expect("清理测试表失败");
    }
    sqlx::query("UPDATE console_meta SET meta_value = '' WHERE meta_key = 'bootstrap'")
        .execute(&store.pool)
        .await
        .expect("重置初始化锁失败");

    assert!(!store.setup_initialized().await.unwrap());
    store
        .initialize_admin("admin", "hash-admin", 100)
        .await
        .unwrap();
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

    store
        .create_user("Alice", UserRole::User, "hash-alice", 103)
        .await
        .unwrap();
    assert!(matches!(
        store
            .create_user("alice", UserRole::User, "hash-alice-2", 104)
            .await,
        Err(AdminError::Conflict(_))
    ));
    let found = store.find_user("ALICE").await.unwrap().expect("应找到用户");
    assert_eq!(found.username, "Alice");
    assert_eq!(found.role, UserRole::User);
    store
        .update_user("alice", Some("hash-alice-new"), Some(UserRole::Admin), 105)
        .await
        .unwrap();
    let updated = store.find_user("alice").await.unwrap().expect("应找到用户");
    assert_eq!(updated.role, UserRole::Admin);
    assert_eq!(updated.password_hash, "hash-alice-new");
    store
        .change_own_password("admin", "hash-admin-new", 106)
        .await
        .unwrap();
    assert_eq!(
        store
            .find_user("admin")
            .await
            .unwrap()
            .unwrap()
            .password_hash,
        "hash-admin-new"
    );
    store.delete_user("alice").await.unwrap();
    assert!(store.find_user("alice").await.unwrap().is_none());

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
    assert!(
        !store
            .is_login_limited("admin", None, now + 301)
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

    store
        .record_audit(NewAuditLog {
            username: "admin".to_string(),
            action: "config_change:POST".to_string(),
            method: "POST".to_string(),
            path: "/api/routes".to_string(),
            status_code: 201,
            detail: "created".to_string(),
            created_at: 20,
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
            created_at: 21,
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
    let by_category = store
        .list_audit_logs(&AuditLogFilter {
            limit: 10,
            action: Some("config_change".to_string()),
            method: Some("POST".to_string()),
            status: Some(AuditStatusFilter::Success),
            start_at: Some(20),
            end_at: Some(20),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(by_category.len(), 1);
    assert_eq!(by_category[0].action, "config_change:POST");
    let older = store
        .list_audit_logs(&AuditLogFilter {
            limit: 10,
            before_id: Some(latest[0].id),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(older.len(), 1);
    assert_eq!(older[0].username, "admin");
    assert_eq!(store.prune_audit_logs(21).await.unwrap(), 1);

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
    assert!(store.list_nodes(110).await.unwrap()[0].online);
    assert!(!store.list_nodes(200).await.unwrap()[0].online);
}
