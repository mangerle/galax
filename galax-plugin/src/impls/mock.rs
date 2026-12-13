use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
    ShortCircuitHeader,
};
use http::HeaderValue;
use http::header::{CONTENT_TYPE, HeaderName};
use pingora::proxy::Session;
use rand::random_range;
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

/// Mock 插件配置。
///
/// 命中路由即短路返回固定响应,不转发上游,用于联调占位、降级 mock 与容错测试。
#[derive(Deserialize)]
pub struct MockConfig {
    /// 响应状态码,省略时默认 200
    pub status: Option<u16>,

    /// 响应体,省略时为空字符串
    #[serde(default)]
    pub body: String,

    /// Content-Type 响应头,省略时默认 application/json。
    /// 若 `headers` 中显式配置了 Content-Type,则以 `headers` 为准。
    pub content_type: Option<String>,

    /// 额外自定义响应头,省略时无
    pub headers: Option<HashMap<String, String>>,

    /// 响应延迟模拟,省略时不延迟
    pub delay: Option<MockDelay>,
}

/// 响应延迟模式
#[derive(Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum MockDelay {
    /// 固定延迟
    Fixed { ms: u64 },
    /// 随机延迟,闭区间 [min_ms, max_ms] 均匀分布
    Random { min_ms: u64, max_ms: u64 },
}

impl MockDelay {
    /// 采样得到本次请求的延迟毫秒数。固定模式返回常量,随机模式在闭区间内均匀采样。
    fn sample_ms(&self) -> u64 {
        match self {
            MockDelay::Fixed { ms } => *ms,
            MockDelay::Random { min_ms, max_ms } => random_range(*min_ms..=*max_ms),
        }
    }
}

pub struct MockPlugin {
    status: u16,
    /// Bytes: 配置期静态 body(可能达 MB 级), 短路路径 Bytes clone 零拷贝;
    body: bytes::Bytes,
    /// 已合并 content_type 的最终响应头列表(content_type 作为默认,headers 中的同名键优先)
    headers: crate::ShortCircuitHeaders,
    delay: Option<MockDelay>,
}

impl MockPlugin {
    /// 校验 Mock 配置状态码与延迟区间合法性（无响应体拷贝副作用）。
    fn validate_config_fields(config: &MockConfig) -> anyhow::Result<()> {
        let status = config.status.unwrap_or(200);
        // 1xx 是信息性响应,无 body 语义,不能作为最终响应下发(客户端会解析错乱)
        if !(200..=599).contains(&status) {
            anyhow::bail!("无效的 HTTP 状态码: {status},必须落在 200..=599");
        }

        // 随机延迟区间校验:上界不能小于下界
        if let Some(MockDelay::Random { min_ms, max_ms }) = config.delay
            && max_ms < min_ms
        {
            anyhow::bail!("随机延迟区间上界({max_ms})不能小于下界({min_ms})");
        }

        // 延迟上限(与 FaultInjection 同口径):注入的 sleep 占用 Pingora worker
        // 请求槽,过大配置等于配置型 DoS(worker 数量有限,每请求阻塞占一个并发槽)。
        const MAX_DELAY_MS: u64 = 60_000;
        if let Some(delay) = &config.delay {
            let max_delay_ms = match delay {
                MockDelay::Fixed { ms } => *ms,
                MockDelay::Random { max_ms, .. } => *max_ms,
            };
            if max_delay_ms > MAX_DELAY_MS {
                anyhow::bail!(
                    "Mock 延迟上限为 {}ms, 当前配置最大 {}ms",
                    MAX_DELAY_MS,
                    max_delay_ms
                );
            }
        }
        Ok(())
    }

    pub fn new(config: MockConfig) -> anyhow::Result<Self> {
        Self::validate_config_fields(&config)?;
        let status = config.status.unwrap_or(200);

        // 合并响应头:content_type 作为 Content-Type 默认值,headers 中已存在的同名键优先保留
        let content_type = config
            .content_type
            .unwrap_or_else(|| "application/json".to_string());
        let raw_headers = config.headers.unwrap_or_default();
        let mut headers: Vec<ShortCircuitHeader> = Vec::with_capacity(raw_headers.len() + 1);
        for (k, v) in raw_headers {
            let name = HeaderName::from_str(&k)
                .map_err(|e| anyhow::anyhow!("Mock 响应头名称 [{}] 非法: {}", k, e))?;
            let val = HeaderValue::from_str(&v)
                .map_err(|e| anyhow::anyhow!("Mock 响应头 [{}] 的值非法: {}", k, e))?;
            headers.push((name, val));
        }
        if !headers.iter().any(|(k, _)| k == CONTENT_TYPE) {
            let val = HeaderValue::from_str(&content_type)
                .map_err(|e| anyhow::anyhow!("Mock content_type [{}] 非法: {}", content_type, e))?;
            headers.push((CONTENT_TYPE, val));
        }

        Ok(Self {
            status,
            body: bytes::Bytes::from(config.body),
            headers: headers.into(),
            delay: config.delay,
        })
    }
}

impl GatewayPlugin for MockPlugin {
    fn name(&self) -> &'static str {
        "Mock"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        _session: &'a mut Session,
        _ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        let action = PluginAction::ShortCircuit {
            status: self.status,
            body: self.body.clone(),
            headers: Some(self.headers.clone()),
            reason: Some(Cow::Borrowed("Mock 插件拦截并返回模拟响应")),
        };

        if let Some(delay) = &self.delay {
            let ms = delay.sample_ms();
            return HookOutput::pending(async move {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Ok(action)
            });
        }

        HookOutput::Ready(Ok(action))
    }
}

impl GatewayPluginWithConfig for MockPlugin {
    type Config = MockConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        Self::validate_config_fields(&config).map_err(crate::PluginError::from)
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(MockPlugin::new(config)?))
    }
}

crate::register_plugin!(
    MockPlugin,
    "Mock",
    "Mock 固定响应 (Mock)",
    "命中路由即短路返回固定状态码、响应体与响应头的模拟响应，支持固定或随机延迟，用于联调占位与容错测试。",
    "traffic"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mock_status_and_content_type_default() {
        // 省略 status 与 content_type 时,分别默认 200 与 application/json
        let config: MockConfig = serde_json::from_str(r#"{"body":"hi"}"#).unwrap();
        let plugin = MockPlugin::new(config).unwrap();
        assert_eq!(plugin.status, 200);
        assert_eq!(plugin.body.as_ref(), b"hi");
        assert_eq!(
            plugin
                .headers
                .iter()
                .find(|(k, _)| k == CONTENT_TYPE)
                .map(|(_, v)| v.to_str().unwrap())
                .unwrap(),
            "application/json"
        );
        assert!(plugin.delay.is_none());
    }

    #[test]
    fn test_mock_headers_override_content_type() {
        // headers 中显式配置 Content-Type 时,优先于 content_type 便捷字段
        let json = r#"{"status":200,"content_type":"text/plain","headers":{"Content-Type":"application/xml","X-Mock":"true"}}"#;
        let config: MockConfig = serde_json::from_str(json).unwrap();
        let plugin = MockPlugin::new(config).unwrap();
        assert_eq!(
            plugin
                .headers
                .iter()
                .find(|(k, _)| k == CONTENT_TYPE)
                .map(|(_, v)| v.to_str().unwrap())
                .unwrap(),
            "application/xml"
        );
        assert_eq!(
            plugin
                .headers
                .iter()
                .find(|(k, _)| k.as_str() == "x-mock")
                .map(|(_, v)| v.to_str().unwrap())
                .unwrap(),
            "true"
        );
    }

    #[test]
    fn test_mock_invalid_status() {
        // 状态码越界:99、600 与 1xx(100,无 body 语义)均应被拒绝,边界值 200 与 599 应通过
        for invalid in [99u16, 100, 600] {
            let config = MockConfig {
                status: Some(invalid),
                body: String::new(),
                content_type: None,
                headers: None,
                delay: None,
            };
            assert!(
                MockPlugin::new(config).is_err(),
                "状态码 {invalid} 应被拒绝"
            );
        }
        for valid in [200u16, 599] {
            let config = MockConfig {
                status: Some(valid),
                body: String::new(),
                content_type: None,
                headers: None,
                delay: None,
            };
            assert!(MockPlugin::new(config).is_ok(), "状态码 {valid} 应通过");
        }
    }

    #[test]
    fn test_mock_random_delay_invalid_range() {
        // 随机延迟上界小于下界应被拒绝
        let json = r#"{"status":200,"delay":{"mode":"random","min_ms":500,"max_ms":100}}"#;
        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert!(MockPlugin::new(config).is_err());

        // 上界等于下界应通过(合法的退化区间)
        let json = r#"{"status":200,"delay":{"mode":"random","min_ms":300,"max_ms":300}}"#;
        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert!(MockPlugin::new(config).is_ok());

        // 回归:延迟超过 60s 上限应拒绝(sleep 占用 worker 请求槽,过大配置
        // 等于配置型 DoS;与 FaultInjection 同口径)
        let json = r#"{"status":200,"delay":{"mode":"fixed","ms":120000}}"#;
        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert!(MockPlugin::new(config).is_err(), "超过上限的延迟必须拒绝");
        let json = r#"{"status":200,"delay":{"mode":"random","min_ms":0,"max_ms":70000}}"#;
        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert!(MockPlugin::new(config).is_err());
    }

    #[test]
    fn test_mock_delay_fixed_parse_and_sample() {
        let json = r#"{"status":200,"delay":{"mode":"fixed","ms":300}}"#;
        let config: MockConfig = serde_json::from_str(json).unwrap();
        let plugin = MockPlugin::new(config).unwrap();
        match &plugin.delay {
            Some(MockDelay::Fixed { ms }) => {
                assert_eq!(*ms, 300);
                assert_eq!(MockDelay::Fixed { ms: 250 }.sample_ms(), 250);
            }
            _ => panic!("预期 Fixed 延迟变体"),
        }
    }

    #[test]
    fn test_mock_delay_random_sample_in_range() {
        // 随机延迟采样值必须始终落在闭区间内
        let random = MockDelay::Random {
            min_ms: 100,
            max_ms: 200,
        };
        for _ in 0..2000 {
            let v = random.sample_ms();
            assert!((100..=200).contains(&v), "采样值 {v} 越出区间");
        }
    }
}
