# ConfigStore 配置仓库重构设计

> 状态：草案 v9（历史演进设计参考；当前代码已进一步演进，权威契约见下方说明）
> 日期：2026-07-20
> 关联模块：galax-model、galax-config、galax-console、galax（数据面）

> **当前权威实现契约（以现行代码为准）**：
> - 配置仓库按三层拆分：持久化后端 `ConfigBackend`（`load_config` / `modify_all` 返回携带后端修订号的 `VersionedConfig`）、变更检测源 `ConfigChangeSource`（`start(ChangeEmitter) -> ChangeSubscription`）与权威运行期快照 `CachedConfigStore`（实现只读视图 `ConfigView` 与读写接口 `ConfigRuntime`，`ConfigViewHandle` 仅向只读消费方共享 `Arc<dyn ConfigView>`）。
> - `ConfigView` 提供 `snapshot` / `current_local_revision` / `metric_families`；`ConfigRuntime` 继承 `ConfigView` 并提供 `modify_all` / `subscribe` / 同步 `shutdown` 与异步 `shutdown_gracefully`。运行期不再提供整份深拷贝 `load_config`。
> - 公共变更层 `store/change/` 统一提供 `ChangeEmitter`（有界广播通道 + 原始内容指纹去重）、`ChangeSubscription`（带任务名的优雅停机与 Drop 兜底）与 `PollingSource`/`RevisionedBackend` 通用轮询驱动；推送型后端（File/Nacos/etcd）只负责传输监听，轮询型后端（MySQL）只实现版本探测 `poll_revision()`。
> - 后端原始变更事件统一为 `ConfigChange::Snapshot { config, revision }` / `ConfigChange::Invalidated`；`CachedConfigStore` 以短临界区提交锁比较修订号并拒绝重复或晚到的旧快照，后端网络/数据库 I/O 均在提交锁外执行。
> - 公共 YAML/JSON 解析、校验、序列化、统一超时、指数退避与抖动收敛到 `crates/galax-config/src/store/contracts/{codec,helpers,backoff}.rs`，各后端不再重复实现；同步解析入口统一为 `parse_dynamic_config`。
> - MySQL 后端采用单表版本化 JSON 快照 `config_snapshots`（见 §7 说明），以 `version` 列作为后端修订号，由通用 `PollingSource` 按可选配置 `dynamic_config.poll.interval_ms`（默认 1000ms，范围 100..=3600000）与 `poll.jitter_ms`（默认 200ms，不大于 interval）轮询版本变化；该模式适合中小规模集群，大规模集群或强实时同步场景建议选用 Nacos / etcd 的推送与 Watch 订阅机制。
> - etcd v3 后端（`crates/galax-config/src/store/etcd/`）：单键存完整 YAML 快照，写路径以 `mod_revision`/`create_revision` 事务 CAS 串行化，订阅走 Watch + 断线重连全量对账，事件修订号来自 `mod_revision`。
> - File 后端写入采用同目录唯一临时文件 + `sync_all` + 原子替换，并以 `.{filename}.lock` 排他文件锁串行化多进程写入；锁为 advisory lock，部署契约与限制见 README。
> - 缺失配置契约：MySQL 无快照行、etcd 无 key 按空配置启动；File 配置文件不存在启动失败（运行期删除保留旧快照）；Nacos `data_id` 必须预发布，缺失返回 `NotFound`，写入强制使用 MD5 CAS 发布，冲突返回 `Conflict`。
> - 启动配置拆分为网关 `GatewayConfig` 与独立管理端 `ConsoleServerConfig`，各自按配置域组织模型与校验；`DynamicConfig` 只承载网关运行时配置，控制台用户、审计日志、共享登录限流与节点注册由独立管理端数据库（`sql/console.sql`）持久化。
> - 下文 §1–§3.3 及 §7.1–§7.3 保留 v9 演进背景与设计推导作为历史参考。

### v9 修订摘要（相对 v8）

| # | 修订点 | 章节 |
|---|--------|------|
| 1 | 写路径收敛：删除 trait 的 `save_config()`，新增原子入口 `modify_all(Box<dyn FnOnce(&mut DynamicConfig) -> Result<()>>)`。理由：load→save 两阶段接口无法表达跨后端的 read-modify-write 原子性（File 要锁、DB 要事务），闭包入口天然是 object-safe，且默认 CRUD 实现委托 modify_all 后各后端无需再逐个覆盖 CRUD 即自动获得并发安全；闭包可返回 Err 使「先检查后写入」（严格 create）在所有后端上原子化 | §3.1 / §3.3 / §3.4 |
| 2 | 新增 `update_route_with(id, 闭包)`：路由嵌套修改（如单插件启停）在后端保护域内原子完成，消除 handler 层「锁外读 → upsert」的丢失更新窗口 | §3.3 / §6.2 / §6.3 |
| 3 | 数据面启动失败改为受控降级：`init_config_store` 返回 `Result`，失败时记录完整错误、取消网关令牌并保持未就绪，数据面统一返回 503；不再 `process::exit(1)` 绕过异步日志刷盘。Lagged 恢复失败只 log 不退出循环；通道关闭补日志 | §5.1 |
| 4 | 订阅顺序修正：**先 subscribe() 后 load_config()**（v8 trait 文档写反，按那个顺序会丢区间事件） | §3.3 / §5.1 |
| 5 | MySQL 竞态修复：`modify_all` 在事务内持 `config_meta` 行锁（`SELECT ... FOR UPDATE`）做**事务内 read-modify-write**，与行级 CRUD（UPDATE config_meta 隐式行锁）互相串行，跨进程（多实例 Console）也安全；新增 `event_order` 本地锁保证「广播顺序 == 提交顺序」（增量重建前置条件）；version 列如实定位为审计/未来乐观锁，不再宣称已实现乐观锁 | §7.2 / §7.3 |
| 6 | File 原子写：同目录临时文件 + rename，修复 watcher 读半截文件问题（原为遗留问题，本次顺带修复） | §4.2 / §10 |
| 7 | 表述修正：broadcast 不保证单个消费方不丢（正确性靠 Lagged→全量恢复兜底）；RouteDefinition 不能直接 derive(PartialEq)（RegexSpec 含无 PartialEq 的编译后 Regex）；问题 3 措辞（数据面现状是全量重建而非"自行 diff"）；删除不存在的 "watch_tx: OnceLock" 描述；P7 改为 mysql.rs；watcher 生命周期契约变更显式声明；Nacos 外部写者风险；MCP 行级校验分层 | §1.2 / §4.1 / §4.5 / §9 / §10 |
| 8 | `domains.certificate_id` 外键由 `ON DELETE SET NULL` 改为 `ON DELETE RESTRICT`，与 File 后端全量校验语义统一（有域名引用时拒删证书） | §7.1 / §7.2 |

---

## 1. 现状与问题

### 1.1 当前架构

ConfigSource trait (crates/galax-model/src/source.rs)：
- load_config()  -> 全量拉取 DynamicConfig
- watch()        -> 全量推送 watch::Receiver<DynamicConfig>
- save_config()  -> 全量覆盖写回

实现：
- FileConfigSource：结构体仅含 `path: PathBuf`；watcher 线程与 watch 通道在 `watch()` 内部创建，notify 监听父目录 + 300ms 防抖，内容级去重后整份推送；接收端全部 drop 后线程退出。
- NacosConfigSource：整份 data_id 推拉；watch 通道由 SDK 回调驱动，接收端 drop 后注销 listener。
- Console handlers：每个写操作都是 load_config -> 修改一条 -> save_config（全量 read-modify-write，无并发保护）。
- 数据面 ControlPlaneService：启动失败记录完整错误、取消网关令牌并保持未就绪，数据面返回 503；运行期消费细粒度 `ConfigNotification`，按脏维度增量重建，失败登记脏掩码并定时重试。

### 1.2 核心问题

| # | 问题 | 影响 |
|---|------|------|
| 1 | 读写粒度为整份文档 | 改一条路由要序列化/反序列化全部配置 |
| 2 | 并发写无保护 | 两个 Console 请求同时 load->modify->save，后写覆盖先写（丢失更新） |
| 3 | 变更通知无差异 | 数据面收到通知只能全量重建，无差异事件可供增量重建使用 |
| 4 | 扩展性不足 | 新增数据库后端（MySQL/Redis）时，整份文档接口无法发挥行级 CRUD 优势 |
| 5 | 配置模型无版本 | 新增字段靠 serde(default) 兜底，无迁移机制 |

---

## 2. 设计目标

1. 单条 CRUD：Console 及未来控制面可以按实体粒度增删改查，无需全量读写。
2. 并发安全：所有写操作统一走 `modify_all` 原子入口或细粒度 CRUD——File 后端全程 Mutex，Nacos 后端本地锁横跨 get→publish，DB 后端事务 + `config_meta` 全局行锁——read-modify-write 全程无竞态，跨进程（多实例 Console + MySQL）同样安全。
3. 细粒度事件：数据面订阅 ConfigEvent，可按需增量重建。
4. 单一 trait：用一个 ConfigStore 替代现有 ConfigSource，不保留两个 trait。
5. 单一通知通道：只保留 subscribe()，去掉 watch()，消除语义重复。
6. 后端无关：File / Nacos / 未来的 MySQL/etcd 均实现同一 trait。

---

## 3. 核心设计：单 trait + 单通知通道 + 原子写入口

### 3.1 设计决策

1. 不保留 ConfigSource + ConfigStore 两个 trait，直接演进为唯一的 ConfigStore。
2. 不保留 watch() + subscribe() 两个通知方法，只保留 subscribe()。
3. 不保留 load→save 两阶段写接口，写操作统一走原子闭包入口 `modify_all`（删除 trait 上的 `save_config`）。

去掉 watch() 的理由：
- subscribe() 是 watch() 的严格超集：FullReload(DynamicConfig) 事件等价于 watch() 的全量推送。
- 保留两个通知方法意味着后端要维护两条通道、两份推送逻辑，无实际收益。
- 数据面按 ConfigEvent 类型增量重建（见 §5.2）：未涉及维度复用旧 state，仅重建变化部分；Lagged 走 apply_dynamic 全量恢复，兜底行为与原 watch() 一致。
- 接口与事件类型已就绪，增量重建无需改动 ConfigStore trait。

用 modify_all 替代 save_config 的理由：
- **并发正确性**：save_config 只是「写」一半，调用方在锁外 load→改→save，任何后端都无法阻止两个调用方的 read-modify-write 交错（v8 的默认 CRUD 实现即此问题；MySQL 全量写与行级 CRUD 之间同样会丢更新）。闭包入口把「读-改-校验-写」整体交给后端在其保护域（File 写锁 / Nacos 本地锁 / MySQL 事务+行锁）内执行，原子性由后端保证。
- **闭包可失败**：`FnOnce(&mut DynamicConfig) -> Result<()>`，闭包返回 Err 则整体不落盘——「严格 create（拒绝重复 id）」等先检查后写入的场景在所有后端上都是原子的，无需各后端额外加方法。
- **默认实现天然安全**：CRUD 默认实现委托 modify_all，后端只要实现 `load_config / modify_all / subscribe` 三个方法就自动获得并发安全的 CRUD；DB 后端可按需覆盖细粒度方法走行级路径。v8 要求「File/Nacos 必须覆盖全部 CRUD 方法」的负担随之消失。
- **object-safe**：ConfigStore 要以 `Arc<dyn ConfigStore>` 使用，泛型方法（`F: FnOnce`）不是 object-safe 的，因此闭包统一装箱为 `Box<dyn FnOnce(...) + Send>`。
- 全量覆盖写（导入/恢复）用 `modify_all(|c| { *c = imported; Ok(()) })` 表达，无需独立方法。

### 3.2 ConfigEvent（细粒度变更事件）

位置：crates/galax-config/src/store/contracts（替代原 source.rs）

```rust
#[derive(Debug, Clone)]
pub enum ConfigEvent {
    /// 路由新增（id 之前不存在）
    RouteCreated(RouteDefinition),
    /// 路由更新（id 已存在，内容变更）
    RouteUpdated(RouteDefinition),
    /// 路由列表顺序变更（包含按新顺序排列的路由 id 列表）
    RouteOrderChanged(Vec<String>),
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

    /// 全量重载兜底（MCP 全局配置变更、modify_all 全量写入、diff 基线不可用等）
    FullReload(DynamicConfig),
}
```

### 3.3 ConfigStore trait（唯一 trait，唯一通知通道，唯一写入口）

位置：crates/galax-config/src/store/contracts

```rust
use tokio::sync::broadcast;

/// 对象安全的配置修改闭包。
/// ConfigStore 需支持 `Arc<dyn ConfigStore>` 对象分发，泛型方法不是 object-safe 的，
/// 因此修改闭包统一装箱。闭包返回 Err -> 本次写入整体放弃（任何后端都不落盘）。
pub type ConfigModify<'a> = Box<dyn FnOnce(&mut DynamicConfig) -> Result<()> + Send + 'a>;

/// 对象安全的单路由原位修改闭包（路由级嵌套修改，如插件启停）。
pub type RouteModify<'a> = Box<dyn FnOnce(&mut RouteDefinition) -> Result<()> + Send + 'a>;

#[async_trait]
pub trait ConfigStore: Send + Sync {
    // ==================== 全量读 ====================

    /// 拉取最新的完整动态配置内容。
    async fn load_config(&self) -> Result<DynamicConfig>;

    // ==================== 原子写（唯一入口） ====================

    /// 在后端并发保护下执行原子的「读-改-校验-写」。
    ///
    /// 后端保证闭包在其保护域内执行：
    /// - File：全程持有写锁，load -> 闭包 -> validate -> 原子落盘；
    /// - Nacos：本地写锁横跨 get_config -> 闭包 -> validate -> publish_config；
    /// - MySQL：单事务 + config_meta 行锁（SELECT ... FOR UPDATE），事务内读全量 ->
    ///   闭包 -> 全量 validate（含交叉校验）-> 事务内全量写回 -> 版本自增 -> 提交。
    ///
    /// 闭包返回 Ok 且 config.validate() 通过才持久化；闭包返回 Err 则整体放弃，
    /// 什么都不写（可据此实现「存在即报错」的严格 create 等先检查后写入语义）。
    /// 校验只在后端实现内发生一次（闭包之后、落盘之前），默认 CRUD 不再重复校验。
    ///
    /// 这是唯一的全量写入口，所有默认 CRUD 实现均委托此方法。
    /// 只读后端可保留默认实现（直接 bail）。
    async fn modify_all(&self, _modify: ConfigModify<'_>) -> Result<()> {
        anyhow::bail!("当前配置源不支持写入操作")
    }

    // ==================== 变更通知（唯一通道） ====================

    /// 订阅配置变更事件流。必填方法，每个后端必须实现。本方法不推送当前状态。
    ///
    /// broadcast 通道：事件会投递给所有消费方；但通道缓冲有限（建议 64 批），
    /// 消费方落后过多时其未消费的早期事件会被覆盖，收到 RecvError::Lagged(n)——
    /// broadcast 并不保证单个消费方不丢事件，正确性由消费方契约
    /// 「Lagged -> load_config 全量恢复」兜底。
    ///
    /// **使用顺序：先调 subscribe() 持有接收端，再调 load_config() 获取初始配置。**
    /// 先订阅可保证区间内发生的变更事件一定进入通道（不丢）；重建是幂等的，
    /// 重复收到事件无害。反序（先 load 后 subscribe）会永久丢失区间内的变更。
    ///
    /// File 后端：内部 watcher 线程 diff 新旧配置，产出精确事件。
    /// Nacos 后端：收到 Nacos 推送后 diff 新旧配置，产出精确事件。
    /// DB 后端：CRUD 写入提交后即时推送事件（广播顺序 == 提交顺序，见 §7.2）。
    async fn subscribe(&self) -> Result<broadcast::Receiver<Vec<ConfigEvent>>>;

    // ==================== 路由 CRUD ====================

    /// 新增或更新一条路由（按 route.id 去重）。
    /// 返回 Ok(true) 表示新增，Ok(false) 表示更新。
    async fn upsert_route(&self, route: RouteDefinition) -> Result<bool> {
        let mut is_new = false;
        self.modify_all(Box::new(|config| {
            if let Some(existing) = config.routes.iter_mut().find(|r| r.id == route.id) {
                *existing = route;
            } else {
                config.routes.push(route);
                is_new = true;
            }
            Ok(())
        }))
        .await?;
        Ok(is_new)
    }

    /// 删除指定 id 的路由。不存在时静默成功。
    async fn delete_route(&self, id: &str) -> Result<()> {
        self.modify_all(Box::new(|config| {
            config.routes.retain(|r| r.id != id);
            Ok(())
        }))
        .await
    }

    /// 原位修改单条路由（路由插件启停等嵌套修改场景）。
    ///
    /// 闭包在后端保护域内执行（File：全程写锁；MySQL：行级 SELECT ... FOR UPDATE），
    /// 「读出路由 -> 修改 -> 校验 -> 落盘」全程原子，杜绝 handler 在锁外读再 upsert
    /// 引入的丢失更新。路由不存在时不写入，返回 Ok(false)。
    /// 默认实现委托 modify_all（全量锁）；MySQL 后端覆盖为行级实现。
    async fn update_route_with(&self, id: &str, modify: RouteModify<'_>) -> Result<bool> {
        let mut found = false;
        self.modify_all(Box::new(|config| {
            if let Some(route) = config.routes.iter_mut().find(|r| r.id == id) {
                modify(route)?;
                found = true;
            }
            Ok(())
        }))
        .await?;
        Ok(found)
    }

    // ==================== 全局插件 CRUD ====================

    /// 返回 Ok(true) 表示新增，Ok(false) 表示更新。
    async fn upsert_global_plugin(&self, plugin: PluginDefinition) -> Result<bool> {
        let mut is_new = false;
        self.modify_all(Box::new(|config| {
            if let Some(existing) = config.global_plugins.iter_mut().find(|p| p.name == plugin.name)
            {
                *existing = plugin;
            } else {
                config.global_plugins.push(plugin);
                is_new = true;
            }
            Ok(())
        }))
        .await?;
        Ok(is_new)
    }

    async fn delete_global_plugin(&self, name: &str) -> Result<()> {
        self.modify_all(Box::new(|config| {
            config.global_plugins.retain(|p| p.name != name);
            Ok(())
        }))
        .await
    }

    // ==================== 服务配置 CRUD ====================

    /// 返回 Ok(true) 表示新增，Ok(false) 表示更新。
    async fn upsert_service(&self, name: String, service: ServiceConfig) -> Result<bool> {
        let mut is_new = false;
        self.modify_all(Box::new(|config| {
            is_new = !config.services.contains_key(&name);
            config.services.insert(name, service);
            Ok(())
        }))
        .await?;
        Ok(is_new)
    }

    async fn delete_service(&self, name: &str) -> Result<()> {
        self.modify_all(Box::new(|config| {
            config.services.remove(name);
            Ok(())
        }))
        .await
    }

    // ==================== 证书 CRUD ====================

    /// 返回 Ok(true) 表示新增，Ok(false) 表示更新。
    async fn upsert_certificate(&self, cert: CertificateConfig) -> Result<bool> {
        let mut is_new = false;
        self.modify_all(Box::new(|config| {
            if let Some(existing) = config.certificates.iter_mut().find(|c| c.id == cert.id) {
                *existing = cert;
            } else {
                config.certificates.push(cert);
                is_new = true;
            }
            Ok(())
        }))
        .await?;
        Ok(is_new)
    }

    async fn delete_certificate(&self, id: &str) -> Result<()> {
        self.modify_all(Box::new(|config| {
            config.certificates.retain(|c| c.id != id);
            Ok(())
        }))
        .await
    }

    // ==================== 域名 CRUD ====================

    /// 返回 Ok(true) 表示新增，Ok(false) 表示更新。
    async fn upsert_domain(&self, domain: DomainConfig) -> Result<bool> {
        let mut is_new = false;
        self.modify_all(Box::new(|config| {
            if let Some(existing) = config.domains.iter_mut().find(|d| d.host == domain.host) {
                *existing = domain;
            } else {
                config.domains.push(domain);
                is_new = true;
            }
            Ok(())
        }))
        .await?;
        Ok(is_new)
    }

    async fn delete_domain(&self, host: &str) -> Result<()> {
        self.modify_all(Box::new(|config| {
            config.domains.retain(|d| d.host != host);
            Ok(())
        }))
        .await
    }

    // ==================== MCP 服务 CRUD ====================

    /// 返回 Ok(true) 表示新增，Ok(false) 表示更新。
    async fn upsert_mcp_service(&self, service: McpServiceConfig) -> Result<bool> {
        let mut is_new = false;
        self.modify_all(Box::new(|config| {
            if let Some(existing) = config.mcp_services.iter_mut().find(|s| s.id == service.id) {
                *existing = service;
            } else {
                config.mcp_services.push(service);
                is_new = true;
            }
            Ok(())
        }))
        .await?;
        Ok(is_new)
    }

    async fn delete_mcp_service(&self, id: &str) -> Result<()> {
        self.modify_all(Box::new(|config| {
            config.mcp_services.retain(|s| s.id != id);
            Ok(())
        }))
        .await
    }
}
```

设计要点：
- 唯一 trait，不再有 ConfigSource。
- 唯一通知通道 subscribe()，不再有 watch()。
- 唯一写入口 modify_all()，不再有 save_config()。全量接口只剩 load_config（读）。
- 所有 CRUD 方法提供默认实现（委托 modify_all），**默认实现即并发安全**：后端只要实现 load_config / modify_all / subscribe 即可；DB 后端可覆盖细粒度方法走行级路径提升效率。
- update_route_with() 为路由嵌套修改提供原子入口，默认委托 modify_all，MySQL 覆盖为行锁实现。
- 校验单层化：validate() 只在各后端 modify_all / 细粒度覆盖实现内部调用一次（闭包之后、落盘之前），默认 CRUD 不重复校验。
- validate() 保留为 galax-model 中 DynamicConfig 的 inherent method，并返回纯类型 `ConfigValidationError`；`galax-config` 在持久化边界统一映射为 `StoreError::Validation`。`galax-model` 不依赖 tokio / async-trait / galax-mcp。
- 实体级校验子集（id/uri 非空、MCP 保留字/下划线/OpenAPI 来源非空等不需要全量配置的规则）保留在 galax-model，供控制台与存储层复用；交叉校验（域名引用证书、base_path 冲突、upstream 存在性）在全量 `validate()` 中执行。
- subscribe() 必填，不推送当前状态；消费方**先 subscribe 后 load_config**。
- `ConfigStore::modify_all()` 直接返回写后共享快照，供 `CachedConfigStore` 立即提交；控制台通过 `ConfigRuntime::modify_all()` 获得简洁的 `ConfigStoreResult<()>` 调用契约。

### 3.3.1 CachedConfigStore 权威快照

位置：`crates/galax-config/src/store/cached.rs`。

- 构造顺序固定为「订阅后端 → 加载初始快照 → 启动监听」，消除启动窗口漏事件。
- `modify_all` 在后端写成功后持提交锁安装新快照，并立即广播与上一权威快照的真实差异；控制台与数据面共享同一 Arc 快照。
- 外部变更事件按类型处理：`ConfigChange::Snapshot` 直接提交完整快照（零重复 I/O），`ConfigChange::Invalidated` 或广播 `Lagged` 时回读后端最新内容；回读失败按统一指数退避重试，保留旧快照。
- 后端事件顺序由各自有界通道保证，`CachedConfigStore` 串行处理事件并在提交锁内安装快照，不再由后端维护修订号序列。
- `ConfigRuntime::current_local_revision()` 暴露当前配置仓库实例的本地修订号；控制面启动、Lagged 恢复和脏维度重试均使用该值提交运行快照，数据面通过 `/health` 与 Prometheus 指标报告 `applied_local_revision`。
- 本地修订号不保证跨实例唯一或可比；跨进程持久版本必须由具体后端提供。
- 仅管理面用户变更不重建数据面路由或插件，但会推进本地修订号，使实例内状态与已消费配置保持同序。
- 配置编译与远程 OpenAPI 预取在运行快照提交锁外执行；发现客户端网络构建在快照提交后由独立写锁串行回收，失败只登记 DISCOVERY 脏维度，不阻塞已提交配置生效。
- 后端不再必须在广播前推进 `prev`；广播失败时保留旧 diff 基线，由下一次变更累积差异，根治永久漏维度。
- 控制台不再维护 500ms TTL 与 SingleFlight 缓存，写后可见性由同一提交管线保证。

---

### 3.4 trait 接口一览


```
ConfigStore: Send + Sync（裸持久化后端，object-safe）
├── load_config()            // 全量读
├── modify_all(闭包)          // 原子 read-modify-write，返回持久化后的 Arc<DynamicConfig>
├── subscribe()              // 原始变更事件通道 broadcast<ConfigChange>
└── shutdown()               // 停止后端监听/轮询任务（默认无操作）

ConfigRuntime: Send + Sync（权威运行期视图，由 CachedConfigStore 实现）
├── load_config()            // 读取当前权威配置值
├── modify_all(闭包)          // 原子修改并提交权威快照、广播细粒度通知
├── subscribe()              // 细粒度通知通道 broadcast<ConfigNotification>
├── snapshot()               // 权威共享快照 Arc<DynamicConfig>（零拷贝）
├── current_local_revision() // 当前实例本地修订号，不可跨实例比较
├── metric_families()        // 导出配置仓库实例级 Prometheus 指标族
└── shutdown()               // 停止装饰器监听并通知后端释放后台任务
```

> **当前事件载体**：后端原始事件 `ConfigChange::{Snapshot(Arc<DynamicConfig>), Invalidated}`；装饰器面向消费方通知 `ConfigNotification { local_revision, config: Arc<DynamicConfig>, mask: ChangeMask, discovery: DiscoveryDiff }`。trait 不再提供实体 CRUD 默认方法，增删改查统一由控制台应用服务层通过 `modify_all` 原子闭包完成。

> **MCP 全局配置说明**：当前 trait 未提供 MCP 全局配置（`McpGlobalConfig`：path_prefix / sse_endpoint_mode / response_buffer_limit）和 MCP 全局插件（`mcp.plugins`）的 CRUD 方法。Console 目前也无此 API，该配置仅通过 YAML 文件设置。MySQL 已预留 `mcp_global` 和 `mcp_global_plugins` 表，待未来 Console 需要时再增加对应 CRUD 方法（P8 阶段为候选）。

---

## 4. File 后端实现

### 4.1 结构变更

```rust
pub struct FileConfigStore {
    path: PathBuf,
    /// 写操作互斥锁，保证 read-modify-write 原子性（tokio::sync::Mutex）
    write_lock: Mutex<()>,
    /// 事件广播通道（构造时 broadcast::channel(64) 创建一次，subscribe 复用）
    event_tx: broadcast::Sender<Vec<ConfigEvent>>,
}
```

注：结构体从 FileConfigSource 重命名为 FileConfigStore。现有 FileConfigSource 仅有 `path` 一个字段，watcher 线程与 watch 通道都在 `watch()` 内部创建；新设计中 watcher 在构造时启动一次（见 §4.4），通道改为 broadcast。

### 4.2 核心辅助方法：原子写

```rust
impl FileConfigStore {
    /// 原子写回配置：先写同目录临时文件，再 rename 覆盖目标。
    /// rename(2) 在 Linux 上是原子的，杜绝 watcher 线程读到半截文件
    /// （v8 及之前直接用 std::fs::write，大文件写入期间 watcher 可能读到不完整 YAML）。
    /// 临时文件与目标同目录，保证 rename 不跨文件系统；watcher 监听父目录，
    /// rename 事件同样会被捕获。
    fn write_atomic(path: &Path, content: &str) -> Result<()> {
        let file_name = path
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("配置文件路径 {:?} 无文件名", path))?
            .to_string_lossy();
        let tmp = path.with_file_name(format!(".{}.tmp", file_name));
        std::fs::write(&tmp, content)
            .with_context(|| format!("写入临时配置文件 {:?} 失败", tmp))?;
        std::fs::rename(&tmp, path)
            .with_context(|| format!("原子替换配置文件 {:?} 失败", path))?;
        Ok(())
    }
}
```

v8 的 `locked_modify` 私有辅助方法不再需要——其语义（全程持锁的 read-modify-write）已提升为 trait 方法 `modify_all`，见 §4.3。

### 4.3 ConfigStore 实现

```rust
#[async_trait]
impl ConfigStore for FileConfigStore {
    async fn load_config(&self) -> Result<DynamicConfig> {
        Self::load_from_path(&self.path)
    }

    async fn modify_all(&self, modify: ConfigModify<'_>) -> Result<()> {
        // 锁横跨整个 load -> 闭包 -> validate -> write 周期，杜绝并发丢失更新
        let _guard = self.write_lock.lock().await;
        let mut config = Self::load_from_path(&self.path)?;
        modify(&mut config).context("修改配置失败")?;
        config.validate().context("修改后配置语义校验失败")?;
        let content = yaml_serde::to_string(&config)?;
        Self::write_atomic(&self.path, &content)?;
        Ok(())
    }

    async fn subscribe(&self) -> Result<broadcast::Receiver<Vec<ConfigEvent>>> {
        Ok(self.event_tx.subscribe())
    }

    // CRUD 方法无需覆盖：默认实现全部委托 modify_all，
    // 在写锁保护下天然具备 read-modify-write 原子性。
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
                // notify 监听父目录 + 300ms 防抖（保持原有逻辑）
                let mut prev: DynamicConfig = Self::load_from_path(&path).unwrap_or_default();

                loop {
                    // 等待文件变更事件（debounce 后）...
                    let new = match Self::load_from_path(&path) {
                        Ok(c) => c,
                        // 解析失败（如外部写入非法 YAML）：仅 log，prev 不更新，
                        // 数据面保留旧配置；下次成功加载时 diff 的是累积变更，事件仍正确
                        Err(e) => { log::error!("热重载失败: {:?}", e); continue; }
                    };
                    let events = diff_configs(&prev, &new);
                    prev = new;
                    if !events.is_empty() {
                        // send 返回 Err 仅表示当前没有接收方，线程不退出（见 §10 生命周期说明）
                        let _ = event_tx.send(events);
                    }
                }
            })
            .expect("启动配置文件监听线程失败");
    }
}
```

**生命周期契约变更**：现有实现在所有接收端 drop 后退出 watcher 线程（File）/注销 listener（Nacos），新设计改为 watcher 随构造启动、随进程存活——broadcast::Sender::send 失败只表示当前无接收方，之后仍可能有新订阅者，线程不能退出。现有 file.rs 中依赖 `drop(rx)` 收尾的测试需要相应迁移（容忍线程留存或改为进程内统一清理）。Nacos 后端同理：listener 随 store 生命周期注册，不再随接收端 drop 注销。

### 4.5 diff_configs 逻辑

逐实体类型对比（按 key 匹配）：

| 实体 | Key | 相等判断 |
|------|-----|----------|
| Route | id | 手动比较各字段（RegexSpec 比较原始 pattern 字符串；编译后的 Regex 无 PartialEq） |
| PluginDefinition | name | 已 derive PartialEq |
| ServiceConfig | BTreeMap key | serde_json 序列化比较 |
| CertificateConfig | id | 已 derive PartialEq |
| DomainConfig | host | 已 derive PartialEq |
| McpServiceConfig | id | 已 derive PartialEq |

Route 事件区分新增/更新：
- 新配置中有、旧配置中无 -> RouteCreated
- 新旧都有但内容不同 -> RouteUpdated
- 旧配置中有、新配置中无 -> RouteDeleted

退化规则：mcp 全局配置（McpGlobalConfig，含 mcp.plugins）变更时，清空细粒度事件，退化为 FullReload；初次加载即解析失败（prev 为默认空配置）后的首次成功加载同样退化为 FullReload，避免把整份配置误报为「全部新增」。

后续如需 derive(PartialEq)：RouteDefinition 无法直接 derive——`Predicates → HeaderMatch::Regex(RegexSpec)` 含编译后的 `regex::Regex`（无 PartialEq 实现），须先为 RegexSpec 手写 PartialEq（比较 pattern 字符串）再逐层 derive；ServiceConfig 各字段均已有 PartialEq，可直接 derive。

事件延迟语义：
- CRUD / modify_all 返回 Ok 后，数据面不会立即收到事件。
- 事件由 watcher 线程在 debounce 周期（300ms）结束后 diff 并广播。
- 300ms 内的多次写入会合并为一次事件批次（只 diff 最终状态）。
- 语义等价但格式不同的变更（如纯排版调整）diff 结果为空，不广播。
- 这是最终一致模型，非强一致：Console 写入成功不代表数据面已生效；
  但 Console 自身的后续读取直接读文件，read-your-writes 对 Console 成立。

---

## 5. 数据面消费

### 5.1 消费流程（先订阅后加载 + 持续消费）

```rust
// ConfigStoreService::start_service
//
// Pingora 的 Service::start_service 返回 ()，因此启动错误在 ControlPlaneService
// 内完成日志记录与收口：init_config_store 返回 Result；失败时调用 gateway.shutdown()，
// 网关保持 ready=false，数据面统一返回 503，不再 process::exit(1)。
// CachedConfigStore 构造内部已固定“先 subscribe 后 load”，避免启动窗口漏事件。
let init = init_config_store(&gateway, spec, startup_discovery, &shutdown_token).await;
let init = match init {
    Ok(init) => init,
    Err(e) => {
        log::error!("控制面启动失败，网关保持未就绪并停止后台任务: {:?}", e);
        gateway.shutdown();
        return;
    }
};
gateway.apply_dynamic(initial).await?;

// 持续消费变更
loop {
    tokio::select! {
        result = rx.recv() => {
            match result {
                Ok(events) => {
                    // 增量重建：按 ConfigEvent 类型选择性重建（见 §5.2）
                    // 运行期加载失败只 log、保留旧配置继续服务。
                    match store.load_config().await {
                        Ok(config) => self.gateway.apply_config_events(config, &events).await,
                        Err(e) => log::error!("加载配置失败，保留旧配置继续服务: {:?}", e),
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    log::warn!("配置事件落后 {} 批，全量恢复", n);
                    // 事件丢失时无法判断变化维度，走 apply_dynamic 全量恢复。
                    // 恢复失败也只 log 不退出循环：下一次事件/Lagged 仍可触发重试。
                    // 若在此处退出循环，配置变更将永远不再被应用且无告警。
                    match store.load_config().await {
                        Ok(config) => self.gateway.apply_dynamic(config).await,
                        Err(e) => log::error!("Lagged 恢复时加载配置失败，保留旧配置继续服务: {:?}", e),
                    }
                }
                Err(broadcast::error::RecvError::Closed) => {
                    log::warn!("配置事件通道已关闭，监听服务退出");
                    break;
                }
            }
        }
        _ = shutdown.changed() => {
            log::info!("配置监听服务收到停机信号，退出");
            break;
        }
    }
}
```

### 5.2 增量重建（`apply_config_events`，已实现）

收到事件批次后，按 `ConfigEvent` 类型判断哪些维度需要重建，**未涉及维度直接复用旧 state 的 `Arc`（指针 clone，零拷贝），仅重建变化部分**。路由树仍为「全量构建 + `ArcSwap` 原子替换」（Radix Tree 不做原位增删），但**仅在路由相关事件时才重建**，Service 配置变更不再触发路由树重建。

`GatewayState` 四个 `Arc` 字段的维度依赖：

| 维度 | 重建触发事件 |
|---|---|
| `route_registry` + `plugin_cache`（耦合：plugin_cache 依赖路由插件） | `Route*` / `GlobalPlugin*` / `McpService*` / `FullReload` |
| `tls_cert_manager` | `Certificate*` / `Domain*` / `FullReload` |
| `mcp_registry` | `McpService*` / `FullReload` |
| LB 策略 + health_check（独立于 state，经 `apply_policies` / `apply_health_check_configs`） | `Service*` / `FullReload` |

```rust
pub async fn apply_config_events(&self, config: DynamicConfig, events: &[ConfigEvent]) {
    // 按事件类型判定各维度是否需要重建
    let need_route = events.iter().any(|e| matches!(e,
        RouteCreated(_) | RouteUpdated(_) | RouteDeleted(_)
        | GlobalPluginUpserted(_) | GlobalPluginDeleted(_)
        | McpServiceUpserted(_) | McpServiceDeleted(_) | FullReload(_)));
    let need_tls = events.iter().any(|e| matches!(e,
        CertificateUpserted(_) | CertificateDeleted(_)
        | DomainUpserted(_) | DomainDeleted(_) | FullReload(_)));
    let need_mcp = events.iter().any(|e| matches!(e,
        McpServiceUpserted(_) | McpServiceDeleted(_) | FullReload(_)));
    let need_lb  = events.iter().any(|e| matches!(e,
        ServiceUpserted(_, _) | ServiceDeleted(_) | FullReload(_)));

    // 选择性重建：未涉及维度复用 prev 的 Arc（零拷贝）；远程 OpenAPI 拉取已改为异步
    // reqwest（fetch_remote_openapi().await），仅 OpenAPI 解析等阻塞/CPU 工作在 spawn_blocking 执行
    let prev = self.state.load_full();
    let new_state = spawn_blocking(move || try_rebuild_state_selective(
        &config, &discovered, default_paths, &prev,
        need_route, need_tls, need_mcp)).await?;

    self.base_config.store(config_arc);
    self.state.store(new_state);   // ArcSwap 原子替换整体 state

    if need_lb { /* apply_policies + apply_health_check_configs */ }
}
```

`try_rebuild_state_selective` 的核心契约：未涉及维度 `prev.xxx.clone()`（`Arc` 指针复制），涉及维度重新构建。单元测试 `test_try_rebuild_state_selective_reuses_unchanged_dimensions` 用 `Arc::ptr_eq` 断言「未变复用、变化重建」。

**增量日志**：重建日志只输出本次实际重建的维度与事件类型，而非 `routes=N` 这种与本次变更无关的全量计数：

```
收到配置变更事件 1 个:DomainUpserted,增量应用
网关增量热更新:重建维度[TLS证书管理器],合并后路由总数 5 (base 显式 3 条, 自动发现服务 2 个)
```

**Lagged 兜底**：broadcast 通道缓冲有限，消费方落后过多会收到 `Lagged(n)`（早期事件被覆盖）。此时无法判断变化维度，走 `apply_dynamic` 全量恢复（行为等价于原 watch 全量推送）。正确性靠「Lagged -> 全量恢复」兜底，不丢配置；重建幂等，重复事件无害。

增量重建前置条件--**事件顺序必须与写入提交顺序一致**，否则同一实体的两次更新可能以旧覆新（A 先提交、B 后提交，但 B 先广播、A 后广播，数据面最终停留在 A 的旧内容）。保证手段：
- 进程内：MySQL 后端用 `event_order` 本地锁（持锁范围覆盖「事务提交 -> 事件广播」，见 §7.2/§7.3），File/Nacos 后端的 watcher 单线程 diff 天然有序。
- 多写者（多实例 Console 共享 MySQL）：进程间广播顺序无法协调，需要事件携带 version、消费方丢弃旧版本，或部署上约定单写者。
- 批次内：File 后端的退化规则已保证细粒度事件与 FullReload 不会同批出现；消费方按批次顺序应用即可。

---

## 6. Console 迁移

### 6.1 AppState 变更

```rust
pub struct AppState {
    pub config_store: Arc<dyn ConfigStore>,
    pub runtime: Arc<Gateway>,
    pub system_info: Arc<SystemInfo>,
    pub metrics: Arc<ConsoleMetrics>,
    // JWT 签名/验签密钥（EncodingKey / DecodingKey 等）
    // 8 个应用服务实例（路由、服务、全局插件、域名、证书、MCP、用户、系统等）
    // metrics_cache（/api/system/metrics 共享快照缓存）
}
```

（说明：当前 `AppState` 已移除早期 `accounts` / `sessions` 内存会话字段，认证演进为 JWT，业务逻辑下沉至 8 个应用服务实例并通过 `runtime: Arc<Gateway>`、`metrics: Arc<ConsoleMetrics>` 与 `metrics_cache` 协作。）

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

// 业务上必须拒绝重复创建（严格 create 语义）：闭包返回 Err -> modify_all 整体不落盘，
// 「检查存在性 + 写入」在任何后端上都是原子的，无竞态窗口。
pub async fn create_route_strict(State(state): State<Arc<AppState>>, Json(payload): Json<...>) {
    let new_route = frontend_to_route_def(&payload)?;
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            if config.routes.iter().any(|r| r.id == new_route.id) {
                anyhow::bail!("路由 ID [{}] 已存在", new_route.id);
            }
            config.routes.push(new_route);
            Ok(())
        }))
        .await;
    // 错误区分：业务冲突（"已存在"，可按消息或自定义错误类型判别）-> bad_request；
    // 其余（校验失败/IO 失败）-> 对应错误码。
    ...
}

// 路由插件启停（嵌套修改）：闭包在后端保护域内执行（File 全程写锁 / MySQL 行级
// SELECT ... FOR UPDATE），读-改-写全程原子。不再需要 handler 在锁外 load 路由
// 再 upsert 整条路由——那个模式与并发 update_route 之间仍会丢失更新。
pub async fn update_route_plugin(State(state): State<Arc<AppState>>, Json(payload): Json<...>) {
    let found = state
        .config_store
        .update_route_with(&route_id, Box::new(move |route| {
            route.plugins.retain(|p| p.name != plugin_name);
            if payload.enabled {
                route.plugins.push(PluginDefinition { name: plugin_name, args, order: payload.priority });
            }
            Ok(())
        }))
        .await?;
    if !found {
        return not_found(format!("未找到路由: {}", route_id));
    }
    ...
}
```

### 6.3 迁移清单

| Handler | 旧模式 | 新模式 |
|---------|--------|--------|
| create_route / update_route | load + push/replace + save | upsert_route()（返回 is_new） |
| delete_route | load + retain + save | delete_route(id) |
| update_route_plugin | load + 嵌套修改 + save | update_route_with(id, 闭包)（读-改-写全程原子） |
| update_service_config | load + insert + save | upsert_service(name, cfg) |
| update_global_plugin | load + replace + save | upsert_global_plugin(plugin) |
| create_domain / delete_domain | load + push/retain + save | upsert_domain() / delete_domain() |
| create/delete_tls_certificate | 同上 | upsert_certificate() / delete_certificate() |
| create/update/delete_mcp_service | 同上 | upsert_mcp_service() / delete_mcp_service() |
| 多实体联合修改 | 多次 load + save | modify_all(闭包)（全量原子 read-modify-write，闭包 Err -> 整体不落盘） |
| 严格拒绝重复创建 | load + 检查 + save（有竞态窗口） | modify_all(闭包内检查，重复则 Err)（检查与写入同原子域） |

---

## 7. 数据库后端实现（MySQL 5.7 兼容）

> **当前实现演进说明**：现行代码（`crates/galax-config/src/store/mysql/mod.rs`）已将 MySQL 后端重构为**单表版本化 JSON 快照**方案（表名 `config_snapshots`）：
> - 写路径在事务内通过 `SELECT ... FOR UPDATE` 锁定最新快照行，执行 `modify_all` 闭包与全量校验后递增 `version` 写回 JSON 快照；
> - 变更感知由后台轮询 `version` 驱动，与 `CachedConfigStore` 配合生成 `ConfigNotification`；
> - 下文 §7.1–§7.3 描述的多表拆分与行级 CRUD 方案仅保留作历史演进参考。

### 7.1 表结构设计

以 MySQL 5.7 为基准，避免 8.0+ 特有功能（窗口函数、CTE、JSON_TABLE、函数索引等）。
JSON 嵌套结构统一用 TEXT 列存储，应用层序列化/反序列化。

```sql
-- ============================================================
-- 配置元信息（全局版本号 + 全量写串行化行锁）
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
    CONSTRAINT fk_domains_cert FOREIGN KEY (certificate_id) REFERENCES certificates(id) ON DELETE RESTRICT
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
| 写串行化模型 | 全量写（modify_all）先 `SELECT ... FROM config_meta FOR UPDATE` 取全局行锁，再在**同一事务内读全量 → 闭包 → validate → 写回 → 版本自增 → 提交**，读到的一定是加锁后的最新状态，杜绝 v8「写入锁外旧快照」的丢失更新。行级 CRUD 依赖行自身排他锁，且其 `UPDATE config_meta` 同样隐式取该行排他锁，因此与 modify_all 天然互斥。**跨进程（多实例 Console 共享 MySQL）同样安全**——行锁由 MySQL 跨连接仲裁 |
| version 列定位 | 写相关表（routes/services/mcp_services）及 config_meta 的 version 用于审计追踪，并为未来多实例乐观锁预留；**当前写入正确性不依赖 version 比对**（依赖上述行锁串行化），不要误读为已实现乐观锁 |
| ON DELETE RESTRICT (domains.certificate_id) | 与 File 后端全量校验语义统一：有域名引用证书时拒绝删除（File 后端 validate 即此行为）。若用 SET NULL，删证书会把域名静默降级为无证书，两个后端语义分叉。Console 需先解绑域名再删证书；store 层将 FK 违例映射为友好错误 |
| MySQL 行级 CRUD 的校验分层 | 实体级校验（id/uri 非空、MCP 保留字/下划线、OpenAPI 来源非空等无需全量配置的规则）由下沉到 galax-model 的校验子集函数（validate_route_entity / validate_mcp_entity）在 store 层调用；交叉校验（base_path 前缀冲突、upstream 须在 services 声明）行级无法完成，依赖 Console handler 前置检查，modify_all 全量路径有 validate() 兜底。残留风险见 §10 |
| 事件广播机制 | 由 `subscribe()` 延迟启动后台 Poller 定时任务（支持随机 Jitter 抖动与超时保护），轮询 `config_meta.version`。检测到 `db_version != local_version` 时读取最新配置并广播 `ConfigEvent::FullReload`。写路径只负责写库与 `bump_version`，彻底解耦写与广播 |
| rows_affected() 语义 | MySQL 连接不得启用 CLIENT_FOUND_ROWS 标志，否则 INSERT ... ON DUPLICATE KEY UPDATE 无实际变更时返回 1 而非 0，导致 is_new 误判。sqlx 默认不启用此标志，实现时确认连接参数。注：因 ON DUPLICATE KEY UPDATE 子句含 version = version + 1，更新分支总有字段变化，实际返回 1（INSERT）或 2（UPDATE） |
| TINYINT(1) 代替 BOOLEAN | MySQL 5.7 的 BOOLEAN 是 TINYINT(1) 的别名，显式写更清晰 |
| DATETIME 代替 TIMESTAMP | TIMESTAMP 有 2038 年上限且受时区影响，DATETIME 更稳定 |
| AUTO_INCREMENT 代替 GENERATED ALWAYS AS IDENTITY | 后者是 MySQL 8.0.13+ / PG 10+ 语法 |
| 避免 CHECK 约束 | MySQL 5.7 解析但忽略 CHECK，用应用层校验替代 |
| 避免窗口函数 / CTE | MySQL 8.0+ 才支持 |

### 7.3 Rust 代码示例（sqlx + MySQL）

```rust
pub struct MysqlConfigStore {
    pool: MySqlPool,
    event_tx: broadcast::Sender<Vec<ConfigEvent>>,
    /// Poller 轮询任务启动标记，防止多次调用 subscribe() 重复启动多个 Poller 协程
    poller_started: AtomicBool,
}

#[async_trait]
impl ConfigStore for MysqlConfigStore {
    async fn load_config(&self) -> Result<DynamicConfig> {
        // 单事务内读取所有表，保证一致性快照（MySQL 默认 REPEATABLE READ）
        let mut tx = self.pool.begin().await?;
        let config = self.load_config_inner(&mut tx).await?;
        tx.commit().await?;
        Ok(config)
    }

    // 全量原子写：事务 + config_meta 行锁 + 事务内 read-modify-write。
    // 与行级 CRUD 通过 config_meta 行锁互相串行化；跨进程同样安全。
    async fn modify_all(&self, modify: ConfigModify<'_>) -> Result<()> {
        let _order = self.event_order.lock().await;
        let mut tx = self.pool.begin().await?;
        // 全局行锁：串行化所有全量写（含其他 Console 实例）
        sqlx::query("SELECT version FROM config_meta WHERE meta_key = 'global' FOR UPDATE")
            .fetch_one(&mut *tx)
            .await?;
        // 加锁后在同一事务内读全量——读到的一定是最新状态，不会写回旧快照
        let mut config = self.load_config_inner(&mut tx).await?;
        modify(&mut config).context("修改配置失败")?; // 闭包 Err -> 回滚，什么都不写
        config.validate()?; // 全量语义校验（含交叉校验），仅此处一次
        self.save_config_inner(&config, &mut tx).await?; // 事务内全量写回各表
        sqlx::query("UPDATE config_meta SET version = version + 1 WHERE meta_key = 'global'")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        // 全量写入后广播 FullReload（仍在 _order 锁内，顺序与提交一致）
        let _ = self.event_tx.send(vec![ConfigEvent::FullReload(config)]);
        Ok(())
    }

    // ===== 行级 CRUD（覆盖默认实现，发挥行级优势）=====

    async fn upsert_route(&self, route: RouteDefinition) -> Result<bool> {
        validate_route_entity(&route)?; // 实体级校验子集（id/uri 非空等）
        let _order = self.event_order.lock().await; // 广播顺序 == 提交顺序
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
        .bind(route.strip_prefix.map(|n| n as i32))
        .bind(route.strip_index.map(|n| n as i32))
        .bind(route.timeout.as_ref().and_then(|t| serde_json::to_string(t).ok()))
        .execute(&mut *tx).await?;

        // MySQL: affected_rows = 1 表示 INSERT，= 2 表示 UPDATE
        let is_new = result.rows_affected() == 1;

        // 全局版本自增（UPDATE 隐式取 config_meta 行排他锁，
        // 与他事务的 modify_all FOR UPDATE 互相串行化）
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
        let _order = self.event_order.lock().await;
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

    // 单路由原位修改：行级 SELECT ... FOR UPDATE，读-改-写全程在事务内。
    async fn update_route_with(&self, id: &str, modify: RouteModify<'_>) -> Result<bool> {
        let _order = self.event_order.lock().await;
        let mut tx = self.pool.begin().await?;
        let Some(row) = sqlx::query_as::<_, RouteRow>(
            "SELECT * FROM routes WHERE id = ? FOR UPDATE")
            .bind(id).fetch_optional(&mut *tx).await?
        else {
            return Ok(false); // 路由不存在，不写入
        };
        let mut route: RouteDefinition = row.into_def()?; // 反序列化（示意）
        modify(&mut route)?;                              // 闭包 Err -> 回滚
        validate_route_entity(&route)?;
        // UPDATE routes SET ... WHERE id = ?（行锁已持有）
        // ...（绑定写回，version = version + 1）
        sqlx::query("UPDATE config_meta SET version = version + 1 WHERE meta_key = 'global'")
            .execute(&mut *tx).await?;
        tx.commit().await?;
        let _ = self.event_tx.send(vec![ConfigEvent::RouteUpdated(route)]);
        Ok(true)
    }

    // ... 其余行级 CRUD 同理（实体级校验 + event_order 锁 + 事务 + 提交后广播）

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
| ConfigSource (trait) | ConfigStore | crates/galax-config/src/store/contracts |
| FileConfigSource | FileConfigStore | crates/galax-config/src/source/file.rs -> store/file.rs |
| NacosConfigSource | NacosConfigStore | crates/galax-config/src/source/nacos.rs -> store/nacos.rs |
| config_source (字段) | config_store | AppState、Gateway、ConfigSourceService 等 |
| ConfigSourceService | ConfigStoreService | crates/galax-core/src/control/config_store.rs |
| source.rs (模块文件) | store.rs | crates/galax-config/src/store/contracts |
| source/ (模块目录) | store/ | crates/galax-config/src/ |
| watch() 方法 | 删除（由 subscribe() 替代） | trait 定义及所有调用处 |
| save_config() 方法 | 删除（写操作统一走 modify_all + CRUD，见 §3.1） | trait 定义及所有调用处 |
| （新增）modify_all() / update_route_with() | 原子写入口 / 单路由原位修改 | crates/galax-config/src/store/contracts |
| DynamicConfigExt::validate() | DynamicConfig::validate()（inherent method），并拆出 validate_route_entity / validate_mcp_entity 等实体级校验子集函数供行级 CRUD 复用 | crates/galax-config/src/dynamic.rs -> crates/galax-model/src/config.rs |

### 8.2 迁移步骤

1. 将 DynamicConfigExt::validate() 下沉为 galax-model 中 DynamicConfig 的 inherent method，并拆出实体级校验子集函数；galax-config 保留 trait 委托与 re-export
2. 新建 crates/galax-config/src/store/contracts，定义 ConfigEvent + ConfigModify/RouteModify 类型别名 + ConfigStore trait（load_config / modify_all / subscribe + CRUD 默认实现 + update_route_with，无 watch、无 save_config）
3. 删除 crates/galax-model/src/source.rs，更新 lib.rs 导出
4. FileConfigSource -> FileConfigStore，实现 ConfigStore：load_config + modify_all（Mutex 全程持锁 + write_atomic 原子落盘）+ subscribe + 构造时启动 watcher；CRUD 直接用 trait 默认实现
5. NacosConfigSource -> NacosConfigStore，实现 ConfigStore：modify_all（本地写锁横跨 get→publish，Nacos 操作加 5s timeout）+ subscribe（收到推送后 diff 产事件）；CRUD 用默认实现
6. 全局替换引用：ConfigSource -> ConfigStore，config_source -> config_store；删除所有 watch() / save_config() 调用
7. 数据面控制面改为消费 subscribe()：CachedConfigStore 内部先 subscribe 后 load_config；启动失败记录错误、取消网关令牌并保持未就绪，数据面返回 503；收到事件 -> apply_config_events 增量重建；Lagged -> apply_dynamic 全量恢复；恢复失败只 log 并由脏维度定时重试
8. Console AppState 改用 Arc<dyn ConfigStore>；handlers 迁移到 CRUD / update_route_with / modify_all（严格 create、多实体联合修改）
9. 编译验证 + 测试（含 watcher 生命周期变更对现有 watch 测试的影响，见 §4.4）

---

## 9. 实施计划

| 阶段 | 内容 | 改动范围 |
|------|------|----------|
| P0 | validate() 下沉（含实体级校验子集拆分）+ 定义 ConfigEvent + ConfigStore trait（单 trait、单通知通道、modify_all 原子写入口） | crates/galax-model/src/config.rs + crates/galax-config/src/store/contracts（新增，替代 source.rs） |
| P1 | File 后端实现（Mutex + modify_all + 临时文件原子写 + watcher diff + subscribe） | crates/galax-config/src/store/file.rs |
| P2 | Nacos 后端重命名 + 适配（modify_all 全程持锁 + 5s timeout + subscribe） | crates/galax-config/src/store/nacos.rs |
| P3 | 全局重命名 ConfigSource -> ConfigStore，删除 watch() 与 save_config() | 所有引用处 |
| P4 | 数据面改为消费 subscribe()（增量重建，启动失败受控降级为 503，CachedConfigStore 内部先 subscribe 后 load） | crates/galax-core/src/control/config_store.rs |
| P5 | Console 迁移到应用服务层 + modify_all | apps/galax-console/src/handlers/*.rs、apps/galax-console/src/application/*.rs |
| P6 | 数据面增量重建（按 ChangeMask 选择性重建） | crates/galax-core/src/engine/mod.rs |
| P7（已重构为单表快照） | MySQL 后端（单表 `config_snapshots` 版本化 JSON 快照 + `FOR UPDATE` 事务 `modify_all` + `version` 轮询） | crates/galax-config/src/store/mysql/mod.rs |
| P8（可选） | 基于 version 的多实例乐观锁、其他后端（PostgreSQL/etcd）、MCP 全局配置 CRUD | crates/galax-model/src/config.rs、galax-config |

---

## 10. 兼容性与风险

- 单 trait + 单通道：不保留 ConfigSource 和 watch()，一步到位。
- 写入口收敛：删除 trait 的 save_config()，外部写操作一律走 CRUD / modify_all；modify_all 闭包返回 Err 则整体不落盘。Console「多实体联合修改」与「严格 create」均通过 modify_all 闭包表达，不再直接触碰全量写。
- File 后端语义不变 + 原子写修复：CRUD 内部仍是全量读写 YAML（Mutex 全程保护，默认实现委托 modify_all 天然原子）；落盘改为同目录临时文件 + rename（Linux rename 原子），修复 watcher 读半截文件的遗留问题。
- Nacos 后端：与 File 同模式（modify_all + subscribe + diff 产事件）。持锁跨网络：modify_all 持锁期间包含 Nacos 网络调用（get + publish），服务端响应慢会阻塞并发写，实现时给 Nacos 操作加 timeout（建议 5s）。
- Nacos 外部写者风险（新增）：本地写锁只串行化本进程的写。另一进程或人工在 Nacos 控制台直接发布同一 data_id 时，modify_all 的「get→改→publish」可能覆盖外部写入。部署要求上约定单写者；如需严格防护，未来可引入 Nacos CAS 发布（cas_md5 乐观校验），本期不展开。
- watcher 生命周期契约变更：现有「所有接收端 drop 后退出 watcher 线程 / 注销 Nacos listener」的契约不再适用——watcher/listener 随 store 构造启动、随进程存活（broadcast send 失败只表示当前无接收方，之后仍可能有订阅者）。依赖 drop(rx) 收尾的现有测试需迁移。
- broadcast 语义（表述修正）：通道不保证单个消费方不丢事件，缓冲（建议 64 批，每批 Vec<ConfigEvent>）溢出时慢消费方收到 Lagged，必须 load_config 全量恢复；正确性由消费方契约兜底，而非通道。
- 数据面启动失败：启动阶段（构造 store / subscribe / 初始 load / 首轮 apply）失败时记录完整错误并取消网关令牌，`ready=false` 期间数据面统一返回 503；不调用 `process::exit(1)`，避免绕过异步日志刷盘。运行期加载失败与 Lagged 恢复失败仅 log、保留旧配置，并通过脏维度定时重试收敛。
- 增量重建事件顺序：进程内由 event_order 锁（MySQL）/ watcher 单线程（File/Nacos）保证广播顺序 == 提交顺序；多写者进程需事件携带 version 丢弃旧版本或约定单写者（见 §5.2）。
- MySQL 多实例安全：行锁由 MySQL 跨连接仲裁，modify_all 的事务内 read-modify-write + config_meta FOR UPDATE 使多实例 Console 共享同一 MySQL 时全量写与行级写互不丢更新；version 列当前仅用于审计与未来乐观锁预留，不参与正确性。
- PartialEq 风险（修正）：RouteDefinition 无法直接 derive(PartialEq)——Predicates → HeaderMatch::Regex(RegexSpec) 含编译后的 Regex（无 PartialEq），须先为 RegexSpec 手写 PartialEq（比较 pattern）再逐层 derive；diff 实现先按 §4.5 表格手动比较。ServiceConfig 各字段均已有 PartialEq，可直接 derive。
- MCP 行级校验残留风险：MySQL 行级 CRUD 只跑实体级校验子集；交叉校验（base_path 冲突、upstream 须在 services 声明）依赖 Console handler 前置检查，modify_all 全量路径有 validate() 兜底。直连 DB 的写入可绕过这些约束，非法 MCP 配置将推迟到运行期暴露——部署上禁止绕过 store 直改配置库。
- 后端删证书语义统一：domains.certificate_id 外键改为 ON DELETE RESTRICT，与 File 后端 validate「有域名引用则拒删」一致；Console 删证书返回 FK 违例时提示先解绑域名。
- 重命名风险：全局替换涉及多处引用，需一次性完成避免编译中断。
- validate() 边界：galax-model 仅保留纯类型 `ConfigValidationError`，不依赖 tokio / async-trait；galax-config 在持久化边界映射为 `StoreError::Validation`。parse_yaml 依赖 yaml_serde，保留在 galax-config。
- MySQL delete 幂等：delete 操作对不存在的记录返回 Ok 但不发事件（检查 rows_affected），与 File 后端 diff 行为一致。

---
