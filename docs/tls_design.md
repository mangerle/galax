# Galax TLS 设计文档

Galax 网关的 TLS 能力分为两条独立链路:**下游 TLS 终止**(客户端→网关,在网关侧终结 TLS)与**上游 TLS**(网关→后端,到 `https://`/`lbs://`/`wss://` 后端的加密连接)。二者由同一个 Pingora TLS feature 统一打通,但配置入口与作用范围完全不同。本文档覆盖下游 TLS 终止的设计,并说明上游 TLS 的协议决策机制。

---

## 1. 设计目标

- **生产可用入口**:网关可在业务端口终结 TLS,提供 HTTPS 入口,不再只能裸 HTTP。
- **三模式灵活监听**:纯 HTTP、纯 HTTPS、双栈共存三种模式均可通过配置切换,至少启用其一。
- **管理面隔离**:可观测性管理端口(健康检查 + 指标)保持明文 HTTP,不随业务 TLS 一起上 TLS,简化 K8s 探针与 Prometheus 采集。
- **上下游解耦**:下游监听是否 TLS,与到后端走 HTTP 还是 HTTPS 相互独立,不耦合决策。
- **动态路由上游协议可声明**:服务发现衍生的兜底路由也能按服务级配置走 HTTPS 上游,不限于显式路由。
- **静态与动态分离**:下游 TLS(端口/证书)属启动期配置,变更频率极低,需重启生效;上游协议(scheme)属动态配置,可热更新。

---

## 2. TLS 后端选型

Pingora 的 TLS 能力由 feature 开关:`openssl`、`rustls`、`boringssl`、`s2n` 四选一。Galax 选用 **`openssl`**。

| 后端 | 选用理由 / 不选理由 |
| :--- | :--- |
| **`openssl`(选用)** | 项目已通过 `reqwest → native-tls` 依赖系统 OpenSSL;启用 pingora `openssl` feature 复用同一套 `openssl` crate 与系统 `libssl`,**不引入第二套 crypto 栈,不增加构建/运行依赖**。 |
| `rustls` | 纯 Rust、内存安全,但会引入 `aws-lc-rs`/`ring` 等第二套 crypto 栈,与现有 OpenSSL 并存,依赖面扩大。若未来计划移除系统 OpenSSL 依赖可再切换。 |
| `boringssl` | 性能最佳(Cloudflare 自用),但需从源码构建 BoringSSL(CMake/Ninja),构建依赖最重,本项目暂不需要。 |

```toml
# Cargo.toml (workspace)
pingora = { version = "0.8", features = ["proxy", "openssl"] }
```

> **注**:启用 `openssl` feature 后,**下游 TLS 终止**与**上游 TLS 连接**同时生效——前者依赖 `TlsSettings`/`add_tls`,后者依赖 pingora 的 TLS connector,二者共享同一 provider。

---

## 3. 下游 TLS 终止配置

### 3.1 配置形态

对应静态启动配置 `gateway.yaml` 的 `http` 段与 `tls` 段,二者相互独立:

```yaml
# 明文 HTTP 监听配置。
http:
  enabled: true          # 默认 true;设 false 关闭明文端口(纯 HTTPS 模式)
  port: 8000

# 下游 TLS 终止(HTTPS 监听)配置。
tls:
  enabled: true          # 默认 false;启用后在网关侧终结 TLS
  port: 8443             # 必须与 http.port 和 observability.port 不同
  cert: "./certs/server.crt"   # PEM 格式证书路径
  key:  "./certs/server.key"   # PEM 格式私钥路径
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
// galax/src/main.rs
let mut gateway_service = http_proxy_service(&server.configuration, gateway.as_ref().clone());
if config.http.enabled {
    let http_addr = format!("0.0.0.0:{}", config.http.port);
    gateway_service.add_tcp(&http_addr);
}
if config.tls.enabled {
    let tls_addr = format!("0.0.0.0:{}", config.tls.port);
    gateway_service.add_tls(&tls_addr, &config.tls.cert, &config.tls.key)?;
}
```

`add_tls` 内部调用 `TlsSettings::intermediate(cert_path, key_path)`,锁定 [Mozilla Intermediate](https://wiki.mozilla.org/Security/Server_Side_TLS#Intermediate_compatibility_.28recommended.29) 兼容配置(TLS 1.2 + 1.3),不开放自定义版本/套件——这是业界默认的安全基线,避免误配导致弱密码套件。

### 3.4 证书热更新

证书/私钥在**启动期一次性加载**,不支持运行时热更新,变更需重启网关。这是 v1 的边界:

- `add_tls` 的 cert/key 路径在 listener build 时读取一次,Pingora 不监视文件变化。
- 后续如需运行期热更新证书(证书轮换场景),可扩展 `TlsAcceptCallbacks`(`openssl`/`boringssl` 后端支持),在 TLS 握手回调中动态加载证书;`rustls` 后端不支持此回调,这也是选用 `openssl` 的隐性优势之一。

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

> 注:自签名证书(如本仓库 `certs/server.crt`)自身即根,无中间证书,单文件即可。

### 3.6 开发用证书

仓库 `certs/` 目录提供一份自签名的 localhost 开发证书(`server.crt` / `server.key`),便于开箱即用验证 HTTPS 路径,无需自行生成。证书信息与重新生成方式见 `certs/README.md`。

- **仅限本地开发与测试,严禁用于生产**。
- 自签名,客户端需 `curl -k` 跳过校验或导入本地信任库。
- `.gitignore` 已配置:仅保留 `certs/server.crt`、`certs/server.key`、`certs/README.md`,其余证书文件一律忽略,防止误提交生产真实证书。

### 3.7 管理端口为何不上 TLS

可观测性管理端口(`observability.port`,默认 9000)保持明文 HTTP,不随业务 TLS 一起启用 TLS:

1. 管理端口的设计定位是**管理面与数据面隔离**,通过 K8s 网络策略限定仅节点与监控系统可达,不靠 TLS 做访问控制。
2. K8s `livenessProbe`/`readinessProbe` 默认走 HTTP;改 HTTPS 需额外配 `scheme: HTTPS` + 证书校验(自签证书还得 `insecureSkipVerify`),徒增集群侧配置负担。
3. Prometheus scrape 同理,HTTP 是最简路径。
4. 管理端口不承载业务流量,上 TLS 安全收益不抵证书管理复杂度。

---

## 4. 上游 TLS 协议决策

「到后端走 HTTP 还是 HTTPS」与下游监听完全独立,由**路由 `uri` 的 scheme** 决定,解析逻辑在 `galax-router::UpstreamTarget::parse`:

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
| **显式路由**(`gateway-dynamic.yaml` 的 `routes`) | 路由 `uri` 的 scheme(`lb://` vs `lbs://`)直接决定 |
| **动态兜底路由**(服务发现衍生,`merge_routes` 生成) | 服务级配置 `services.<name>` 的 `protocol` + `tls` 字段决定,默认 `http` |

### 4.2 动态兜底路由的 TLS 字段

动态兜底路由由 `merge_routes` 自动生成,此前硬编码 `lb://`(HTTP),使自动发现的服务无法走 HTTPS 上游。现在由 `ServiceConfig` 的 `protocol` + `tls` 两个字段决定:

```yaml
# gateway-dynamic.yaml 的 services 段
services:
  user-service:
    lb_policy: "round_robin"
    protocol: "http"   # http / http2 / websocket
    tls: true          # true 时兜底路由生成 lbs://(HTTPS);默认 false
```

> ⚠️ 注意:早期文档曾记载 `services.<name>.scheme` 字段,该字段**并不存在**;
> serde 对未知键静默忽略,按旧文档配置 `scheme: https` 的 HTTPS 上游声明会被
> 静默丢弃、流量明文上行且无任何报错。请使用 `protocol` + `tls` 字段。

`merge_routes` 生成兜底路由时,按服务名查 `base.services` 取 `protocol`/`tls`:

```rust
// galax-core/src/engine/builder.rs (merge_routes)
let service_cfg = base.services.get(svc);
let (protocol, tls) = service_cfg.map(|s| (s.protocol, s.tls)).unwrap_or_default();
let target = UpstreamTarget::LoadBalance { service_name: svc, is_tls: tls, protocol };
```

**作用范围**:`protocol`/`tls` **仅作用于动态兜底路由**。显式路由的协议始终由其 `uri` scheme 决定,不受此字段影响——避免一份配置两个入口互相覆盖。

**热更新**:随 `services` 段热重载,与 `lb_policy` 同路径:修改 `gateway-dynamic.yaml` 保存后,300ms 内 `ConfigStoreService` 推送新配置,`apply_dynamic` 重建路由树并原子替换,`lbs://` 兜底路由即时生效。

**抑制规则不变**:若显式路由已存在同 URI 的 `lbs://svc`,则 discovered 中 `svc` 的兜底路由被抑制(避免重复),与 `scheme` 取值无关。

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
# gateway-dynamic.yaml:某个后端服务需走 HTTPS 上游
services:
  payment-service:
    lb_policy: "p2c"
    scheme: "https"
```

### 5.2 双栈:HTTP + HTTPS 共存

```yaml
http:
  enabled: true
  port: 8000
tls:
  enabled: true
  port: 8443
  cert: "./certs/server.crt"
  key:  "./certs/server.key"
```

> 双栈模式下两个端口共享路由树与插件链。如需 HTTP→HTTPS 重定向,当前版本不内置,建议在前端 ingress 或负载均衡器做;后续可扩展为 redirect 插件。

---

## 6. 边界与后续

**v1 范围内**:
- 下游 TLS 终止(HTTPS 监听),三模式可切换;
- 上游 TLS(显式路由 `lbs://`/`https://`/`wss://`);
- 动态兜底路由上游协议(服务级 `scheme`)。

**v1 不做(留作后续)**:
- HTTP→HTTPS 重定向(建议前端 ingress 承担,或后续做 redirect 插件);
- 多 SNI 证书热加载(需 `TlsAcceptCallbacks`,openssl/boringssl 后端支持);
- 下游 HTTP/2(ALPN `enable_h2`);
- 客户端 mTLS(`set_client_cert_verifier`);
- 管理端口 TLS。
