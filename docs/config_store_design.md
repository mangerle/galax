# ConfigStore 配置仓库重构设计

> 状态：草案 v8（validate 下沉 galax-common、代码示例修正、MySQL 事务/校验补齐、MCP 全局配置说明）
> 日期：2026-07-20
> 关联模块：galax-common、galax-config、galax-console、galax（数据面）

---

## 1. 现状与问题

### 1.1 当前架构

ConfigSource trait (galax-common/src/source.rs)：
- load_config()  -> 全量拉取 DynamicConfig
- watch()        -> 全量推送 watch::Receiver<DynamicConfig>
- save_config()  -> 全量覆盖写回

实现：
- FileConfigSource：单文件 YAML，notify 监听 + 300ms 防抖，整份读写。
- NacosConfigSource：整份 data_id 推拉。
- Console handlers：每个写操作都是 load_config -> 修改一条 -> save_config（全量 read-modify-write）。
- 数据面 ConfigSourceService：收到 watch 推送后调用 gateway.apply_dynamic(整份配置) 全量重建。

### 1.2 核心问题

| # | 问题 | 影响 |
|---|------|------|
| 1 | 读写粒度为整份文档 | 改一条路由要序列化/反序列化全部配置 |
| 2 | 并发写无保护 | 两个 Console 请求同时 load->modify->save，后写覆盖先写（丢失更新） |
| 3 | 变更通知无差异 | 数据面收到全量配置后需自行 diff 才知道哪条变了 |
| 4 | 扩展性不足 | 新增数据库后端（MySQL/Redis）时，整份文档接口无法发挥行级 CRUD 优势 |
| 5 | 配置模型无版本 | 新增字段靠 serde(default) 兜底，无迁移机制 |

---

## 2. 设计目标

1. 单条 CRUD：Console 及未来控制面可以按实体粒度增删改查，无需全量读写。
2. 并发安全：写操作串行化（File 后端用 Mutex，DB 后端用行锁/事务）。
3. 细粒度事件：数据面订阅 ConfigEvent，可按需增量重建。
4. 单一 trait：用一个 ConfigStore 替代现有 ConfigSource，不保留两个 trait。
5. 单一通知通道：只保留 subscribe()，去掉 watch()，消除语义重复。
6. 后端无关：File / Nacos / 未来的 MySQL/etcd 均实现同一 trait。

---

## 3. 核心设计：单 trait + 单通知通道

### 3.1 设计决策

1. 不保留 ConfigSource + ConfigStore 两个 trait，直接演进为唯一的 ConfigStore。
2. 不保留 watch() + subscribe() 两个通知方法，只保留 subscribe()。

去掉 watch() 的理由：
- subscribe() 是 watch() 的严格超集：FullReload(DynamicConfig) 事件等价于 watch() 的全量推送。
- 保留两个通知方法意味着后端要维护两条通道、两份推送逻辑，无实际收益。
- 数据面第一阶段收到任何事件后 load_config + 全量重建，行为与原 watch() 完全一致。
- 第二阶段做增量重建时，按事件类型分发即可，接口不用改。

### 3.2 ConfigEvent（细粒度变更事件）

位置：galax-common/src/store.rs（替代原 source.rs）

```rust
#[derive(Debug, Clone)]
pub enum ConfigEvent {
    /// 路由新增（id 之前不存在）
    RouteCreated(RouteDefinition),
    /// 路由更新（id 已存在，内容变更）
    RouteUpdated(RouteDefinition),
    /// 路由删除（携带被删路由 id）
    RouteDeleted(String),

    /// 全局插件新增或更新
    GlobalPluginUpserted(PluginDefinition),
    /// 全局插件删除
    GlobalPluginDeleted(String),

    /// 服务配置新增或更新
    ServiceUpserted(String, ServiceConfig),
    /// 服务配置删除
    ServiceDeleted(String),

    /// 证书新增或更新
    CertificateUpserted(CertificateConfig),
    /// 证书删除
    CertificateDeleted(String),

    /// 域名新增或更新
    DomainUpserted(DomainConfig),
    /// 域名删除
    DomainDeleted(String),

    /// MCP 服务新增或更新
    McpServiceUpserted(McpServiceConfig),
    /// MCP 服务删除
    McpServiceDeleted(String),

    /// 全量重载兜底（首次启动、diff 失败、MCP 全局配置变更等）
    FullReload(DynamicConfig),
}
```

### 3.3 ConfigStore trait（唯一 trait，唯一通知通道）

位置：galax-common/src/store.rs

```rust
use tokio::sync::broadcast;

#[async_trait]
pub trait ConfigStore: Send + Sync {
    // ==================== 全量读写 ====================

    /// 拉取最新的完整动态配置内容。
    async fn load_config(&self) -> Result<DynamicConfig>;

    /// 【内部方法】将更新后的完整动态配置持久化写回到配置源。
    /// 仅供 CRUD 默认实现内部调用，Console / 数据面禁止直接使用。
    /// 外部写操作一律通过 CRUD 方法进行。
    /// 实现方必须在写入前调用 config.validate() 做语义校验。
    async fn save_config(&self, config: &DynamicConfig) -> Result<()> {
        anyhow::bail!("当前配置源不支持写入操作")
    }

    // ==================== 变更通知（唯一通道） ====================

    /// 订阅配置变更事件流。
    ///
    /// 使用 broadcast 通道，保证每条事件都被所有消费方收到，不会因慢消费而丢失。
    /// 消费方落后过多时会收到 RecvError::Lagged(n)，此时应 load_config 全量恢复。
    ///
    /// 数据面第一阶段：收到任何事件 -> load_config -> apply_dynamic（全量重建）。
    /// 数据面第二阶段：按事件类型分发，增量重建。
    ///
    /// 必填方法，每个后端必须实现。本方法不推送当前状态，
    /// 消费方必须先调 load_config() 获取初始配置，再调 subscribe() 监听后续变更。
    ///
    /// File 后端：内部 watcher 线程 diff 新旧配置，产出精确事件。
    /// Nacos 后端：收到 Nacos 推送后 diff 新旧配置，产出精确事件。
    /// DB 后端：CRUD 写入时即时推送事件。
    async fn subscribe(&self) -> Result<broadcast::Receiver<Vec<ConfigEvent>>>;

    // ==================== 路由 CRUD ====================

    /// 新增或更新一条路由（按 route.id 去重）。
    /// 返回 Ok(true) 表示新增，Ok(false) 表示更新。
    async fn upsert_route(&self, route: RouteDefinition) -> Result<bool> {
        let mut config = self.load_config().await?;
        let is_new = if let Some(existing) = config.routes.iter_mut().find(|r| r.id == route.id) {
            *existing = route;
            false
        } else {
            config.routes.push(route);
            true
        };
        config.validate()?;
        self.save_config(&config).await?;
        Ok(is_new)
    }

    /// 删除指定 id 的路由。不存在时静默成功。
    async fn delete_route(&self, id: &str) -> Result<()> {
        let mut config = self.load_config().await?;
        config.routes.retain(|r| r.id != id);
        config.validate()?;
        self.save_config(&config).await
    }

    // ==================== 全局插件 CRUD ====================

    /// 返回 Ok(true) 表示新增，Ok(false) 表示更新。
    async fn upsert_global_plugin(&self, plugin: PluginDefinition) -> Result<bool> {
        let mut config = self.load_config().await?;
        let is_new = if let Some(existing) = config.global_plugins.iter_mut().find(|p| p.name == plugin.name) {
            *existing = plugin;
            false
        } else {
            config.global_plugins.push(plugin);
            true
        };
        config.validate()?;
        self.save_config(&config).await?;
        Ok(is_new)
    }

    async fn delete_global_plugin(&self, name: &str) -> Result<()> {
        let mut config = self.load_config().await?;
        config.global_plugins.retain(|p| p.name != name);
        config.validate()?;
        self.save_config(&config).await
    }

    // ==================== 服务配置 CRUD ====================

    /// 返回 Ok(true) 表示新增，Ok(false) 表示更新。
    async fn upsert_service(&self, name: String, service: ServiceConfig) -> Result<bool> {
        let mut config = self.load_config().await?;
        let is_new = !config.services.contains_key(&name);
        config.services.insert(name, service);
        config.validate()?;
        self.save_config(&config).await?;
        Ok(is_new)
    }

    async fn delete_service(&self, name: &str) -> Result<()> {
        let mut config = self.load_config().await?;
        config.services.remove(name);
        config.validate()?;
        self.save_config(&config).await
    }

    // ==================== 证书 CRUD ====================

    /// 返回 Ok(true) 表示新增，Ok(false) 表示更新。
    async fn upsert_certificate(&self, cert: CertificateConfig) -> Result<bool> {
        let mut config = self.load_config().await?;
        let is_new = if let Some(existing) = config.certificates.iter_mut().find(|c| c.id == cert.id) {
            *existing = cert;
            false
        } else {
            config.certificates.push(cert);
            true
        };
        config.validate()?;
        self.save_config(&config).await?;
        Ok(is_new)
    }

    async fn delete_certificate(&self, id: &str) -> Result<()> {
        let mut config = self.load_config().await?;
        config.certificates.retain(|c| c.id != id);
        config.validate()?;
        self.save_config(&config).await
    }

    // ==================== 域名 CRUD ====================

    /// 返回 Ok(true) 表示新增，Ok(false) 表示更新。
    async fn upsert_domain(&self, domain: DomainConfig) -> Result<bool> {
        let mut config = self.load_config().await?;
        let is_new = if let Some(existing) = config.domains.iter_mut().find(|d| d.host == domain.host) {
            *existing = domain;
            false
        } else {
            config.domains.push(domain);
            true
        };
        config.validate()?;
        self.save_config(&config).await?;
        Ok(is_new)
    }

    async fn delete_domain(&self, host: &str) -> Result<()> {
        let mut config = self.load_config().await?;
        config.domains.retain(|d| d.host != host);
        config.validate()?;
        self.save_config(&config).await
    }

    // ==================== MCP 服务 CRUD ====================

    /// 返回 Ok(true) 表示新增，Ok(false) 表示更新。
    async fn upsert_mcp_service(&self, service: McpServiceConfig) -> Result<bool> {
        let mut config = self.load_config().await?;
        let is_new = if let Some(existing) = config.mcp_services.iter_mut().find(|s| s.id == service.id) {
            *existing = service;
            false
        } else {
            config.mcp_services.push(service);
            true
        };
        config.validate()?;
        self.save_config(&config).await?;
        Ok(is_new)
    }

    async fn delete_mcp_service(&self, id: &str) -> Result<()> {
        let mut config = self.load_config().await?;
        config.mcp_services.retain(|s| s.id != id);
        config.validate()?;
        self.save_config(&config).await
    }
}
```

设计要点：
- 唯一 trait，不再有 ConfigSource。
- 唯一通知通道 subscribe()，不再有 watch()。
- 全量接口只保留 load_config / save_config（读/写）。
- 所有 CRUD 方法提供默认实现（load -> modify -> validate -> save）。注意：默认实现的 load 与 save 之间无锁保护，仅适用于无并发写场景；File / Nacos 后端必须覆盖全部 CRUD 方法，通过 locked_modify 全程持锁保证 read-modify-write 原子性。
- validate() 须下沉为 galax-common 中 DynamicConfig 的 inherent method（原在 galax-config 的 DynamicConfigExt trait 中），否则 trait 默认实现跨 crate 不可达、编译不过。
- subscribe() 使用 broadcast 通道，事件不丢失。必填方法，不推送当前状态。
- upsert_route 返回 bool 区分新增/更新。
- save_config 约定实现方必须 validate()。

---

### 3.4 trait 接口一览


```
ConfigStore: Send + Sync
├── load_config()          // 全量读
├── save_config()          // 【内部】全量写（必须 validate，外部禁止直接调用）
├── subscribe()            // 唯一通知通道（broadcast<Vec<ConfigEvent>>，必填）
├── upsert_route()         // 路由 CRUD（返回 is_new）
├── delete_route()
├── upsert_global_plugin() // 全局插件 CRUD（返回 is_new）
├── delete_global_plugin()
├── upsert_service()       // 服务配置 CRUD（返回 is_new）
├── delete_service()
├── upsert_certificate()   // 证书 CRUD（返回 is_new）
├── delete_certificate()
├── upsert_domain()        // 域名 CRUD（返回 is_new）
├── delete_domain()
├── upsert_mcp_service()   // MCP 服务 CRUD（返回 is_new）
└── delete_mcp_service()
```

> **MCP 全局配置说明**：当前 trait 未提供 MCP 全局配置（`McpGlobalConfig`：path_prefix / sse_endpoint_mode / response_buffer_limit）和 MCP 全局插件（`mcp.plugins`）的 CRUD 方法。Console 目前也无此 API，该配置仅通过 YAML 文件设置。MySQL 已预留 `mcp_global` 和 `mcp_global_plugins` 表，待未来 Console 需要时再增加对应 CRUD 方法（P8 阶段）。

---

## 4. File 后端实现

### 4.1 结构变更

```rust
pub struct FileConfigStore {
    path: PathBuf,
    /// 写操作互斥锁，保证 read-modify-write 原子性
    write_lock: Mutex<()>,
    /// 事件广播通道（subscribe 复用，只初始化一次）
    event_tx: broadcast::Sender<Vec<ConfigEvent>>,
}
```

注：结构体从 FileConfigSource 重命名为 FileConfigStore。
去掉了 watch_tx: OnceLock 字段——不再需要 watch 通道。

### 4.2 核心辅助方法

```rust
impl FileConfigStore {
    /// 在写锁保护下执行 read-modify-write 原子操作（内部辅助方法）。
    /// 锁横跨整个 load -> modify -> validate -> write 周期，杜绝并发丢失更新。
    /// 所有 CRUD 覆盖方法均通过此方法串行化。
    async fn locked_modify<F>(&self, modify: F) -> Result<()>
    where
        F: FnOnce(&mut DynamicConfig),
    {
        let _guard = self.write_lock.lock().await;
        let mut config = Self::load_from_path(&self.path)?;
        modify(&mut config);
        config.validate().context("修改后配置语义校验失败")?;
        let content = serde_yaml::to_string(&config)?;
        std::fs::write(&self.path, content)?;
        Ok(())
    }
}
```

### 4.3 ConfigStore 实现

```rust
#[async_trait]
impl ConfigStore for FileConfigStore {
    async fn load_config(&self) -> Result<DynamicConfig> {
        Self::load_from_path(&self.path)
    }

    async fn save_config(&self, config: &DynamicConfig) -> Result<()> {
        let _guard = self.write_lock.lock().await;
        config.validate().context("保存配置前进行语义校验失败")?;
        let content = serde_yaml::to_string(config)?;
        std::fs::write(&self.path, content)?;
        Ok(())
    }

    async fn subscribe(&self) -> Result<broadcast::Receiver<Vec<ConfigEvent>>> {
        Ok(self.event_tx.subscribe())
    }

    // CRUD 方法全部覆盖，通过 locked_modify 保证锁横跨整个 read-modify-write 周期。
    // 不使用 trait 默认实现（默认实现的 load 和 save 之间无锁，并发会丢失更新）。

    async fn upsert_route(&self, route: RouteDefinition) -> Result<bool> {
        let mut is_new = false;
        self.locked_modify(|config| {
            if let Some(existing) = config.routes.iter_mut().find(|r| r.id == route.id) {
                *existing = route;
            } else {
                config.routes.push(route);
                is_new = true;
            }
        }).await?;
        Ok(is_new)
    }

    async fn delete_route(&self, id: &str) -> Result<()> {
        self.locked_modify(|config| {
            config.routes.retain(|r| r.id != id);
        }).await
    }

    // upsert_global_plugin / delete_global_plugin / upsert_service / delete_service
    // upsert_certificate / delete_certificate / upsert_domain / delete_domain
    // upsert_mcp_service / delete_mcp_service 同理，均通过 locked_modify 串行化。
}
```

### 4.4 文件监听与事件推送（内部实现）

文件监听线程在 FileConfigStore 构造时启动一次（不在 subscribe 里创建），
负责监听文件变更、diff 新旧配置、向 event_tx 广播事件：

```rust
impl FileConfigStore {
    /// 启动文件监听（构造时调用一次）
    fn spawn_watcher(path: PathBuf, event_tx: broadcast::Sender<Vec<ConfigEvent>>) {
        std::thread::Builder::new()
            .name("galax-cfg-watcher".into())
            .spawn(move || {
                // notify + 300ms 防抖（保持原有逻辑）
                let mut prev: DynamicConfig = Self::load_from_path(&path).unwrap_or_default();

                loop {
                    // 等待文件变更事件（debounce 后）...
                    let new = match Self::load_from_path(&path) {
                        Ok(c) => c,
                        Err(e) => { log::error!("热重载失败: {:?}", e); continue; }
                    };
                    let events = diff_configs(&prev, &new);
                    prev = new;
                    if !events.is_empty() {
                        let _ = event_tx.send(events);
                    }
                }
            })
            .expect("启动配置文件监听线程失败");
    }
}
```

### 4.5 diff_configs 逻辑

逐实体类型对比（按 key 匹配）：

| 实体 | Key | 相等判断 |
|------|-----|----------|
| Route | id | 手动比较各字段（未 derive PartialEq） |
| PluginDefinition | name | 已 derive PartialEq |
| ServiceConfig | BTreeMap key | serde_json 序列化比较 |
| CertificateConfig | id | 已 derive PartialEq |
| DomainConfig | host | 已 derive PartialEq |
| McpServiceConfig | id | 已 derive PartialEq |

Route 事件区分新增/更新：
- 新配置中有、旧配置中无 -> RouteCreated
- 新旧都有但内容不同 -> RouteUpdated
- 旧配置中有、新配置中无 -> RouteDeleted

退化规则：mcp 全局配置（McpGlobalConfig）变更时，清空细粒度事件，退化为 FullReload。

事件延迟语义：
- CRUD 方法返回 Ok 后，数据面不会立即收到事件。
- 事件由 watcher 线程在 debounce 周期（300ms）结束后 diff 并广播。
- 300ms 内的多次写入会合并为一次事件批次（只 diff 最终状态）。
- 这是最终一致模型，非强一致。Console 写入成功不代表数据面已生效。

---

## 5. 数据面消费

### 5.1 第一阶段（全量重建，行为等价于原 watch）

```rust
// ConfigStoreService::start_service
let mut rx = store.subscribe().await?;

// 初始加载
let initial = store.load_config().await?;
gateway.apply_dynamic(initial).await;

// 持续消费变更
loop {
    tokio::select! {
        result = rx.recv() => {
            match result {
                Ok(_events) => {
                    // 第一阶段：不关心具体哪条变了，统一全量重建
                    match store.load_config().await {
                        Ok(config) => gateway.apply_dynamic(config).await,
                        Err(e) => log::error!("加载配置失败，保留旧配置继续服务: {:?}", e),
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    log::warn!("配置事件落后 {} 批，全量恢复", n);
                    let config = store.load_config().await?;
                    gateway.apply_dynamic(config).await;
                }
                Err(_) => break, // 通道关闭
            }
        }
        _ = shutdown.changed() => {
            log::info!("配置监听服务收到停机信号，退出");
            break;
        }
    }
}
```

### 5.2 第二阶段（增量重建，可选）

```rust
Ok(events) => {
    for event in &events {
        match event {
            ConfigEvent::RouteCreated(r)  => gateway.insert_route(r),
            ConfigEvent::RouteUpdated(r)  => gateway.replace_route(r),
            ConfigEvent::RouteDeleted(id) => gateway.remove_route(id),
            ConfigEvent::FullReload(cfg)  => gateway.apply_dynamic(cfg.clone()),
            _ => { /* 服务/插件/MCP 等同理 */ }
        }
    }
}
```

---

## 6. Console 迁移

### 6.1 AppState 变更

```rust
pub struct AppState {
    pub config_store: Arc<dyn ConfigStore>,
    pub gateway: Arc<Gateway>,
    pub sessions: Arc<RwLock<HashMap<String, Session>>>,
    pub system_info: SystemInfo,
}
```

### 6.2 Handler 迁移示例

Before（全量 read-modify-write，有 TOCTOU 竞态）：

```rust
pub async fn create_route(State(state): State<Arc<AppState>>, Json(payload): Json<...>) {
    let mut config = load_config_or_err!(state);
    config.routes.push(new_route);
    save_config_or_err!(state, &config);
}
```

After（单条 CRUD）：

```rust
// create 和 update 统一走 upsert_route，前端通过 HTTP 方法区分语义：
// POST /routes -> create（前端保证不重复提交）
// PUT /routes/:id -> update
pub async fn create_or_update_route(State(state): State<Arc<AppState>>, Json(payload): Json<...>) {
    state.config_store.upsert_route(new_route).await?;
}

// 如果业务上必须拒绝重复创建（严格 create 语义），前置检查：
pub async fn create_route_strict(State(state): State<Arc<AppState>>, Json(payload): Json<...>) {
    let config = state.config_store.load_config().await?;
    if config.routes.iter().any(|r| r.id == payload.id) {
        return bad_request("路由 ID 已存在");
    }
    state.config_store.upsert_route(new_route).await?;
}
// 注：严格模式有极小概率竞态（两个请求同时通过检查），
// 但 Console 为低频人工操作，实际不会发生。
// 若需严格原子，File 后端可覆盖 create_route 在锁内判断。
```

### 6.3 迁移清单

| Handler | 旧模式 | 新模式 |
|---------|--------|--------|
| create_route / update_route | load + push/replace + save | upsert_route()（返回 is_new） |
| delete_route | load + retain + save | delete_route(id) |
| update_route_plugin | load + 嵌套修改 + save | upsert_route(整条路由) |
| update_service_config | load + insert + save | upsert_service(name, cfg) |
| update_global_plugin | load + replace + save | upsert_global_plugin(plugin) |
| create_domain / delete_domain | load + push/retain + save | upsert_domain() / delete_domain() |
| create/delete_tls_certificate | 同上 | upsert_certificate() / delete_certificate() |
| create/update/delete_mcp_service | 同上 | upsert_mcp_service() / delete_mcp_service() |
| 多实体联合修改 | 多次 load + save | load_config + 手动修改 + save_config（极低频场景） |

---

## 7. 数据库后端实现（MySQL 5.7 兼容）

### 7.1 表结构设计

以 MySQL 5.7 为基准，避免 8.0+ 特有功能（窗口函数、CTE、JSON_TABLE、函数索引等）。
JSON 嵌套结构统一用 TEXT 列存储，应用层序列化/反序列化。

```sql
-- ============================================================
-- 配置元信息（全局版本号，用于乐观锁）
-- ============================================================
CREATE TABLE config_meta (
    meta_key    VARCHAR(64)  NOT NULL PRIMARY KEY,
    version     BIGINT       NOT NULL DEFAULT 0,
    updated_at  DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

INSERT INTO config_meta (meta_key, version) VALUES ('global', 0);

-- ============================================================
-- 路由
-- ============================================================
CREATE TABLE routes (
    id           VARCHAR(255) NOT NULL PRIMARY KEY COMMENT '路由业务 id',
    uri          TEXT         NOT NULL,
    predicates   TEXT         NOT NULL COMMENT 'JSON: Path/Header/Method 等断言',
    plugins      TEXT         NOT NULL COMMENT 'JSON 数组: 路由级插件列表',
    strip_prefix INT                   DEFAULT NULL,
    strip_index  INT                   DEFAULT NULL,
    timeout      TEXT                  DEFAULT NULL COMMENT 'JSON: {connect, read, write, idle}',
    version      BIGINT       NOT NULL DEFAULT 0,
    created_at   DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at   DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

-- ============================================================
-- 全局插件
-- ============================================================
CREATE TABLE global_plugins (
    name       VARCHAR(128) NOT NULL PRIMARY KEY,
    args       TEXT                  DEFAULT NULL COMMENT 'JSON: 插件参数',
    `order`    INT          NOT NULL DEFAULT 0,
    created_at DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

-- ============================================================
-- 服务配置
-- ============================================================
CREATE TABLE services (
    name         VARCHAR(255) NOT NULL PRIMARY KEY,
    lb_policy    VARCHAR(64)  NOT NULL DEFAULT 'round_robin',
    protocol     VARCHAR(32)  NOT NULL DEFAULT 'http' COMMENT 'http / h2 / websocket',
    tls          TINYINT(1)   NOT NULL DEFAULT 0,
    health_check TEXT                  DEFAULT NULL COMMENT 'JSON: {type, path, interval_secs, ...}',
    timeout      TEXT                  DEFAULT NULL COMMENT 'JSON: 超时配置',
    version      BIGINT       NOT NULL DEFAULT 0,
    created_at   DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at   DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

-- ============================================================
-- 证书
-- ============================================================
CREATE TABLE certificates (
    id         VARCHAR(255) NOT NULL PRIMARY KEY,
    cert       TEXT         NOT NULL COMMENT 'PEM 内容或路径',
    `key`      TEXT         NOT NULL COMMENT '私钥 PEM 内容或路径',
    created_at DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

-- ============================================================
-- 域名
-- ============================================================
CREATE TABLE domains (
    host           VARCHAR(255) NOT NULL PRIMARY KEY,
    certificate_id VARCHAR(255)          DEFAULT NULL,
    https_mode     VARCHAR(16)  NOT NULL DEFAULT 'off' COMMENT 'off / on / force',
    created_at     DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at     DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
    KEY idx_cert_id (certificate_id),
    CONSTRAINT fk_domains_cert FOREIGN KEY (certificate_id) REFERENCES certificates(id) ON DELETE SET NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

-- ============================================================
-- MCP 全局配置（单行表）
-- ============================================================
CREATE TABLE mcp_global (
    id                    INT          NOT NULL PRIMARY KEY DEFAULT 1 COMMENT '此表只允许 id=1 一行，应用层保证',
    path_prefix           VARCHAR(255) NOT NULL DEFAULT '/mcp-servers',
    sse_endpoint_mode     VARCHAR(32)  NOT NULL DEFAULT 'merged',
    response_buffer_limit BIGINT       NOT NULL DEFAULT 16777216,
    updated_at            DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

INSERT INTO mcp_global (id) VALUES (1);

-- MCP 全局插件
CREATE TABLE mcp_global_plugins (
    name       VARCHAR(128) NOT NULL PRIMARY KEY,
    args       TEXT                  DEFAULT NULL COMMENT 'JSON: 插件参数',
    `order`    INT          NOT NULL DEFAULT 0,
    created_at DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

-- ============================================================
-- MCP 服务
-- ============================================================
CREATE TABLE mcp_services (
    id              VARCHAR(255) NOT NULL PRIMARY KEY,
    enabled         TINYINT(1)   NOT NULL DEFAULT 1,
    description     TEXT                  DEFAULT NULL,
    base_path       VARCHAR(255)          DEFAULT NULL,
    upstream        VARCHAR(255)          DEFAULT NULL,
    openapi_type    VARCHAR(16)  NOT NULL COMMENT 'local / remote',
    openapi_path    TEXT                  DEFAULT NULL COMMENT 'type=local 时的文件路径',
    openapi_url     TEXT                  DEFAULT NULL COMMENT 'type=remote 时的 URL',
    openapi_refresh INT          NOT NULL DEFAULT 300 COMMENT '远程拉取间隔(秒)',
    openapi_include TEXT         NOT NULL COMMENT 'JSON 数组: 白名单 operationId',
    openapi_exclude TEXT         NOT NULL COMMENT 'JSON 数组: 黑名单 operationId',
    version         BIGINT       NOT NULL DEFAULT 0,
    created_at      DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at      DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
```

### 7.2 设计说明

| 决策 | 理由 |
|------|------|
| JSON 嵌套结构用 TEXT 存储 | MySQL 5.7 的 JSON 类型功能有限，TEXT 兼容性最好，应用层 serde_json 序列化 |
| 路由插件内联 routes.plugins 列 | 插件总是随路由整体读写，拆表增加 JOIN 无收益 |
| global_plugins 独立建表 | 全局插件数量少，总是整体读写，无需内联到某张表 |
| mcp_global 单行表 | 全局只有一份配置，单行表比 key-value 表更直观 |
| 每张表带 version | 支持 UPDATE ... WHERE version = ? 乐观锁 |
| config_meta 全局版本 | load_config 组装时可校验一致性 |
| ON DELETE SET NULL (domains.certificate_id) | 删证书时域名回退到无证书状态 |
| TINYINT(1) 代替 BOOLEAN | MySQL 5.7 的 BOOLEAN 是 TINYINT(1) 的别名，显式写更清晰 |
| DATETIME 代替 TIMESTAMP | TIMESTAMP 有 2038 年上限且受时区影响，DATETIME 更稳定 |
| AUTO_INCREMENT 代替 GENERATED ALWAYS AS IDENTITY | 后者是 MySQL 8.0.13+ / PG 10+ 语法 |
| 避免 CHECK 约束 | MySQL 5.7 解析但忽略 CHECK，用应用层校验替代 |
| 避免窗口函数 / CTE | MySQL 8.0+ 才支持 |
| MySQL CRUD 不调用全量 validate() | 行级 CRUD 无法加载全量配置做交叉校验（如域名引用证书）。实体级校验（id 非空、uri 非空等）由 Console handler 前置完成；交叉校验依赖数据库约束（外键、NOT NULL）兑底。全量 validate() 仅在 save_config 内调用 |
| rows_affected() 语义 | MySQL 连接不得启用 CLIENT_FOUND_ROWS 标志，否则 INSERT ... ON DUPLICATE KEY UPDATE 无实际变更时返回 1 而非 0，导致 is_new 误判。sqlx 默认不启用此标志，实现时确认连接参数 |

### 7.3 Rust 代码示例（sqlx + MySQL）

```rust
pub struct MysqlConfigStore {
    pool: MySqlPool,
    event_tx: broadcast::Sender<Vec<ConfigEvent>>,
}

#[async_trait]
impl ConfigStore for MysqlConfigStore {
    async fn load_config(&self) -> Result<DynamicConfig> {
        // 单事务内读取所有表，保证一致性快照（MySQL 默认 REPEATABLE READ）
        let mut tx = self.pool.begin().await?;
        let routes = sqlx::query_as::<_, RouteRow>("SELECT * FROM routes")
            .fetch_all(&mut *tx).await?;
        // ... 组装 plugins、services、certificates、domains、mcp 等
        tx.commit().await?;
        todo!()
    }

    // save_config 内部开事务 + SELECT FOR UPDATE 串行化并发写
    async fn save_config(&self, config: &DynamicConfig) -> Result<()> {
        config.validate()?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT version FROM config_meta WHERE meta_key = 'global' FOR UPDATE")
            .fetch_one(&mut *tx).await?;
        // 事务内全量写入各表
        self.save_config_inner(config, &mut tx).await?;
        sqlx::query("UPDATE config_meta SET version = version + 1 WHERE meta_key = 'global'")
            .execute(&mut *tx).await?;
        tx.commit().await?;
        // 全量写入后广播 FullReload，确保数据面感知变更
        let _ = self.event_tx.send(vec![ConfigEvent::FullReload(config.clone())]);
        Ok(())
    }

    // ===== 行级 CRUD =====

    async fn upsert_route(&self, route: RouteDefinition) -> Result<bool> {
        let mut tx = self.pool.begin().await?;

        // MySQL 5.7 兼容的 upsert：INSERT ... ON DUPLICATE KEY UPDATE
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
                 version = version + 1"
        )
        .bind(&route.id)
        .bind(&route.uri)
        .bind(serde_json::to_string(&route.predicates)?)
        .bind(serde_json::to_string(&route.plugins)?)
        .bind(route.strip_prefix)
        .bind(route.strip_index)
        .bind(route.timeout.as_ref().map(|t| serde_json::to_string(t).ok()).flatten())
        .execute(&mut *tx).await?;

        // MySQL: affected_rows = 1 表示 INSERT，= 2 表示 UPDATE
        let is_new = result.rows_affected() == 1;


        // 全局版本自增
        sqlx::query("UPDATE config_meta SET version = version + 1 WHERE meta_key = 'global'")
            .execute(&mut *tx).await?;

        tx.commit().await?;

        let event = if is_new {
            ConfigEvent::RouteCreated(route)
        } else {
            ConfigEvent::RouteUpdated(route)
        };
        let _ = self.event_tx.send(vec![event]);
        Ok(is_new)
    }

    async fn delete_route(&self, id: &str) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let result = sqlx::query("DELETE FROM routes WHERE id = ?")
            .bind(id).execute(&mut *tx).await?;
        if result.rows_affected() == 0 {
            return Ok(());  // 路由不存在，幂等返回，不发事件
        }
        sqlx::query("UPDATE config_meta SET version = version + 1 WHERE meta_key = 'global'")
            .execute(&mut *tx).await?;
        tx.commit().await?;

        let _ = self.event_tx.send(vec![ConfigEvent::RouteDeleted(id.to_string())]);
        Ok(())
    }

    // ... 其余 CRUD 同理

    async fn subscribe(&self) -> Result<broadcast::Receiver<Vec<ConfigEvent>>> {
        Ok(self.event_tx.subscribe())
    }
}
```

### 7.4 MySQL 5.7 兼容性要点

| 避免使用 | 替代方案 |
|----------|----------|
| JSON / JSONB 列类型 | TEXT + 应用层 serde_json |
| GENERATED ALWAYS AS IDENTITY | AUTO_INCREMENT |
| ON CONFLICT ... DO UPDATE ... RETURNING | INSERT ... ON DUPLICATE KEY UPDATE + rows_affected() |
| RETURNING (xmax = 0) | rows_affected(): 1=INSERT, 2=UPDATE |
| CHECK 约束 | 应用层 validate() |
| 窗口函数 (ROW_NUMBER 等) | 应用层排序/分页 |
| CTE (WITH ... AS) | 子查询或临时表 |
| TIMESTAMPTZ | DATETIME |
| 函数索引 / 表达式索引 | 普通索引 + 应用层过滤 |
| $1, $2 占位符 | ? 占位符 |

## 8. 重命名与迁移策略

### 8.1 全局重命名清单

| 旧名称 | 新名称 | 位置 |
|--------|--------|------|
| ConfigSource (trait) | ConfigStore | galax-common/src/source.rs -> store.rs |
| FileConfigSource | FileConfigStore | galax-config/src/source/file.rs |
| NacosConfigSource | NacosConfigStore | galax-config/src/source/nacos.rs |
| config_source (字段) | config_store | AppState、Gateway、ConfigSourceService 等 |
| ConfigSourceService | ConfigStoreService | galax/src/config_source.rs |
| source.rs (模块文件) | store.rs | galax-common/src/ |
| watch() 方法 | 删除（由 subscribe() 替代） | trait 定义及所有调用处 |
| DynamicConfigExt::validate() | DynamicConfig::validate()（inherent method） | galax-config/src/dynamic.rs -> galax-common/src/config.rs |

### 8.2 迁移步骤

1. 将 DynamicConfigExt::validate() 下沉为 galax-common 中 DynamicConfig 的 inherent method，galax-config 保留 re-export
2. 新建 galax-common/src/store.rs，定义 ConfigEvent + ConfigStore trait（无 watch）
3. 删除 galax-common/src/source.rs，更新 lib.rs 导出
4. FileConfigSource -> FileConfigStore，实现 ConfigStore（覆盖全部 CRUD 通过 locked_modify 全程持锁 + subscribe + 内部 watcher）
5. NacosConfigSource -> NacosConfigStore，实现 ConfigStore（覆盖全部 CRUD 通过 locked_modify + subscribe）
6. 全局替换引用：ConfigSource -> ConfigStore，config_source -> config_store
7. 数据面 ConfigSourceService 改为消费 subscribe()（第一阶段：收到事件 -> load_config -> apply_dynamic）
8. Console AppState 改用 Arc<dyn ConfigStore>，handlers 迁移到 CRUD
9. 编译验证 + 测试

---

## 9. 实施计划

| 阶段 | 内容 | 改动范围 |
|------|------|----------|
| P0 | validate() 下沉 + 定义 ConfigEvent + ConfigStore trait（单 trait，单通知通道） | galax-common/src/config.rs + store.rs（新增，替代 source.rs） |
| P1 | File 后端实现（Mutex + 覆盖全部 CRUD 全程持锁 + diff + subscribe） | galax-config/src/source/file.rs |
| P2 | Nacos 后端重命名 + 适配（覆盖全部 CRUD 全程持锁 + subscribe） | galax-config/src/source/nacos.rs |
| P3 | 全局重命名 ConfigSource -> ConfigStore，删除 watch() | 所有引用处 |
| P4 | 数据面改为消费 subscribe()（第一阶段全量重建） | galax/src/config_source.rs |
| P5 | Console 迁移到 CRUD 接口 | galax-console-server/src/handlers.rs、service.rs |
| P6（可选） | 数据面增量重建 | galax-core/src/engine.rs |
| P7（可选） | 数据库后端（PostgreSQL/MySQL） | 新增 galax-config/src/source/postgres.rs |
| P8（可选） | DynamicConfig 加 version 字段 + 乐观锁 | galax-common/src/config.rs |

---

## 10. 兼容性与风险

- 单 trait + 单通道：不保留 ConfigSource 和 watch()，一步到位。
- File 后端语义不变：CRUD 内部仍是全量读写 YAML，加了 Mutex 保护 + 对外暴露细粒度接口。
- Nacos 后端：与 File 后端相同模式，覆盖全部 CRUD 方法通过内部 locked_modify 全程持锁。
- Nacos subscribe() 实现：与 File 后端相同模式——收到 Nacos 推送的整份配置后，与内存中缓存的上一份 diff，产出细粒度事件广播。需维护 prev: DynamicConfig 缓存和 event_tx: broadcast::Sender。
- Nacos 持锁跨网络：locked_modify 持锁期间包含 Nacos 网络调用（拉取 + 发布），若 Nacos 服务端响应慢会阻塞并发 CRUD。实现时应给 Nacos 操作加 timeout（建议 5s），避免 Console 请求无限排队。
- 数据面行为不变（第一阶段）：收到事件 -> load_config -> apply_dynamic，等价于原 watch 全量重建。
- 风险点：RouteDefinition 和 ServiceConfig 均未 derive PartialEq，diff 需手动比较或 serde_json 序列化比较；后续建议补上 derive。
- 重命名风险：全局替换涉及多处引用，需一次性完成避免编译中断。
- broadcast 通道容量：默认 64 条缓冲，极端情况下消费方可能 Lagged，需回退全量恢复。
- 文件写入非原子：std::fs::write 在 Linux 上对大文件非原子，watcher 线程可能读到半截文件。可选修复：写临时文件后 rename（Linux 上 rename 是原子的）。此为现有代码遗留问题，非本次设计引入。
- validate() 下沉：需将 galax-config 中 DynamicConfigExt::validate() 迁移为 galax-common 中 DynamicConfig 的 inherent method。该方法依赖的类型（RouteDefinition、CertificateConfig、McpGlobalConfig 等）均在 galax-common + galax-mcp 中，依赖已满足。galax-config 中保留 DynamicConfigExt trait 作为重导出（re-export），避免现有调用处中断。
- MySQL delete 幂等：delete 操作对不存在的记录返回 Ok 但不发事件（检查 rows_affected），与 File 后端 diff 行为一致。

---

