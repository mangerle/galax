use std::collections::BTreeMap;

use anyhow::{Context, Result};
use sqlx::Transaction;
use sqlx::mysql::MySql;

use super::MysqlConfigStore;
use super::rows::*;
use galax_common::{
    CertificateConfig, DiscoveryConfig, DomainConfig, DynamicConfig, McpGlobalConfig,
    McpServiceConfig, OpenapiLocation, PluginDefinition, RouteDefinition, ServiceConfig,
    StoreError, UserDefinition,
};

/// MCP 远程 OpenAPI 默认刷新间隔(秒)。
const DEFAULT_OPENAPI_REFRESH_SECS: i32 = 300;

impl MysqlConfigStore {
    // ==================== 事务内全量读写 ====================

    /// 事务内全量读:同一事务(REPEATABLE READ)读取所有表,保证一致性快照。
    pub(super) async fn load_config_inner(
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<DynamicConfig> {
        let routes = sqlx::query_as::<_, RouteRow>(
            "SELECT id, uri, `order`, predicates, plugins, strip_prefix, strip_index, timeout
             FROM routes ORDER BY position, id",
        )
        .fetch_all(&mut **tx)
        .await
        .context("查询 routes 表失败")?
        .into_iter()
        .map(RouteRow::into_def)
        .collect::<Result<Vec<_>>>()?;

        let global_plugins = sqlx::query_as::<_, GlobalPluginRow>(
            "SELECT name, args, `order` FROM global_plugins ORDER BY name",
        )
        .fetch_all(&mut **tx)
        .await
        .context("查询 global_plugins 表失败")?
        .into_iter()
        .map(GlobalPluginRow::into_def)
        .collect::<Result<Vec<_>>>()?;

        let services = sqlx::query_as::<_, ServiceRow>(
            "SELECT name, lb_policy, protocol, tls, health_check, timeout FROM services ORDER BY name",
        )
        .fetch_all(&mut **tx)
        .await
        .context("查询 services 表失败")?
        .into_iter()
        .map(ServiceRow::into_pair)
        .collect::<Result<BTreeMap<_, _>>>()?;

        let certificates = sqlx::query_as::<_, CertificateRow>(
            "SELECT id, cert, `key` FROM certificates ORDER BY id",
        )
        .fetch_all(&mut **tx)
        .await
        .context("查询 certificates 表失败")?
        .into_iter()
        .map(CertificateRow::into_def)
        .collect::<Result<Vec<_>>>()?;

        let domains = sqlx::query_as::<_, DomainRow>(
            "SELECT host, certificate_id, https_mode FROM domains ORDER BY host",
        )
        .fetch_all(&mut **tx)
        .await
        .context("查询 domains 表失败")?
        .into_iter()
        .map(DomainRow::into_def)
        .collect::<Result<Vec<_>>>()?;

        let mcp_row = sqlx::query_as::<_, McpGlobalRow>(
            "SELECT path_prefix, sse_endpoint_mode, response_buffer_limit FROM mcp_global WHERE id = 1",
        )
        .fetch_optional(&mut **tx)
        .await
        .context("查询 mcp_global 表失败")?;

        let mcp_global_plugins = sqlx::query_as::<_, GlobalPluginRow>(
            "SELECT name, args, `order` FROM mcp_global_plugins ORDER BY name",
        )
        .fetch_all(&mut **tx)
        .await
        .context("查询 mcp_global_plugins 表失败")?
        .into_iter()
        .map(GlobalPluginRow::into_def)
        .collect::<Result<Vec<_>>>()?;

        let mcp = match mcp_row {
            Some(row) => McpGlobalConfig {
                path_prefix: row.path_prefix,
                plugins: mcp_global_plugins,
                sse_endpoint_mode: varchar_to_enum(
                    &row.sse_endpoint_mode,
                    "mcp.sse_endpoint_mode",
                )?,
                response_buffer_limit: usize::try_from(row.response_buffer_limit)
                    .map_err(|_| anyhow::anyhow!("mcp.response_buffer_limit 字段非法(负数)"))?,
            },
            None => McpGlobalConfig::default(),
        };

        let mcp_services = sqlx::query_as::<_, McpServiceRow>(
            "SELECT id, enabled, description, base_path, upstream,
                    openapi_type, openapi_path, openapi_url, openapi_content, openapi_refresh,
                    openapi_include, openapi_exclude
             FROM mcp_services ORDER BY id",
        )
        .fetch_all(&mut **tx)
        .await
        .context("查询 mcp_services 表失败")?
        .into_iter()
        .map(McpServiceRow::into_def)
        .collect::<Result<Vec<_>>>()?;

        let discovery_sources = sqlx::query_as::<_, DiscoverySourceRow>(
            "SELECT id, config FROM discovery_sources ORDER BY id",
        )
        .fetch_all(&mut **tx)
        .await
        .context("查询 discovery_sources 表失败")?
        .into_iter()
        .map(DiscoverySourceRow::into_def)
        .collect::<Result<Vec<_>>>()?;

        // username 列有意使用 utf8mb4_bin 排序规则(与 File 后端一致,大小写敏感精确匹配,
        // 见 docs/sql/mysql.sql 与 mysql-migration.sql);MySQL 会为 _bin 列置 BINARY 标志,
        // sqlx 将其上报为 VARBINARY 而非 VARCHAR,String 解码直接不兼容。
        // CONVERT 转回连接字符集的文本形态(非二进制排序规则),仅影响读取形态,不改变列定义。
        let users = sqlx::query_as::<_, UserRow>(
            "SELECT CONVERT(username USING utf8mb4) AS username,
                    role, password_hash, created_at, updated_at
             FROM users ORDER BY created_at, username",
        )
        .fetch_all(&mut **tx)
        .await
        .context("查询 users 表失败")?
        .into_iter()
        .map(UserRow::into_def)
        .collect::<Result<Vec<_>>>()?;

        Ok(DynamicConfig {
            routes,
            global_plugins,
            services,
            certificates,
            domains,
            mcp,
            mcp_services,
            discovery_sources,
            users,
        })
    }

    /// 事务内全量写:全量替换各表内容。
    pub(super) async fn save_config_inner(
        config: &DynamicConfig,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<()> {
        // 路由全量写采用「增量 upsert + 只删已移除」而非 DELETE+重插:
        // 重插会把所有行的 created_at 重置为同一秒(DATETIME 秒级精度),
        // load 按 (position, id) 排序后路由顺序退化为按 id——配置列表序
        // (等 order 路由的 tie-break)在一次无关的全量写(如改密码)后被
        // 静默改写。ON DUPLICATE KEY UPDATE 不触碰 created_at,既有行的
        // 创建顺序得以保留;已移除的路由在此精确删除。
        // position 列显式按配置列表序写入,保证重载后列表顺序与配置一致。
        let keep: std::collections::HashSet<&str> =
            config.routes.iter().map(|r| r.id.as_str()).collect();
        let existing_ids: Vec<String> = sqlx::query_scalar("SELECT id FROM routes")
            .fetch_all(&mut **tx)
            .await
            .context("查询既有路由 id 失败")?;
        for id in existing_ids {
            if !keep.contains(id.as_str()) {
                sqlx::query("DELETE FROM routes WHERE id = ?")
                    .bind(&id)
                    .execute(&mut **tx)
                    .await
                    .context("删除已移除的路由失败")?;
            }
        }
        for (idx, route) in config.routes.iter().enumerate() {
            let position = i32::try_from(idx)
                .map_err(|_| anyhow::anyhow!("路由数量超出 i32 范围,无法写入 position 列"))?;
            Self::upsert_route_inner_with_position(route, Some(position), tx).await?;
        }

        sqlx::query("DELETE FROM global_plugins")
            .execute(&mut **tx)
            .await
            .context("清空 global_plugins 表失败")?;
        for plugin in &config.global_plugins {
            Self::upsert_plugin_inner("global_plugins", plugin, tx).await?;
        }

        sqlx::query("DELETE FROM services")
            .execute(&mut **tx)
            .await
            .context("清空 services 表失败")?;
        for (name, service) in &config.services {
            Self::upsert_service_inner(name, service, tx).await?;
        }

        // 清空顺序:先 domains 再 certificates(certificate_id 外键 ON DELETE
        // RESTRICT 引用 certificates,反向清空 DELETE 报 1451 外键违例)。
        sqlx::query("DELETE FROM domains")
            .execute(&mut **tx)
            .await
            .context("清空 domains 表失败")?;
        sqlx::query("DELETE FROM certificates")
            .execute(&mut **tx)
            .await
            .context("清空 certificates 表失败")?;

        // 写回顺序与清空相反:先 certificates 再 domains,否则新域名引用
        // 同一事务中新建的证书时外键检查失败(引用的证书不存在)。
        for cert in &config.certificates {
            Self::upsert_certificate_inner(cert, tx).await?;
        }
        for domain in &config.domains {
            Self::upsert_domain_inner(domain, tx).await?;
        }

        let sse_mode_str = enum_to_varchar(&config.mcp.sse_endpoint_mode, "mcp.sse_endpoint_mode")?;
        let limit_i64 = i64::try_from(config.mcp.response_buffer_limit)
            .map_err(|_| anyhow::anyhow!("mcp.response_buffer_limit 超出 i64 范围"))?;
        sqlx::query(
            "INSERT INTO mcp_global (id, path_prefix, sse_endpoint_mode, response_buffer_limit)
             VALUES (1, ?, ?, ?)
             ON DUPLICATE KEY UPDATE
                 path_prefix = VALUES(path_prefix),
                 sse_endpoint_mode = VALUES(sse_endpoint_mode),
                 response_buffer_limit = VALUES(response_buffer_limit)",
        )
        .bind(&config.mcp.path_prefix)
        .bind(sse_mode_str)
        .bind(limit_i64)
        .execute(&mut **tx)
        .await
        .context("写回 mcp_global 表失败")?;

        sqlx::query("DELETE FROM mcp_global_plugins")
            .execute(&mut **tx)
            .await
            .context("清空 mcp_global_plugins 表失败")?;
        for plugin in &config.mcp.plugins {
            Self::upsert_plugin_inner("mcp_global_plugins", plugin, tx).await?;
        }

        sqlx::query("DELETE FROM mcp_services")
            .execute(&mut **tx)
            .await
            .context("清空 mcp_services 表失败")?;
        for service in &config.mcp_services {
            Self::upsert_mcp_service_inner(service, tx).await?;
        }

        sqlx::query("DELETE FROM discovery_sources")
            .execute(&mut **tx)
            .await
            .context("清空 discovery_sources 表失败")?;
        for source in &config.discovery_sources {
            Self::upsert_discovery_source_inner(source, tx).await?;
        }

        sqlx::query("DELETE FROM users")
            .execute(&mut **tx)
            .await
            .context("清空 users 表失败")?;
        for user in &config.users {
            Self::upsert_user_inner(user, tx).await?;
        }

        Ok(())
    }

    /// 递增全局配置版本号。必须在写事务提交前调用。
    pub(super) async fn bump_version(tx: &mut Transaction<'_, MySql>) -> Result<()> {
        sqlx::query("UPDATE config_meta SET version = version + 1 WHERE meta_key = 'global'")
            .execute(&mut **tx)
            .await
            .context("更新全局版本号失败")?;
        Ok(())
    }

    // ==================== 行级写逻辑(内部 SQL 实现) ====================

    /// 主键存在性检查,配合 config_meta 行锁使用(全部写路径先取该行锁,
    /// 串行化后「查 → 写」无竞态)。
    ///
    /// 为什么需要:sqlx 连接开启 CLIENT_FOUND_ROWS 能力位,`INSERT ... ON DUPLICATE
    /// KEY UPDATE` 的 `rows_affected()` 恒为「匹配行数」(新增 1、命中更新也 1),
    /// 无法据此区分新增/更新;须先查主键存在性,返回 `!exists` 作 is_new。
    pub(super) async fn entity_exists_inner(
        tx: &mut Transaction<'_, MySql>,
        table: &str,
        pk_col: &str,
        pk: &str,
    ) -> Result<bool> {
        let sql = format!("SELECT 1 FROM {table} WHERE {pk_col} = ? LIMIT 1");
        let found = sqlx::query_scalar::<_, i64>(&sql)
            .bind(pk)
            .fetch_optional(&mut **tx)
            .await
            .with_context(|| format!("查询 {table} 主键 [{pk}] 存在性失败"))?;
        Ok(found.is_some())
    }

    pub(super) async fn upsert_route_inner(
        route: &RouteDefinition,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        // 行级 CRUD 语义:新行追加到列表末尾,旧行保持既有 position
        // (内容更新不改变列表序,与 File 后端行为一致)。
        Self::upsert_route_inner_with_position(route, None, tx).await
    }

    /// 路由 upsert 的底层实现。
    ///
    /// `position` 语义:
    /// - `Some(p)`:全量写路径显式指定配置列表序(见 [`MysqlConfigStore::save_config_inner`]);
    /// - `None`:行级 CRUD 路径——新行取 `MAX(position)+1` 追加到末尾,
    ///   既有行保持原 position(更新不改列表序)。
    ///
    /// 更新路径用 `-1` 哨兵值绑定:INSERT 分支不会执行(行已存在),
    /// ON DUPLICATE UPDATE 分支经 `IF(VALUES(position) = -1, position, ...)`
    /// 保留既有值,避免 `VALUES(position)` 的 0 默认值覆盖真实位置。
    pub(super) async fn upsert_route_inner_with_position(
        route: &RouteDefinition,
        position: Option<i32>,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let predicates_str = to_json_text(&route.predicates, "predicates")?;
        let plugins_str = to_json_text(&route.plugins, "plugins")?;
        let strip_prefix_i32 = route
            .strip_prefix
            .map(i32::try_from)
            .transpose()
            .map_err(|_| anyhow::anyhow!("路由 [{}] 的 strip_prefix 超出 i32 范围", route.id))?;
        let strip_index_i32 = route
            .strip_index
            .map(i32::try_from)
            .transpose()
            .map_err(|_| anyhow::anyhow!("路由 [{}] 的 strip_index 超出 i32 范围", route.id))?;
        let timeout_str = match &route.timeout {
            Some(t) => Some(to_json_text(t, "timeout")?),
            None => None,
        };

        let is_new = !Self::entity_exists_inner(tx, "routes", "id", &route.id).await?;
        let position_val = match position {
            Some(p) => p,
            None if is_new => {
                let max: Option<i32> = sqlx::query_scalar("SELECT MAX(position) FROM routes")
                    .fetch_optional(&mut **tx)
                    .await
                    .context("查询路由最大 position 失败")?;
                max.unwrap_or(-1) + 1
            }
            None => -1, // 哨兵:更新路径保持既有 position
        };
        sqlx::query(
            "INSERT INTO routes (id, uri, `order`, predicates, plugins, strip_prefix, strip_index, timeout, position)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON DUPLICATE KEY UPDATE
                 uri = VALUES(uri),
                 `order` = VALUES(`order`),
                 predicates = VALUES(predicates),
                 plugins = VALUES(plugins),
                 strip_prefix = VALUES(strip_prefix),
                 strip_index = VALUES(strip_index),
                 timeout = VALUES(timeout),
                 position = IF(VALUES(position) = -1, position, VALUES(position))",
        )
        .bind(&route.id)
        .bind(&route.uri)
        .bind(route.order)
        .bind(predicates_str)
        .bind(plugins_str)
        .bind(strip_prefix_i32)
        .bind(strip_index_i32)
        .bind(timeout_str)
        .bind(position_val)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("写入路由 [{}] 失败", route.id))?;

        Ok(is_new)
    }

    pub(super) async fn delete_route_inner(
        id: &str,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let result = sqlx::query("DELETE FROM routes WHERE id = ?")
            .bind(id)
            .execute(&mut **tx)
            .await
            .with_context(|| format!("删除路由 [{}] 失败", id))?;
        Ok(result.rows_affected() > 0)
    }

    pub(super) async fn upsert_plugin_inner(
        table: &str,
        plugin: &PluginDefinition,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let args_str = match &plugin.args {
            Some(v) => Some(to_json_text(v, "plugin.args")?),
            None => None,
        };

        let is_new = !Self::entity_exists_inner(tx, table, "name", &plugin.name).await?;
        let sql = format!(
            "INSERT INTO {table} (name, args, `order`)
             VALUES (?, ?, ?)
             ON DUPLICATE KEY UPDATE
                 args = VALUES(args),
                 `order` = VALUES(`order`)"
        );

        sqlx::query(&sql)
            .bind(&plugin.name)
            .bind(args_str)
            .bind(plugin.order)
            .execute(&mut **tx)
            .await
            .with_context(|| format!("写入插件 [{}] 到表 [{table}] 失败", plugin.name))?;

        Ok(is_new)
    }

    pub(super) async fn delete_plugin_inner(
        table: &str,
        name: &str,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let sql = format!("DELETE FROM {table} WHERE name = ?");
        let result = sqlx::query(&sql)
            .bind(name)
            .execute(&mut **tx)
            .await
            .with_context(|| format!("从表 [{table}] 删除插件 [{name}] 失败"))?;
        Ok(result.rows_affected() > 0)
    }

    pub(super) async fn upsert_service_inner(
        name: &str,
        service: &ServiceConfig,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let protocol_str =
            enum_to_varchar(&service.protocol, &format!("services[{name}].protocol"))?;
        let health_check_str = match &service.health_check {
            Some(hc) => Some(to_json_text(hc, "service.health_check")?),
            None => None,
        };
        let timeout_str = match &service.timeout {
            Some(t) => Some(to_json_text(t, "service.timeout")?),
            None => None,
        };

        let is_new = !Self::entity_exists_inner(tx, "services", "name", name).await?;
        sqlx::query(
            "INSERT INTO services (name, lb_policy, protocol, tls, health_check, timeout)
             VALUES (?, ?, ?, ?, ?, ?)
             ON DUPLICATE KEY UPDATE
                 lb_policy = VALUES(lb_policy),
                 protocol = VALUES(protocol),
                 tls = VALUES(tls),
                 health_check = VALUES(health_check),
                 timeout = VALUES(timeout)",
        )
        .bind(name)
        .bind(service.lb_policy.as_str())
        .bind(protocol_str)
        .bind(service.tls)
        .bind(health_check_str)
        .bind(timeout_str)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("写入服务 [{name}] 失败"))?;

        Ok(is_new)
    }

    pub(super) async fn delete_service_inner(
        name: &str,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let result = sqlx::query("DELETE FROM services WHERE name = ?")
            .bind(name)
            .execute(&mut **tx)
            .await
            .with_context(|| format!("删除服务 [{name}] 失败"))?;
        Ok(result.rows_affected() > 0)
    }

    pub(super) async fn upsert_certificate_inner(
        cert: &CertificateConfig,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let is_new = !Self::entity_exists_inner(tx, "certificates", "id", &cert.id).await?;
        sqlx::query(
            "INSERT INTO certificates (id, cert, `key`)
             VALUES (?, ?, ?)
             ON DUPLICATE KEY UPDATE
                 cert = VALUES(cert),
                 `key` = VALUES(`key`)",
        )
        .bind(&cert.id)
        .bind(&cert.cert)
        .bind(&cert.key)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("写入证书 [{}] 失败", cert.id))?;

        Ok(is_new)
    }

    pub(super) async fn delete_certificate_inner(
        id: &str,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let result = sqlx::query("DELETE FROM certificates WHERE id = ?")
            .bind(id)
            .execute(&mut **tx)
            .await
            .map_err(|e| {
                if is_fk_violation(&e) {
                    anyhow::anyhow!(StoreError::Conflict(format!(
                        "无法删除此证书 [{id}]：当前仍有域名与其绑定，请先修改域名的证书关联"
                    )))
                } else {
                    anyhow::anyhow!("删除证书 [{id}] 失败: {e:?}")
                }
            })?;
        Ok(result.rows_affected() > 0)
    }

    pub(super) async fn upsert_domain_inner(
        domain: &DomainConfig,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let https_mode_str = enum_to_varchar(
            &domain.https_mode,
            &format!("domains[{}].https_mode", domain.host),
        )?;

        let is_new = !Self::entity_exists_inner(tx, "domains", "host", &domain.host).await?;
        sqlx::query(
            "INSERT INTO domains (host, certificate_id, https_mode)
             VALUES (?, ?, ?)
             ON DUPLICATE KEY UPDATE
                 certificate_id = VALUES(certificate_id),
                 https_mode = VALUES(https_mode)",
        )
        .bind(&domain.host)
        .bind(&domain.certificate_id)
        .bind(https_mode_str)
        .execute(&mut **tx)
        .await
        .map_err(|e| {
            if is_fk_violation(&e) {
                let cert_id = domain.certificate_id.as_deref().unwrap_or("<unknown>");
                anyhow::anyhow!(StoreError::Validation(format!(
                    "关联证书 [{cert_id}] 不存在"
                )))
            } else {
                anyhow::anyhow!("写入域名 [{}] 失败: {e:?}", domain.host)
            }
        })?;

        Ok(is_new)
    }

    pub(super) async fn delete_domain_inner(
        host: &str,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let result = sqlx::query("DELETE FROM domains WHERE host = ?")
            .bind(host)
            .execute(&mut **tx)
            .await
            .with_context(|| format!("删除域名 [{host}] 失败"))?;
        Ok(result.rows_affected() > 0)
    }

    pub(super) async fn upsert_mcp_service_inner(
        service: &McpServiceConfig,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let (type_str, path_val, url_val, content_val, refresh_val) = match &service.openapi.source
        {
            OpenapiLocation::Local { path } => (
                "local",
                Some(path.clone()),
                None,
                None,
                DEFAULT_OPENAPI_REFRESH_SECS,
            ),
            OpenapiLocation::Remote {
                url,
                refresh_interval,
            } => (
                "remote",
                None,
                Some(url.clone()),
                None,
                i32::try_from(*refresh_interval).map_err(|_| {
                    anyhow::anyhow!(
                        "MCP 服务 [{}] 的 refresh_interval 超出 i32 范围",
                        service.id
                    )
                })?,
            ),
            OpenapiLocation::Inline { content } => (
                "inline",
                None,
                None,
                Some(content.clone()),
                DEFAULT_OPENAPI_REFRESH_SECS,
            ),
        };

        let include_str = to_json_text(&service.openapi.include, "mcp_services.openapi_include")?;
        let exclude_str = to_json_text(&service.openapi.exclude, "mcp_services.openapi_exclude")?;

        let is_new = !Self::entity_exists_inner(tx, "mcp_services", "id", &service.id).await?;
        sqlx::query(
            "INSERT INTO mcp_services
                (id, enabled, description, base_path, upstream,
                 openapi_type, openapi_path, openapi_url, openapi_content, openapi_refresh,
                 openapi_include, openapi_exclude)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON DUPLICATE KEY UPDATE
                 enabled = VALUES(enabled),
                 description = VALUES(description),
                 base_path = VALUES(base_path),
                 upstream = VALUES(upstream),
                 openapi_type = VALUES(openapi_type),
                 openapi_path = VALUES(openapi_path),
                 openapi_url = VALUES(openapi_url),
                 openapi_content = VALUES(openapi_content),
                 openapi_refresh = VALUES(openapi_refresh),
                 openapi_include = VALUES(openapi_include),
                 openapi_exclude = VALUES(openapi_exclude)",
        )
        .bind(&service.id)
        .bind(service.enabled)
        .bind(&service.description)
        .bind(&service.base_path)
        .bind(&service.upstream)
        .bind(type_str)
        .bind(path_val)
        .bind(url_val)
        .bind(content_val)
        .bind(refresh_val)
        .bind(include_str)
        .bind(exclude_str)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("写入 MCP 服务 [{}] 失败", service.id))?;

        Ok(is_new)
    }

    pub(super) async fn delete_mcp_service_inner(
        id: &str,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let result = sqlx::query("DELETE FROM mcp_services WHERE id = ?")
            .bind(id)
            .execute(&mut **tx)
            .await
            .with_context(|| format!("删除 MCP 服务 [{id}] 失败"))?;
        Ok(result.rows_affected() > 0)
    }

    pub(super) async fn upsert_discovery_source_inner(
        source: &DiscoveryConfig,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let type_str = source.type_name();
        let config_str = to_json_text(source, "discovery_source")?;

        let is_new = !Self::entity_exists_inner(tx, "discovery_sources", "id", source.id()).await?;
        sqlx::query(
            "INSERT INTO discovery_sources (id, type, config)
             VALUES (?, ?, ?)
             ON DUPLICATE KEY UPDATE
                 type = VALUES(type),
                 config = VALUES(config)",
        )
        .bind(source.id())
        .bind(type_str)
        .bind(config_str)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("写入发现源 [{}] 失败", source.id()))?;

        Ok(is_new)
    }

    pub(super) async fn delete_discovery_source_inner(
        id: &str,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let result = sqlx::query("DELETE FROM discovery_sources WHERE id = ?")
            .bind(id)
            .execute(&mut **tx)
            .await
            .with_context(|| format!("删除发现源 [{id}] 失败"))?;
        Ok(result.rows_affected() > 0)
    }

    pub(super) async fn upsert_user_inner(
        user: &UserDefinition,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let role_str = enum_to_varchar(&user.role, "users.role")?;
        let is_new = !Self::entity_exists_inner(tx, "users", "username", &user.username).await?;
        sqlx::query(
            "INSERT INTO users (username, role, password_hash, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?)
             ON DUPLICATE KEY UPDATE
                 role = VALUES(role),
                 password_hash = VALUES(password_hash),
                 updated_at = VALUES(updated_at)",
        )
        .bind(&user.username)
        .bind(role_str)
        .bind(&user.password_hash)
        .bind(user.created_at)
        .bind(user.updated_at)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("写入用户 [{}] 失败", user.username))?;
        Ok(is_new)
    }
}
