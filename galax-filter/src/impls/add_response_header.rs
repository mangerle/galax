use async_trait::async_trait;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use crate::traits::GatewayFilter;

/// 添加响应头的后置过滤器。
pub struct AddResponseHeaderFilter {
    pub name: String,
    pub value: String,
}

impl AddResponseHeaderFilter {
    pub fn new(name: String, value: String) -> Self {
        Self { name, value }
    }
}

#[async_trait]
impl GatewayFilter for AddResponseHeaderFilter {
    fn name(&self) -> &str {
        "AddResponseHeader"
    }

    async fn response_filter(
        &self,
        _session: &mut Session,
        upstream_response: &mut ResponseHeader,
    ) -> anyhow::Result<()> {
        use std::str::FromStr;
        let header_name = http::header::HeaderName::from_str(&self.name)
            .map_err(|e| anyhow::anyhow!("无效的 Header 键: {}", e))?;
        let header_value = http::header::HeaderValue::from_str(&self.value)
            .map_err(|e| anyhow::anyhow!("无效的 Header 值: {}", e))?;
        upstream_response
            .insert_header(header_name, header_value)
            .map_err(|e| anyhow::anyhow!("插入响应头失败: {:?}", e))?;
        Ok(())
    }
}

pub struct AddResponseHeaderCreator;

impl crate::traits::FilterCreator for AddResponseHeaderCreator {
    fn filter_name(&self) -> &'static str {
        "AddResponseHeader"
    }

    fn create(&self, args: &str) -> anyhow::Result<std::sync::Arc<dyn GatewayFilter>> {
        let sub_parts: Vec<&str> = args.split(',').collect();
        if sub_parts.len() == 2 {
            Ok(std::sync::Arc::new(AddResponseHeaderFilter::new(
                sub_parts[0].trim().to_string(),
                sub_parts[1].trim().to_string(),
            )))
        } else {
            Err(anyhow::anyhow!("AddResponseHeader 参数格式无效，应为: Key,Value"))
        }
    }
}

inventory::submit! {
    &AddResponseHeaderCreator as &'static dyn crate::traits::FilterCreator
}
