# 控制台认证与用户管理设计文档

> **状态**:已评审定稿(2026-07-27)
> **关联**:解决架构评审报告 S1(硬编码 JWT 默认密钥)、S5(控制台密码全程明文)两项高危问题

> **当前实现说明（以现行代码为准）**：
> - 用户账号、审计日志、共享登录限流与节点注册已迁移至独立的管理端 MySQL 数据库（配置项 `console.database`，建表脚本 `sql/console.sql`），不再存放在动态配置快照 `DynamicConfig` 中；配置中心只承载网关运行时配置。
> - 登录限流改为管理端数据库共享存储，支持多控制台副本一致生效。
> - 管理端以独立二进制 `galax-console -c configs/console.yaml` 运行（不再支持嵌入式控制台，配置模型已与网关 `configs/gateway.yaml` 分离，参见 `ConsoleServerConfig` / `NodeRegistrationConfig`）；数据面节点通过 `console.url` 与 `console.token` 注册心跳，节点心跳必须上报本机 IP 与端口，管理端据此生成节点标识与运行态查询地址，并通过受令牌保护的节点内部只读接口查询指标、服务、MCP 与系统信息；连续 5 分钟无心跳的过期节点记录由后台清理任务自动删除。
> - 审计日志默认保留 90 天，由控制台后台任务每小时按创建时间清理超期记录；查询接口 `GET /api/audit-logs` 支持 `limit`、`username` 与 `before_id` 游标分页（返回 `id` 倒序数组，以末条记录的 `id` 作为下一页游标）。
> - 管理端 JWT 鉴权每次请求回查管理端数据库，确保用户删除、改密与角色变更即时撤销（故障时 fail-closed）；当前管理请求量下保持直接查库，后续如需进一步降低库压力可引入带用户版本号的短时缓存。
> - 下文关于 `DynamicConfig.users`、ConfigStore 热更新同步用户及内存限流的描述属于历史设计背景。

---

## 1. 背景与目标

### 1.1 现状问题

当前 `AdminConsoleConfig`(`crates/galax-config/src/startup.rs:292-342`)存在三项安全隐患:

1. **硬编码 JWT 默认密钥**:`DEFAULT_JWT_SECRET` 为公开常量,`jwt_secret` 未配置时回落该常量。任何读过源码的人可伪造管理员 JWT,直接绕过认证。
2. **明文密码**:`ConsoleAccount.password` 明文存储于静态 yaml;登录用 `a.password == payload.password` 明文比对。
3. **默认账户**:`accounts` 为空时回落内置 `admin/admin123`,仅日志 warn。

### 1.2 设计目标

- 消除硬编码默认密钥与默认账户
- 密码以 argon2id 哈希存储,不存明文
- 支持首次启动引导设置管理员密码
- 支持超级用户管理子用户(admin/user 两级权限)
- 支持多节点部署(jwt_secret 与 users 列表全集群共享)

### 1.3 关键决策记录

| 决策点 | 选择 | 说明 |
|---|---|---|
| jwt_secret | 静态配置必填,base64 编码且解码后 ≥32 字节,不配则启动失败 | 多节点各节点配同一值;由用户自行生成随机密钥(如 `openssl rand -base64 32`) |
| 密码存储 | argon2id PHC 编码字符串 | per-user salt 内含于字符串;salt 公开无害,抗爆破靠 argon2id 代价参数 |
| 首个管理员建立途径 | 首次启动引导(`setup/init` 接口) | users 为空时进入未初始化状态 |
| `setup/init` 来源限制 | **不限制**(接受 bind 0.0.0.0 下的抢占窗口) | 见 §6.1 风险标注 |
| `host` 字段 | 新增可选监听地址,默认 `0.0.0.0`,可按需显式收敛到 `127.0.0.1` | |
| 旧 `accounts` 兼容 | **不兼容**,直接删除字段 | 动态配置严格反序列化后，未知 `accounts` 字段会在加载时显式报错 |
| 用户存储位置 | 独立管理端数据库 `console_users` | 与管理端审计/限流/节点注册共用管理端库，与配置中心完全解耦 |
| 权限模型 | admin / user 两级 | 第一版不做细粒度资源权限 |
| 密码强度 | ≥8 位且含字母+数字 | 创建/改密时校验 |

---

## 2. 设计概览

### 2.1 两个独立密钥概念

| | 性质 | 泄露后果 | 存储位置 |
|---|---|---|---|
| **jwt_secret** | 对称签名密钥 | 能伪造任意用户 token(致命) | 静态配置,所有节点同一个 |
| **password_hash** | 单向哈希值 | 只能离线爆破(argon2id 抗爆破) | 动态配置,per-user salt |

二者性质完全不同:jwt_secret 泄露致命,password_hash 泄露可被 argon2id 代价参数抵御。salt 公开(编码在 password_hash 内)不削弱安全,抗爆破靠 argon2id 的慢与内存硬,不靠藏 salt。

### 2.2 用户存储

用户列表作为 `DynamicConfig` 的一个实体段,走现有 `ConfigStore` 抽象:

| 后端 | 多节点 | 说明 |
|---|---|---|
| File | ❌ 单节点 | 本地文件,除非共享文件系统 |
| MySQL | ✅ | 所有节点读同一个库 |
| Nacos | ✅ | 配置中心推送同步 |

多节点部署用 MySQL/Nacos,任一节点 CRUD 用户后通过现有热更新机制(MySQL 轮询 / Nacos 推送 / broadcast 事件)同步全集群。

### 2.3 状态机

```
                    启动(console.enabled=true)
                              │
                     加载 DynamicConfig.users
                              │
                              ▼
                    ┌─────────────────┐
                    │ users 为空?     │
                    └────────┬────────┘
                       Yes   │   No
                    ┌────────┴────────┐
                    ▼                 ▼
            ┌──────────────┐   ┌──────────────┐
            │ Uninitialized│   │  Initialized │
            │ (未初始化)    │   │  (已初始化)  │
            └──────┬───────┘   └──────────────┘
                   │ POST /api/setup/init {username, password}
                   │ (不限制来源 IP;仅 Uninitialized 状态可调)
                   ▼
            ┌──────────────┐
            │  Initialized │◀──── admin CRUD 子用户
            └──────────────┘     (热更新同步全集群)
```

- **Uninitialized**:users 为空。控制台前端显示"设置管理员密码"引导页。`setup/init` 接口可用。
- **Initialized**:users 非空。`setup/init` 接口拒绝(返回 409)。正常登录与用户管理。

---

## 3. 数据模型

### 3.1 静态配置变更（历史嵌入式设计草案）

> 以下代码块描述早期嵌入式控制台方案，仅保留历史背景；现行独立管理端配置为
> `crates/galax-config/src/startup/models/console.rs` 中的 `ConsoleServerConfig` 与
> `ConsoleAdminConfig`（不含 `enabled`/`accounts`，`jwt_secret`、`database`、`token` 由启动校验强制配置）。

```rust
/// 控制台管理服务配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminConsoleConfig {
    /// 是否启用控制台,默认 false。
    #[serde(default)]
    pub enabled: bool,

    /// 控制台服务监听主机地址,默认 "0.0.0.0"(仅需本机访问时显式配置 "127.0.0.1")。
    #[serde(default = "AdminConsoleConfig::default_host")]
    pub host: IpAddr,

    /// 控制台服务监听端口,默认 9001。
    #[serde(default = "AdminConsoleConfig::default_port")]
    pub port: u16,

    /// JWT 签名密钥(base64 编码,解码后 ≥32 字节)。必填(enabled=true 时)。
    /// 多节点高可用时各节点必须配置同一值。由用户自行生成随机密钥并填入。
    pub jwt_secret: String,

    /// 可选 TLS 证书 PEM 路径。配置后控制台以 HTTPS 监听(登录密码与会话 token
    /// 不再明文传输);未配置保持 HTTP,生产建议经反代终结 TLS。须与 tls_key 成对。
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
}
```

**删除项**:
- `ConsoleAccount` 结构体(静态配置不再承载用户)
- `accounts: Vec<ConsoleAccount>` 字段
- `DEFAULT_JWT_SECRET` 公开常量
- `effective_jwt_secret()` 回落方法
- `Option<String>` 改为 `String`(必填)

**启动校验**(`validate()` 中,`enabled=true` 时):
- `jwt_secret` 非空,base64 解码成功且 ≥ 32 字节,否则启动失败
- `port` 与业务端口、可观测性端口不冲突(沿用现有校验)

> 动态配置已启用 `deny_unknown_fields`。旧配置中的 `accounts` 字段会在加载时显式报未知字段错误，用户升级时需先删除旧 `accounts` 配置并走首次初始化。

### 3.2 动态配置新增 users 实体(`crates/galax-model/src/config.rs`)

```rust
pub struct DynamicConfig {
    // ... 现有七段(routes/global_plugins/services/certificates/domains/mcp/mcp_services/discovery_sources) ...

    /// 控制台用户列表(随动态配置热更新)。
    /// 为空表示 Uninitialized 状态,控制台进入首次引导流程。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub users: Vec<UserDefinition>,
}

/// 用户角色
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UserRole {
    /// 管理员:可管理用户 + 全部业务配置
    Admin,
    /// 普通用户:仅业务配置,不能 CRUD 用户
    User,
}

/// 控制台用户定义
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserDefinition {
    /// 用户名(唯一键,匹配 ^[a-zA-Z0-9_-]{3,32}$)
    pub username: String,
    /// 角色
    pub role: UserRole,
    /// argon2id PHC 编码字符串(含 per-user salt + 代价参数)。
    /// 示例:$argon2id$v=19$m=19456,t=2,p=1$<base64-salt>$<base64-hash>
    pub password_hash: String,
    /// 创建时间(Unix 秒)
    pub created_at: i64,
    /// 最后修改密码时间(Unix 秒)
    pub updated_at: i64,
}
```

> `UserDefinition` 的 `Debug` 实现:`password_hash` 字段输出 `******`,避免日志泄露哈希值(虽哈希泄露危害有限,但遵循最小披露原则)。

### 3.3 校验(`crates/galax-model/src/config.rs`)

新增 `validate_users(users: &[UserDefinition]) -> Result<()>`:
- username 格式 `^[a-zA-Z0-9_-]{3,32}$`
- username 唯一(不允许重复)
- 若 users 非空,至少含一个 `Admin` 角色
- `password_hash` 非空且为合法 argon2 PHC 格式(用 `argon2::PasswordHash::new` 解析校验)

该校验在 `DynamicConfig::validate()` 中调用,与其他实体的 `validate_route_entity` 等同级。

### 3.4 ConfigStore 扩展(`crates/galax-config/src/store/contracts`)

`ConfigEvent` 新增变体:

```rust
pub enum ConfigEvent {
    // ... 现有 ...
    /// 用户新增或更新
    UserUpserted(UserDefinition),
    /// 用户删除(携带被删用户名)
    UserDeleted(String),
}
```

`ConfigStore` trait 新增默认 CRUD(委托 `modify_all`,与现有实体模式一致):

```rust
/// 新增或更新一个用户(按 username 去重)。返回 Ok(true) 表示新增。
async fn upsert_user(&self, user: UserDefinition) -> Result<bool> {
    let mut is_new = false;
    self.modify_all(Box::new(|config| {
        if let Some(existing) = config.users.iter_mut().find(|u| u.username == user.username) {
            *existing = user;
        } else {
            config.users.push(user);
            is_new = true;
        }
        Ok(())
    }))
    .await?;
    Ok(is_new)
}

/// 删除指定用户名的用户。不存在时静默成功。
async fn delete_user(&self, username: &str) -> Result<()> {
    self.modify_all(Box::new(|config| {
        config.users.retain(|u| u.username != username);
        Ok(())
    }))
    .await
}
```

`diff_configs` 增加 users 段(按 username 匹配,与 routes 同模式):

```rust
// 用户:按 username 匹配
for u in &new.users {
    match prev.users.iter().find(|x| x.username == u.username) {
        Some(old) if old == u => {}
        _ => events.push(ConfigEvent::UserUpserted(u.clone())),
    }
}
for old in &prev.users {
    if !new.users.iter().any(|x| x.username == old.username) {
        events.push(ConfigEvent::UserDeleted(old.username.clone()));
    }
}
```

### 3.5 MySQL 后端(`crates/galax-config/src/store/mysql/`)

新增 users 表(`sql/mysql.sql`):

```sql
-- 与 sql/mysql.sql 保持一致:username 为主键,utf8mb4_bin 精确匹配;
-- 大小写不敏感的重名拒绝在应用层(create_user)完成,避免账号语义歧义。
CREATE TABLE IF NOT EXISTS users (
    username      VARCHAR(32)  NOT NULL PRIMARY KEY COLLATE utf8mb4_bin,
    role          VARCHAR(16)  NOT NULL COMMENT 'admin / user',
    password_hash VARCHAR(255) NOT NULL COMMENT 'argon2id PHC 编码字符串(含 salt)',
    created_at    BIGINT       NOT NULL,
    updated_at    BIGINT       NOT NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
```

`operations.rs` 新增 SELECT/INSERT/DELETE/UPSERT 语句,模式与现有 routes/certificates 实体一致。

> ⚠️ **必须同步新增 users 表的集成测试**(与其它 MySQL 用例一致标 `#[ignore]`,需真实 MySQL 环境手动验证),避免重蹈评审报告 D1-D3 的 schema 漂移覆辙。

---

## 4. 接口设计

### 4.1 公开接口(无需认证)

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/setup/status` | 返回 `{initialized: bool}`。前端据此判断显示引导页或登录页 |
| POST | `/api/setup/init` | 首次初始化。body `{username, password}`。**仅 Uninitialized 状态可调**,Initialized 状态返回 409 |
| POST | `/api/session/login` | 登录,返回 JWT |

### 4.2 认证接口(需 Bearer JWT)

| 方法 | 路径 | 角色 | 说明 |
|---|---|---|---|
| POST | `/api/session/logout` | any | 递增当前用户 `token_version`，立即撤销该用户全部已签发 JWT 会话 |
| GET | `/api/user/info` | any | 当前用户信息（含网关数据面协议/端口） |
| PUT | `/api/user/password` | any | 当前用户校验原密码后自助改密，同步刷新 `updated_at` 吊销旧 token |
| GET | `/api/system/metrics` | any | 网关运行监控指标（异步采集 + 2s 共享快照缓存 + 高基数 Top-N 聚合桶） |
| GET | `/api/system/info` | **admin** | 网关运行时系统信息（含配置源路径/内网地址，限 admin） |
| GET / POST | `/api/users` | **admin** | 用户列表（不含 `password_hash`）/ 严格创建用户（201 Created / 409 Conflict） |
| PUT / DELETE | `/api/users/{username}` | **admin** | 改密码或角色 / 删除用户（禁止删己及最后一个 admin） |
| GET / POST | `/api/tls-certificates` | **admin** | 证书列表（私钥不回显，有效期 ISO-8601 UTC）/ 严格创建证书（201 / 409） |
| PUT / DELETE | `/api/tls-certificates/{id}` | **admin** | 严格更新证书（私钥留空保留原值，防 TOCTOU）/ 删除证书（被域名引用拒删） |
| GET | `/api/tls-certificates/names` | any | 轻量证书 ID 列表（不含 PEM 与私钥），供普通用户在域名管理中安全绑定证书 |
| GET / POST / PUT / DELETE | `/api/discovery-sources[/{id}]` | **admin** | 服务发现源管理（含凭据脱敏、201 创建与 `/toggle` 启停，基础设施敏感配置收归 admin） |
| GET / POST / PUT / DELETE | `/api/domains[/{name}]` | any | 严格创建（201/409）与更新（200/404），校验关联证书存在性，删除前检查路由引用 |
| GET / POST / PUT / DELETE | `/api/routes[/{id}]` | any / 敏感插件需 **admin** | 严格路由 CRUD；创建路由内嵌 `auth`/`security` 分类插件及修改路由敏感插件（`/routes/{id}/plugins/{name}`）仅 admin |
| GET / PUT / DELETE | `/api/services[/{name}[/config]]` | any | 服务列表（2s 快照缓存、支持 `keyword`/`force_refresh`）、轻量名称 `/services/names`、配置更新与孤儿配置清理 |
| GET / PUT | `/api/global-plugins[/{name}]` | GET any / PUT **admin** | 全局插件列表与启停配置（全局影响所有路由，写入仅 admin） |
| GET / POST / PUT / DELETE | `/api/mcp/services[/{id}]` | any | MCP 服务 CRUD（201 创建）与工具明细查询；`local` OpenAPI 源额外限制仅 **admin** 可配 |
| GET | `/api/audit-logs` | **admin** | 审计日志查询，支持 `limit`、`username`、`action`、`method`、`status`、`start_at`、`end_at` 与 `before_id` 游标分页 |
| GET | `/api/nodes/overview` | **admin** | 集群节点治理聚合视图，合并注册节点心跳状态与在线节点 `ConfigApplyStatus` 及集群收敛汇总 |

### 4.3 JWT Claims

```rust
#[derive(Debug, Serialize, Deserialize)]
pub struct Claims {
    /// 用户名
    pub sub: String,
    /// 角色,用于接口鉴权
    pub role: UserRole,
    /// 过期时间(Unix 秒)
    pub exp: u64,
    /// 签发时间(Unix 秒)
    pub iat: u64,
}
```

- `auth_middleware`：解码 JWT 后**回查当前配置中的用户存在性、角色与 `updated_at`**（被删除、降级或改密前的旧 token 立即失效，实现撤销语义）。用户数据复用配置仓库的权威共享快照；当配置源瞬时故障且有历史快照时继续校验历史快照，**若连历史快照都没有则按 fail-closed 拒绝放行并递增 `galax_console_auth_fail_closed_total` 指标**。通过后注入 `CurrentUser { username, role }` 到请求扩展。
- `require_admin` 中间件：校验 `role == Admin`，否则返回 403。挂在用户管理、证书管理、服务发现源与系统信息路由组上。
- `AppState` 与应用层：启动期通过 `AppState::new(AppStateInit)` 一次性初始化全部 8 个应用服务（Route / Domain / Plugin / Service / Discovery / Mcp / Certificate / User），HTTP handler 通过只读借用调用应用层，仅负责请求解析、认证上下文与状态码映射。

### 4.4 响应中的用户 DTO(不含 password_hash)

```rust
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserView {
    pub username: String,
    pub role: UserRole,
    pub created_at: i64,
    pub updated_at: i64,
}
```

`GET /api/users` 返回 `Vec<UserView>`,绝不序列化 `password_hash`。

---

## 5. 关键流程

### 5.1 首次启动初始化

1. **启动**：独立管理端进程 `galax-console -c configs/console.yaml` 校验 `console.jwt_secret`（base64 解码 ≥32 字节）、`console.database` 与 `console.token` 必填项后监听 `console.host:console.port`（默认 `0.0.0.0:9001`）。
2. 管理端数据库 `console_users` 为空 -> `Uninitialized` 状态。
3. 前端访问控制台 -> `GET /api/setup/status` 返回 `{initialized: false}` -> 显示"设置管理员密码"引导页。
4. 用户填用户名+密码 -> `POST /api/setup/init {username, password}`
   - 后端校验：`console_users` 为空（仅未初始化可调），否则 409
   - 校验密码强度（≥8 位含字母+数字）、username 格式
   - `argon2::hash_password(密码, rng)` 生成 PHC 字符串
   - 构造 `UserDefinition { username, role: Admin, password_hash, token_version, created_at, updated_at }`
   - 写入管理端数据库 `console_users`
5. 签发 JWT（含 `sub=username`、`role=Admin` 与 `token_version`），返回前端，进入控制台。
6. **多节点**：各管理端副本共享同一管理端数据库，用户、初始化状态、登录限流与令牌版本直接一致，不依赖 ConfigStore 热更新同步。

### 5.2 登录

1. `POST /api/session/login {username, password}`
2. 后端从 ConfigStore 快照读 users,按 username 查找
3. `argon2::verify_password(输入密码, user.password_hash)` 比对
4. 通过 -> 签发 JWT(sub, role, exp, iat);失败 -> 401
5. **防爆破**:对 `/api/session/login` 加 **用户名 + IP 双维度**速率限制
   (用户名 30 次/5 分钟,IP 20 次/5 分钟;成功登录同时清除两个维度的失败计数)。
   不存在用户的请求也执行一次固定盐 argon2 验证,抹平时延差防用户名时序枚举

### 5.3 用户管理(admin)

- **创建用户**:`POST /api/users {username, password, role}`
  - 校验 username 格式、密码强度、role 合法
  - `argon2::hash_password` -> `upsert_user`
- **改密码/角色**:`PUT /api/users/:username {password?, role?}`
  - 改密码:`argon2::hash_password(新密码)` -> 更新 `password_hash` + `updated_at`
  - 改角色:直接更新 `role`
- **删除用户**:`DELETE /api/users/:username`
  - **禁止删当前登录用户**(返回 409 ConflictErr)
  - **禁止删最后一个 admin**(在 `modify_all` 闭包内校验,违反则 `bail!(ConflictErr)`)
- 所有写操作经 ConfigStore 热更新同步全集群

### 5.4 多节点同步

| 项 | 同步方式 |
|---|---|
| jwt_secret | 静态配置各节点同一个值 -> 任意节点签的 token 全集群有效 |
| users | 管理端独立数据库 `console_users` -> 多控制台副本直接共享同一数据库 |
| 登录验证 | 各节点从本地 ConfigStore 快照读 users 做 verify,无需跨节点调用 |
| 首次初始化 | 仅需在一个节点执行 `setup/init`,users 写入后端后全集群同步进入 Initialized |

### 5.5 会话有效期

沿用现有设计:登录时 `remember` 字段控制,勾选 7 天,否则 1 小时。JWT exp 据此设置。

---

## 6. 安全考量

### 6.1 ⚠️ setup/init 抢占窗口(已接受风险)

**风险**:`setup/init` 不限制来源 IP,监听固定 `0.0.0.0`。在 `Uninitialized` 状态下,任何能访问控制台端口的人都可调用 `setup/init` 抢先设置管理员密码。一旦抢占,合法运维无法再初始化(users 非空后接口返回 409)。

**缓解措施**:
- `setup/init` 仅在 `Uninitialized` 状态可调,初始化完成后接口自动失效(只能用一次)
- 部署后**立即**完成初始化,缩短窗口
- 控制台端口不应直接对公网暴露(通过网络层/防火墙限制访问)
- 若被抢占,运维可直接修改 ConfigStore 后端(如编辑 File 配置文件、或 MySQL 清空 users 表)重置回 `Uninitialized`

**本方案接受此风险**(依据设计决策,不限制来源、不加 bind 字段)。

### 6.2 其他安全项

| 项 | 措施 |
|---|---|
| JWT 密钥 | 必填 ≥32 字节,无默认值,多节点同一值,不进日志 |
| 密码存储 | argon2id PHC,salt 公开无害,抗 GPU 爆破(默认 m=19456 KiB, t=2, p=1) |
| 登录爆破 | login 接口 IP 级速率限制 |
| 越权 | admin-only 接口 `require_admin` 中间件,JWT 携带 role |
| 误删管理员 | 禁止删自己 + 禁止删最后一个 admin(modify_all 闭包内校验) |
| 密码强度 | 创建/改密校验 ≥8 位含字母+数字 |
| 凭据日志 | jwt_secret 不打日志;`UserDefinition` Debug 手写,password_hash 输出 `******` |
| 用户列表泄露 | `GET /api/users` 返回 UserView,绝不序列化 password_hash |
| 旧明文配置 | 不兼容旧 `accounts`；动态配置启用 `deny_unknown_fields`，加载时显式报未知字段错误，升级需删除旧字段并走首次初始化 |

### 6.3 argon2id 参数

采用 OASP 推荐值:

| 参数 | 值 | 说明 |
|---|---|---|
| m (memory) | 19456 KiB (~19 MB) | 内存硬,抗 GPU |
| t (iterations) | 2 | 迭代次数 |
| p (parallelism) | 1 | 并行度 |
| 算法 | argon2id | 混合抗侧信道 + 抗 GPU |

`argon2` crate 的 `Argon2::default()` 已接近此配置,可直接使用或显式指定。

---

## 7. 实现改动清单

| 文件 | 改动 |
|---|---|
| `crates/galax-config/src/startup/models/console.rs` | 现行 `ConsoleServerConfig` / `ConsoleAdminConfig`：`jwt_secret` 为 base64 ≥32 字节必填，`database` 与 `token` 必填，已移除历史 `enabled`/`accounts` 字段 |
| `crates/galax-model/src/config.rs` | 现行用户模型由管理端数据库 `console_users` 承载；`DynamicConfig` 仅保留网关运行时配置 |
| `crates/galax-config/src/store/contracts` | `ConfigEvent` 加 `UserUpserted`/`UserDeleted`;`ConfigStore` 加 `upsert_user`/`delete_user` 默认实现;`diff_configs` 加 users 段 |
| `crates/galax-model/src/lib.rs` | re-export `UserRole`/`UserDefinition` |
| `crates/galax-config/src/store/mysql/operations.rs` | users 表 SELECT/INSERT/DELETE/UPSERT |
| `crates/galax-config/src/store/mysql/rows.rs` | UserRow 映射 |
| `sql/mysql.sql` | 新增 users 建表语句 |
| `crates/galax-config/src/store/mysql/tests.rs` | ⚠️ 新增 users CRUD 集成测试(标 `#[ignore]`,需真实 MySQL 手动验证) |
| `crates/galax-config/src/store/file.rs` | 无需改(users 走 DynamicConfig 通用序列化) |
| `apps/galax-console/.../service.rs` | `AppState`:删 `accounts`,加 `config_store` 读 users;jwt_secret 从配置取 |
| `apps/galax-console/.../handlers/auth.rs` | 登录改 argon2 verify;新增 `setup_status`/`setup_init` handler;Claims 加 role;`require_admin` 中间件 |
| `apps/galax-console/.../handlers/users.rs` | 新增:用户 CRUD handler(列表/创建/改密/删除) |
| `apps/galax-console/.../handlers/mod.rs` | 注册 users handler 模块 |
| `apps/galax-console/.../router.rs` | 路由表加 setup + users 端点;users 路由组挂 `require_admin` |
| `apps/galax-console/.../models.rs` | 新增 `UserView`/`CreateUserRequest`/`UpdateUserRequest`/`SetupRequest` DTO |
| `apps/galax/src/main.rs` | `setup_console` 改传 `jwt_secret`(替代旧 `accounts` + `effective_jwt_secret`) |
| `Cargo.toml` | `galax-console` 加 `argon2` 依赖 |
| `apps/galax-console/frontend` | 新增首次引导页 + 用户管理页;登录页据 setup/status 切换 |

---

## 8. 升级指南(面向已部署用户)

本版本为 **breaking change**:

1. **生成 jwt_secret**:自行生成一个随机密钥(如 `openssl rand -base64 32`,解码后 32 字节),填入 `configs/gateway.yaml` 的 `console.jwt_secret`
2. **删除旧 accounts**:从 `configs/gateway.yaml` 的 `console.accounts` 移除(配置将被忽略,但建议清理)
3. **重启网关**:启动后控制台进入 `Uninitialized` 状态
4. **首次初始化**:浏览器访问控制台 -> 设置管理员用户名+密码 -> 进入控制台
5. **多节点**:只需在一个节点完成初始化,其他节点自动同步
6. **MySQL 后端用户名大小写对齐**:本版本 `users.username` 改用 `utf8mb4_bin`(大小写敏感),与配置层 `String` 比较语义一致,避免 `Admin`/`admin` 在 File 与 MySQL 后端间行为分裂。已部署的 MySQL 库需执行:
   ```sql
   ALTER TABLE users MODIFY username VARCHAR(32) NOT NULL PRIMARY KEY COLLATE utf8mb4_bin;
   ```

---

## 9. 附:密码哈希与 salt 说明

### 9.1 为什么 salt 公开无害

salt 的目的不是保密,而是:
1. **让彩虹表失效**:per-user salt 使预计算的"密码->hash"大表无法复用,必须逐用户重算
2. **相同密码不产生相同 hash**:两个用户都用 `password123`,salt 不同则 hash 不同,无法看出密码相同

这两点只需"salt 每人不同",不需"salt 藏起来"。

### 9.2 真正抗爆破的是 argon2id 代价参数

哈希函数的安全前提:攻击者拿到 hash + salt 仍无法逆推密码。安全性来自:
- 哈希单向性
- argon2id 的慢(迭代)与内存硬(~19MB/次)

对比:

| 算法 | GPU 每秒尝试次数 | 破解 8 位复杂密码 |
|---|---|---|
| SHA256 | ~100 亿次 | 秒级 |
| argon2id(默认参数) | ~1 万次 | 天文数字年 |

攻击者看到 salt 无所谓--本就需要 salt 才能算 argon2id。藏 salt 不会让 argon2 更难破。

### 9.3 PHC 编码字符串自包含

argon2 的 `hash_password` 返回 PHC 标准格式,一个字符串包含算法版本+代价参数+salt+hash:

```
$argon2id$v=19$m=19456,t=2,p=1$Y2hhcnNhbHQ$/hashedvalue...
```

`verify_password(输入密码, 该字符串)` 自动解析 salt 与参数比对。无需单独 salt 列,一个 `password_hash` 字段存完。每用户 salt 不同(argon2 每次哈希自动生成随机盐),编码在各自字符串内。
