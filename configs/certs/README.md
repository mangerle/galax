# Galax 开发用 TLS 证书

> ⚠️ **仅用于本地开发与测试,严禁用于任何生产环境。**

本目录下的 `server.crt` / `server.key` 是一份**自签名**的 localhost 开发证书,便于开箱即用验证
Galax 网关的下游 TLS 终止(HTTPS 监听)能力,无需自行生成证书即可将 `configs/gateway.yaml` 的
`tls.enabled` 置为 `true` 跑通 HTTPS 路径。

## 证书信息

| 项 | 值 |
| :--- | :--- |
| 类型 | RSA 2048 自签名(issuer == subject) |
| Subject | `O=Galax Dev, CN=localhost` |
| SAN | `DNS:localhost`、`DNS:*.localhost`、`IP:127.0.0.1`、`IP:::1` |
| 有效期 | 10 年(自生成日起) |
| 私钥 | 无口令保护(`server.key`) |

由于是自签名,客户端需跳过证书校验(如 `curl -k`)或将其导入本地信任库,否则握手会因
不可信而失败。这是开发证书的预期行为。

## 重新生成

如需重新生成(例如过期后),执行:

```bash
openssl req -x509 -newkey rsa:2048 -nodes \
  -keyout configs/certs/server.key \
  -out configs/certs/server.crt \
  -days 3650 \
  -subj "/O=Galax Dev/CN=localhost" \
  -addext "subjectAltName=DNS:localhost,DNS:*.localhost,IP:127.0.0.1,IP:::1"
```

## 生产部署须知

生产环境**不要**使用本目录的证书,应使用受信任 CA 签发的证书。Galax 的 `tls.cert` 字段
指向的是**完整证书链文件**(PEM 格式):叶子证书在前,中间 CA 证书在后,按顺序拼接在
同一个文件里。底层调用 OpenSSL 的 `SSL_CTX_use_certificate_chain_file` 一次性加载整条链。

如果你的证书由中间 CA 签发(常见情况),只放叶子证书会导致客户端无法验证链、握手失败。
正确做法示例:

```bash
# 拼接叶子证书 + 中间证书为完整链文件
cat leaf.crt intermediate.crt > server.crt
```

根 CA 证书通常无需放入(客户端信任库自带)。详见 `docs/tls_design.md`。
