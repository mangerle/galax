use async_trait::async_trait;
use pingora::proxy::Session;
use crate::traits::GatewayFilter;

/// 路径前缀裁剪过滤器。
pub struct StripPrefixFilter {
    parts_to_strip: usize,
}

impl StripPrefixFilter {
    pub fn new(parts_to_strip: usize) -> Self {
        Self { parts_to_strip }
    }
}

#[async_trait]
impl GatewayFilter for StripPrefixFilter {
    fn name(&self) -> &str {
        "StripPrefix"
    }

    async fn request_filter(&self, session: &mut Session) -> anyhow::Result<bool> {
        let uri = session.req_header().uri.clone();
        let path = uri.path();
        
        // 拆分路径并去除前 N 个部分
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if segments.len() >= self.parts_to_strip {
            let new_path = "/".to_string() + &segments[self.parts_to_strip..].join("/");
            
            // 保持 query 部分不变
            let new_uri_str = if let Some(query) = uri.query() {
                format!("{}?{}", new_path, query)
            } else {
                new_path
            };
            
            let new_uri: http::Uri = new_uri_str.parse()?;
            session.req_header_mut().set_uri(new_uri);
            log::info!("StripPrefix 过滤器成功修改请求 URI 路径为: {}", session.req_header().uri.path());
        }
        
        Ok(true)
    }
}

pub struct StripPrefixCreator;

impl crate::traits::FilterCreator for StripPrefixCreator {
    fn filter_name(&self) -> &'static str {
        "StripPrefix"
    }

    fn create(&self, args: &str) -> anyhow::Result<std::sync::Arc<dyn GatewayFilter>> {
        let count = args.parse::<usize>().unwrap_or(0);
        Ok(std::sync::Arc::new(StripPrefixFilter::new(count)))
    }
}

inventory::submit! {
    &StripPrefixCreator as &'static dyn crate::traits::FilterCreator
}
