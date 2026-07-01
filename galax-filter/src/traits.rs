use async_trait::async_trait;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use galax_discovery::ServiceInstance;
use std::sync::Arc;

/// 统一的短路响应辅助函数，确保 EOF 正确关闭，避免客户端无限挂起。
pub async fn respond_short_circuit(
    session: &mut Session,
    status: u16,
    msg: &str,
) -> anyhow::Result<()> {
    let mut resp = ResponseHeader::build(status, None)
        .map_err(|e| anyhow::anyhow!("构建响应头失败: {:?}", e))?;
    
    resp.insert_header("Content-Type", "application/json")
        .map_err(|e| anyhow::anyhow!("插入 Content-Type 失败: {:?}", e))?;
    resp.insert_header("Content-Length", msg.len().to_string())
        .map_err(|e| anyhow::anyhow!("插入 Content-Length 失败: {:?}", e))?;
    
    // 写入 HTTP 头部，表示后面有 body 数据
    session
        .write_response_header(Box::new(resp), false)
        .await
        .map_err(|e| anyhow::anyhow!("写入响应头失败: {:?}", e))?;
    
    // 写入 HTTP Body。注意：第二个参数 (eof) 必须设为 true 以正确关闭响应流
    let body_bytes = bytes::Bytes::copy_from_slice(msg.as_bytes());
    session
        .write_response_body(Some(body_bytes), true)
        .await
        .map_err(|e| anyhow::anyhow!("写入响应体失败: {:?}", e))?;
    
    Ok(())
}

/// 统一的网关过滤器特征，提供和 Pingora 的代理执行阶段（Phases）相匹配的回调接口，共 7 个切面。
#[async_trait]
pub trait GatewayFilter: Send + Sync {
    /// 过滤器的唯一名称，例如 "StripPrefix"
    fn name(&self) -> &str;
    
    /// 1. 对应 Pingora 的 request_filter 阶段。在请求被转发给上游服务之前调用。
    /// 返回 `Ok(true)` 表示请求允许继续；
    /// 返回 `Ok(false)` 表示该过滤器已拦截并完成了短路响应。
    async fn request_filter(&self, session: &mut Session) -> anyhow::Result<bool> {
        let _ = session;
        Ok(true)
    }

    /// 2. 对应 Pingora 的 upstream_peer 阶段。允许过滤器动态调整从注册中心获取到的全量可用健康实例。
    async fn upstream_peer_filter(
        &self,
        session: &mut Session,
        instances: &mut Vec<ServiceInstance>,
    ) -> anyhow::Result<()> {
        let _ = session;
        let _ = instances;
        Ok(())
    }

    /// 3. 对应 Pingora 的 response_filter 阶段。在上游返回响应、准备写回给客户端之前调用。
    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
    ) -> anyhow::Result<()> {
        let _ = session;
        let _ = upstream_response;
        Ok(())
    }

    /// 4. 对应 Pingora 的 logging 阶段。在请求彻底完成并记录 Access Log / 打点监控时调用。
    async fn logging(
        &self,
        session: &mut Session,
    ) {
        let _ = session;
    }
}

/// 过滤器创建器特征，用于在工厂和注册表（FilterRegistry）中统一实例化特定的过滤器对象。
pub trait FilterCreator: Send + Sync {
    /// 该创建器能生产的过滤器的名称（如 "StripPrefix"）
    fn filter_name(&self) -> &'static str;

    /// 根据配置的参数字符串，动态实例化对应的 GatewayFilter 对象
    fn create(&self, args: &str) -> anyhow::Result<Arc<dyn GatewayFilter>>;
}

// 声明收集器，用于在编译期自动汇聚所有通过 inventory::submit! 注册的 FilterCreator
inventory::collect!(&'static dyn FilterCreator);
