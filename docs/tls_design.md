# Galax TLS 设计文档

Galax 网关的 TLS 能力分为两条独立链路:**下游 TLS 终止**(客户端→网关,在网关侧终结 TLS)与**上游 TLS**(网关→后端,到 `https://`/`lbs://`/`wss://` 后端的加密连接)。二者由同一个 Pingora TLS feature 统一打通,但配置入口与作用范围完全不同。本文档覆盖下游 TLS 终止的设计,并说明上游 TLS 的协议决策机制。

> 相关扩展文档：如需了解基于 RFC 8555 的控制面自动证书签发与 HTTP-01 / DNS-01 挑战机制，请参阅 [ACME 自动证书设计文档](./acme_design.md)；如需不终结 TLS 的四层 SNI 透传，请参阅 [L4 透传代理设计文档](./l4_proxy_design.md)。

---

## 1. 设计目标

- **生产可用入口**:网关可在业务端口终结 TLS,提供 HTTPS 入口,不再只能裸 HTTP。
- **三模式灵活监听**:纯 HTTP、纯 HTTPS、双栈共存三种模式均可通过配置切换,至少启用其一。
- **管理面隔离**:可观测性管理端口(健康检查 + 指标)保持明文 HTTP,不随业务 TLS 一起上 TLS,简化 K8s 探针与 Prometheus 采集。
- **上下游解耦**:下游监听是否 TLS,与到后端走 HTTP 还是 HTTPS 相互独立,不耦合决策。
- **动态路由上游协议可声明**:服务发现衍生的兜底路由也能按服务级配置走 HTTPS 上游,不限于显式路由。
- **静态监听与动态证书分离**:下游 TLS 端口和默认证书属启动期配置；动态配置中的证书与域名随运行时快照热更新，在 SNI 回调中即时切换；上游协议(scheme)仍由数据面动态配置控制。

---

## 2. TLS 后端选型

Pingora 的 TLS 能力由 feature 开关:`openssl`、`rustls`、`boringssl`、`s2n` 四选一。Galax 选用 **`openssl`**。

| 后端 | 选用理由 / 不选理由 |
| :--- | :--- |
| **`openssl`(数据面选用)** | Pingora 数据面（下游 TLS 终止与上游 TLS 连接）启用 `openssl` feature，原生支持 `TlsAcceptCallbacks` 动态 SNI 证书切换与 ALPN HTTP/2 协商。 |
| `rustls`（控制面/客户端已启用） | 控制面与外围组件 `reqwest`、`sqlx`、`axum-server` 已启用 `rustls`，避免非数据面链路强绑定系统 OpenSSL 版本；Pingora 数据面保留 OpenSSL 以利用其动态 SNI 回调能力。 |
| `boringssl` | 性能最佳(Cloudflare 自用),但需从源码构建 BoringSSL(CMake/Ninja),构建依赖最重,本项目暂不需要。 |

```toml
# Cargo.toml (workspace)
pingora = { version = "0.9", features = ["proxy", "openssl"] }
```

> **注**:启用 `openssl` feature 后,**下游 TLS 终止**与**上游 TLS 连接**同时生效——前者依赖 `TlsSettings`/`add_tls`,后者依赖 pingora 的 TLS connector,二者共享同一 provider。

---

## 3. 下游 TLS 终止配置

### 3.1 配置形态

对应静态启动配置 `configs/gateway.yaml` 的 `http` 段与 `tls` 段,二者相互独立:

```yaml
# 明文 HTTP 监听配置。
http:
  enabled: true          # 默认 true;设 false 关闭明文端口(纯 HTTPS 模式)
  port: 8000

# 下游 TLS 终止(HTTPS 监听)配置。
tls:
  enabled: true          # 默认 false;启用后在网关侧终结 TLS
  port: 8443             # 必须与 http.port 和 observability.port 不同
  cert: "./configs/certs/server.crt"   # PEM 格式证书路径
  key:  "./configs/certs/server.key"   # PEM 格式私钥路径
```

### 3.2 三种监听模式

| 模式 | `http.enabled` | `tls.enabled` | 监听端口 |
| :--- | :--- | :--- | :--- |
| 纯 HTTP(向后兼容) | `true` | `false` | `http.port` 明文 |
| 纯 HTTPS | `false` | `true` | `tls.port` TLS |
| 双栈共存 | `true` | `true` | `http.port` 明文 + `tls.port` TLS |

校验规则([`GatewayConfig::validate`]):`http.enabled` 与 `tls.enabled` **至少一个为 true**,否则启动报错;所有启用的监听端口(`http.port`、`tls.port`、`observability.port`)两两不同;TLS 启用时 `cert`/`key` 路径非空且文件存在(启动即暴露问题,避免 Pingora listener build 阶段才 panic)。

### 3.3 实现要点

TLS listener 与明文 HTTP listener 挂载到**同一个 `HttpProxyService`** 上,共享路由树与插件链——这是 Pingora `Listeners` 原生支持的多端点能力,无需额外接线:

```rust
// apps/galax/src/lib.rs
let mut gateway_service = http_proxy_service(&server.configuration, gateway.as_ref().clone());
if config.http.enabled {
    let http_addr = SocketAddr::new(config.http.host, config.http.port).to_string();
    gateway_service.add_tcp(&http_addr);
}
if config.tls.enabled {
    let tls_addr = SocketAddr::new(config.tls.host, config.tls.port).to_string();
    let mut settings = TlsSettings::with_callbacks(gateway.tls_acceptor())?;
    if config.tls.h2 {
        settings.enable_h2();
    }
    gateway_service.add_tls_with_settings(&tls_addr, None, settings);
}
```

通过 `TlsSettings::with_callbacks(gateway.tls_acceptor())` 注册动态 SNI 证书回调，并在开启 `tls.h2` 时调用 `settings.enable_h2()` 协商 ALPN HTTP/2，最后经 `add_tls_with_settings` 挂载到同一 `HttpProxyService`。默认采用 Mozilla Intermediate 兼容安全基线（TLS 1.2 + 1.3）。

### 3.4 证书热更新

动态配置中的证书与域名会随配置快照原子替换，TLS 握手回调在每次 SNI 解析时读取最新的 `TlsCertificateManager`，因此证书轮换无需重启网关：

- `configs/gateway.yaml` 的默认监听证书仍作为启动期兜底，修改后需要重启；
- 动态配置中的证书、私钥和域名绑定支持热更新；
- 未匹配到动态证书时继续使用默认证书或回退上下文。

### 3.5 证书链加载

`tls.cert` 字段指向的是**完整证书链** PEM 文件,而非单独的叶子证书。底层加载链路:

```
add_tls(cert_path, key_path)
  → TlsSettings::intermediate(cert_path, key_path)
    → SslAcceptorBuilder::set_certificate_chain_file(cert_path)
      → OpenSSL: SSL_CTX_use_certificate_chain_file()
```

[`SSL_CTX_use_certificate_chain_file`](https://www.openssl.org/docs/man3.0/man3/SSL_CTX_use_certificate_chain_file.html) 从单个 PEM 文件一次性加载整条链,文件内证书顺序要求:

1. **叶子(服务器)证书**在最前;
2. **中间 CA 证书**按签发顺序跟在后;
3. **根 CA 证书**通常省略(客户端信任库自带)。

**为何必须放完整链**:若证书由中间 CA 签发(生产常见),仅放叶子证书会导致客户端拿不到中间证书、无法构建到根的验证路径,握手失败或浏览器报「不安全」。正确做法:

```bash
# 拼接叶子证书 + 中间证书为完整链文件
cat leaf.crt intermediate.crt > server.crt
```

> 注:自签名证书(如本仓库 `configs/certs/server.crt`)自身即根,无中间证书,单文件即可。

### 3.6 开发用证书

仓库 `configs/certs/` 目录提供一份自签名的 localhost 开发证书(`server.crt` / `server.key`),便于开箱即用验证 HTTPS 路径,无需自行生成。证书信息与重新生成方式见 `configs/certs/README.md`。

- **仅限本地开发与测试,严禁用于生产**。
- 自签名,客户端需 `curl -k` 跳过校验或导入本地信任库。
- `.gitignore` 已配置:仅保留 `configs/certs/server.crt`、`configs/certs/server.key`、`configs/certs/README.md`,其余证书文件一律忽略,防止误提交生产真实证书。

### 3.7 管理端口为何不上 TLS

可观测性管理端口(`observability.port`,默认 9000)保持明文 HTTP,不随业务 TLS 一起启用 TLS:

1. 管理端口的设计定位是**管理面与数据面隔离**,通过 K8s 网络策略限定仅节点与监控系统可达,不靠 TLS 做访问控制。
2. K8s `livenessProbe`/`readinessProbe` 默认走 HTTP;改 HTTPS 需额外配 `scheme: HTTPS` + 证书校验(自签证书还得 `insecureSkipVerify`),徒增集群侧配置负担。
3. Prometheus scrape 同理,HTTP 是最简路径。
4. 管理端口不承载业务流量,上 TLS 安全收益不抵证书管理复杂度。

---

## 4. 上游 TLS 协议决策

「到后端走 HTTP 还是 HTTPS」与下游监听完全独立,由**路由 `uri` 的 scheme** 决定,解析逻辑在 `galax_model::UpstreamTarget::parse`:

| 路由 uri 写法 | 到后端协议 |
| :--- | :--- |
| `lb://svc` | HTTP 负载均衡 |
| `lbs://svc` | HTTPS 负载均衡 |
| `http://host` / `https://host` | 直连 HTTP / HTTPS |
| `lb:ws://` / `lb:wss://` | WebSocket 明文 / WS over TLS |
| `ws://` / `wss://` | 直连 WebSocket 明文 / WS over TLS |

启用 `openssl` feature 后,这部分代码**无需任何改动**即自动获得上游 TLS 能力——之前 `is_tls` 配置能解析但运行时是空操作(noop_tls 桩),现在 TLS connector 实装生效。

### 4.1 显式路由 vs 动态兜底路由

| 路由来源 | 上游协议决定方式 |
| :--- | :--- |
| **显式路由**(`configs/gateway-dynamic.yaml` 的 `routes`) | 路由 `uri` 的 scheme(`lb://` vs `lbs://`)直接决定 |
| **动态兜底路由**(服务发现衍生,`merge_routes` 生成) | 服务级配置 `services.<name>` 的 `protocol` + `tls` 字段决定,默认 `http` |

### 4.2 动态兜底路由的 TLS 字段

动态兜底路由由 `merge_routes` 自动生成,此前硬编码 `lb://`(HTTP),使自动发现的服务无法走 HTTPS 上游。现在由 `ServiceConfig` 的 `protocol` + `tls` 两个字段决定:

```yaml
# configs/gateway-dynamic.yaml 的 services 段
services:
  user-service:
    lb_policy: "round_robin"
    protocol: "http"   # http / http2 / websocket
    tls: true          # true 时兜底路由生成 lbs://(HTTPS);默认 false
```

> 注意:早期文档曾记载 `services.<name>.scheme` 字段,该字段**并不存在**;
> 当前配置结构启用了 `deny_unknown_fields`，旧文档中的 `scheme: https` 会在加载时
> 显式报未知字段错误而不会静默生效。请使用 `protocol` + `tls` 字段。

`merge_routes` 生成兜底路由时,按服务名查 `base.services` 取 `protocol`/`tls`:

```rust
// crates/galax-core/src/engine/builder/mod.rs (merge_routes)
let service_cfg = base.services.get(svc);
let (protocol, tls) = service_cfg.map(|s| (s.protocol, s.tls)).unwrap_or_default();
let target = UpstreamTarget::LoadBalance { service_name: svc, is_tls: tls, protocol };
```

**作用范围**:`protocol`/`tls` **仅作用于动态兜底路由**。显式路由的协议始终由其 `uri` scheme 决定,不受此字段影响——避免一份配置两个入口互相覆盖。

**热更新**:随 `services` 段热重载,与 `lb_policy` 同路径:修改 `configs/gateway-dynamic.yaml` 保存后,300ms 内 控制面配置监听循环推送新配置,`apply_dynamic` 重建路由树并原子替换,`lbs://` 兜底路由即时生效。

**抑制规则不变**:若显式路由已存在同 URI 的 `lbs://svc`,则 discovered 中 `svc` 的兜底路由被抑制(避免重复),与服务级 `protocol`/`tls` 取值无关。

---

## 5. 配置示例

### 5.1 典型生产部署:纯 HTTPS 入口

```yaml
http:
  enabled: false         # 关闭明文,仅 HTTPS 入口
tls:
  enabled: true
  port: 8443
  cert: "/etc/galax/certs/server.crt"
  key:  "/etc/galax/certs/server.key"
```

```yaml
# configs/gateway-dynamic.yaml:某个后端服务需走 HTTPS 上游
services:
  payment-service:
    lb_policy: "p2c"
    protocol: "http"
    tls: true
```

### 5.2 双栈:HTTP + HTTPS 共存

```yaml
http:
  enabled: true
  port: 8000
tls:
  enabled: true
  port: 8443
  cert: "./configs/certs/server.crt"
  key:  "./configs/certs/server.key"
```

> 双栈模式下两个端口共享路由树与插件链。如需 HTTP→HTTPS 重定向,当前版本不内置,建议在前端 ingress 或负载均衡器做;后续可扩展为 redirect 插件。

---

## 6. 控制台证书管理契约

控制台围绕 `/api/tls-certificates` 提供严格的 RESTful 证书生命周期管理与安全边界：

- **严格 REST 语义**：
  - `POST /api/tls-certificates`：创建证书，成功返回 `201 Created`，ID 冲突返回 `409 Conflict`；
  - `PUT /api/tls-certificates/{id}`：更新证书，成功返回 `200 OK`，不存在返回 `404 Not Found`；更新时若 `key` 留空，在 `modify_all` 原子闭包内自动保留原有私钥，消除读-改-写 TOCTOU 竞态；
  - `DELETE /api/tls-certificates/{id}`：删除前校验域名引用关系，若仍有域名绑定该证书则拒绝删除（引用保护）。
- **RBAC 权限隔离**：`/api/tls-certificates` 完整管理接口仅限 `admin` 角色访问；面向只读下拉展示的 `/api/tls-certificates/names` 对全员已认证角色开放，避免私钥或完整证书元数据越权暴露。
- **元数据解析与缓存**：证书有效期统一规范为 **ISO-8601 UTC** 时间字符串输出，解析结果基于证书内容 **SHA-256** 哈希做 LRU 缓存，避免高频列表查询重复解析 X.509 PEM。

---

## 6.5 域名级 SNI mTLS（双向客户端证书认证）

除监听器全局 mTLS 外，动态配置中的域名条目支持通过 `client_auth` 字段按 SNI 粒度独立启用客户端双向认证（支持热重载）：

```yaml
domains:
  - host: "mtls.example.com"
    https_mode: "force"
    certificate_id: "srv-cert"
    client_auth:
      mode: "required"            # none | optional | required
      ca_cert: "/etc/ssl/client-ca.pem"  # 磁盘路径或内联 PEM 证书链
      verify_depth: 2             # 可选，范围 1..=16
      forward_headers: true       # 是否向上游透传 X-SSL-Client-* 身份头
```

**安全与热重载实现要点**：
- **单次读盘 `reconcile`**：证书热重载时通过 `TlsCertificateManager::reconcile` 一次性读取证书、私钥与 CA PEM 字节并比对内容 SHA-256 指纹；无变化返回 `Ok(None)`，有变化直接复用内存字节重建 `SslContext`，消除双倍磁盘 IO 与 TOCTOU 窗口。
- **防伪造透传头**：启用 `forward_headers: true` 后，数据面在注入前先循环移除客户端可能伪造的全部 `X-SSL-Client-Verify`、`X-SSL-Client-DN`、`X-SSL-Client-Issuer`、`X-SSL-Client-Serial`、`X-SSL-Client-Fingerprint`、`X-SSL-Client-SAN` 头，再写入经 OpenSSL 验签提取的真实证书摘要。
- **域前置拦截**：`apply_downstream_mtls_identity` 同时比对 TLS `SNI` 与 HTTP `Host`（`:authority`）所属的 mTLS 策略域；二者不一致时直接返回 `421 Misdirected Request`，防止普通 SNI 建连 + 伪造 mTLS `Host` 绕过头剥离。
- **热路径优化**：普通单向 HTTPS 连接（未启用透传且无对端证书/校验错误）直接跳过完整 X.509 解析与 `ColdCtx` 分配。

---

## 7. 边界与后续

**已实现能力**:
- 下游 TLS 终止(HTTPS 监听),纯 HTTP / 纯 HTTPS / 双栈三模式可切换;
- 上游 TLS(显式路由 `lbs://`/`https://`/`wss://`);
- 动态兜底路由上游协议(服务级 `protocol` + `tls: true`);
- HTTP→HTTPS 重定向(域名级 `https_mode: force`);
- 多 SNI 动态证书热加载(`TlsSettings::with_callbacks(gateway.tls_acceptor())`);
- 域名级 SNI mTLS 客户端双向认证、防伪造 `X-SSL-Client-*` 头透传与域前置 `421` 拦截;
- 下游 HTTP/2(ALPN `settings.enable_h2()`)。
- HTTPS 入站 PROXY protocol（v1 / v2）真实源 IP 透传（`tls.proxy_protocol: true` + 必填 `tls.proxy_protocol_trusted_proxies`；通过 `PreTlsProcess` 校验底层 FD 物理对端白名单并重建 `SocketDigest` 写入真实源地址，未开启时零回调开销）。

**暂不纳入(留作后续)**:
- 管理端口 TLS。
