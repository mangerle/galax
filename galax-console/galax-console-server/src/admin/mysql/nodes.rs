//! 管理端 MySQL 节点注册心跳存储实现。

use async_trait::async_trait;

use super::{MysqlAdminStore, run_db, truncate_chars};
use crate::admin::{
    AdminError, NODE_ONLINE_TTL_SECS, NodeRecord, NodeRegistration, NodeRegistryStore,
};

#[async_trait]
impl NodeRegistryStore for MysqlAdminStore {
    async fn upsert_node_heartbeat(
        &self,
        registration: NodeRegistration,
        now: i64,
    ) -> Result<(), AdminError> {
        let node_id = truncate_chars(&registration.node_id, 128);
        let api_url = truncate_chars(&registration.api_url, 512);
        let version = truncate_chars(&registration.version, 64);
        let metadata = truncate_chars(&registration.metadata, 1024);
        run_db("更新节点心跳", async {
            sqlx::query(
                "INSERT INTO console_nodes (node_id, api_url, version, started_at, last_heartbeat_at, metadata) VALUES (?, ?, ?, ?, ?, ?) \
                 ON DUPLICATE KEY UPDATE api_url = VALUES(api_url), version = VALUES(version), started_at = VALUES(started_at), last_heartbeat_at = VALUES(last_heartbeat_at), metadata = VALUES(metadata)",
            )
            .bind(node_id)
            .bind(api_url)
            .bind(version)
            .bind(registration.started_at)
            .bind(now)
            .bind(metadata)
            .execute(&self.pool)
            .await?;
            Ok(())
        })
        .await
    }

    async fn list_nodes(&self, now: i64) -> Result<Vec<NodeRecord>, AdminError> {
        type NodeRow = (String, String, String, i64, i64, String);
        let rows: Vec<NodeRow> = run_db("查询注册节点", async {
            sqlx::query_as(
                "SELECT node_id, api_url, version, started_at, last_heartbeat_at, metadata FROM console_nodes ORDER BY last_heartbeat_at DESC",
            )
            .fetch_all(&self.pool)
            .await
        })
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(node_id, api_url, version, started_at, last_heartbeat_at, metadata)| {
                    let online = now.saturating_sub(last_heartbeat_at) <= NODE_ONLINE_TTL_SECS;
                    NodeRecord {
                        node_id,
                        api_url,
                        version,
                        started_at,
                        last_heartbeat_at,
                        metadata,
                        online,
                    }
                },
            )
            .collect())
    }

    async fn prune_expired_nodes(&self, cutoff: i64) -> Result<u64, AdminError> {
        let result = run_db("清理过期节点记录", async {
            sqlx::query("DELETE FROM console_nodes WHERE last_heartbeat_at < ?")
                .bind(cutoff)
                .execute(&self.pool)
                .await
        })
        .await?;
        Ok(result.rows_affected())
    }
}
