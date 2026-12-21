# Galax ACME 自动证书签发与续签设计文档

本文档阐述 Galax 基于 RFC 8555（ACME v2，如 Let's Encrypt）的自动 TLS 证书签发、续签评估、HTTP-01 / DNS-01 挑战协同、防并发与坏 Nonce 重试以及与数据面动态 SNI 热加载的集成机制。

---

## 1. 设计目标与架构分工

在多副本网关集群中，如果让每个数据面节点各自向 CA 发起证书申请，会导致挑战响应不一致、触发 CA 速率限制以及配置漂移。Galax 采用**控制面集中签发、配置中心原子分发、数据面被动消费**的严格分工：

- **控制面集中引擎（`apps/galax-console/src/application/tls/acme/`）**：由 `galax-console`（按职责拆分为 `mod.rs`、`protocol.rs`、`state.rs`、`dns_provider.rs`）统一执行 RFC 8555 协议状态机、密钥/CSR 生成、挑战写入与证书持久化。
- **数据面零状态响应（`crates/galax-core/src/proxy/filter.rs` & `tls.rs`）**：数据面仅持有独立的 `ArcSwap<HashMap<String, String>>`（`acme_challenges`）响应 HTTP-01 验证请求，并在证书落地后通过 `TlsCertificateManager::rebuild_incremental` 增量无锁热加载，未变更证书直接复用现有 OpenSSL `SslContext`。

```mermaid
sequenceDiagram
    participant Admin as 管理员 / 定时任务
    participant Console as galax-console (ACME 引擎)
    participant Store as 动态配置中心 (ChangeMask::TLS)
    participant Data as 数据面节点集群
    participant CA as ACME CA (如 Let's Encrypt)

    Admin->>Console: POST /api/tls-certificates/acme/issue
    Note over Console: 获取 certificateId 并发互斥守卫 + 清扫过期挑战
    Console->>CA: newAccount / newOrder / authorizations
    alt HTTP-01 挑战
        Console->>Store: 写入 acme_http_challenges[token] = key_auth
        Store-->>Data: 热同步至 acme_challenges (跳过 OpenSSL 重建)
        Console->>CA: 通知验证挑战
        CA->>Data: GET /.well-known/acme-challenge/{token}
        Data-->>CA: 200 OK (text/plain key_auth)
    else DNS-01 Webhook 挑战
        Console->>Console: POST Webhook 创建 _acme-challenge TXT 记录并等待传播
        Console->>CA: 通知验证挑战
    end
    Console->>CA: finalize (ECDSA P-256 CSR) 并轮询下载 PEM 证书链
    Console->>Store: 原子写入 certificates 并清理挑战记录
    Store-->>Data: rebuild_incremental 增量热加载新证书
```

---

## 2. 管理 API 与请求模型

ACME 接口挂载在独立管理端 `/api` 路由下，强制管理员权限（`require_admin`）：

| 接口 | 说明 |
| :--- | :--- |
| `GET /api/tls-certificates/acme/renewal-status` | 评估全部托管证书的到期时间、剩余天数及是否进入续签窗口（默认阈值 `DEFAULT_RENEWAL_BEFORE_DAYS = 30` 天） |
| `POST /api/tls-certificates/acme/issue` | 对指定 `certificateId` 发起一次 RFC 8555 签发或续签流程 |

> **当前边界说明**：系统提供续签状态评估接口与按需签发接口，供管理员在控制台点击续签或由外部 Cron/运维任务定时调用；当前版本尚未内置后台自动定时续签调度器与 EAB（External Account Binding）字段。

### `POST /api/tls-certificates/acme/issue` 请求体（JSON `camelCase`）

```json
{
  "certificateId": "prod-api-cert",
  "domains": ["api.example.com", "www.example.com"],
  "email": "ops@example.com",
  "directoryUrl": "https://acme-v02.api.letsencrypt.org/directory",
  "challenge": {
    "type": "http-01"
  }
}
```

使用 DNS-01 Webhook（支持通配符证书如 `*.example.com`）：

```json
{
  "certificateId": "wildcard-example-cert",
  "domains": ["*.example.com", "example.com"],
  "email": "ops@example.com",
  "challenge": {
    "type": "dns-01-webhook",
    "webhook_url": "https://dns-hook.internal/acme",
    "auth_token": "<BEARER_TOKEN>",
    "propagation_wait_secs": 15
  }
}
```

| 字段 | 类型 | 默认值 | 校验与说明 |
| :--- | :--- | :--- | :--- |
| `certificateId` | `String` | 必填 | 目标证书 ID（不存在则新增，存在则原地覆盖更新） |
| `domains` | `Vec<String>` | 必填 | 域名列表（主域名 `domains[0]` 长度上限 `64` 字节，符合 X.509 CN 约束） |
| `email` | `String` | 必填 | ACME 账户联系邮箱（必须包含 `@`） |
| `directoryUrl` | `Option<String>` | Let's Encrypt 生产目录 | `https://acme-v02.api.letsencrypt.org/directory`（测试可切换 Staging 目录） |
| `challenge` | `http-01` \| `dns-01-webhook` | `http-01` | `http-01` 拒绝含 `*` 的通配符域名；`dns-01-webhook` 等待时长默认 `10s`，上限 `300s` |

---

## 3. 挑战协议与数据面协同

### 3.1 HTTP-01 挑战与 TTL 清扫

1. **配置下发**：控制面通过 `store.modify_all_with_mask(ChangeMask::TLS, ...)` 将 `token -> "{token}.{jwk_thumbprint}"` 写入 `DynamicConfig.acme_http_challenges`。
2. **数据面零开销快路径**：数据面 `ProxyEngine` 持有独立的 `acme_challenges: Arc<ArcSwap<HashMap<String, String>>>`。常规无挑战时为空表，请求入口 `handle_request_filter` 一次 O(1) 判空即跳过；非空时拦截 `GET /.well-known/acme-challenge/{token}`（拒绝含 `/` 的异常 token），直接短路返回 `200 OK`、`Content-Type: text/plain; charset=utf-8` 与 `key_auth`，短路来源记为 `"acme_http01"`。
3. **不触发 OpenSSL 重建**：仅 `acme_http_challenges` 变化而证书/域名未变时，`TlsCertificateManager::matches_config` 判定无需重编证书，跳过 OpenSSL `SslContext` 重建。
4. **TTL 自动清扫**：`AcmeRuntimeState` 记录每个 token 的过期时间（`HTTP01_CHALLENGE_TTL = 15 分钟`）；验证结束后立即移除，且每次新签发前调用 `prune_expired_http01_challenges` 清理历史异常中断残留的条目。

### 3.2 DNS-01 Webhook 挑战（`WebhookDnsProvider`）

- 计算 TXT 记录值 `base64url_nopad(SHA256(key_auth))`，记录名 `_acme-challenge.{domain.trim_start_matches("*.")}`。
- **写入记录**：`POST webhook_url`（可选 `Authorization: Bearer <auth_token>`），请求体：
  ```json
  {
    "action": "present",
    "domain": "example.com",
    "recordName": "_acme-challenge.example.com",
    "recordType": "TXT",
    "value": "<base64url_sha256_digest>"
  }
  ```
- 等待 `propagation_wait_secs` 后触发 CA 校验并轮询订单状态；无论成功或失败，最终均发送 `DELETE webhook_url`（`"action": "cleanup"`）清理临时 TXT 记录。

---

## 4. 密钥生成、协议健壮性与安全加固

1. **密钥与 CSR 卸载生成**：账户密钥与域名私钥均采用 **ECDSA P-256**（ES256 JWS 签名，域名私钥以 PKCS#8 PEM 存储，附带全量 SAN DER CSR）；密钥生成与签名等 CPU 密集步骤通过 `tokio::task::spawn_blocking` 卸载，避免阻塞异步运行时。每次签发使用临时账户密钥注册 `newAccount` 获取 `KID`，不落盘持久化账户私钥。
2. **订单轮询与增量热加载**：挑战验证与证书签发轮询最多 `MAX_CHALLENGE_POLL_ATTEMPTS = 30` 次，每次间隔 `2s`；以 `Accept: application/pem-certificate-chain` 下载完整证书链后，通过 `ChangeMask::TLS` 原子 upsert 到配置仓库的 `certificates`，数据面经 `TlsCertificateManager::rebuild_incremental` 无锁热生效（详见 [tls_design.md](./tls_design.md)）。
3. **同证书并发互斥**：`AcmeRuntimeState::acquire_issue_guard(cert_id)` 返回 RAII 守卫 `CertIssueGuard`，拒绝针对同一 `certificateId` 的并发签发请求，防止配置竞态与重复消耗 CA 配额。
4. **Bad Nonce 自动重试**：`AcmeJwsSession` 实时追踪 `Replay-Nonce` 响应头；遇到 `urn:ietf:params:acme:error:badNonce` 时自动刷新 Nonce（优先取响应头，缺失则 `HEAD newNonce`）并重试最多 `MAX_BAD_NONCE_RETRIES = 2` 次。
5. **出站 URL SSRF 与重定向防护**：所有 ACME 端点（Directory / newNonce / newAccount / newOrder / authorization / challenge / finalize / order / certificate）及 DNS-01 Webhook URL 均经过 `galax_common::validate_outbound_url` 校验（强制 HTTPS，仅回环测试地址允许 HTTP，启用 DNS 解析防 Rebinding）；全局单例 `reqwest::Client` 禁用重定向（`Policy::none()`），建连超时 `5s`，单次请求超时 `15s`。
