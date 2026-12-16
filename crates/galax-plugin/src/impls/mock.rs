use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
    ShortCircuitHeader,
};
use pingora::proxy::Session;
use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

pub use galax_plugin_schema::mock::*;

/// 按延迟规格采样本次延迟毫秒数（随机采样留在插件侧，避免 schema crate 引入 `rand`）。
pub(crate) fn sample_delay_ms(spec: &DelaySpec) -> u64 {
    match spec {
        DelaySpec::Fixed { ms } => *ms,
        DelaySpec::Random { min_ms, max_ms } => rand::random_range(*min_ms..=*max_ms),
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
    pub fn new(config: MockConfig) -> anyhow::Result<Self> {
        validate_config_fields(&config)?;
        let status = config.status.unwrap_or(200);
        // 响应头合并与校验统一复用 schema 层实现，确保预检与实例化判据完全一致。
        let headers: Vec<ShortCircuitHeader> = compile_response_headers(&config)?;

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
        META.name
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
            let ms = sample_delay_ms(delay);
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

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(MockPlugin::new(config).map_err(|error| {
            crate::PluginError::construction(META.name, error)
        })?))
    }
}

crate::register_plugin!(MockPlugin, galax_plugin_schema::mock::META);

#[cfg(test)]
mod tests {
    use super::*;
    use http::header::CONTENT_TYPE;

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
                assert_eq!(sample_delay_ms(&MockDelay::Fixed { ms: 250 }), 250);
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
            let v = sample_delay_ms(&random);
            assert!((100..=200).contains(&v), "采样值 {v} 越出区间");
        }
    }
}
