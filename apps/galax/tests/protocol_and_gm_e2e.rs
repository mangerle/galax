use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use bytes::Bytes;
use galax_common::proxy_protocol::{
    ProxyProtocolHeader, encode_v1, encode_v2, read_proxy_protocol_exact,
};
use galax_plugin::gm::{
    DEFAULT_SM2_DIST_ID, Sm4Mode, decode_sm4_key, decrypt_field_sm4, hmac_sm3, sm3_digest,
};
use http::{StatusCode, header::CONTENT_TYPE};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use serde_json::{Value, json};
use sm2::dsa::{Signature as Sm2Signature, SigningKey, signature::Signer};
use sm2::pkcs8::{EncodePublicKey, LineEnding};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;

const GALAX_BIN: &str = env!("CARGO_BIN_EXE_galax");

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("定位仓库根目录失败")
}

/// 将测试私钥复制到临时目录并在 Unix 下收紧为 0600。
///
/// Git 仅跟踪可执行位而不保留 0600 权限，CI 检出后 `configs/certs/server.key`
/// 权限为 644，直接引用会触发启动期私钥权限校验失败。
fn prepare_private_key(src: &Path, tmp_dir: &Path) -> PathBuf {
    let dst = tmp_dir.join("server.key");
    fs::copy(src, &dst).expect("复制测试私钥到临时目录失败");
    #[cfg(unix)]
    fs::set_permissions(&dst, fs::Permissions::from_mode(0o600))
        .expect("设置临时测试私钥权限为 0600 失败");
    dst
}

#[derive(Debug)]
struct NoVerify;

impl ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ED25519,
        ]
    }
}

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

fn hex_lower(bytes: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(H[(b >> 4) as usize] as char);
        s.push(H[(b & 0x0f) as usize] as char);
    }
    s
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn build_client_hello(sni: &str) -> Vec<u8> {
    let host_bytes = sni.as_bytes();
    let entry_len = 1 + 2 + host_bytes.len();
    let ext_len = 2 + entry_len;
    let mut exts = Vec::new();
    exts.extend_from_slice(&0x0000u16.to_be_bytes());
    exts.extend_from_slice(&(ext_len as u16).to_be_bytes());
    exts.extend_from_slice(&(entry_len as u16).to_be_bytes());
    exts.push(0x00);
    exts.extend_from_slice(&(host_bytes.len() as u16).to_be_bytes());
    exts.extend_from_slice(host_bytes);

    let mut ch = Vec::new();
    ch.extend_from_slice(&[0x03, 0x03]);
    ch.extend_from_slice(&[0u8; 32]);
    ch.push(0); // session_id len
    ch.extend_from_slice(&2u16.to_be_bytes());
    ch.extend_from_slice(&[0x13, 0x01]);
    ch.push(1);
    ch.push(0);
    ch.extend_from_slice(&(exts.len() as u16).to_be_bytes());
    ch.extend_from_slice(&exts);

    let mut hs = Vec::new();
    hs.push(0x01);
    let hl = ch.len();
    hs.extend_from_slice(&[
        ((hl >> 16) & 0xff) as u8,
        ((hl >> 8) & 0xff) as u8,
        (hl & 0xff) as u8,
    ]);
    hs.extend_from_slice(&ch);

    let mut rec = Vec::new();
    rec.extend_from_slice(&[0x16, 0x03, 0x01]);
    rec.extend_from_slice(&(hs.len() as u16).to_be_bytes());
    rec.extend_from_slice(&hs);
    rec
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn read_http_response<S: AsyncReadExt + Unpin>(stream: &mut S) -> (u16, String, Vec<u8>) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut tmp).await.unwrap();
        assert!(
            n > 0,
            "连接意外关闭，已读 {} 字节: {:?}",
            buf.len(),
            String::from_utf8_lossy(&buf)
        );
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }
    let header_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let status: u16 = header_text
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let lower = header_text.to_ascii_lowercase();
    let mut body = buf[header_end..].to_vec();
    if let Some(cl_line) = lower.lines().find(|l| l.starts_with("content-length:")) {
        let cl: usize = cl_line.split(':').nth(1).unwrap().trim().parse().unwrap();
        while body.len() < cl {
            let n = stream.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(cl);
    } else if lower.contains("transfer-encoding: chunked") {
        let mut raw = body;
        loop {
            if let Some(pos) = raw.windows(5).position(|w| w == b"0\r\n\r\n") {
                body = decode_chunked(&raw[..pos + 5]);
                break;
            }
            let n = stream.read(&mut tmp).await.unwrap();
            if n == 0 {
                body = decode_chunked(&raw);
                break;
            }
            raw.extend_from_slice(&tmp[..n]);
        }
    }
    (status, header_text, body)
}

fn decode_chunked(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < raw.len() {
        let Some(crlf) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let len_str = std::str::from_utf8(&raw[pos..pos + crlf])
            .unwrap_or("0")
            .split(';')
            .next()
            .unwrap()
            .trim();
        let len = usize::from_str_radix(len_str, 16).unwrap_or(0);
        pos += crlf + 2;
        if len == 0 {
            break;
        }
        out.extend_from_slice(&raw[pos..pos + len]);
        pos += len + 2;
    }
    out
}

async fn send_h1(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() || method == "POST" {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    if !body.is_empty() {
        stream.write_all(body).await.unwrap();
    }
    read_http_response(&mut stream).await
}

async fn send_https_with_proxy_protocol(
    port: u16,
    pp_header: &[u8],
    path: &str,
) -> Result<(u16, String, Vec<u8>), String> {
    let mut tcp = TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| format!("connect: {e}"))?;
    tcp.write_all(pp_header)
        .await
        .map_err(|e| format!("write pp: {e}"))?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerify))
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(cfg));
    let server_name = ServerName::try_from("localhost").unwrap();
    let mut tls = connector
        .connect(server_name, tcp)
        .await
        .map_err(|e| format!("tls: {e}"))?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n");
    tls.write_all(req.as_bytes())
        .await
        .map_err(|e| format!("write req: {e}"))?;
    Ok(read_http_response(&mut tls).await)
}

async fn spawn_http_echo_server(port: u16) {
    let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end;
                loop {
                    let Ok(n) = sock.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = p + 4;
                        break;
                    }
                }
                let hdr = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let mut body = buf[header_end..].to_vec();
                let lower = hdr.to_ascii_lowercase();
                if let Some(cl_line) = lower.lines().find(|l| l.starts_with("content-length:")) {
                    let cl: usize = cl_line
                        .split(':')
                        .nth(1)
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap_or(0);
                    while body.len() < cl {
                        let Ok(n) = sock.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        body.extend_from_slice(&tmp[..n]);
                    }
                    body.truncate(cl);
                } else if lower.contains("transfer-encoding: chunked") {
                    let mut raw = body;
                    loop {
                        if let Some(p) = raw.windows(5).position(|w| w == b"0\r\n\r\n") {
                            body = decode_chunked(&raw[..p + 5]);
                            break;
                        }
                        let Ok(n) = sock.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            body = decode_chunked(&raw);
                            break;
                        }
                        raw.extend_from_slice(&tmp[..n]);
                    }
                }
                let mut headers_map = serde_json::Map::new();
                for line in hdr.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        headers_map.insert(k.trim().to_ascii_lowercase(), json!(v.trim()));
                    }
                }
                let resp_body = if hdr.lines().next().unwrap_or("").contains("/sm4-echo") {
                    // 回传上游实际收到的密文头与密文字段（验证 RequestTransform 已加密、ResponseTransform 能解密）
                    let mut obj: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
                    obj["seen_header"] =
                        headers_map.get("x-secret").cloned().unwrap_or(Value::Null);
                    serde_json::to_vec(&obj).unwrap()
                } else {
                    serde_json::to_vec(&json!({
                        "headers": headers_map,
                        "body": String::from_utf8_lossy(&body),
                    }))
                    .unwrap()
                };
                let resp_secret_hdr = headers_map
                    .get("x-secret")
                    .and_then(Value::as_str)
                    .map(|s| format!("X-Secret: {s}\r\n"))
                    .unwrap_or_default();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{resp_secret_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.write_all(&resp_body).await;
            });
        }
    });
}

async fn spawn_h2_grpc_server(port: u16) {
    let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let Ok(mut conn) = h2::server::handshake(sock).await else {
                    return;
                };
                while let Some(Ok((req, mut respond))) = conn.accept().await {
                    tokio::spawn(async move {
                        let ct = req
                            .headers()
                            .get(CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        let te = req
                            .headers()
                            .get("te")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        let path = req.uri().path().to_string();
                        let mut body_stream = req.into_body();
                        let mut req_bytes = Vec::new();
                        while let Some(Ok(chunk)) = body_stream.data().await {
                            let _ = body_stream.flow_control().release_capacity(chunk.len());
                            req_bytes.extend_from_slice(&chunk);
                        }
                        if path.contains("TrailersOnly") {
                            let resp = http::Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "application/grpc+proto")
                                .header("grpc-status", "12")
                                .header("grpc-message", "unimplemented")
                                .body(())
                                .unwrap();
                            let _ = respond.send_response(resp, true);
                            return;
                        }
                        let resp = http::Response::builder()
                            .status(StatusCode::OK)
                            .header(CONTENT_TYPE, "application/grpc+proto")
                            .header("x-seen-ct", ct)
                            .header("x-seen-te", te)
                            .body(())
                            .unwrap();
                        let Ok(mut send) = respond.send_response(resp, false) else {
                            return;
                        };
                        let _ = send.send_data(Bytes::from(req_bytes), false);
                        let mut trailers = http::HeaderMap::new();
                        trailers.insert("grpc-status", "0".parse().unwrap());
                        trailers.insert("grpc-message", "ok".parse().unwrap());
                        let _ = send.send_trailers(trailers);
                    });
                }
            });
        }
    });
}

async fn spawn_l4_echo_server(port: u16) {
    let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if sock.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
                let _ = sock.shutdown().await;
            });
        }
    });
}

fn sign_api_payload(
    app_key: &str,
    ts: &str,
    method: &str,
    host: &str,
    path: &str,
    query: &str,
    body_digest: Option<&str>,
) -> Vec<u8> {
    let mut s = format!("{app_key}\n{ts}\n{method}\n{host}\n{path}\n{query}");
    if let Some(d) = body_digest {
        s.push('\n');
        s.push_str(d);
    }
    s.into_bytes()
}

#[tokio::test]
async fn protocol_and_gm_end_to_end() {
    let http_port = free_port();
    let tls_port = free_port();
    let tls_untrusted_port = free_port();
    let obs_port = free_port();
    let l4_trusted_port = free_port();
    let l4_untrusted_port = free_port();
    let echo_port = free_port();
    let h2_port = free_port();
    let l4_up_port = free_port();

    spawn_http_echo_server(echo_port).await;
    spawn_h2_grpc_server(h2_port).await;
    spawn_l4_echo_server(l4_up_port).await;

    let sk = SigningKey::from_slice(DEFAULT_SM2_DIST_ID, &[7u8; 32]).unwrap();
    let sm2_pub_pem = sk
        .verifying_key()
        .to_public_key_pem(LineEnding::LF)
        .unwrap();
    let sm4_key_hex = "0123456789abcdeffedcba9876543210";
    let sm4_key = decode_sm4_key(sm4_key_hex).unwrap();

    let tmp_guard = tempfile::tempdir().expect("创建 E2E 临时目录失败");
    let tmp_dir = tmp_guard.path();

    let workspace = workspace_root();
    let cert_path = workspace.join("configs/certs/server.crt");
    let key_path = prepare_private_key(&workspace.join("configs/certs/server.key"), tmp_dir);
    let cert_path_s = cert_path.to_str().unwrap();
    let key_path_s = key_path.to_str().unwrap();

    let dynamic_yaml_path = tmp_dir.join("gateway-dynamic.yaml");
    let gateway_yaml_path = tmp_dir.join("gateway.yaml");
    let gateway_untrusted_yaml_path = tmp_dir.join("gateway-untrusted.yaml");

    let sm2_pem_indented = sm2_pub_pem
        .lines()
        .map(|l| format!("              {l}"))
        .collect::<Vec<_>>()
        .join("\n");

    let dynamic_yaml = format!(
        r#"routes:
  - id: ip-check
    uri: "http://127.0.0.1:{echo_port}"
    predicates:
      path: ["/ip-check"]
    plugins:
      - name: "IPRestriction"
        args:
          allow_list: ["203.0.113.42"]
  - id: grpc-web-route
    uri: "h2c://127.0.0.1:{h2_port}"
    grpc_web: true
    predicates:
      path: ["/pkg.Echo/**"]
  - id: api-gm-hsm3
    uri: "http://127.0.0.1:{echo_port}"
    predicates:
      path: ["/api-gm-hsm3"]
    plugins:
      - name: "ApiSignature"
        args:
          algorithm: "hmac_sm3"
          app_secrets:
            app1: "gm-secret-for-sm3-123456"
  - id: api-gm-sm2
    uri: "http://127.0.0.1:{echo_port}"
    predicates:
      path: ["/api-gm-sm2"]
    plugins:
      - name: "ApiSignature"
        args:
          algorithm: "sm2"
          public_keys:
            app2: |
{sm2_pem_indented}
  - id: jwt-hsm3
    uri: "http://127.0.0.1:{echo_port}"
    predicates:
      path: ["/jwt-hsm3"]
    plugins:
      - name: "Jwt"
        args:
          algorithm: "HSM3"
          secret: "super-strong-sm3-secret-key"
          inject_claims:
            sub: "X-User"
  - id: jwt-sm2
    uri: "http://127.0.0.1:{echo_port}"
    predicates:
      path: ["/jwt-sm2"]
    plugins:
      - name: "Jwt"
        args:
          algorithm: "SM2"
          public_key: |
{sm2_pem_indented}
          inject_claims:
            sub: "X-User"
  - id: sm4-gcm-echo
    uri: "http://127.0.0.1:{echo_port}"
    predicates:
      path: ["/sm4-echo/gcm"]
    plugins:
      - name: "RequestTransform"
        args:
          operations:
            - action: "sm4_encrypt"
              path: "$.phone"
              mode: "gcm"
              key: "{sm4_key_hex}"
          sm4_headers:
            - name: "X-Secret"
              action: "encrypt"
              mode: "gcm"
              key: "{sm4_key_hex}"
      - name: "ResponseTransform"
        args:
          operations:
            - action: "sm4_decrypt"
              path: "$.phone"
              mode: "gcm"
              key: "{sm4_key_hex}"
          sm4_headers:
            - name: "X-Secret"
              action: "decrypt"
              mode: "gcm"
              key: "{sm4_key_hex}"
  - id: sm4-cbc-echo
    uri: "http://127.0.0.1:{echo_port}"
    predicates:
      path: ["/sm4-echo/cbc"]
    plugins:
      - name: "RequestTransform"
        args:
          operations:
            - action: "sm4_encrypt"
              path: "$.phone"
              mode: "cbc"
              key: "{sm4_key_hex}"
          sm4_headers:
            - name: "X-Secret"
              action: "encrypt"
              mode: "cbc"
              key: "{sm4_key_hex}"
      - name: "ResponseTransform"
        args:
          operations:
            - action: "sm4_decrypt"
              path: "$.phone"
              mode: "cbc"
              key: "{sm4_key_hex}"
          sm4_headers:
            - name: "X-Secret"
              action: "decrypt"
              mode: "cbc"
              key: "{sm4_key_hex}"
l4_routes:
  - id: l4-trusted
    listen_port: {l4_trusted_port}
    protocol: "tls_passthrough"
    sni_hosts: ["pp.e2e.local"]
    upstream: "127.0.0.1:{l4_up_port}"
    upstream_proxy_protocol: "v2"
  - id: l4-untrusted
    listen_port: {l4_untrusted_port}
    protocol: "tls_passthrough"
    sni_hosts: ["pp.e2e.local"]
    upstream: "127.0.0.1:{l4_up_port}"
    upstream_proxy_protocol: "v2"
"#
    );
    std::fs::write(&dynamic_yaml_path, dynamic_yaml).unwrap();

    let gateway_yaml = format!(
        r#"http:
  enabled: true
  port: {http_port}
tls:
  enabled: true
  port: {tls_port}
  cert: "{cert_path_s}"
  key: "{key_path_s}"
  enable_h2: true
  proxy_protocol: true
  proxy_protocol_trusted_proxies: ["127.0.0.1"]
  proxy_protocol_timeout_ms: 2000
l4_listeners:
  - host: "127.0.0.1"
    port: {l4_trusted_port}
    proxy_protocol: true
    trusted_proxies: ["127.0.0.1"]
    proxy_protocol_timeout_ms: 2000
  - host: "127.0.0.1"
    port: {l4_untrusted_port}
    proxy_protocol: true
    trusted_proxies: ["10.0.0.0/8"]
    proxy_protocol_timeout_ms: 2000
observability:
  enabled: true
  port: {obs_port}
pingora:
  threads: 2
  daemon: false
  grace_period_seconds: 5
log:
  level: "warn"
  console:
    enabled: true
  file:
    enabled: false
dynamic_config:
  type: "File"
  path: "{}"
"#,
        dynamic_yaml_path.display()
    );
    std::fs::write(&gateway_yaml_path, gateway_yaml).unwrap();

    let obs_untrusted = free_port();
    let http_untrusted = free_port();
    let gateway_untrusted_yaml = format!(
        r#"http:
  enabled: true
  port: {http_untrusted}
tls:
  enabled: true
  port: {tls_untrusted_port}
  cert: "{cert_path_s}"
  key: "{key_path_s}"
  proxy_protocol: true
  proxy_protocol_trusted_proxies: ["10.0.0.0/8"]
  proxy_protocol_timeout_ms: 2000
observability:
  enabled: true
  port: {obs_untrusted}
pingora:
  threads: 1
  daemon: false
log:
  level: "warn"
  console:
    enabled: true
  file:
    enabled: false
dynamic_config:
  type: "File"
  path: "{}"
"#,
        dynamic_yaml_path.display()
    );
    std::fs::write(&gateway_untrusted_yaml_path, gateway_untrusted_yaml).unwrap();

    let _gw = ChildGuard(
        Command::new(GALAX_BIN)
            .current_dir(tmp_dir)
            .args(["-c", gateway_yaml_path.to_str().unwrap()])
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("启动 galax 主测试进程失败"),
    );
    let _gw_untrusted = ChildGuard(
        Command::new(GALAX_BIN)
            .current_dir(tmp_dir)
            .args(["-c", gateway_untrusted_yaml_path.to_str().unwrap()])
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("启动 galax 非可信测试进程失败"),
    );

    // 等待两个实例 /ready
    for (name, port) in [("main", obs_port), ("untrusted", obs_untrusted)] {
        let mut ready = false;
        for _ in 0..80 {
            if let Ok(mut sock) = TcpStream::connect(("127.0.0.1", port)).await {
                let req = format!(
                    "GET /ready HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
                );
                if sock.write_all(req.as_bytes()).await.is_ok() {
                    let mut buf = [0u8; 256];
                    if let Ok(Ok(n)) =
                        tokio::time::timeout(Duration::from_millis(200), sock.read(&mut buf)).await
                        && n > 0
                        && String::from_utf8_lossy(&buf[..n]).contains(" 200 ")
                    {
                        ready = true;
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(ready, "galax [{name}] 未在预期时间内就绪");
    }
    // 断言双进程就绪

    // 1. HTTPS PROXY protocol (v1/v2 真实 IP 透传 + 非白名单 403 + 非可信代理拒绝)
    let allowed_src = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 42)), 54321);
    let denied_src = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 99)), 54321);
    let dst = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), tls_port);

    let (st, _, _) = send_https_with_proxy_protocol(
        tls_port,
        &encode_v1(allowed_src, dst).unwrap(),
        "/ip-check",
    )
    .await
    .expect("HTTPS PROXY v1 允许 IP 应成功");
    assert_eq!(
        st, 200,
        "HTTPS PROXY v1 透传 203.0.113.42 应命中白名单返回 200"
    );

    let (st, _, _) =
        send_https_with_proxy_protocol(tls_port, &encode_v2(allowed_src, dst), "/ip-check")
            .await
            .expect("HTTPS PROXY v2 允许 IP 应成功");
    assert_eq!(
        st, 200,
        "HTTPS PROXY v2 透传 203.0.113.42 应命中白名单返回 200"
    );

    let (st, _, _) =
        send_https_with_proxy_protocol(tls_port, &encode_v2(denied_src, dst), "/ip-check")
            .await
            .expect("HTTPS PROXY v2 非白名单请求应正常握手返回 403");
    assert_eq!(
        st, 403,
        "HTTPS PROXY v2 透传 198.51.100.99 应被 IPRestriction 拦截为 403"
    );

    let rejected = send_https_with_proxy_protocol(
        tls_untrusted_port,
        &encode_v2(
            allowed_src,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), tls_untrusted_port),
        ),
        "/ip-check",
    )
    .await;
    assert!(
        rejected.is_err(),
        "HTTPS 非可信代理直连发送 PROXY 头必须被拒绝断开，实际: {rejected:?}"
    );

    // 2. L4 PROXY protocol 入站 v1 (粘包 ClientHello) + SNI 路由 + 出站 v2 重编码 + 非可信拦截
    let hello = build_client_hello("pp.e2e.local");
    let mut pkt = encode_v1(
        allowed_src,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), l4_trusted_port),
    )
    .unwrap();
    pkt.extend_from_slice(&hello);
    let mut l4_cli = TcpStream::connect(("127.0.0.1", l4_trusted_port))
        .await
        .unwrap();
    l4_cli.write_all(&pkt).await.unwrap();
    let recv_pp = read_proxy_protocol_exact(&mut l4_cli, Duration::from_secs(2))
        .await
        .expect("L4 上游应收到重编码 PROXY v2 头");
    assert_eq!(
        recv_pp,
        ProxyProtocolHeader::Proxied {
            src: allowed_src,
            dst: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), l4_trusted_port),
        }
    );
    let mut recv_hello = vec![0u8; hello.len()];
    l4_cli.read_exact(&mut recv_hello).await.unwrap();
    assert_eq!(recv_hello, hello, "L4 上游收到的 ClientHello 必须一字不差");

    let mut l4_bad = TcpStream::connect(("127.0.0.1", l4_untrusted_port))
        .await
        .unwrap();
    l4_bad.write_all(&pkt).await.unwrap();
    let mut tmp = [0u8; 32];
    let n = l4_bad.read(&mut tmp).await.unwrap_or(0);
    assert_eq!(n, 0, "L4 非可信代理连接必须被拒绝关闭");

    // 3. gRPC-Web（二进制 + text Base64）
    let grpc_frame: &[u8] = b"\x00\x00\x00\x00\x05hello";
    let (st, hdr, body) = send_h1(
        http_port,
        "POST",
        "/pkg.Echo/Say",
        &[("Content-Type", "application/grpc-web+proto")],
        grpc_frame,
    )
    .await;
    assert_eq!(st, 200, "gRPC-Web binary 应返回 200: {hdr}");
    let lower_hdr = hdr.to_ascii_lowercase();
    assert!(
        lower_hdr.contains("content-type: application/grpc-web+proto"),
        "响应 Content-Type 应为 grpc-web+proto: {hdr}"
    );
    assert!(
        lower_hdr.contains("x-seen-ct: application/grpc+proto"),
        "上游应收到 application/grpc+proto: {hdr}"
    );
    assert!(
        lower_hdr.contains("x-seen-te: trailers"),
        "上游应收到 te: trailers: {hdr}"
    );
    assert_eq!(
        &body[..grpc_frame.len()],
        grpc_frame,
        "gRPC-Web 数据帧应一致"
    );
    let trailer_frame = &body[grpc_frame.len()..];
    assert_eq!(trailer_frame[0], 0x80, "尾部应为 0x80 Trailer Frame");
    assert!(
        String::from_utf8_lossy(&trailer_frame[5..]).contains("grpc-status:0"),
        "Trailer 应含 grpc-status:0"
    );

    let text_req = STANDARD.encode(grpc_frame);
    let (st, hdr, body) = send_h1(
        http_port,
        "POST",
        "/pkg.Echo/Say",
        &[("Content-Type", "application/grpc-web-text+proto")],
        text_req.as_bytes(),
    )
    .await;
    assert_eq!(st, 200, "gRPC-Web text 应返回 200: {hdr}");
    let lower_hdr = hdr.to_ascii_lowercase();
    assert!(
        lower_hdr.contains("content-type: application/grpc-web-text+proto"),
        "响应 Content-Type 应为 grpc-web-text+proto: {hdr}"
    );
    let decoded_resp = STANDARD
        .decode(&body)
        .expect("gRPC-Web text 响应应为合法 Base64");
    assert_eq!(&decoded_resp[..grpc_frame.len()], grpc_frame);
    assert_eq!(decoded_resp[grpc_frame.len()], 0x80);

    // 额外探针：Trailers-Only gRPC 错误响应在 grpc-web-text 下也应正常返回 200 并携带 grpc-status
    let (st, hdr, body) = send_h1(
        http_port,
        "POST",
        "/pkg.Echo/TrailersOnly",
        &[("Content-Type", "application/grpc-web-text+proto")],
        text_req.as_bytes(),
    )
    .await;
    assert_eq!(st, 200, "gRPC-Web text Trailers-Only 应返回 200: {hdr}");
    assert!(
        hdr.to_ascii_lowercase().contains("grpc-status"),
        "Trailers-Only 响应头应携带 grpc-status: {hdr}"
    );
    assert!(
        body.is_empty(),
        "Trailers-Only 响应体应为空，实际 {} 字节",
        body.len()
    );

    // 4. 应用层国密插件端到端（ApiSignature HMAC-SM3 / SM2 + Jwt HSM3 / SM2 + SM4-GCM / SM4-CBC）
    let ts = now_secs().to_string();
    let host_hdr = format!("127.0.0.1:{http_port}");
    let payload_body = br#"{"amount":100}"#;
    let body_sm3_hex = hex_lower(&sm3_digest(payload_body));

    // 4a. ApiSignature HMAC-SM3
    let sign_in = sign_api_payload(
        "app1",
        &ts,
        "POST",
        &host_hdr,
        "/api-gm-hsm3",
        "",
        Some(&body_sm3_hex),
    );
    let sig_hex = hex_lower(&hmac_sm3(b"gm-secret-for-sm3-123456", &sign_in).unwrap());
    let (st, _, _) = send_h1(
        http_port,
        "POST",
        "/api-gm-hsm3",
        &[
            ("X-App-Key", "app1"),
            ("X-Timestamp", &ts),
            ("X-Signature", &sig_hex),
            ("X-Body-Sm3", &body_sm3_hex),
            ("Content-Type", "application/json"),
        ],
        payload_body,
    )
    .await;
    assert_eq!(st, 200, "ApiSignature HMAC-SM3 合法请求应放行");
    // 重放必须 401
    let (st, _, _) = send_h1(
        http_port,
        "POST",
        "/api-gm-hsm3",
        &[
            ("X-App-Key", "app1"),
            ("X-Timestamp", &ts),
            ("X-Signature", &sig_hex),
            ("X-Body-Sm3", &body_sm3_hex),
            ("Content-Type", "application/json"),
        ],
        payload_body,
    )
    .await;
    assert_eq!(st, 401, "ApiSignature HMAC-SM3 重放请求必须 401");
    // 篡改 Body（新时间戳避免撞重放）必须 401
    let ts2 = (now_secs() + 1).to_string();
    let sign_in2 = sign_api_payload(
        "app1",
        &ts2,
        "POST",
        &host_hdr,
        "/api-gm-hsm3",
        "",
        Some(&body_sm3_hex),
    );
    let sig_hex2 = hex_lower(&hmac_sm3(b"gm-secret-for-sm3-123456", &sign_in2).unwrap());
    let (st, _, _) = send_h1(
        http_port,
        "POST",
        "/api-gm-hsm3",
        &[
            ("X-App-Key", "app1"),
            ("X-Timestamp", &ts2),
            ("X-Signature", &sig_hex2),
            ("X-Body-Sm3", &body_sm3_hex),
            ("Content-Type", "application/json"),
        ],
        br#"{"amount":999}"#,
    )
    .await;
    assert_eq!(st, 401, "ApiSignature HMAC-SM3 篡改 Body 必须 401");

    // 4b. ApiSignature SM2 (DER Base64 + 错签拒绝)
    let sm2_in = sign_api_payload(
        "app2",
        &ts,
        "POST",
        &host_hdr,
        "/api-gm-sm2",
        "",
        Some(&body_sm3_hex),
    );
    let sm2_sig: Sm2Signature = sk.sign(&sm2_in);
    let sm2_sig_b64 = STANDARD.encode(sm2_sig.to_der().to_bytes());
    let (st, _, _) = send_h1(
        http_port,
        "POST",
        "/api-gm-sm2",
        &[
            ("X-App-Key", "app2"),
            ("X-Timestamp", &ts),
            ("X-Signature", &sm2_sig_b64),
            ("X-Body-Sm3", &body_sm3_hex),
            ("Content-Type", "application/json"),
        ],
        payload_body,
    )
    .await;
    assert_eq!(st, 200, "ApiSignature SM2 DER 签名合法请求应放行");
    let bad_sig_b64 = STANDARD.encode([0u8; 64]);
    let (st, _, _) = send_h1(
        http_port,
        "POST",
        "/api-gm-sm2",
        &[
            ("X-App-Key", "app2"),
            ("X-Timestamp", &ts),
            ("X-Signature", &bad_sig_b64),
            ("X-Body-Sm3", &body_sm3_hex),
            ("Content-Type", "application/json"),
        ],
        payload_body,
    )
    .await;
    assert_eq!(st, 401, "ApiSignature SM2 错误签名必须 401");

    // 4c. Jwt HSM3 & SM2 + inject_claims + hide_credentials + 算法混淆拒绝
    let claims = json!({ "sub": "alice", "exp": now_secs() + 300 });
    let p_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());

    let h_hsm3 = URL_SAFE_NO_PAD.encode(r#"{"alg":"HSM3","typ":"JWT"}"#);
    let jwt_in_h = format!("{h_hsm3}.{p_b64}");
    let jwt_hsm3 = format!(
        "{jwt_in_h}.{}",
        URL_SAFE_NO_PAD
            .encode(hmac_sm3(b"super-strong-sm3-secret-key", jwt_in_h.as_bytes()).unwrap())
    );
    let (st, _, body) = send_h1(
        http_port,
        "GET",
        "/jwt-hsm3",
        &[("Authorization", &format!("Bearer {jwt_hsm3}"))],
        b"",
    )
    .await;
    assert_eq!(st, 200, "Jwt HSM3 应放行");
    let json_resp: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json_resp["headers"]["x-user"], "alice");
    assert!(
        json_resp["headers"].get("authorization").is_none(),
        "hide_credentials 应剥离 Authorization"
    );

    let h_sm2 = URL_SAFE_NO_PAD.encode(r#"{"alg":"SM2","typ":"JWT"}"#);
    let jwt_in_s = format!("{h_sm2}.{p_b64}");
    let j_sig: Sm2Signature = sk.sign(jwt_in_s.as_bytes());
    let jwt_sm2 = format!("{jwt_in_s}.{}", URL_SAFE_NO_PAD.encode(j_sig.to_bytes()));
    let (st, _, body) = send_h1(
        http_port,
        "GET",
        "/jwt-sm2",
        &[("Authorization", &format!("Bearer {jwt_sm2}"))],
        b"",
    )
    .await;
    assert_eq!(st, 200, "Jwt SM2 应放行");
    let json_resp: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json_resp["headers"]["x-user"], "alice");
    assert!(json_resp["headers"].get("authorization").is_none());

    let (st, _, _) = send_h1(
        http_port,
        "GET",
        "/jwt-hsm3",
        &[("Authorization", &format!("Bearer {jwt_sm2}"))],
        b"",
    )
    .await;
    assert_eq!(st, 401, "Jwt 算法混淆（SM2 token 打 HSM3 路由）必须 401");

    // 4d. RequestTransform / ResponseTransform 字段与 Header 级 SM4-GCM & SM4-CBC 闭环
    for (mode_path, mode) in [
        ("/sm4-echo/gcm", Sm4Mode::Gcm),
        ("/sm4-echo/cbc", Sm4Mode::Cbc),
    ] {
        let req_body = br#"{"phone":"13800138000","name":"alice"}"#;
        let (st, hdr, body) = send_h1(
            http_port,
            "POST",
            mode_path,
            &[
                ("Content-Type", "application/json"),
                ("X-Secret", "top-secret-header"),
            ],
            req_body,
        )
        .await;
        assert_eq!(st, 200, "SM4 {mode_path} 应返回 200");
        let resp_json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            resp_json["phone"], "13800138000",
            "响应体 phone 经 encrypt->decrypt 应完整还原"
        );
        // seen_header 是上游实际收到的加密后值（ResponseTransform 未解密 seen_header 字段），验证上游确实看到的是合法密文！
        let seen_ct = resp_json["seen_header"]
            .as_str()
            .expect("上游应收到加密后的 X-Secret");
        assert_ne!(
            seen_ct, "top-secret-header",
            "上游收到的 X-Secret 必须已加密"
        );
        let dec_seen =
            decrypt_field_sm4(mode, &sm4_key, seen_ct).expect("上游收到的密文应能用 SM4 解密");
        assert_eq!(dec_seen, b"top-secret-header");
        let resp_secret_hdr = hdr
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("x-secret:"))
            .and_then(|l| l.split_once(':').map(|(_, v)| v.trim()))
            .unwrap_or("");
        assert_eq!(
            resp_secret_hdr, "top-secret-header",
            "响应头 X-Secret 经 encrypt->decrypt 应还原为明文"
        );
    }
    // 5. 校验 Prometheus 可排障指标（插件执行耗时与 PROXY protocol 拒绝计数）
    let (st_m, _, body_m) = send_h1(obs_port, "GET", "/metrics", &[], b"").await;
    assert_eq!(st_m, 200, "主进程 /metrics 应返回 200");
    let metrics_text = String::from_utf8_lossy(&body_m);
    assert!(
        metrics_text.contains("galax_plugin_execution_duration_seconds"),
        "/metrics 应暴露插件执行耗时直方图"
    );
    assert!(
        metrics_text.contains(r#"plugin="ApiSignature""#)
            && metrics_text.contains(r#"plugin="Jwt""#)
            && metrics_text.contains(r#"plugin="IPRestriction""#),
        "/metrics 应包含各插件耗时维度标签"
    );

    assert!(
        metrics_text
            .contains(r#"galax_proxy_protocol_rejections_total{layer="l4",reason="untrusted"} 1"#),
        "主进程 L4 非可信代理拦截应精确记入 galax_proxy_protocol_rejections_total，实际:\n{metrics_text}"
    );

    let (st_u, _, body_u) = send_h1(obs_untrusted, "GET", "/metrics", &[], b"").await;
    assert_eq!(st_u, 200, "非可信测试进程 /metrics 应返回 200");
    let untrusted_metrics = String::from_utf8_lossy(&body_u);
    assert!(
        untrusted_metrics.contains(
            r#"galax_proxy_protocol_rejections_total{layer="https",reason="untrusted"} 1"#
        ),
        "非可信代理进程 HTTPS 拦截应精确记入 galax_proxy_protocol_rejections_total，实际:\n{untrusted_metrics}"
    );
}
