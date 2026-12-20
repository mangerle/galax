//! 压测场景配置、HS256 JWT 与静态发现源 YAML 生成器。

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

/// 压测专用 HS256 JWT 共享密钥。
pub const JWT_SECRET: &str = "galax-unified-bench-hs256-secret-key-2026";

/// 内置压测场景枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scenario {
    Forward,
    Jwt,
    RateLimitAllow,
    RateLimitReject,
    RoutesScale,
    HotReload,
    HotUpgrade,
}

impl Scenario {
    pub const ALL: [Self; 6] = [
        Self::Forward,
        Self::Jwt,
        Self::RateLimitAllow,
        Self::RateLimitReject,
        Self::RoutesScale,
        Self::HotReload,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Forward => "forward",
            Self::Jwt => "jwt",
            Self::RateLimitAllow => "ratelimit_allow",
            Self::RateLimitReject => "ratelimit_reject",
            Self::RoutesScale => "routes_scale",
            Self::HotReload => "hot_reload",
            Self::HotUpgrade => "hot_upgrade",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::Forward => "纯 HTTP/1.1 反向代理转发",
            Self::Jwt => "JWT (HS256) 鉴权转发",
            Self::RateLimitAllow => "高并发限流（1000 Key 放行）",
            Self::RateLimitReject => "高并发限流（429 本地短路）",
            Self::RoutesScale => "大规模路由表内存与匹配",
            Self::HotReload => "配置热更新期间 P99 抖动与零丢包",
            Self::HotUpgrade => "Pingora 二进制零停机热升级 (-u)",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim() {
            "forward" => Ok(Self::Forward),
            "jwt" => Ok(Self::Jwt),
            "ratelimit_allow" => Ok(Self::RateLimitAllow),
            "ratelimit_reject" => Ok(Self::RateLimitReject),
            "routes_scale" => Ok(Self::RoutesScale),
            "hot_reload" => Ok(Self::HotReload),
            "hot_upgrade" => Ok(Self::HotUpgrade),
            other => anyhow::bail!("未知压测场景: {other}"),
        }
    }
}

/// 生成合法的 HS256 JWT 字符串（不依赖外部工具）。
pub fn make_hs256_jwt(secret: &str, ttl_secs: u64) -> Result<String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let exp = now.saturating_add(ttl_secs);
    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let payload = URL_SAFE_NO_PAD.encode(format!(r#"{{"sub":"bench-user","exp":{exp}}}"#));
    let signing_input = format!("{header}.{payload}");

    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).context("初始化 HS256 MAC 失败")?;
    mac.update(signing_input.as_bytes());
    let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    Ok(format!("{signing_input}.{sig}"))
}

/// 写出静态启动配置 `gateway.yaml`（可选注入 `upgrade_sock` 支持 Pingora `-u` 热升级）。
pub fn write_gateway_yaml(
    path: &Path,
    http_port: u16,
    obs_port: u16,
    threads: usize,
    dynamic_path: &Path,
    upgrade_sock: Option<&Path>,
) -> Result<()> {
    let upgrade_lines = match upgrade_sock {
        Some(sock) => format!(
            "\n  upgrade_sock: \"{}\"\n  grace_period_seconds: 5\n  graceful_shutdown_timeout_seconds: 3",
            sock.display()
        ),
        None => String::new(),
    };
    let content = format!(
        r#"http:
  enabled: true
  host: "127.0.0.1"
  port: {http_port}

tls:
  enabled: false

dynamic_route: false
background_threads: 1

pingora:
  threads: {threads}
  daemon: false
  upstream_keepalive_pool_size: 512{upgrade_lines}

timeout:
  connect: 3
  read: 15
  write: 15
  idle: 60
  tcp_keepalive:
    idle: 30
    interval: 10
    count: 3

log:
  level: "warn,nacos_sdk=error,tracing=warn"
  format: compact
  console:
    enabled: true
    target: stderr
  file:
    enabled: false
  access_log:
    enabled: false
    console: false
    path: ""

observability:
  enabled: true
  host: "127.0.0.1"
  port: {obs_port}

tracing:
  enabled: false

dynamic_config:
  type: File
  path: "{}"
"#,
        dynamic_path.display()
    );
    fs::write(path, content).with_context(|| format!("写入 gateway.yaml 失败: {}", path.display()))
}

/// 原子写出场景对应的 `dynamic.yaml`（通过 `BufWriter` 高速生成十万级路由，再原子 rename）。
pub fn write_dynamic_yaml(
    path: &Path,
    scenario: Scenario,
    upstream_ports: &[u16],
    route_count: usize,
    hot_reload_round: usize,
) -> Result<()> {
    let tmp_path = path.with_extension("yaml.tmp");
    {
        let file = File::create(&tmp_path)
            .with_context(|| format!("创建临时动态配置失败: {}", tmp_path.display()))?;
        let mut w = BufWriter::with_capacity(256 * 1024, file);

        writeln!(w, "discovery_sources:")?;
        writeln!(w, "  - id: \"bench-static\"")?;
        writeln!(w, "    type: \"Static\"")?;
        writeln!(w, "    enabled: true")?;
        writeln!(w, "    services:")?;
        writeln!(w, "      bench-svc:")?;
        for &port in upstream_ports {
            writeln!(w, "        - instance_id: \"127.0.0.1:{port}#bench-svc\"")?;
            writeln!(w, "          service_name: \"bench-svc\"")?;
            writeln!(w, "          ip: \"127.0.0.1\"")?;
            writeln!(w, "          port: {port}")?;
            writeln!(w, "          weight: 100")?;
        }
        writeln!(w)?;
        writeln!(w, "routes:")?;

        match scenario {
            Scenario::Forward | Scenario::HotUpgrade => {
                writeln!(
                    w,
                    r#"  - id: "bench-forward"
    uri: "lb://bench-svc"
    order: 0
    predicates:
      path:
        - "/**""#
                )?;
            }
            Scenario::Jwt => {
                writeln!(
                    w,
                    r#"  - id: "bench-jwt"
    uri: "lb://bench-svc"
    order: 0
    predicates:
      path:
        - "/**"
    plugins:
      - name: "Jwt"
        order: 10
        args:
          algorithm: "HS256"
          secret: "{JWT_SECRET}"
          require_exp: true
          hide_credentials: true"#
                )?;
            }
            Scenario::RateLimitAllow => {
                writeln!(
                    w,
                    r#"  - id: "bench-ratelimit-allow"
    uri: "lb://bench-svc"
    order: 0
    predicates:
      path:
        - "/**"
    plugins:
      - name: "RateLimit"
        order: 10
        args:
          algorithm:
            type: "TokenBucket"
            capacity: 1000000
            refill_rate: 1000000
          key:
            type: "Header"
            name: "X-Api-Key""#
                )?;
            }
            Scenario::RateLimitReject => {
                writeln!(
                    w,
                    r#"  - id: "bench-ratelimit-reject"
    uri: "lb://bench-svc"
    order: 0
    predicates:
      path:
        - "/**"
    plugins:
      - name: "RateLimit"
        order: 10
        args:
          algorithm:
            type: "TokenBucket"
            capacity: 1
            refill_rate: 1"#
                )?;
            }
            Scenario::RoutesScale => {
                for i in 0..route_count {
                    writeln!(
                        w,
                        "  - id: \"r-{i}\"\n    uri: \"lb://bench-svc\"\n    order: {i}\n    strip_prefix: 1\n    predicates:\n      path:\n        - \"/r-{i}/**\""
                    )?;
                }
            }
            Scenario::HotReload => {
                writeln!(
                    w,
                    r#"  - id: "bench-hot-primary"
    uri: "lb://bench-svc"
    order: 0
    predicates:
      path:
        - "/256""#
                )?;
                let base = hot_reload_round.saturating_mul(100);
                for i in 0..100 {
                    let id = base + i;
                    writeln!(
                        w,
                        "  - id: \"churn-{id}\"\n    uri: \"lb://bench-svc\"\n    order: {}\n    strip_prefix: 1\n    predicates:\n      path:\n        - \"/churn-{id}/**\"",
                        i + 1
                    )?;
                }
            }
        }
        w.flush()?;
    }
    fs::rename(&tmp_path, path).with_context(|| format!("原子替换动态配置失败: {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jwt_token_has_three_valid_base64url_segments() {
        let token = make_hs256_jwt(JWT_SECRET, 3600).expect("生成 JWT 应成功");
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|p| !p.is_empty()));
    }
}
