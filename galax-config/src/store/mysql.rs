//! MySQL 动态配置仓库(兼容 MySQL 5.7,见设计文档 §7)。
//!
//! 表结构见初始化脚本 `docs/sql/mysql.sql`,由用户手动执行建表;
//! 本后端构造时仅校验种子行(`config_meta` 全局版本行 + `mcp_global` 单行)存在性,
//! 缺失即 fail-fast 并提示执行初始化脚本,不自动建表。
//!
//! ## 并发模型(设计文档 §7.2)
//!
//! - 全量写 [`modify_all`](ConfigStore::modify_all):单事务内先 `SELECT ... FROM config_meta FOR UPDATE`
//!   取全局行锁,再「事务内读全量 → 闭包 → validate → 全量写回 → 版本自增 → 提交」;
//! - 行级 CRUD:依赖行自身排他锁,且其 `UPDATE config_meta` 同样隐式取该行排他锁,
//!   与 modify_all 天然互斥。行锁由 MySQL 跨连接仲裁,跨进程(多实例 Console)同样安全;
//! - 事件广播顺序:`event_order` 本地锁覆盖「事务提交 → 事件广播」全程,
//!   保证进程内广播顺序 == 提交顺序(数据面增量重建的前置条件,见设计文档 §5.2)。
//!
//! ## 存储映射
//!
//! JSON 嵌套结构(predicates/plugins/timeout/args 等)统一用 TEXT 列存储,
//! 应用层 serde_json 序列化(MySQL 5.7 的 JSON 类型功能有限,TEXT 兼容性最好);
//! 枚举列(protocol/https_mode/sse_endpoint_mode)按各自 serde 映射串存 VARCHAR,
//! 与 YAML 配置共享同一套 serde 规则,单一事实来源。
//!
//! ## 校验分层
//!
//! 行级 CRUD 只执行实体级校验子集(`validate_route_entity` / `validate_mcp_entity` 等);
//! 交叉校验(域名引用证书、base_path 冲突、upstream 存在性)由 [`DynamicConfig::validate`]
//! 在 modify_all 全量路径兜底。域名-证书引用完整性另由 `domains.certificate_id` 外键
//! (ON DELETE RESTRICT)在数据库层强制,外键违例映射为与 File 后端一致的友好错误。

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::mysql::{MySql, MySqlPool, MySqlPoolOptions};
use sqlx::{FromRow, Transaction};
use tokio::sync::broadcast;

use galax_common::store::{ConfigEvent, ConfigModify, ConfigStore, RouteModify};
use galax_common::{
    CertificateConfig, DiscoveryConfig, DomainConfig, DynamicConfig, McpGlobalConfig,
    McpServiceConfig, OpenapiConfig, OpenapiLocation, PluginDefinition, RouteDefinition,
    ServiceConfig, validate_certificate_entity, validate_domain_entity, validate_mcp_entity,
    validate_route_entity,
};

/// 连接池获取连接超时:启动期拿不到连接即 fail-fast。
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);

/// MCP 远程 OpenAPI 默认刷新间隔(秒)。与 galax-common 的 `default_refresh_interval` 一致;
/// `OpenapiLocation::Local` 不携带刷新间隔字段,写库时以此默认值填充 NOT NULL 列。
const DEFAULT_OPENAPI_REFRESH_SECS: i32 = 300;

/// 基于 MySQL 的动态配置仓库。
///
/// 每个配置实体(路由/插件/服务/证书/域名/MCP 服务)独占一行,
/// 写操作走行级 CRUD(覆盖 trait 默认实现)或全量原子入口 [`modify_all`](ConfigStore::modify_all);
/// 写入事务提交后自增全局版本号,由后台定时轮询任务(Poller)感知版本变更并广播更新事件。
#[derive(Debug)]
pub struct MysqlConfigStore {
    pool: MySqlPool,
    /// 事件广播通道(构造时创建一次,subscribe 复用)
    event_tx: broadcast::Sender<Vec<ConfigEvent>>,
    /// Poller 轮询任务启动标记,防止多次调用 subscribe() 重复启动多个 Poller 协程
    poller_started: AtomicBool,
}

/// 脱敏 mysql:// 连接串中的用户信息段(用户名:密码),用于日志与系统信息展示,
/// 防止凭证明文泄漏。用户信息以最后一个 '@' 为界(密码中可能含 '@')。
pub fn mask_mysql_url(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => match rest.rsplit_once('@') {
            Some((_, after)) => format!("{scheme}://******@{after}"),
            None => url.to_string(),
        },
        None => url.to_string(),
    }
}

impl MysqlConfigStore {
    /// 连接 MySQL 配置库并校验 schema 已初始化。
    ///
    /// 建表不由本方法负责:连接成功后校验 `config_meta` 全局版本种子行与
    /// `mcp_global` 单行种子数据,任一缺失即报错并提示执行 `docs/sql/mysql.sql`。
    pub async fn new(url: &str) -> Result<Self> {
        let masked = mask_mysql_url(url);
        let pool = MySqlPoolOptions::new()
            .max_connections(8)
            .acquire_timeout(ACQUIRE_TIMEOUT)
            .connect(url)
            .await
            .with_context(|| format!("连接 MySQL 配置库失败({masked})"))?;

        // 校验种子行:config_meta 全局版本行是全量写 FOR UPDATE 的锁锚点,
        // mcp_global 单行是全量读写路径的必经数据,缺失即 fail-fast。
        let version: i64 = sqlx::query_scalar::<_, i64>(
            "SELECT version FROM config_meta WHERE meta_key = 'global'",
        )
        .fetch_optional(&pool)
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "MySQL 配置库 schema 校验失败(config_meta 表可能不存在),请先执行初始化脚本 docs/sql/mysql.sql: {e:?}"
            )
        })?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "MySQL 配置库缺少 config_meta 全局版本种子行(meta_key='global'),请重新执行初始化脚本 docs/sql/mysql.sql"
            )
        })?;
        sqlx::query_scalar::<_, String>("SELECT path_prefix FROM mcp_global WHERE id = 1")
            .fetch_optional(&pool)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "MySQL 配置库 schema 校验失败(mcp_global 表可能不存在),请先执行初始化脚本 docs/sql/mysql.sql: {e:?}"
                )
            })?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "MySQL 配置库缺少 mcp_global 单行种子数据(id=1),请重新执行初始化脚本 docs/sql/mysql.sql"
                )
            })?;

        log::info!("MySQL 动态配置仓库已就绪:连接={masked},当前全局版本={version}");

        let (event_tx, _rx) = broadcast::channel(64);
        Ok(Self {
            pool,
            event_tx,
            poller_started: AtomicBool::new(false),
        })
    }

    /// 通过连接池开启读事务全量加载最新配置快照。
    pub(crate) async fn fetch_config_by_pool(pool: &MySqlPool) -> Result<DynamicConfig> {
        let mut tx = pool.begin().await.context("开启配置读事务失败")?;
        let config = Self::load_config_inner(&mut tx).await?;
        tx.commit().await.context("提交配置读事务失败")?;
        Ok(config)
    }

    // ==================== 事务内全量读写 ====================

    /// 事务内全量读:同一事务(REPEATABLE READ)读取所有表,保证一致性快照。
    async fn load_config_inner(tx: &mut Transaction<'_, MySql>) -> Result<DynamicConfig> {
        // 路由:按 created_at, id 稳定排序。匹配引擎(matchit)按模式特异性而非列表顺序匹配,
        // 此排序仅为保证多次全量读回读顺序稳定;ON DUPLICATE KEY UPDATE 不更新 created_at,
        // 行级 upsert 不会改变既有路由的排序位置。
        let routes = sqlx::query_as::<_, RouteRow>(
            "SELECT id, uri, predicates, plugins, strip_prefix, strip_index, timeout
             FROM routes ORDER BY created_at, id",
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
        .context("查询 mcp_global 表失败")?
        .ok_or_else(|| {
            anyhow::anyhow!("mcp_global 单行记录(id=1)不存在,请执行初始化脚本 docs/sql/mysql.sql")
        })?;

        let mcp_plugins = sqlx::query_as::<_, GlobalPluginRow>(
            "SELECT name, args, `order` FROM mcp_global_plugins ORDER BY name",
        )
        .fetch_all(&mut **tx)
        .await
        .context("查询 mcp_global_plugins 表失败")?
        .into_iter()
        .map(GlobalPluginRow::into_def)
        .collect::<Result<Vec<_>>>()?;

        let mcp = McpGlobalConfig {
            path_prefix: mcp_row.path_prefix,
            sse_endpoint_mode: varchar_to_enum(
                &mcp_row.sse_endpoint_mode,
                "mcp_global.sse_endpoint_mode",
            )?,
            plugins: mcp_plugins,
            response_buffer_limit: usize::try_from(mcp_row.response_buffer_limit)
                .map_err(|_| anyhow::anyhow!("mcp_global.response_buffer_limit 非法(负数)"))?,
        };

        let mcp_services = sqlx::query_as::<_, McpServiceRow>(
            "SELECT id, enabled, description, base_path, upstream, openapi_type, openapi_path,
                    openapi_url, openapi_content, openapi_refresh, openapi_include, openapi_exclude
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

        Ok(DynamicConfig {
            routes,
            global_plugins,
            services,
            certificates,
            domains,
            mcp,
            mcp_services,
            discovery_sources,
        })
    }

    /// 事务内全量写回:逐个 upsert 新实体、删除新配置中已不存在的旧实体。
    ///
    /// 证书/域名存在 ON DELETE RESTRICT 外键,写入顺序严格约束:
    /// 先写新证书 → 写新域名(此时域名引用的证书均已存在,validate 已保证)→
    /// 删除缺失域名(释放引用)→ 删除缺失证书(此时已无引用)。
    async fn save_config_inner(
        config: &DynamicConfig,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<()> {
        // ---- 路由 ----
        let old_ids: Vec<String> = sqlx::query_scalar::<_, String>("SELECT id FROM routes")
            .fetch_all(&mut **tx)
            .await
            .context("查询 routes 现有主键失败")?;
        let new_ids: HashSet<&str> = config.routes.iter().map(|r| r.id.as_str()).collect();
        for route in &config.routes {
            Self::upsert_route_inner(route, tx).await?;
        }
        for id in old_ids.iter().filter(|id| !new_ids.contains(id.as_str())) {
            Self::delete_route_inner(id, tx).await?;
        }

        // ---- 全局插件 ----
        Self::rewrite_plugin_table("global_plugins", &config.global_plugins, tx).await?;

        // ---- 服务配置 ----
        let old_names: Vec<String> = sqlx::query_scalar::<_, String>("SELECT name FROM services")
            .fetch_all(&mut **tx)
            .await
            .context("查询 services 现有主键失败")?;
        for (name, service) in &config.services {
            Self::upsert_service_inner(name, service, tx).await?;
        }
        for name in old_names
            .iter()
            .filter(|n| !config.services.contains_key(n.as_str()))
        {
            Self::delete_service_inner(name, tx).await?;
        }

        // ---- 证书与域名(外键顺序敏感,见方法注释)----
        let old_cert_ids: Vec<String> =
            sqlx::query_scalar::<_, String>("SELECT id FROM certificates")
                .fetch_all(&mut **tx)
                .await
                .context("查询 certificates 现有主键失败")?;
        let old_hosts: Vec<String> = sqlx::query_scalar::<_, String>("SELECT host FROM domains")
            .fetch_all(&mut **tx)
            .await
            .context("查询 domains 现有主键失败")?;
        let new_cert_ids: HashSet<&str> =
            config.certificates.iter().map(|c| c.id.as_str()).collect();
        let new_hosts: HashSet<&str> = config.domains.iter().map(|d| d.host.as_str()).collect();

        for cert in &config.certificates {
            Self::upsert_certificate_inner(cert, tx).await?;
        }
        for domain in &config.domains {
            Self::upsert_domain_inner(domain, tx).await?;
        }
        for host in old_hosts.iter().filter(|h| !new_hosts.contains(h.as_str())) {
            Self::delete_domain_inner(host, tx).await?;
        }
        for id in old_cert_ids
            .iter()
            .filter(|id| !new_cert_ids.contains(id.as_str()))
        {
            Self::delete_certificate_inner(id, tx).await?;
        }

        // ---- MCP 全局配置(单行表)----
        sqlx::query(
            "UPDATE mcp_global
             SET path_prefix = ?, sse_endpoint_mode = ?, response_buffer_limit = ?
             WHERE id = 1",
        )
        .bind(&config.mcp.path_prefix)
        .bind(enum_to_varchar(
            &config.mcp.sse_endpoint_mode,
            "mcp_global.sse_endpoint_mode",
        )?)
        .bind(
            i64::try_from(config.mcp.response_buffer_limit)
                .map_err(|_| anyhow::anyhow!("mcp.response_buffer_limit 过大,超出 BIGINT 范围"))?,
        )
        .execute(&mut **tx)
        .await
        .context("更新 mcp_global 失败")?;

        // ---- MCP 全局插件 ----
        Self::rewrite_plugin_table("mcp_global_plugins", &config.mcp.plugins, tx).await?;

        // ---- MCP 服务 ----
        let old_mcp_ids: Vec<String> =
            sqlx::query_scalar::<_, String>("SELECT id FROM mcp_services")
                .fetch_all(&mut **tx)
                .await
                .context("查询 mcp_services 现有主键失败")?;
        let new_mcp_ids: HashSet<&str> =
            config.mcp_services.iter().map(|s| s.id.as_str()).collect();
        for service in &config.mcp_services {
            Self::upsert_mcp_service_inner(service, tx).await?;
        }
        for id in old_mcp_ids
            .iter()
            .filter(|id| !new_mcp_ids.contains(id.as_str()))
        {
            Self::delete_mcp_service_inner(id, tx).await?;
        }

        // ---- 服务发现源 ----
        let old_disc_ids: Vec<String> =
            sqlx::query_scalar::<_, String>("SELECT id FROM discovery_sources")
                .fetch_all(&mut **tx)
                .await
                .context("查询 discovery_sources 现有主键失败")?;
        let new_disc_ids: HashSet<&str> = config.discovery_sources.iter().map(|s| s.id()).collect();
        for src in &config.discovery_sources {
            Self::upsert_discovery_source_inner(src, tx).await?;
        }
        for id in old_disc_ids
            .iter()
            .filter(|id| !new_disc_ids.contains(id.as_str()))
        {
            Self::delete_discovery_source_inner(id, tx).await?;
        }

        Ok(())
    }

    /// 插件表(global_plugins / mcp_global_plugins)的全量重写:
    /// upsert 新列表全部插件,删除不在新列表中的旧插件。表名由调用方以常量传入。
    async fn rewrite_plugin_table(
        table: &'static str,
        plugins: &[PluginDefinition],
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<()> {
        let old_names: Vec<String> =
            sqlx::query_scalar::<_, String>(&format!("SELECT name FROM {table}"))
                .fetch_all(&mut **tx)
                .await
                .with_context(|| format!("查询 {table} 现有主键失败"))?;
        let new_names: HashSet<&str> = plugins.iter().map(|p| p.name.as_str()).collect();
        for plugin in plugins {
            Self::upsert_plugin_inner(table, plugin, tx).await?;
        }
        for name in old_names.iter().filter(|n| !new_names.contains(n.as_str())) {
            Self::delete_plugin_inner(table, name, tx).await?;
        }
        Ok(())
    }

    // ==================== 事务内行级写入 ====================

    /// 行级路由写入:INSERT ... ON DUPLICATE KEY UPDATE(MySQL 5.7 兼容 upsert)。
    ///
    /// ON DUPLICATE KEY UPDATE 子句恒含 `version = version + 1`,更新分支总有字段变化;
    /// sqlx 默认不启用 CLIENT_FOUND_ROWS,故 rows_affected():1 = INSERT,2 = UPDATE。
    /// 返回 true 表示新增,false 表示更新。
    async fn upsert_route_inner(
        route: &RouteDefinition,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let strip_prefix = route
            .strip_prefix
            .map(i32::try_from)
            .transpose()
            .map_err(|_| {
                anyhow::anyhow!("路由 [{}] 的 strip_prefix 过大,超出 INT 范围", route.id)
            })?;
        let strip_index = route
            .strip_index
            .map(i32::try_from)
            .transpose()
            .map_err(|_| {
                anyhow::anyhow!("路由 [{}] 的 strip_index 过大,超出 INT 范围", route.id)
            })?;
        let result = sqlx::query(
            "INSERT INTO routes (id, uri, predicates, plugins, strip_prefix, strip_index, timeout, version)
             VALUES (?, ?, ?, ?, ?, ?, ?, 1)
             ON DUPLICATE KEY UPDATE
                 uri = VALUES(uri),
                 predicates = VALUES(predicates),
                 plugins = VALUES(plugins),
                 strip_prefix = VALUES(strip_prefix),
                 strip_index = VALUES(strip_index),
                 timeout = VALUES(timeout),
                 version = version + 1",
        )
        .bind(&route.id)
        .bind(&route.uri)
        .bind(to_json_text(&route.predicates, "routes.predicates")?)
        .bind(to_json_text(&route.plugins, "routes.plugins")?)
        .bind(strip_prefix)
        .bind(strip_index)
        .bind(
            route
                .timeout
                .as_ref()
                .map(|t| to_json_text(t, "routes.timeout"))
                .transpose()?,
        )
        .execute(&mut **tx)
        .await
        .with_context(|| format!("写入路由 [{}] 失败", route.id))?;
        Ok(result.rows_affected() == 1)
    }

    /// 行级路由删除。返回是否真有行被删除(供调用方决定是否发事件)。
    async fn delete_route_inner(id: &str, tx: &mut Transaction<'_, MySql>) -> Result<bool> {
        let result = sqlx::query("DELETE FROM routes WHERE id = ?")
            .bind(id)
            .execute(&mut **tx)
            .await
            .with_context(|| format!("删除路由 [{}] 失败", id))?;
        Ok(result.rows_affected() > 0)
    }

    /// 插件行写入(global_plugins / mcp_global_plugins 结构相同,以表名区分)。
    async fn upsert_plugin_inner(
        table: &'static str,
        plugin: &PluginDefinition,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        // 插件表无 version 列,不能靠 rows_affected 判定 is_new:sqlx 无条件启用
        // CLIENT_FOUND_ROWS,相同内容 UPDATE 返回 1 而非 0,会误判为新增。改为 upsert 前查存在性。
        let exists: Option<i32> =
            sqlx::query_scalar(&format!("SELECT 1 FROM {table} WHERE name = ?"))
                .bind(&plugin.name)
                .fetch_optional(&mut **tx)
                .await
                .with_context(|| format!("查询 {table} 中插件 [{}] 存在性失败", plugin.name))?;
        let is_new = exists.is_none();

        sqlx::query(&format!(
            "INSERT INTO {table} (name, args, `order`) VALUES (?, ?, ?)
             ON DUPLICATE KEY UPDATE args = VALUES(args), `order` = VALUES(`order`)"
        ))
        .bind(&plugin.name)
        .bind(
            plugin
                .args
                .as_ref()
                .map(|a| to_json_text(a, &format!("{table}.args")))
                .transpose()?,
        )
        .bind(plugin.order)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("写入插件 [{}] 到 {table} 失败", plugin.name))?;
        Ok(is_new)
    }

    /// 插件行删除。
    async fn delete_plugin_inner(
        table: &'static str,
        name: &str,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let result = sqlx::query(&format!("DELETE FROM {table} WHERE name = ?"))
            .bind(name)
            .execute(&mut **tx)
            .await
            .with_context(|| format!("从 {table} 删除插件 [{}] 失败", name))?;
        Ok(result.rows_affected() > 0)
    }

    /// 行级服务配置写入。
    async fn upsert_service_inner(
        name: &str,
        service: &ServiceConfig,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let result = sqlx::query(
            "INSERT INTO services (name, lb_policy, protocol, tls, health_check, timeout, version)
             VALUES (?, ?, ?, ?, ?, ?, 1)
             ON DUPLICATE KEY UPDATE
                 lb_policy = VALUES(lb_policy),
                 protocol = VALUES(protocol),
                 tls = VALUES(tls),
                 health_check = VALUES(health_check),
                 timeout = VALUES(timeout),
                 version = version + 1",
        )
        .bind(name)
        .bind(&service.lb_policy)
        .bind(enum_to_varchar(&service.protocol, "services.protocol")?)
        .bind(service.tls)
        .bind(
            service
                .health_check
                .as_ref()
                .map(|h| to_json_text(h, "services.health_check"))
                .transpose()?,
        )
        .bind(
            service
                .timeout
                .as_ref()
                .map(|t| to_json_text(t, "services.timeout"))
                .transpose()?,
        )
        .execute(&mut **tx)
        .await
        .with_context(|| format!("写入服务配置 [{}] 失败", name))?;
        Ok(result.rows_affected() == 1)
    }

    /// 行级服务配置删除。
    async fn delete_service_inner(name: &str, tx: &mut Transaction<'_, MySql>) -> Result<bool> {
        let result = sqlx::query("DELETE FROM services WHERE name = ?")
            .bind(name)
            .execute(&mut **tx)
            .await
            .with_context(|| format!("删除服务配置 [{}] 失败", name))?;
        Ok(result.rows_affected() > 0)
    }

    /// 行级证书写入。
    ///
    /// 证书表无 version 列,不能靠 rows_affected 判定 is_new:sqlx 无条件启用
    /// CLIENT_FOUND_ROWS,相同内容 UPDATE 返回 1 而非 0,会误判为新增。改为 upsert 前查存在性。
    async fn upsert_certificate_inner(
        cert: &CertificateConfig,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let exists: Option<i32> = sqlx::query_scalar("SELECT 1 FROM certificates WHERE id = ?")
            .bind(&cert.id)
            .fetch_optional(&mut **tx)
            .await
            .with_context(|| format!("查询证书 [{}] 存在性失败", cert.id))?;
        let is_new = exists.is_none();

        sqlx::query(
            "INSERT INTO certificates (id, cert, `key`) VALUES (?, ?, ?)
             ON DUPLICATE KEY UPDATE cert = VALUES(cert), `key` = VALUES(`key`)",
        )
        .bind(&cert.id)
        .bind(&cert.cert)
        .bind(&cert.key)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("写入证书 [{}] 失败", cert.id))?;
        Ok(is_new)
    }

    /// 行级证书删除。
    ///
    /// 外键约束(domains.certificate_id ON DELETE RESTRICT)违例映射为友好错误,
    /// 与 File 后端全量 validate「有域名引用则拒删」语义一致。
    async fn delete_certificate_inner(id: &str, tx: &mut Transaction<'_, MySql>) -> Result<bool> {
        let result = match sqlx::query("DELETE FROM certificates WHERE id = ?")
            .bind(id)
            .execute(&mut **tx)
            .await
        {
            Ok(r) => r,
            Err(e) if is_fk_violation(&e) => {
                bail!(
                    "证书 [{}] 仍被域名引用,请先解除引用该证书的域名绑定后再删除",
                    id
                )
            }
            Err(e) => return Err(e).with_context(|| format!("删除证书 [{}] 失败", id)),
        };
        Ok(result.rows_affected() > 0)
    }

    /// 行级域名写入。
    ///
    /// 外键约束违例(绑定不存在的证书)映射为友好错误,
    /// 与 File 后端全量 validate「域名绑定证书 id 须存在」语义一致。
    ///
    /// 域名表无 version 列,不能靠 rows_affected 判定 is_new:sqlx 无条件启用
    /// CLIENT_FOUND_ROWS,相同内容 UPDATE 返回 1 而非 0,会误判为新增。改为 upsert 前查存在性。
    async fn upsert_domain_inner(
        domain: &DomainConfig,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let exists: Option<i32> = sqlx::query_scalar("SELECT 1 FROM domains WHERE host = ?")
            .bind(&domain.host)
            .fetch_optional(&mut **tx)
            .await
            .with_context(|| format!("查询域名 [{}] 存在性失败", domain.host))?;
        let is_new = exists.is_none();

        if let Err(e) = sqlx::query(
            "INSERT INTO domains (host, certificate_id, https_mode) VALUES (?, ?, ?)
             ON DUPLICATE KEY UPDATE
                 certificate_id = VALUES(certificate_id),
                 https_mode = VALUES(https_mode)",
        )
        .bind(&domain.host)
        .bind(domain.certificate_id.clone())
        .bind(enum_to_varchar(&domain.https_mode, "domains.https_mode")?)
        .execute(&mut **tx)
        .await
        {
            if is_fk_violation(&e) {
                bail!(
                    "域名 [{}] 绑定证书失败:证书 [{}] 不存在",
                    domain.host,
                    domain.certificate_id.as_deref().unwrap_or("-")
                );
            }
            return Err(e).with_context(|| format!("写入域名 [{}] 失败", domain.host));
        }
        Ok(is_new)
    }

    /// 行级域名删除。
    async fn delete_domain_inner(host: &str, tx: &mut Transaction<'_, MySql>) -> Result<bool> {
        let result = sqlx::query("DELETE FROM domains WHERE host = ?")
            .bind(host)
            .execute(&mut **tx)
            .await
            .with_context(|| format!("删除域名 [{}] 失败", host))?;
        Ok(result.rows_affected() > 0)
    }

    /// 行级 MCP 服务写入。
    ///
    /// OpenAPI 来源按列拆分存储:`openapi_type`(local/remote,对应 serde 标签)+
    /// `openapi_path` / `openapi_url` / `openapi_refresh`,与
    /// `OpenapiLocation` 的 `#[serde(tag = "type", rename_all = "lowercase")]` 对应。
    async fn upsert_mcp_service_inner(
        service: &McpServiceConfig,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let (openapi_type, openapi_path, openapi_url, openapi_content, openapi_refresh) =
            match &service.openapi.source {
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
                            "MCP 服务 [{}] 的 openapi_refresh 过大,超出 INT 范围",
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
        let result = sqlx::query(
            "INSERT INTO mcp_services
                 (id, enabled, description, base_path, upstream, openapi_type, openapi_path, openapi_url,
                  openapi_content, openapi_refresh, openapi_include, openapi_exclude, version)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1)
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
                 openapi_exclude = VALUES(openapi_exclude),
                 version = version + 1",
        )
        .bind(&service.id)
        .bind(service.enabled)
        .bind(service.description.clone())
        .bind(service.base_path.clone())
        .bind(service.upstream.clone())
        .bind(openapi_type)
        .bind(openapi_path)
        .bind(openapi_url)
        .bind(openapi_content)
        .bind(openapi_refresh)
        .bind(to_json_text(&service.openapi.include, "mcp_services.openapi_include")?)
        .bind(to_json_text(&service.openapi.exclude, "mcp_services.openapi_exclude")?)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("写入 MCP 服务 [{}] 失败", service.id))?;
        Ok(result.rows_affected() == 1)
    }

    /// 行级 MCP 服务删除。
    async fn delete_mcp_service_inner(id: &str, tx: &mut Transaction<'_, MySql>) -> Result<bool> {
        let result = sqlx::query("DELETE FROM mcp_services WHERE id = ?")
            .bind(id)
            .execute(&mut **tx)
            .await
            .with_context(|| format!("删除 MCP 服务 [{}] 失败", id))?;
        Ok(result.rows_affected() > 0)
    }

    /// 行级服务发现源写入(upsert)。config 列存完整 DiscoveryConfig 序列化(JSON)。
    async fn upsert_discovery_source_inner(
        source: &DiscoveryConfig,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let id = source.id().to_string();
        let type_name = source.type_name();
        let config =
            serde_json::to_string(source).with_context(|| format!("序列化发现源 [{}] 失败", id))?;
        let result = sqlx::query(
            "INSERT INTO discovery_sources (id, type, config, version)
             VALUES (?, ?, ?, 1)
             ON DUPLICATE KEY UPDATE
                 type = VALUES(type),
                 config = VALUES(config),
                 version = version + 1",
        )
        .bind(&id)
        .bind(type_name)
        .bind(&config)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("写入发现源 [{}] 失败", id))?;
        Ok(result.rows_affected() == 1)
    }

    /// 行级服务发现源删除。
    async fn delete_discovery_source_inner(
        id: &str,
        tx: &mut Transaction<'_, MySql>,
    ) -> Result<bool> {
        let result = sqlx::query("DELETE FROM discovery_sources WHERE id = ?")
            .bind(id)
            .execute(&mut **tx)
            .await
            .with_context(|| format!("删除发现源 [{}] 失败", id))?;
        Ok(result.rows_affected() > 0)
    }

    /// 全局版本自增(写侧事务内、提交前执行)。
    ///
    /// 行级 CRUD 与 modify_all 均在事务内自增:UPDATE 隐式取 config_meta 行排他锁,
    /// 与 modify_all 的 FOR UPDATE 天然互斥(跨进程由 MySQL 仲裁)。
    async fn bump_version(tx: &mut Transaction<'_, MySql>) -> Result<()> {
        sqlx::query("UPDATE config_meta SET version = version + 1 WHERE meta_key = 'global'")
            .execute(&mut **tx)
            .await
            .context("配置全局版本自增失败")?;
        Ok(())
    }
}

#[async_trait]
impl ConfigStore for MysqlConfigStore {
    async fn load_config(&self) -> Result<DynamicConfig> {
        Self::fetch_config_by_pool(&self.pool).await
    }

    async fn modify_all(&self, modify: ConfigModify<'_>) -> Result<()> {
        let mut tx = self.pool.begin().await.context("开启配置写事务失败")?;
        // 全局行锁:串行化所有全量写(含其他 Console 实例,行锁由 MySQL 跨连接仲裁)。
        // fetch_one 强制要求种子行存在,缺失即报错而非静默跳过加锁。
        sqlx::query_scalar::<_, i64>(
            "SELECT version FROM config_meta WHERE meta_key = 'global' FOR UPDATE",
        )
        .fetch_one(&mut *tx)
        .await
        .context("获取 config_meta 全局行锁失败(请确认已执行初始化脚本 docs/sql/mysql.sql)")?;
        // 加锁后在同一事务内读全量——读到的一定是最新状态,不会写回旧快照
        let mut config = Self::load_config_inner(&mut tx).await?;
        modify(&mut config).context("修改配置失败")?; // 闭包 Err -> 回滚,什么都不写
        config.validate().context("修改后配置语义校验失败")?;
        Self::save_config_inner(&config, &mut tx).await?;
        Self::bump_version(&mut tx).await?;
        tx.commit().await.context("提交配置写事务失败")?;
        Ok(())
    }

    async fn subscribe(&self) -> Result<broadcast::Receiver<Vec<ConfigEvent>>> {
        if self
            .poller_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            let pool = self.pool.clone();
            let event_tx = self.event_tx.clone();

            tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(1));
                // 启动时优先读取当前版本作为基准，避免启动期触发不必要的重复全量加载
                let mut local_version: i64 = sqlx::query_scalar::<_, i64>(
                    "SELECT version FROM config_meta WHERE meta_key = 'global'",
                )
                .fetch_optional(&pool)
                .await
                .ok()
                .flatten()
                .unwrap_or(-1);

                loop {
                    interval.tick().await;

                    // 0 ~ 199ms 的随机 Jitter 抖动打散多节点请求
                    let jitter_ms = (std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.subsec_nanos() % 200)
                        .unwrap_or(0)) as u64;
                    if jitter_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(jitter_ms)).await;
                    }

                    // 1 秒严格超时查询，防止连接池死锁
                    let query_fut = sqlx::query_scalar::<_, i64>(
                        "SELECT version FROM config_meta WHERE meta_key = 'global'",
                    )
                    .fetch_optional(&pool);

                    match tokio::time::timeout(Duration::from_secs(1), query_fut).await {
                        Ok(Ok(Some(db_version))) => {
                            if db_version != local_version {
                                // 尝试开启读事务拉取最新配置，只有拉取成功后才更新 local_version，
                                // 保证若拉取中途失败（如网络抖动），下一次轮询仍能自动重试。
                                match Self::fetch_config_by_pool(&pool).await {
                                    Ok(config) => {
                                        log::info!(
                                            "MySQL 配置 Poller 检测到全局版本变更: {} -> {}",
                                            local_version,
                                            db_version
                                        );
                                        local_version = db_version;
                                        let _ =
                                            event_tx.send(vec![ConfigEvent::FullReload(config)]);
                                    }
                                    Err(e) => {
                                        log::warn!(
                                            "MySQL 配置 Poller 检测到版本变更({})但加载最新配置失败(将在下次轮询重试): {:?}",
                                            db_version,
                                            e
                                        );
                                    }
                                }
                            }
                        }
                        Ok(Ok(None)) => {
                            log::warn!(
                                "MySQL 配置 Poller 查询失败: config_meta 缺失 global 种子行"
                            );
                        }
                        Ok(Err(e)) => {
                            log::warn!("MySQL 配置 Poller 查询版本失败(自动重试): {:?}", e);
                        }
                        Err(_) => {
                            log::warn!("MySQL 配置 Poller 查询版本超时(自动重试)");
                        }
                    }
                }
            });
            log::info!("MySQL 动态配置仓库 Poller 定时轮询任务已成功启动");
        }

        Ok(self.event_tx.subscribe())
    }

    // ==================== 行级 CRUD(覆盖默认实现,走行级路径)====================

    async fn upsert_route(&self, route: RouteDefinition) -> Result<bool> {
        validate_route_entity(&route)?; // 实体级校验子集(id/uri 非空)
        let mut tx = self.pool.begin().await.context("开启配置写事务失败")?;
        let is_new = Self::upsert_route_inner(&route, &mut tx).await?;
        Self::bump_version(&mut tx).await?;
        tx.commit().await.context("提交配置写事务失败")?;
        Ok(is_new)
    }

    async fn delete_route(&self, id: &str) -> Result<()> {
        let mut tx = self.pool.begin().await.context("开启配置写事务失败")?;
        let deleted = Self::delete_route_inner(id, &mut tx).await?;
        if !deleted {
            return Ok(()); // 路由不存在,幂等返回
        }
        Self::bump_version(&mut tx).await?;
        tx.commit().await.context("提交配置写事务失败")?;
        Ok(())
    }

    async fn update_route_with(&self, id: &str, modify: RouteModify<'_>) -> Result<bool> {
        let mut tx = self.pool.begin().await.context("开启配置写事务失败")?;
        // 行级 SELECT ... FOR UPDATE:读-改-写全程在事务内,杜绝锁外读再 upsert 的丢失更新
        let Some(row) = sqlx::query_as::<_, RouteRow>(
            "SELECT id, uri, predicates, plugins, strip_prefix, strip_index, timeout
             FROM routes WHERE id = ? FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .with_context(|| format!("锁定路由 [{}] 失败", id))?
        else {
            return Ok(false); // 路由不存在,不写入
        };
        let mut route = row.into_def()?;
        modify(&mut route).context("修改路由失败")?; // 闭包 Err -> 回滚
        validate_route_entity(&route)?;
        Self::upsert_route_inner(&route, &mut tx).await?;
        Self::bump_version(&mut tx).await?;
        tx.commit().await.context("提交配置写事务失败")?;
        Ok(true)
    }

    async fn upsert_global_plugin(&self, plugin: PluginDefinition) -> Result<bool> {
        let mut tx = self.pool.begin().await.context("开启配置写事务失败")?;
        let is_new = Self::upsert_plugin_inner("global_plugins", &plugin, &mut tx).await?;
        Self::bump_version(&mut tx).await?;
        tx.commit().await.context("提交配置写事务失败")?;
        Ok(is_new)
    }

    async fn delete_global_plugin(&self, name: &str) -> Result<()> {
        let mut tx = self.pool.begin().await.context("开启配置写事务失败")?;
        let deleted = Self::delete_plugin_inner("global_plugins", name, &mut tx).await?;
        if !deleted {
            return Ok(());
        }
        Self::bump_version(&mut tx).await?;
        tx.commit().await.context("提交配置写事务失败")?;
        Ok(())
    }

    async fn upsert_service(&self, name: String, service: ServiceConfig) -> Result<bool> {
        let mut tx = self.pool.begin().await.context("开启配置写事务失败")?;
        let is_new = Self::upsert_service_inner(&name, &service, &mut tx).await?;
        Self::bump_version(&mut tx).await?;
        tx.commit().await.context("提交配置写事务失败")?;
        Ok(is_new)
    }

    async fn delete_service(&self, name: &str) -> Result<()> {
        let mut tx = self.pool.begin().await.context("开启配置写事务失败")?;
        let deleted = Self::delete_service_inner(name, &mut tx).await?;
        if !deleted {
            return Ok(());
        }
        Self::bump_version(&mut tx).await?;
        tx.commit().await.context("提交配置写事务失败")?;
        Ok(())
    }

    async fn upsert_certificate(&self, cert: CertificateConfig) -> Result<bool> {
        validate_certificate_entity(&cert)?; // 实体级校验子集(id/cert/key 非空)
        let mut tx = self.pool.begin().await.context("开启配置写事务失败")?;
        let is_new = Self::upsert_certificate_inner(&cert, &mut tx).await?;
        Self::bump_version(&mut tx).await?;
        tx.commit().await.context("提交配置写事务失败")?;
        Ok(is_new)
    }

    async fn delete_certificate(&self, id: &str) -> Result<()> {
        let mut tx = self.pool.begin().await.context("开启配置写事务失败")?;
        let deleted = Self::delete_certificate_inner(id, &mut tx).await?;
        if !deleted {
            return Ok(());
        }
        Self::bump_version(&mut tx).await?;
        tx.commit().await.context("提交配置写事务失败")?;
        Ok(())
    }

    async fn upsert_domain(&self, domain: DomainConfig) -> Result<bool> {
        validate_domain_entity(&domain)?; // 实体级校验子集(host 非空)
        let mut tx = self.pool.begin().await.context("开启配置写事务失败")?;
        let is_new = Self::upsert_domain_inner(&domain, &mut tx).await?;
        Self::bump_version(&mut tx).await?;
        tx.commit().await.context("提交配置写事务失败")?;
        Ok(is_new)
    }

    async fn delete_domain(&self, host: &str) -> Result<()> {
        let mut tx = self.pool.begin().await.context("开启配置写事务失败")?;
        let deleted = Self::delete_domain_inner(host, &mut tx).await?;
        if !deleted {
            return Ok(());
        }
        Self::bump_version(&mut tx).await?;
        tx.commit().await.context("提交配置写事务失败")?;
        Ok(())
    }

    async fn upsert_mcp_service(&self, service: McpServiceConfig) -> Result<bool> {
        let mut tx = self.pool.begin().await.context("开启配置写事务失败")?;
        // 实体级校验需要全局 path_prefix(保留字/冲突判定),事务内读取保证与写入一致
        let path_prefix: String =
            sqlx::query_scalar::<_, String>("SELECT path_prefix FROM mcp_global WHERE id = 1")
                .fetch_optional(&mut *tx)
                .await
                .context("查询 mcp_global 失败")?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "mcp_global 单行记录(id=1)不存在,请执行初始化脚本 docs/sql/mysql.sql"
                    )
                })?;
        validate_mcp_entity(&service, &path_prefix)?;
        let is_new = Self::upsert_mcp_service_inner(&service, &mut tx).await?;
        Self::bump_version(&mut tx).await?;
        tx.commit().await.context("提交配置写事务失败")?;
        Ok(is_new)
    }

    async fn delete_mcp_service(&self, id: &str) -> Result<()> {
        let mut tx = self.pool.begin().await.context("开启配置写事务失败")?;
        let deleted = Self::delete_mcp_service_inner(id, &mut tx).await?;
        if !deleted {
            return Ok(());
        }
        Self::bump_version(&mut tx).await?;
        tx.commit().await.context("提交配置写事务失败")?;
        Ok(())
    }

    async fn upsert_discovery_source(&self, source: DiscoveryConfig) -> Result<bool> {
        let mut tx = self.pool.begin().await.context("开启配置写事务失败")?;
        let is_new = Self::upsert_discovery_source_inner(&source, &mut tx).await?;
        Self::bump_version(&mut tx).await?;
        tx.commit().await.context("提交配置写事务失败")?;
        Ok(is_new)
    }

    async fn delete_discovery_source(&self, id: &str) -> Result<()> {
        let mut tx = self.pool.begin().await.context("开启配置写事务失败")?;
        let deleted = Self::delete_discovery_source_inner(id, &mut tx).await?;
        if !deleted {
            return Ok(());
        }
        Self::bump_version(&mut tx).await?;
        tx.commit().await.context("提交配置写事务失败")?;
        Ok(())
    }
}

// ==================== 行映射与序列化工具 ====================

/// 结构体序列化为 JSON 字符串,存入 TEXT 列。
fn to_json_text<T: Serialize>(value: &T, field: &str) -> Result<String> {
    serde_json::to_string(value).with_context(|| format!("序列化配置字段 {field} 失败"))
}

/// TEXT 列的 JSON 字符串还原为目标类型。
fn from_json_text<T: DeserializeOwned>(text: &str, field: &str) -> Result<T> {
    serde_json::from_str(text).with_context(|| format!("反序列化配置字段 {field} 失败"))
}

/// 枚举按其 serde 表示串存入 VARCHAR 列(与 YAML 配置共享 serde 映射,单一事实来源)。
fn enum_to_varchar<T: Serialize>(value: &T, field: &str) -> Result<String> {
    serde_json::to_value(value)
        .with_context(|| format!("序列化配置字段 {field} 失败"))?
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("配置字段 {field} 的序列化结果不是字符串"))
}

/// VARCHAR 列值按 serde 映射规则解析回枚举。
fn varchar_to_enum<T: DeserializeOwned>(text: &str, field: &str) -> Result<T> {
    serde_json::from_value(serde_json::Value::String(text.to_string()))
        .with_context(|| format!("解析配置字段 {field} 的值 [{text}] 失败"))
}

/// 判断是否为外键违例错误。
///
/// 不用 `DatabaseError::code()` 匹配数字错误码:sqlx 对 MySQL 返回的是 SQLSTATE
/// 字符串(外键违例统一为 "23000",无法区分错误类型);`ErrorKind::ForeignKeyViolation`
/// 由 sqlx 按数字错误码(1216/1452 引用行不存在、1217/1451 行仍被引用)语义映射,
/// 各调用方按自身上下文决定友好提示文案。
fn is_fk_violation(err: &sqlx::Error) -> bool {
    matches!(
        err,
        sqlx::Error::Database(db_err)
            if db_err.kind() == sqlx::error::ErrorKind::ForeignKeyViolation
    )
}

/// 路由行 ↔ [`RouteDefinition`] 映射。
#[derive(FromRow)]
struct RouteRow {
    id: String,
    uri: String,
    predicates: String,
    plugins: String,
    strip_prefix: Option<i32>,
    strip_index: Option<i32>,
    timeout: Option<String>,
}

impl RouteRow {
    fn into_def(self) -> Result<RouteDefinition> {
        let predicates = serde_json::from_str(&self.predicates)
            .with_context(|| format!("反序列化路由 [{}] 的 predicates 字段失败", self.id))?;
        let plugins = serde_json::from_str(&self.plugins)
            .with_context(|| format!("反序列化路由 [{}] 的 plugins 字段失败", self.id))?;
        let strip_prefix = self
            .strip_prefix
            .map(usize::try_from)
            .transpose()
            .map_err(|_| anyhow::anyhow!("路由 [{}] 的 strip_prefix 字段非法(负数)", self.id))?;
        let strip_index = self
            .strip_index
            .map(usize::try_from)
            .transpose()
            .map_err(|_| anyhow::anyhow!("路由 [{}] 的 strip_index 字段非法(负数)", self.id))?;
        let timeout = match &self.timeout {
            Some(s) => Some(
                serde_json::from_str(s)
                    .with_context(|| format!("反序列化路由 [{}] 的 timeout 字段失败", self.id))?,
            ),
            None => None,
        };
        Ok(RouteDefinition {
            id: self.id,
            uri: self.uri,
            predicates,
            plugins,
            strip_prefix,
            strip_index,
            timeout,
        })
    }
}

/// 插件行(global_plugins / mcp_global_plugins 共用)↔ [`PluginDefinition`] 映射。
#[derive(FromRow)]
struct GlobalPluginRow {
    name: String,
    args: Option<String>,
    order: i32,
}

impl GlobalPluginRow {
    fn into_def(self) -> Result<PluginDefinition> {
        let args = match &self.args {
            Some(s) => Some(
                serde_json::from_str(s)
                    .with_context(|| format!("反序列化插件 [{}] 的 args 字段失败", self.name))?,
            ),
            None => None,
        };
        Ok(PluginDefinition {
            name: self.name,
            args,
            order: self.order,
        })
    }
}

/// 服务行 ↔ [`ServiceConfig`] 映射。
#[derive(FromRow)]
struct ServiceRow {
    name: String,
    lb_policy: String,
    protocol: String,
    tls: bool,
    health_check: Option<String>,
    timeout: Option<String>,
}

impl ServiceRow {
    fn into_pair(self) -> Result<(String, ServiceConfig)> {
        let health_check = match &self.health_check {
            Some(s) => Some(serde_json::from_str(s).with_context(|| {
                format!("反序列化服务 [{}] 的 health_check 字段失败", self.name)
            })?),
            None => None,
        };
        let timeout = match &self.timeout {
            Some(s) => Some(
                serde_json::from_str(s)
                    .with_context(|| format!("反序列化服务 [{}] 的 timeout 字段失败", self.name))?,
            ),
            None => None,
        };
        let service = ServiceConfig {
            lb_policy: self.lb_policy,
            protocol: varchar_to_enum(
                &self.protocol,
                &format!("services[{}].protocol", self.name),
            )?,
            tls: self.tls,
            health_check,
            timeout,
        };
        Ok((self.name, service))
    }
}

/// 证书行 ↔ [`CertificateConfig`] 映射。
#[derive(FromRow)]
struct CertificateRow {
    id: String,
    cert: String,
    key: String,
}

impl CertificateRow {
    fn into_def(self) -> Result<CertificateConfig> {
        Ok(CertificateConfig {
            id: self.id,
            cert: self.cert,
            key: self.key,
        })
    }
}

/// 域名行 ↔ [`DomainConfig`] 映射。
#[derive(FromRow)]
struct DomainRow {
    host: String,
    certificate_id: Option<String>,
    https_mode: String,
}

impl DomainRow {
    fn into_def(self) -> Result<DomainConfig> {
        Ok(DomainConfig {
            https_mode: varchar_to_enum(
                &self.https_mode,
                &format!("domains[{}].https_mode", self.host),
            )?,
            host: self.host,
            certificate_id: self.certificate_id,
        })
    }
}

/// MCP 全局配置单行 ↔ [`McpGlobalConfig`] 字段映射(`plugins` 来自 mcp_global_plugins 表)。
#[derive(FromRow)]
struct McpGlobalRow {
    path_prefix: String,
    sse_endpoint_mode: String,
    response_buffer_limit: i64,
}

/// MCP 服务行 ↔ [`McpServiceConfig`] 映射。
#[derive(FromRow)]
struct McpServiceRow {
    id: String,
    enabled: bool,
    description: Option<String>,
    base_path: Option<String>,
    upstream: Option<String>,
    openapi_type: String,
    openapi_path: Option<String>,
    openapi_url: Option<String>,
    openapi_content: Option<String>,
    openapi_refresh: i32,
    openapi_include: String,
    openapi_exclude: String,
}

impl McpServiceRow {
    fn into_def(self) -> Result<McpServiceConfig> {
        // 列拆分存储还原为 OpenapiLocation(openapi_type 对应 serde 标签 local/remote/inline)
        let source = match self.openapi_type.as_str() {
            "local" => OpenapiLocation::Local {
                path: self.openapi_path.unwrap_or_default(),
            },
            "remote" => OpenapiLocation::Remote {
                url: self.openapi_url.unwrap_or_default(),
                refresh_interval: u64::try_from(self.openapi_refresh).map_err(|_| {
                    anyhow::anyhow!("MCP 服务 [{}] 的 openapi_refresh 字段非法(负数)", self.id)
                })?,
            },
            "inline" => OpenapiLocation::Inline {
                content: self.openapi_content.unwrap_or_default(),
            },
            other => bail!("MCP 服务 [{}] 的 openapi_type 未知: {other}", self.id),
        };
        Ok(McpServiceConfig {
            id: self.id,
            enabled: self.enabled,
            description: self.description,
            base_path: self.base_path,
            openapi: OpenapiConfig {
                source,
                include: from_json_text(&self.openapi_include, "mcp_services.openapi_include")?,
                exclude: from_json_text(&self.openapi_exclude, "mcp_services.openapi_exclude")?,
            },
            upstream: self.upstream,
        })
    }
}

/// discovery_sources 表行映射:id + config(完整 JSON,含 type tag)。
/// type 列在表中冗余存储供外部查询展示,本映射不读取。
#[derive(FromRow)]
struct DiscoverySourceRow {
    id: String,
    config: String,
}

impl DiscoverySourceRow {
    fn into_def(self) -> Result<DiscoveryConfig> {
        serde_json::from_str::<DiscoveryConfig>(&self.config)
            .with_context(|| format!("反序列化发现源 [{}] 的 config 失败", self.id))
    }
}

// 集成测试有意持有 std::sync::Mutex 闸(DB_LOCK)跨越 await 以串行化全部真库用例——
// 各用例在独立线程的运行时中执行,等锁方只是阻塞线程,不存在同运行时内自死锁。
#[allow(clippy::await_holding_lock)]
#[cfg(test)]
mod tests {
    use super::*;
    use galax_common::{
        HealthCheckConfig, HttpsMode, TcpKeepaliveConfig, TimeoutConfig, UpstreamProtocol,
    };
    use serde_json::json;

    // ====================== 纯函数单测 ======================

    #[test]
    fn test_mask_mysql_url() {
        // 常规:脱敏用户名与密码
        assert_eq!(
            mask_mysql_url("mysql://root:secret@127.0.0.1:3306/galax"),
            "mysql://******@127.0.0.1:3306/galax"
        );
        // 密码含 '@':以最后一个 '@' 为界,不泄漏密码片段
        assert_eq!(
            mask_mysql_url("mysql://root:p@ss@127.0.0.1:3306/galax"),
            "mysql://******@127.0.0.1:3306/galax"
        );
        // 无用户信息:原样返回
        assert_eq!(
            mask_mysql_url("mysql://127.0.0.1:3306/galax"),
            "mysql://127.0.0.1:3306/galax"
        );
        // 无 scheme:原样返回
        assert_eq!(mask_mysql_url("not-a-url"), "not-a-url");
    }

    #[test]
    fn test_enum_varchar_round_trip() {
        // 枚举 ↔ VARCHAR 串往返,与各自 serde 映射一致
        assert_eq!(enum_to_varchar(&HttpsMode::Force, "t").unwrap(), "force");
        assert!(matches!(
            varchar_to_enum::<HttpsMode>("force", "t").unwrap(),
            HttpsMode::Force
        ));
        assert_eq!(
            enum_to_varchar(&UpstreamProtocol::Http2, "t").unwrap(),
            "h2"
        );
        assert!(matches!(
            varchar_to_enum::<UpstreamProtocol>("websocket", "t").unwrap(),
            UpstreamProtocol::WebSocket
        ));
        // 非法值应报错而非静默兜底
        assert!(varchar_to_enum::<HttpsMode>("bad", "t").is_err());
    }

    #[test]
    fn test_json_text_round_trip() {
        let timeout = TimeoutConfig {
            connect: Some(3),
            read: None,
            write: None,
            idle: Some(60),
            tcp_keepalive: None,
        };
        let text = to_json_text(&timeout, "t").unwrap();
        let back: TimeoutConfig = from_json_text(&text, "t").unwrap();
        assert_eq!(timeout, back);
        // 非法 JSON 应报错
        assert!(from_json_text::<TimeoutConfig>("{bad", "t").is_err());
    }

    // ====================== 集成测试(需要真实 MySQL 实例)======================
    //
    // 通过环境变量 GALAX_TEST_MYSQL_URL 指定连接串启用,例如:
    //   GALAX_TEST_MYSQL_URL="mysql://root:galax123@127.0.0.1:13306/galax" \
    //       cargo test -p galax-config mysql
    // 前置条件:目标库已执行 docs/sql/mysql.sql 初始化脚本;
    // 另需一个空的同实例数据库 galax_empty(供 schema 缺失用例),建库即可、不执行脚本。
    // 未设置环境变量时用例直接跳过,保证常规 `cargo test` 无外部依赖。

    /// 测试库连接串;未配置时返回 None(用例跳过)。
    fn test_mysql_url() -> Option<String> {
        std::env::var("GALAX_TEST_MYSQL_URL").ok()
    }

    /// 集成测试串行闸:多个用例共享同一测试库,串行执行避免相互踩踏。
    static DB_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 清空全部实体表并复位种子行,保证用例间完全隔离。
    /// 按外键顺序清理:domains 引用 certificates,须先删域名。
    async fn truncate_all(pool: &MySqlPool) {
        for table in [
            "domains",
            "certificates",
            "mcp_services",
            "mcp_global_plugins",
            "routes",
            "global_plugins",
            "services",
        ] {
            sqlx::query(&format!("DELETE FROM {table}"))
                .execute(pool)
                .await
                .unwrap_or_else(|e| panic!("清空 {table} 失败: {e:?}"));
        }
        sqlx::query("UPDATE config_meta SET version = 0 WHERE meta_key = 'global'")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE mcp_global
             SET path_prefix = '/mcp-servers', sse_endpoint_mode = 'merged', response_buffer_limit = 16777216
             WHERE id = 1",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    /// 构造已就绪(已清库)的测试仓库;环境变量未配置时返回 None,用例跳过。
    async fn setup() -> Option<MysqlConfigStore> {
        let url = test_mysql_url()?;
        let store = MysqlConfigStore::new(&url).await.expect("连接测试库应成功");
        truncate_all(&store.pool).await;
        Some(store)
    }

    /// 在超时内接收下一批事件(集成测试已串行,不会收到其他用例的事件)。
    async fn recv_events(rx: &mut broadcast::Receiver<Vec<ConfigEvent>>) -> Vec<ConfigEvent> {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("应在超时内收到事件批次")
            .expect("通道未关闭且未 Lagged")
    }

    fn route(id: &str, uri: &str) -> RouteDefinition {
        let mut r = RouteDefinition::new(id, uri);
        r.predicates.path = Some(vec![format!("/{id}/**")]);
        r
    }

    fn mcp_service(id: &str) -> McpServiceConfig {
        McpServiceConfig {
            id: id.to_string(),
            enabled: true,
            description: Some("测试 MCP 服务".to_string()),
            base_path: None,
            openapi: OpenapiConfig {
                source: OpenapiLocation::Local {
                    path: "/tmp/openapi.yaml".to_string(),
                },
                include: vec![],
                exclude: vec![],
            },
            upstream: None,
        }
    }

    #[tokio::test]
    async fn test_mysql_load_empty_config() {
        let _guard = DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(store) = setup().await else { return };

        let config = store.load_config().await.expect("load 应成功");
        assert!(config.routes.is_empty());
        assert!(config.global_plugins.is_empty());
        assert!(config.services.is_empty());
        assert!(config.certificates.is_empty());
        assert!(config.domains.is_empty());
        assert!(config.mcp_services.is_empty());
        // mcp 全局配置回落为种子默认值
        assert_eq!(config.mcp.path_prefix, "/mcp-servers");
    }

    /// 边界验证:upsert 完全相同的内容(唯一变化是 version+1)时,is_new 必须返回 false。
    ///
    /// sqlx 0.8 无条件启用 CLIENT_FOUND_ROWS(stream.rs),设计文档 §7.2 要求「不得启用」;
    /// 但因 ON DUPLICATE KEY UPDATE 恒含 version = version + 1,更新分支总有字段变化,
    /// MySQL 对「有变化的 UPDATE」返回 2(FOUND_ROWS 只把「无变化的 UPDATE」从 0 改成 1)。
    /// 本测试实证验证这一推理:若 is_new 误判为 true,说明 FOUND_ROWS 破坏了判定。
    /// 回归验证:证书/域名/插件表无 version 列,相同内容 upsert 的 is_new 必须返回 false。
    ///
    /// sqlx 0.8 无条件启用 CLIENT_FOUND_ROWS(stream.rs),这些表无 version+1 保证字段变化,
    /// 若靠 rows_affected 判定 is_new 会误判(UPDATE 无变化时返回 1 而非 0)。
    /// 修复后改为 upsert 前查存在性,本测试锁定该修复。
    #[tokio::test]
    async fn test_mysql_upsert_identical_content_is_not_new_no_version_tables() {
        let _guard = DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(store) = setup().await else { return };

        // 证书(无 version 列)
        let cert = CertificateConfig {
            id: "c1".to_string(),
            cert: "/tmp/c.pem".to_string(),
            key: "/tmp/c.key".to_string(),
        };
        assert!(
            store.upsert_certificate(cert.clone()).await.unwrap(),
            "证书首次应为新增"
        );
        assert!(
            !store.upsert_certificate(cert.clone()).await.unwrap(),
            "证书相同内容再次 upsert 不应误判为新增"
        );

        // 域名(无 version 列)
        store.upsert_certificate(cert.clone()).await.unwrap(); // 确保引用的证书存在
        let domain = DomainConfig {
            host: "a.com".to_string(),
            certificate_id: Some("c1".to_string()),
            https_mode: HttpsMode::Force,
        };
        assert!(
            store.upsert_domain(domain.clone()).await.unwrap(),
            "域名首次应为新增"
        );
        assert!(
            !store.upsert_domain(domain.clone()).await.unwrap(),
            "域名相同内容再次 upsert 不应误判为新增"
        );

        // 全局插件(无 version 列)
        let plugin = PluginDefinition {
            name: "RequestId".to_string(),
            args: Some(json!({"header": "X-Request-Id"})),
            order: 0,
        };
        assert!(
            store.upsert_global_plugin(plugin.clone()).await.unwrap(),
            "插件首次应为新增"
        );
        assert!(
            !store.upsert_global_plugin(plugin.clone()).await.unwrap(),
            "插件相同内容再次 upsert 不应误判为新增"
        );
    }

    #[tokio::test]
    async fn test_mysql_upsert_identical_content_is_not_new() {
        let _guard = DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(store) = setup().await else { return };

        let route = route("same", "lb://same");
        let is_new_1 = store
            .upsert_route(route.clone())
            .await
            .expect("首次 upsert 应成功");
        assert!(is_new_1, "首次写入应为新增");

        // 完全相同的内容再次 upsert(仅 version+1 变化)
        let is_new_2 = store
            .upsert_route(route.clone())
            .await
            .expect("二次 upsert 应成功");
        assert!(
            !is_new_2,
            "相同内容再次 upsert 不应误判为新增;若失败说明 sqlx 的 FOUND_ROWS 破坏了 is_new 判定"
        );

        // 连续多次相同 upsert,is_new 恒为 false
        for _ in 0..3 {
            let is_new = store.upsert_route(route.clone()).await.unwrap();
            assert!(!is_new, "重复 upsert 恒为更新而非新增");
        }
    }

    #[tokio::test]
    async fn test_mysql_route_crud_and_events() {
        let _guard = DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(store) = setup().await else { return };
        let mut rx = store.subscribe().await.expect("subscribe 应成功");

        // 新增 -> Poller 广播 FullReload
        let is_new = store
            .upsert_route(route("a", "lb://a"))
            .await
            .expect("upsert 应成功");
        assert!(is_new);
        let events = recv_events(&mut rx).await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::FullReload(_)))
        );

        // 同 id 更新 -> Poller 广播 FullReload
        let is_new = store
            .upsert_route(route("a", "lb://a-v2"))
            .await
            .expect("upsert 应成功");
        assert!(!is_new);
        let events = recv_events(&mut rx).await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::FullReload(_)))
        );

        // 删除 -> Poller 广播 FullReload
        store.delete_route("a").await.expect("delete 应成功");
        let events = recv_events(&mut rx).await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::FullReload(_)))
        );

        // 删除不存在的路由 -> 静默成功,version 不变,Poller 不发事件
        store
            .delete_route("not-exist")
            .await
            .expect("幂等删除应成功");
        let no_event = tokio::time::timeout(Duration::from_millis(1500), rx.recv()).await;
        assert!(no_event.is_err(), "删除不存在的实体不应广播事件");
    }

    #[tokio::test]
    async fn test_mysql_update_route_with() {
        let _guard = DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(store) = setup().await else { return };
        store.upsert_route(route("a", "lb://a")).await.unwrap();
        let mut rx = store.subscribe().await.expect("subscribe 应成功");

        // 存在:原位加插件
        let found = store
            .update_route_with(
                "a",
                Box::new(|r| {
                    r.plugins.push(PluginDefinition {
                        name: "RequestId".to_string(),
                        args: None,
                        order: 0,
                    });
                    Ok(())
                }),
            )
            .await
            .expect("update_route_with 应成功");
        assert!(found);
        let config = store.load_config().await.unwrap();
        assert_eq!(config.routes[0].plugins.len(), 1);
        assert_eq!(config.routes[0].plugins[0].name, "RequestId");
        let events = recv_events(&mut rx).await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::FullReload(_)))
        );

        // 不存在:不写入,返回 false
        let found = store
            .update_route_with(
                "not-exist",
                Box::new(|r| {
                    r.uri = "lb://hacked".to_string();
                    Ok(())
                }),
            )
            .await
            .expect("不存在应返回 Ok(false)");
        assert!(!found);
    }

    #[tokio::test]
    async fn test_mysql_round_trip_all_entities() {
        let _guard = DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(store) = setup().await else { return };

        // 路由:含 predicates / plugins / strip / timeout 全字段
        let mut r = route("rt", "lb://svc");
        r.strip_prefix = Some(1);
        r.strip_index = Some(2);
        r.timeout = Some(TimeoutConfig {
            connect: Some(3),
            read: Some(5),
            write: Some(5),
            idle: Some(60),
            tcp_keepalive: Some(TcpKeepaliveConfig {
                idle: Some(30),
                interval: Some(10),
                count: Some(3),
            }),
        });
        r.plugins.push(PluginDefinition {
            name: "Header".to_string(),
            args: Some(json!({"rules": [{"action": "add", "name": "X-A", "value": "1"}]})),
            order: -100,
        });
        store.upsert_route(r.clone()).await.unwrap();

        // 全局插件
        let plugin = PluginDefinition {
            name: "RequestId".to_string(),
            args: Some(json!({"header": "X-Request-Id"})),
            order: 0,
        };
        store.upsert_global_plugin(plugin.clone()).await.unwrap();

        // 服务:含 protocol / tls / health_check / timeout
        let service = ServiceConfig {
            lb_policy: "weighted_round_robin".to_string(),
            protocol: UpstreamProtocol::Http2,
            tls: true,
            health_check: Some(HealthCheckConfig {
                check_type: "http".to_string(),
                path: "/health".to_string(),
                interval_secs: 10,
                timeout_ms: 2000,
                consecutive_success: 2,
                consecutive_failure: 3,
                parallel: false,
            }),
            timeout: Some(TimeoutConfig {
                connect: Some(1),
                ..Default::default()
            }),
        };
        store
            .upsert_service("svc".to_string(), service.clone())
            .await
            .unwrap();

        // 证书与域名(https_mode 走 force)
        let cert = CertificateConfig {
            id: "c1".to_string(),
            cert: "/tmp/c.pem".to_string(),
            key: "/tmp/c.key".to_string(),
        };
        store.upsert_certificate(cert.clone()).await.unwrap();
        let domain = DomainConfig {
            host: "a.example.com".to_string(),
            certificate_id: Some("c1".to_string()),
            https_mode: HttpsMode::Force,
        };
        store.upsert_domain(domain.clone()).await.unwrap();

        // MCP 服务:remote 来源 + 过滤名单
        let mcp = McpServiceConfig {
            id: "petstore".to_string(),
            enabled: false,
            description: None,
            base_path: Some("/pets".to_string()),
            openapi: OpenapiConfig {
                source: OpenapiLocation::Remote {
                    url: "https://example.com/openapi.yaml".to_string(),
                    refresh_interval: 60,
                },
                include: vec!["getPets".to_string()],
                exclude: vec!["deletePet".to_string()],
            },
            upstream: Some("svc".to_string()),
        };
        store.upsert_mcp_service(mcp.clone()).await.unwrap();

        // 全量回读,逐实体比对往返一致性
        let config = store.load_config().await.expect("load 应成功");
        assert_eq!(config.routes, vec![r]);
        assert_eq!(config.global_plugins, vec![plugin]);
        assert_eq!(config.services.get("svc"), Some(&service));
        assert_eq!(config.certificates, vec![cert]);
        assert_eq!(config.domains, vec![domain]);
        assert_eq!(config.mcp_services, vec![mcp]);
    }

    /// 路由断言全维度(Path 多值 / Method / Host / Header 精确/前缀/正则)往返。
    /// 重点覆盖 RegexSpec 的自定义 Serialize/Deserialize 经 serde_json(TEXT 列)的无损性。
    #[tokio::test]
    async fn test_mysql_route_predicates_round_trip() {
        let _guard = DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(store) = setup().await else { return };

        let mut r = RouteDefinition::new("pred", "lb://svc");
        r.predicates.path = Some(vec!["/api/**".to_string(), "/v2/**".to_string()]);
        r.predicates.method = Some(vec!["GET".to_string(), "POST".to_string()]);
        r.predicates.host = Some(vec![
            "api.example.com".to_string(),
            "*.example.com".to_string(),
        ]);
        r.predicates.header = Some(std::collections::HashMap::from([
            (
                "X-Exact".to_string(),
                galax_common::HeaderMatch::Exact("v1".to_string()),
            ),
            (
                "X-Prefix".to_string(),
                galax_common::HeaderMatch::Prefix("pre-".to_string()),
            ),
            (
                "X-Regex".to_string(),
                galax_common::HeaderMatch::Regex(
                    galax_common::RegexSpec::new("^v[0-9]+$").unwrap(),
                ),
            ),
        ]));
        store.upsert_route(r.clone()).await.expect("upsert 应成功");

        let config = store.load_config().await.expect("load 应成功");
        assert_eq!(config.routes, vec![r], "含正则断言的路由应无损往返");
    }

    /// modify_all 全量写回路径的外键排序:证书/域名的换绑、解绑删证、同批删域名+证书
    /// 均须在 save_config_inner「写证书 → 写域名 → 删域名 → 删证书」顺序下正确完成,
    /// 不触发 ON DELETE RESTRICT 外键违例。
    #[tokio::test]
    async fn test_mysql_modify_all_fk_ordered_rewrite() {
        let _guard = DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(store) = setup().await else { return };

        let cert = |id: &str| CertificateConfig {
            id: id.to_string(),
            cert: format!("/tmp/{id}.pem"),
            key: format!("/tmp/{id}.key"),
        };

        // #1 全量写入证书 c1 + 域名 a.com→c1
        store
            .modify_all(Box::new(|config| {
                config.certificates.push(cert("c1"));
                config.domains.push(DomainConfig {
                    host: "a.com".to_string(),
                    certificate_id: Some("c1".to_string()),
                    https_mode: HttpsMode::Off,
                });
                Ok(())
            }))
            .await
            .expect("写入证书+域名应成功");

        // #2 同批换绑 c1→c2 并删除 c1(顺序:先写 c2 → 更新域名指向 → 删 c1,不应撞外键)
        store
            .modify_all(Box::new(|config| {
                config.certificates.retain(|c| c.id != "c1");
                config.certificates.push(cert("c2"));
                config.domains[0].certificate_id = Some("c2".to_string());
                Ok(())
            }))
            .await
            .expect("换绑证书并删除旧证书应成功");
        let config = store.load_config().await.unwrap();
        assert_eq!(config.certificates.len(), 1);
        assert_eq!(config.certificates[0].id, "c2");
        assert_eq!(config.domains[0].certificate_id.as_deref(), Some("c2"));

        // #3 同批删除域名+证书(顺序:先删域名释放引用,再删证书,不应撞外键)
        store
            .modify_all(Box::new(|config| {
                config.domains.clear();
                config.certificates.clear();
                Ok(())
            }))
            .await
            .expect("同批删除域名与证书应成功");
        let config = store.load_config().await.unwrap();
        assert!(config.domains.is_empty());
        assert!(config.certificates.is_empty());

        // #4 反例:闭包删除证书但保留引用它的域名 -> 全量 validate 拒绝,整体回滚
        store.upsert_certificate(cert("c3")).await.unwrap();
        store
            .upsert_domain(DomainConfig {
                host: "b.com".to_string(),
                certificate_id: Some("c3".to_string()),
                https_mode: HttpsMode::Off,
            })
            .await
            .unwrap();
        let err = store
            .modify_all(Box::new(|config| {
                config.certificates.clear(); // 域名仍引用 c3 -> 交叉校验应拒绝
                Ok(())
            }))
            .await
            .expect_err("删除仍被域名引用的证书应被 validate 拒绝");
        assert!(
            format!("{:?}", err).contains("不存在"),
            "错误信息应提示证书不存在,实际:{err:?}"
        );
        let config = store.load_config().await.unwrap();
        assert_eq!(config.certificates.len(), 1, "校验失败应整体回滚");
    }

    #[tokio::test]
    async fn test_mysql_domain_certificate_fk_semantics() {
        let _guard = DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(store) = setup().await else { return };

        // 绑定不存在的证书 -> 友好错误(外键 1452 映射)
        let err = store
            .upsert_domain(DomainConfig {
                host: "a.com".to_string(),
                certificate_id: Some("no-such".to_string()),
                https_mode: HttpsMode::Off,
            })
            .await
            .expect_err("绑定不存在的证书应失败");
        assert!(
            format!("{:?}", err).contains("不存在"),
            "错误信息应提示证书不存在,实际:{err:?}"
        );

        // 正常绑定
        store
            .upsert_certificate(CertificateConfig {
                id: "c1".to_string(),
                cert: "/tmp/c.pem".to_string(),
                key: "/tmp/c.key".to_string(),
            })
            .await
            .unwrap();
        store
            .upsert_domain(DomainConfig {
                host: "a.com".to_string(),
                certificate_id: Some("c1".to_string()),
                https_mode: HttpsMode::On,
            })
            .await
            .unwrap();

        // 删除仍被引用的证书 -> 友好错误(外键 1451 映射)
        let err = store
            .delete_certificate("c1")
            .await
            .expect_err("删除被引用证书应失败");
        assert!(
            format!("{:?}", err).contains("引用"),
            "错误信息应提示证书被引用,实际:{err:?}"
        );

        // 解绑域名后删除成功
        store.delete_domain("a.com").await.unwrap();
        store.delete_certificate("c1").await.unwrap();
        let config = store.load_config().await.unwrap();
        assert!(config.domains.is_empty());
        assert!(config.certificates.is_empty());
    }

    #[tokio::test]
    async fn test_mysql_mcp_service_entity_validation() {
        let _guard = DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(store) = setup().await else { return };

        // 保留字 id 拒绝
        let mut svc = mcp_service("sse");
        let err = store
            .upsert_mcp_service(svc.clone())
            .await
            .expect_err("保留字 id 应拒绝");
        assert!(format!("{:?}", err).contains("保留字"));

        // 含下划线的 id 拒绝
        svc = mcp_service("bad_id");
        let err = store
            .upsert_mcp_service(svc.clone())
            .await
            .expect_err("下划线 id 应拒绝");
        assert!(format!("{:?}", err).contains("下划线"));

        // 合法 id + 事件
        let mut rx = store.subscribe().await.expect("subscribe 应成功");
        svc = mcp_service("petstore");
        let is_new = store.upsert_mcp_service(svc).await.expect("upsert 应成功");
        assert!(is_new);
        let events = recv_events(&mut rx).await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::FullReload(_)))
        );
        store.delete_mcp_service("petstore").await.unwrap();
        let events = recv_events(&mut rx).await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::FullReload(_)))
        );
    }

    #[tokio::test]
    async fn test_mysql_mcp_service_inline_content_roundtrip() {
        let _guard = DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(store) = setup().await else { return };

        let inline_svc = McpServiceConfig {
            id: "inline-petstore".to_string(),
            enabled: true,
            description: Some("内联 OpenAPI 测试服务".to_string()),
            base_path: None,
            openapi: OpenapiConfig {
                source: OpenapiLocation::Inline {
                    content: "openapi: 3.0.0\ninfo:\n  title: Petstore\n  version: 1.0.0"
                        .to_string(),
                },
                include: vec![],
                exclude: vec![],
            },
            upstream: None,
        };

        store
            .upsert_mcp_service(inline_svc.clone())
            .await
            .expect("写入 Inline MCP 服务应成功");

        let loaded = store.load_config().await.expect("读取配置应成功");
        let found = loaded
            .mcp_services
            .iter()
            .find(|s| s.id == "inline-petstore")
            .expect("应能读到写入的 Inline MCP 服务");

        if let OpenapiLocation::Inline { content } = &found.openapi.source {
            assert_eq!(
                content,
                "openapi: 3.0.0\ninfo:\n  title: Petstore\n  version: 1.0.0"
            );
        } else {
            panic!("期望 OpenapiLocation::Inline 模式");
        }

        store.delete_mcp_service("inline-petstore").await.unwrap();
    }

    #[tokio::test]
    async fn test_mysql_modify_all_full_reload_and_abort() {
        let _guard = DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(store) = setup().await else { return };
        let mut rx = store.subscribe().await.expect("subscribe 应成功");

        // 修改 MCP 全局配置 -> 提交后广播 FullReload,全局版本 +1
        let version_before: i64 =
            sqlx::query_scalar("SELECT version FROM config_meta WHERE meta_key = 'global'")
                .fetch_one(&store.pool)
                .await
                .unwrap();
        store
            .modify_all(Box::new(|config| {
                config.mcp.path_prefix = "/custom-prefix".to_string();
                Ok(())
            }))
            .await
            .expect("modify_all 应成功");
        let events = recv_events(&mut rx).await;
        assert_eq!(events.len(), 1, "全量写应只产出一个 FullReload");
        assert!(
            matches!(&events[0], ConfigEvent::FullReload(cfg) if cfg.mcp.path_prefix == "/custom-prefix")
        );
        let version_after: i64 =
            sqlx::query_scalar("SELECT version FROM config_meta WHERE meta_key = 'global'")
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert_eq!(version_after, version_before + 1, "全量写应自增全局版本");

        // 闭包返回 Err -> 整体回滚:版本不变、配置不变
        let err = store
            .modify_all(Box::new(|config| {
                config.routes.push(route("ghost", "lb://ghost"));
                anyhow::bail!("业务冲突:模拟先检查后写入的失败");
            }))
            .await
            .expect_err("闭包 Err 应导致整体失败");
        assert!(format!("{:?}", err).contains("业务冲突"));
        let config = store.load_config().await.unwrap();
        assert!(config.routes.is_empty(), "闭包失败时不应落盘");
        let version_aborted: i64 =
            sqlx::query_scalar("SELECT version FROM config_meta WHERE meta_key = 'global'")
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert_eq!(version_aborted, version_after, "回滚时全局版本不应变化");
    }

    #[tokio::test]
    async fn test_mysql_modify_all_validates_before_persist() {
        let _guard = DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(store) = setup().await else { return };

        // 空 uri 过不了 validate -> 不落盘
        let err = store
            .upsert_route(RouteDefinition::new("bad", ""))
            .await
            .expect_err("空 uri 应校验失败");
        assert!(format!("{:?}", err).contains("uri"));
        let config = store.load_config().await.unwrap();
        assert!(config.routes.is_empty(), "校验失败时不应落盘");
    }

    #[tokio::test]
    async fn test_mysql_concurrent_upserts_no_lost_updates() {
        let _guard = DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(store) = setup().await else { return };
        let store = std::sync::Arc::new(store);

        // 20 个并发 upsert(不同 id):行锁 + config_meta 串行化保证无丢失更新
        let mut handles = Vec::new();
        for i in 0..20 {
            let s = store.clone();
            handles.push(tokio::spawn(async move {
                s.upsert_route(route(&format!("r{i}"), &format!("lb://svc-{i}")))
                    .await
                    .expect("并发 upsert 应成功");
            }));
        }
        for h in handles {
            h.await.unwrap();
        }

        let config = store.load_config().await.expect("load 应成功");
        assert_eq!(config.routes.len(), 20, "并发写入不应丢失更新");
    }

    #[tokio::test]
    async fn test_mysql_schema_missing_fails_fast() {
        let _guard = DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(url) = test_mysql_url() else { return };

        // 推导同实例的空库连接串(该库只建库、不执行初始化脚本)
        let empty_url = match url.rsplit_once('/') {
            Some((head, _)) => format!("{head}/galax_empty"),
            None => return,
        };
        let err = MysqlConfigStore::new(&empty_url)
            .await
            .expect_err("未初始化的库应 fail-fast");
        assert!(
            format!("{:?}", err).contains("docs/sql/mysql.sql"),
            "错误信息应提示执行初始化脚本,实际:{err:?}"
        );
    }
}
