//! 基于 `redis-rs`（1.8+）的异步 Redis 分布式后端（支持单机多连接分片与集群自动路由）。
//!
//! # 设计原理（Why）
//! - 复用 `redis-rs` 原生 `ConnectionManager`（自动重连、指数退避、有界流水线背压）与
//!   `ClusterConnection`（自动 `MOVED`/`ASK` 重定向与拓扑维护），依赖面精简且上游活跃；
//! - `from_config` 阶段仅构建纯配置对象，将连接句柄初始化延迟到控制面异步生命周期循环内，
//!   杜绝在无 Tokio Runtime 上下文中调用 `Runtime::locate()` 引发 panic；
//! - `NOSCRIPT` 后通过有界通道 + 按 SHA-1 防抖冷却交由生命周期循环执行集群主节点预热，无孤儿任务；
//! - 全部热路径命令统一包裹 `tokio::time::timeout` / `timeout_at`，防止半开 TCP 无限挂起。

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use dashmap::DashMap;
use log::{debug, info, warn};
use parking_lot::RwLock;
use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use redis::cluster::{ClusterClient, ClusterConfig};
use redis::cluster_async::ClusterConnection;
use redis::cluster_routing::{MultipleNodeRoutingInfo, RoutingInfo};
use redis::{AsyncCommands, Client, ErrorKind, RedisError as DriverError, ServerErrorKind, cmd};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use galax_model::RedisConfig;
use galax_plugin::{RedisError, RedisFuture, RedisRateLimitReply, RedisScript, RedisService};

mod config;

use config::{BuiltRedisClient, build_redis_client};

/// 集群脚本预热与定期探活单次超时上限。
const MAINTENANCE_TIMEOUT: Duration = Duration::from_secs(5);
/// 单机默认探活保活周期（用于主动发现半开连接并更新 `is_connected()` 状态）。
const STANDALONE_HEALTH_INTERVAL: Duration = Duration::from_secs(15);
/// 相同脚本 SHA-1 触发集群预热的最小冷却间隔，防重启洪峰重复广播 `SCRIPT LOAD`。
const WARM_COOLDOWN: Duration = Duration::from_secs(10);
/// 集群脚本异步预热有界队列容量（严禁无界通道，满队直接丢弃由下次回退兜底）。
const WARM_QUEUE_CAPACITY: usize = 16;

struct ScriptWarmRequest {
    sha1: String,
    source: String,
}

#[derive(Clone)]
enum RedisDriver {
    Standalone(Vec<ConnectionManager>),
    Cluster(ClusterConnection),
}

enum LazyBootstrap {
    Standalone {
        client: Client,
        manager_config: ConnectionManagerConfig,
        pool_size: usize,
    },
    Cluster {
        client: ClusterClient,
    },
}

/// 网关共享的分布式 Redis 后端实例（基于 `redis-rs` 实现 [`RedisService`]）。
pub struct RedisBackend {
    driver: RwLock<Option<RedisDriver>>,
    bootstrap: Option<LazyBootstrap>,
    rr_cursor: AtomicUsize,
    connected: AtomicBool,
    key_prefix: String,
    is_cluster: bool,
    fail_fast: bool,
    maintenance_interval: Duration,
    default_command_timeout: Duration,
    /// 不变量：键集合恒为插件内置固定 Lua 脚本 SHA-1（4 个），不会随流量无界增长。
    warm_cooldowns: DashMap<String, Instant>,
    warm_tx: mpsc::Sender<ScriptWarmRequest>,
}

impl RedisBackend {
    /// 根据启动配置初始化 Redis 后端实例与交由控制面纳管的后台维护任务工厂。
    ///
    /// - `config.enabled == false` 时返回 `Ok((None, None))`，零网络连接开销。
    ///
    /// # Errors
    /// 配置校验失败、节点 URL 非法或 TLS/mTLS 证书加载失败时返回错误。
    pub fn from_config(
        config: &RedisConfig,
    ) -> Result<(
        Option<Arc<Self>>,
        Option<crate::control::ManagedBackgroundTask>,
    )> {
        if !config.enabled {
            return Ok((None, None));
        }
        config
            .validate()
            .map_err(|msg| anyhow::anyhow!("Redis 配置校验失败: {msg}"))?;

        let built = build_redis_client(config)?;
        let (bootstrap, is_cluster, default_command_timeout, maintenance_interval, pool_size) =
            match built {
                BuiltRedisClient::Standalone {
                    client,
                    manager_config,
                    pool_size,
                    command_timeout,
                } => (
                    LazyBootstrap::Standalone {
                        client,
                        manager_config,
                        pool_size,
                    },
                    false,
                    command_timeout,
                    STANDALONE_HEALTH_INTERVAL,
                    pool_size,
                ),
                BuiltRedisClient::Cluster {
                    client,
                    command_timeout,
                    health_probe_interval,
                } => (
                    LazyBootstrap::Cluster { client },
                    true,
                    command_timeout,
                    health_probe_interval.unwrap_or(STANDALONE_HEALTH_INTERVAL),
                    1,
                ),
            };

        let (warm_tx, warm_rx) = mpsc::channel(WARM_QUEUE_CAPACITY);
        let backend = Arc::new(Self {
            driver: RwLock::new(None),
            bootstrap: Some(bootstrap),
            rr_cursor: AtomicUsize::new(0),
            connected: AtomicBool::new(false),
            key_prefix: config.key_prefix.clone(),
            is_cluster,
            fail_fast: config.pool.fail_fast,
            maintenance_interval,
            default_command_timeout,
            warm_cooldowns: DashMap::new(),
            warm_tx,
        });

        let mode_label = if is_cluster { "cluster" } else { "standalone" };
        info!(
            "已初始化 Redis 客户端 (redis-rs) [mode={}, pool_size={}, fail_fast={}, key_prefix={}]",
            mode_label, pool_size, config.pool.fail_fast, config.key_prefix
        );

        let bg_backend = Arc::clone(&backend);
        let task: crate::control::ManagedBackgroundTask =
            Box::new(move |shutdown| Box::pin(bg_backend.run_lifecycle_loop(warm_rx, shutdown)));
        Ok((Some(backend), Some(task)))
    }

    /// 返回当前 Redis 后端是否要求启动期强失败（供控制面决定任务重要性）。
    pub fn fail_fast(&self) -> bool {
        self.fail_fast
    }

    fn prefixed_key(&self, key: &str) -> String {
        let mut out = String::with_capacity(self.key_prefix.len().saturating_add(key.len()));
        out.push_str(&self.key_prefix);
        out.push_str(key);
        out
    }

    fn effective_timeout(&self, timeout: Duration) -> Duration {
        if timeout.is_zero() {
            self.default_command_timeout
        } else {
            timeout
        }
    }

    fn init_driver_lazy(&self) -> Result<RedisDriver, String> {
        let Some(ref bootstrap) = self.bootstrap else {
            return Err("Redis 启动引导配置缺失".to_string());
        };
        match bootstrap {
            LazyBootstrap::Standalone {
                client,
                manager_config,
                pool_size,
            } => {
                let mut conns = Vec::with_capacity(*pool_size);
                for _ in 0..(*pool_size).max(1) {
                    let mgr = ConnectionManager::new_lazy_with_config(
                        client.clone(),
                        manager_config.clone(),
                    )
                    .map_err(|err| format!("创建 Redis ConnectionManager 失败: {err}"))?;
                    conns.push(mgr);
                }
                Ok(RedisDriver::Standalone(conns))
            }
            LazyBootstrap::Cluster { client } => {
                let cluster_cfg = ClusterConfig::new();
                let conn = client.get_pending_async_connection_with_config(cluster_cfg);
                Ok(RedisDriver::Cluster(conn))
            }
        }
    }

    fn pick_conn(&self) -> Result<SelectedConn, RedisError> {
        let guard = self.driver.read();
        let Some(driver) = guard.as_ref() else {
            return Err(RedisError::Unavailable {
                reason: "Redis 连接尚未完成初始化".to_string(),
            });
        };
        Ok(match driver {
            RedisDriver::Standalone(conns) => {
                let idx = self.rr_cursor.fetch_add(1, Ordering::Relaxed) % conns.len();
                SelectedConn::Standalone(conns[idx].clone())
            }
            RedisDriver::Cluster(conn) => SelectedConn::Cluster(conn.clone()),
        })
    }

    fn mark_result<T>(&self, res: &Result<T, DriverError>) {
        match res {
            Ok(_) => self.connected.store(true, Ordering::Release),
            Err(err) if is_disconnect_error(err) => {
                self.connected.store(false, Ordering::Release);
            }
            Err(_) => {}
        }
    }

    /// 在 `NOSCRIPT` 后尝试防抖投递集群主节点脚本预热请求（非阻塞，满队丢弃）。
    fn enqueue_script_warm(&self, sha1: &str, source: &str) {
        if !self.is_cluster {
            return;
        }
        let now = Instant::now();
        if let Some(last) = self.warm_cooldowns.get(sha1)
            && now.duration_since(*last) < WARM_COOLDOWN
        {
            return;
        }
        self.warm_cooldowns.insert(sha1.to_string(), now);
        let req = ScriptWarmRequest {
            sha1: sha1.to_string(),
            source: source.to_string(),
        };
        if self.warm_tx.try_send(req).is_err() {
            debug!("Redis 集群脚本预热队列已满或已关闭，跳过本次异步预热");
        }
    }

    /// 控制面纳管的后台生命周期循环：构建懒连接、首连探活、消费预热、周期保活与优雅退场。
    async fn run_lifecycle_loop(
        self: Arc<Self>,
        mut warm_rx: mpsc::Receiver<ScriptWarmRequest>,
        shutdown: CancellationToken,
    ) {
        let driver = match self.init_driver_lazy() {
            Ok(d) => d,
            Err(err) => {
                log::error!("初始化 Redis 运行时连接句柄失败: {err}");
                return;
            }
        };
        *self.driver.write() = Some(driver);

        if let Err(err) = self.probe_connectivity().await {
            self.connected.store(false, Ordering::Release);
            if self.fail_fast {
                log::error!(
                    "Redis 首次连接探活失败且 fail_fast=true，终止维护任务以触发故障门禁: {err}"
                );
                return;
            }
            warn!("Redis 首次连接探活失败，将以自动重连模式继续运行: {err}");
        } else {
            self.connected.store(true, Ordering::Release);
            info!(
                "Redis 连接已就绪 (redis-rs) [is_cluster={}]",
                self.is_cluster
            );
        }

        let mut ticker = tokio::time::interval(self.maintenance_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                Some(req) = warm_rx.recv() => {
                    self.execute_script_warm(req).await;
                }
                _ = ticker.tick() => {
                    if let Err(err) = self.probe_connectivity().await {
                        debug!("Redis 周期探活失败: {err}");
                    }
                }
            }
        }
        info!("Redis 后端维护任务已优雅退出");
    }

    async fn probe_connectivity(&self) -> Result<(), RedisError> {
        let mut conn = self.pick_conn()?;
        let op = if self.is_cluster {
            "CLUSTER_SLOTS"
        } else {
            "PING"
        };
        let res: Result<redis::Value, DriverError> =
            tokio::time::timeout(MAINTENANCE_TIMEOUT, conn.ping_or_slots())
                .await
                .map_err(|_| {
                    self.connected.store(false, Ordering::Release);
                    RedisError::Timeout {
                        op,
                        timeout_ms: MAINTENANCE_TIMEOUT.as_millis() as u64,
                    }
                })?;
        self.mark_result(&res);
        res.map(|_| ()).map_err(|err| RedisError::Command {
            op,
            reason: err.to_string(),
        })
    }

    async fn execute_script_warm(&self, req: ScriptWarmRequest) {
        let Ok(SelectedConn::Cluster(mut conn)) = self.pick_conn() else {
            return;
        };
        let mut load_cmd = cmd("SCRIPT");
        load_cmd.arg("LOAD").arg(req.source.as_str());
        let routing = RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, None));
        match tokio::time::timeout(MAINTENANCE_TIMEOUT, conn.route_command(load_cmd, routing)).await
        {
            Ok(Ok(_)) => debug!("Redis 集群全部主节点已预热限流脚本 [sha1={}]", req.sha1),
            Ok(Err(err)) => debug!("Redis 集群预热限流脚本失败 [sha1={}]: {err}", req.sha1),
            Err(_) => debug!("Redis 集群预热限流脚本超时 [sha1={}]", req.sha1),
        }
    }

    async fn eval_with_noscript_fallback(
        &self,
        script: RedisScript<'_>,
        full_key: &str,
        args: &[i64],
        timeout: Duration,
        deadline: tokio::time::Instant,
    ) -> Result<Vec<i64>, RedisError> {
        let mut conn = self.pick_conn()?;
        let mut evalsha_cmd = cmd("EVALSHA");
        evalsha_cmd.arg(script.sha1).arg(1u8).arg(full_key);
        for &arg in args {
            evalsha_cmd.arg(arg);
        }
        let first = tokio::time::timeout_at(deadline, conn.query::<Vec<i64>>(&evalsha_cmd))
            .await
            .map_err(|_| RedisError::Timeout {
                op: "EVALSHA",
                timeout_ms: timeout.as_millis() as u64,
            })?;
        self.mark_result(&first);

        match first {
            Ok(values) => Ok(values),
            Err(err) if is_noscript_error(&err) => {
                let mut eval_cmd = cmd("EVAL");
                eval_cmd.arg(script.source).arg(1u8).arg(full_key);
                for &arg in args {
                    eval_cmd.arg(arg);
                }
                let evaluated =
                    tokio::time::timeout_at(deadline, conn.query::<Vec<i64>>(&eval_cmd))
                        .await
                        .map_err(|_| RedisError::Timeout {
                            op: "EVAL",
                            timeout_ms: timeout.as_millis() as u64,
                        })?;
                self.mark_result(&evaluated);
                let values = evaluated.map_err(|eval_err| RedisError::Command {
                    op: "EVAL",
                    reason: eval_err.to_string(),
                })?;
                self.enqueue_script_warm(script.sha1, script.source);
                Ok(values)
            }
            Err(err) => Err(RedisError::Command {
                op: "EVALSHA",
                reason: err.to_string(),
            }),
        }
    }

    async fn run_with_timeout<T, F>(
        &self,
        op: &'static str,
        timeout: Duration,
        fut: F,
    ) -> Result<T, RedisError>
    where
        F: Future<Output = Result<T, DriverError>>,
    {
        let res = tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| RedisError::Timeout {
                op,
                timeout_ms: timeout.as_millis() as u64,
            })?;
        self.mark_result(&res);
        res.map_err(|err| RedisError::Command {
            op,
            reason: err.to_string(),
        })
    }
}

enum SelectedConn {
    Standalone(ConnectionManager),
    Cluster(ClusterConnection),
}

impl SelectedConn {
    async fn query<T: redis::FromRedisValue>(
        &mut self,
        command: &redis::Cmd,
    ) -> Result<T, DriverError> {
        match self {
            Self::Standalone(conn) => command.query_async(conn).await,
            Self::Cluster(conn) => command.query_async(conn).await,
        }
    }

    async fn ping_or_slots(&mut self) -> Result<redis::Value, DriverError> {
        match self {
            Self::Standalone(conn) => cmd("PING").query_async(conn).await,
            Self::Cluster(conn) => cmd("CLUSTER").arg("SLOTS").query_async(conn).await,
        }
    }
}

impl RedisService for RedisBackend {
    fn key_prefix(&self) -> &str {
        &self.key_prefix
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    fn get<'a>(&'a self, key: &'a str, timeout: Duration) -> RedisFuture<'a, Option<String>> {
        let full_key = self.prefixed_key(key);
        let timeout = self.effective_timeout(timeout);
        Box::pin(async move {
            let mut conn = self.pick_conn()?;
            match &mut conn {
                SelectedConn::Standalone(c) => {
                    self.run_with_timeout("GET", timeout, c.get::<_, Option<String>>(full_key))
                        .await
                }
                SelectedConn::Cluster(c) => {
                    self.run_with_timeout("GET", timeout, c.get::<_, Option<String>>(full_key))
                        .await
                }
            }
        })
    }

    fn set_ex<'a>(
        &'a self,
        key: &'a str,
        value: &'a str,
        ttl: Duration,
        timeout: Duration,
    ) -> RedisFuture<'a, ()> {
        let full_key = self.prefixed_key(key);
        let value = value.to_string();
        let timeout = self.effective_timeout(timeout);
        let ttl_secs = ttl.as_secs().max(1);
        Box::pin(async move {
            let mut conn = self.pick_conn()?;
            match &mut conn {
                SelectedConn::Standalone(c) => {
                    self.run_with_timeout(
                        "SET_EX",
                        timeout,
                        c.set_ex::<_, _, ()>(full_key, value, ttl_secs),
                    )
                    .await
                }
                SelectedConn::Cluster(c) => {
                    self.run_with_timeout(
                        "SET_EX",
                        timeout,
                        c.set_ex::<_, _, ()>(full_key, value, ttl_secs),
                    )
                    .await
                }
            }
        })
    }

    fn del<'a>(&'a self, key: &'a str, timeout: Duration) -> RedisFuture<'a, bool> {
        let full_key = self.prefixed_key(key);
        let timeout = self.effective_timeout(timeout);
        Box::pin(async move {
            let mut conn = self.pick_conn()?;
            let deleted: i64 = match &mut conn {
                SelectedConn::Standalone(c) => {
                    self.run_with_timeout("DEL", timeout, c.del(full_key))
                        .await?
                }
                SelectedConn::Cluster(c) => {
                    self.run_with_timeout("DEL", timeout, c.del(full_key))
                        .await?
                }
            };
            Ok(deleted > 0)
        })
    }

    fn eval_rate_limit<'a>(
        &'a self,
        script: RedisScript<'a>,
        key: &'a str,
        args: &'a [i64],
        timeout: Duration,
    ) -> RedisFuture<'a, RedisRateLimitReply> {
        let full_key = self.prefixed_key(key);
        let timeout = self.effective_timeout(timeout);
        let deadline = tokio::time::Instant::now() + timeout;
        Box::pin(async move {
            let raw = self
                .eval_with_noscript_fallback(script, &full_key, args, timeout, deadline)
                .await?;
            if raw.len() < 3 {
                return Err(RedisError::Command {
                    op: "EVALSHA",
                    reason: format!("限流 Lua 脚本返回元素数量不足: {}", raw.len()),
                });
            }
            Ok(RedisRateLimitReply::from_lua_triple(raw[0], raw[1], raw[2]))
        })
    }

    fn eval_i64_script<'a>(
        &'a self,
        script: RedisScript<'a>,
        key: &'a str,
        args: &'a [i64],
        timeout: Duration,
    ) -> RedisFuture<'a, Vec<i64>> {
        let full_key = self.prefixed_key(key);
        let timeout = self.effective_timeout(timeout);
        let deadline = tokio::time::Instant::now() + timeout;
        Box::pin(async move {
            self.eval_with_noscript_fallback(script, &full_key, args, timeout, deadline)
                .await
        })
    }
}

fn is_noscript_error(err: &DriverError) -> bool {
    err.kind() == ErrorKind::Server(ServerErrorKind::NoScript)
}

fn is_disconnect_error(err: &DriverError) -> bool {
    err.is_connection_dropped() || err.is_io_error() || err.is_timeout()
}
