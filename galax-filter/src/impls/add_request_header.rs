use async_trait::async_trait;
use pingora::proxy::Session;
use crate::traits::GatewayFilter;

/// 添加请求头的前置过滤器。
pub struct AddRequestHeaderFilter {
    pub name: String,
    pub value: String,
}

impl AddRequestHeaderFilter {
    pub fn new(name: String, value: String) -> Self {
        Self { name, value }
    }
}

#[async_trait]
impl GatewayFilter for AddRequestHeaderFilter {
    fn name(&self) -> &str {
        "AddRequestHeader"
    }

    async fn request_filter(&self, session: &mut Session) -> anyhow::Result<bool> {
        use std::str::FromStr;
        let header_name = http::header::HeaderName::from_str(&self.name)
            .map_err(|e| anyhow::anyhow!("无效的 Header 键: {}", e))?;
        let header_value = http::header::HeaderValue::from_str(&self.value)
            .map_err(|e| anyhow::anyhow!("无效的 Header 值: {}", e))?;
        session
            .req_header_mut()
            .insert_header(header_name, header_value)
            .map_err(|e| anyhow::anyhow!("插入请求头失败: {:?}", e))?;
        Ok(true)
    }
}

pub struct AddRequestHeaderCreator;

impl crate::traits::FilterCreator for AddRequestHeaderCreator {
    fn filter_name(&self) -> &'static str {
        "AddRequestHeader"
    }

    fn create(&self, args: &str) -> anyhow::Result<std::sync::Arc<dyn GatewayFilter>> {
        let sub_parts: Vec<&str> = args.split(',').collect();
        if sub_parts.len() == 2 {
            Ok(std::sync::Arc::new(AddRequestHeaderFilter::new(
                sub_parts[0].trim().to_string(),
                sub_parts[1].trim().to_string(),
            )))
        } else {
            Err(anyhow::anyhow!("AddRequestHeader 参数格式无效，应为: Key,Value"))
        }
    }
}

inventory::submit! {
    &AddRequestHeaderCreator as &'static dyn crate::traits::FilterCreator
}
