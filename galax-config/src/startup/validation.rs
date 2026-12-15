use super::models::{DynamicConfigSpec, GatewayConfig};
use anyhow::Context;
use base64::Engine;
use std::fs;
use std::path::Path;

impl GatewayConfig {
    /// 校验静态启动配置语义。
    pub fn validate(&self) -> anyhow::Result<()> {
        self.ensure_at_least_one_listener()?;
        self.validate_dynamic_config()?;
        self.validate_http_port()?;
        self.validate_tls()?;
        self.validate_observability()?;
        self.ensure_no_port_conflict()?;
        self.validate_console()?;
        self.validate_discovery()?;
        if self.background_threads == 0 {
            anyhow::bail!("background_threads 必须大于 0");
        }
        Ok(())
    }

    fn validate_discovery(&self) -> anyhow::Result<()> {
        if self.discovery.is_empty() {
            return Ok(());
        }
        let mut sources = self.discovery.clone();
        for s in sources.iter_mut() {
            s.ensure_id();
        }
        galax_model::validate_discovery_sources(&sources).context("discovery 段发现源校验失败")?;
        Ok(())
    }

    fn ensure_at_least_one_listener(&self) -> anyhow::Result<()> {
        let console_only = self.console.enabled && self.console.standalone;
        if !self.http.enabled && !self.tls.enabled && !console_only {
            anyhow::bail!(
                "至少需要启用一个业务监听端口:http.enabled 或 tls.enabled；独立控制台须设置 console.standalone=true"
            );
        }
        Ok(())
    }

    fn validate_dynamic_config(&self) -> anyhow::Result<()> {
        match &self.dynamic_config {
            DynamicConfigSpec::File { path } => {
                if path.trim().is_empty() {
                    anyhow::bail!("动态配置源 File 的 path 不能为空");
                }
            }
            DynamicConfigSpec::Nacos {
                server_addr,
                data_id,
                ..
            } => {
                if server_addr.trim().is_empty() {
                    anyhow::bail!("动态配置源 Nacos 的 server_addr 不能为空");
                }
                if data_id.trim().is_empty() {
                    anyhow::bail!("动态配置源 Nacos 的 data_id 不能为空");
                }
            }
            DynamicConfigSpec::Mysql {
                url,
                tls_sni_servername,
                poll,
            } => {
                if url.trim().is_empty() {
                    anyhow::bail!("动态配置源 Mysql 的 url 不能为空");
                }
                if let Some(sni) = tls_sni_servername
                    && sni.trim().is_empty()
                {
                    anyhow::bail!("动态配置源 Mysql 的 tls_sni_servername 不能为空");
                }
                if poll.interval_ms < 100 {
                    anyhow::bail!("动态配置源 Mysql 的 poll.interval_ms 不能小于 100 毫秒");
                }
                if poll.interval_ms > 3_600_000 {
                    anyhow::bail!(
                        "动态配置源 Mysql 的 poll.interval_ms 不能超过 3600000 毫秒(1 小时)"
                    );
                }
                if poll.jitter_ms > poll.interval_ms {
                    anyhow::bail!(
                        "动态配置源 Mysql 的 poll.jitter_ms({}) 不能大于 poll.interval_ms({})",
                        poll.jitter_ms,
                        poll.interval_ms
                    );
                }
            }
            DynamicConfigSpec::Etcd {
                endpoints,
                key,
                username,
                password,
            } => {
                if endpoints.is_empty() {
                    anyhow::bail!("动态配置源 Etcd 的 endpoints 不能为空");
                }
                for (index, endpoint) in endpoints.iter().enumerate() {
                    if endpoint.trim().is_empty() {
                        anyhow::bail!("动态配置源 Etcd 的 endpoints 第 {} 项不能为空", index + 1);
                    }
                }
                if key.trim().is_empty() {
                    anyhow::bail!("动态配置源 Etcd 的 key 不能为空");
                }
                match (username, password) {
                    (Some(user), Some(pass)) => {
                        if user.trim().is_empty() {
                            anyhow::bail!("动态配置源 Etcd 的 username 不能为空");
                        }
                        if pass.expose_secret().trim().is_empty() {
                            anyhow::bail!("动态配置源 Etcd 的 password 不能为空");
                        }
                    }
                    (None, None) => {}
                    _ => anyhow::bail!("动态配置源 Etcd 的 username 与 password 必须成对配置"),
                }
            }
        }
        Ok(())
    }

    fn validate_http_port(&self) -> anyhow::Result<()> {
        if self.http.enabled && self.http.port == 0 {
            anyhow::bail!("http.port 不能为 0");
        }
        Ok(())
    }

    fn validate_tls(&self) -> anyhow::Result<()> {
        if !self.tls.enabled {
            return Ok(());
        }
        if self.tls.port == 0 {
            anyhow::bail!("tls.port 不能为 0");
        }
        if self.tls.cert.trim().is_empty() {
            anyhow::bail!("tls.cert 路径不能为空");
        }
        if self.tls.key.trim().is_empty() {
            anyhow::bail!("tls.key 路径不能为空");
        }
        fs::metadata(&self.tls.cert)
            .with_context(|| format!("tls.cert 文件不存在: {}", self.tls.cert))?;
        fs::metadata(&self.tls.key)
            .with_context(|| format!("tls.key 文件不存在: {}", self.tls.key))?;
        Ok(())
    }

    fn validate_observability(&self) -> anyhow::Result<()> {
        if !self.observability.enabled {
            return Ok(());
        }
        if self.observability.port == 0 {
            anyhow::bail!("observability.port 不能为 0");
        }
        if self.http.enabled && self.observability.port == self.http.port {
            anyhow::bail!(
                "observability.port ({}) 不能与 http.port 相同",
                self.observability.port
            );
        }
        if self.tls.enabled && self.observability.port == self.tls.port {
            anyhow::bail!(
                "observability.port ({}) 不能与 tls.port 相同",
                self.observability.port
            );
        }
        let paths = [
            ("live_path", self.observability.live_path.as_str()),
            ("ready_path", self.observability.ready_path.as_str()),
            ("health_path", self.observability.health_path.as_str()),
            ("metrics_path", self.observability.metrics_path.as_str()),
        ];
        for (name, path) in paths {
            if !path.starts_with('/') {
                anyhow::bail!("observability.{name} ({path}) 必须以 / 开头");
            }
        }
        for i in 0..paths.len() {
            for j in (i + 1)..paths.len() {
                if paths[i].1 == paths[j].1 {
                    anyhow::bail!(
                        "observability.{} ({}) 与 observability.{} 路径相同,管理端点必须互异",
                        paths[i].0,
                        paths[i].1,
                        paths[j].0
                    );
                }
            }
        }
        Ok(())
    }

    fn ensure_no_port_conflict(&self) -> anyhow::Result<()> {
        if self.http.enabled && self.tls.enabled && self.http.port == self.tls.port {
            anyhow::bail!("http.port ({}) 不能与 tls.port 相同", self.http.port);
        }
        Ok(())
    }

    fn validate_console(&self) -> anyhow::Result<()> {
        if let Some(url) = self.console.url.as_deref() {
            let url = url.trim();
            if url.is_empty() {
                anyhow::bail!("console.url 不能为空字符串");
            }
            if !url.starts_with("http://") && !url.starts_with("https://") {
                anyhow::bail!("console.url 必须以 http:// 或 https:// 开头: {url}");
            }
            if self.console.token.is_empty() {
                anyhow::bail!("配置 console.url 时必须同时配置 console.token");
            }
            if !self.observability.enabled {
                anyhow::bail!(
                    "配置 console.url 时必须启用 observability，供独立控制台查询节点运行态"
                );
            }
        }
        if self.console.standalone && !self.console.enabled {
            anyhow::bail!("console.standalone=true 时必须同时设置 console.enabled=true");
        }
        if !self.console.enabled {
            return Ok(());
        }
        if self.console.port == 0 {
            anyhow::bail!("console.port 不能为 0");
        }
        let jwt_secret = self.console.jwt_secret.expose_secret().trim();
        if jwt_secret.is_empty() {
            anyhow::bail!("console.jwt_secret 不能为空,请配置一个 base64 编码的 ≥32 字节随机密钥");
        }
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(jwt_secret)
            .map_err(|e| anyhow::anyhow!("console.jwt_secret 不是合法的 base64: {e}"))?;
        if decoded.len() < 32 {
            anyhow::bail!(
                "console.jwt_secret 解码后长度不足:须 ≥32 字节(当前 {}),请配置一个更长的随机密钥",
                decoded.len()
            );
        }
        // 安全告警由 collect_security_warnings() 收集并在日志系统就绪后输出，避免 validate() 早于 init_logger 执行被静默吞掉。
        match (&self.console.tls_cert, &self.console.tls_key) {
            (Some(c), Some(k)) => {
                if !Path::new(c).is_file() {
                    anyhow::bail!("console.tls_cert 文件不存在: {c}");
                }
                if !Path::new(k).is_file() {
                    anyhow::bail!("console.tls_key 文件不存在: {k}");
                }
            }
            (None, None) => {}
            (Some(_), None) => anyhow::bail!("console.tls_cert 已配置但 tls_key 缺失,须成对配置"),
            (None, Some(_)) => anyhow::bail!("console.tls_key 已配置但 tls_cert 缺失,须成对配置"),
        }
        if self.http.enabled && self.console.port == self.http.port {
            anyhow::bail!("console.port ({}) 不能与 http.port 相同", self.console.port);
        }
        if self.tls.enabled && self.console.port == self.tls.port {
            anyhow::bail!("console.port ({}) 不能与 tls.port 相同", self.console.port);
        }
        if self.observability.enabled && self.console.port == self.observability.port {
            anyhow::bail!(
                "console.port ({}) 不能与 observability.port 相同",
                self.console.port
            );
        }
        let Some(database) = self.console.database.as_ref() else {
            anyhow::bail!("启用控制台时必须配置 console.database（管理端独立 MySQL 数据库）");
        };
        if database.url.trim().is_empty() {
            anyhow::bail!("console.database.url 不能为空");
        }
        if let Some(sni) = database.tls_sni_servername.as_deref()
            && sni.trim().is_empty()
        {
            anyhow::bail!("console.database.tls_sni_servername 不能为空");
        }
        if self.console.standalone && self.console.token.is_empty() {
            anyhow::bail!("独立控制台部署时必须配置 console.token（节点内部接口与心跳鉴权令牌）");
        }
        Ok(())
    }

    /// 收集启动配置中的高危安全告警信息（供日志系统初始化完成后统一打印）。
    ///
    /// 启动配置校验早于 `logging::init_logger` 执行，若在 `validate` 内直接调用 `log::warn!`
    /// 会被无声丢弃；拆分为纯返回列表后由入口在日志就绪时打印。
    pub fn collect_security_warnings(&self) -> Vec<String> {
        const SHIPPED_DEFAULT_SECRET: &str = "7KTYe9kTSMg0ck/fSuE7N42S7IAxadxZkWLGGXeVZHY=";
        let mut warnings = Vec::new();
        if self.console.enabled
            && self.console.jwt_secret.expose_secret().trim() == SHIPPED_DEFAULT_SECRET
        {
            warnings.push(
                "console.jwt_secret 使用的是仓库内置默认密钥,该值公开可知,任何看过仓库的人 \
                 都能伪造管理员令牌。生产环境必须更换:`openssl rand -base64 32` 生成随机密钥"
                    .to_string(),
            );
        }
        warnings
    }
}
