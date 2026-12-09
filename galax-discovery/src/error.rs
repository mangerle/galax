use thiserror::Error;

/// 复合服务发现客户端领域错误。
#[derive(Debug, Error)]
pub enum DiscoveryError {
    /// 所有适用子源均无法返回指定服务实例。
    #[error("复合服务发现客户端获取服务实例全部失败: {details}")]
    AllInstancesFailed { details: String },
    /// 获取服务列表时至少一个子源失败，拒绝返回不完整集合。
    #[error("复合服务发现客户端获取服务列表失败: {details}")]
    ServicesFailed { details: String },
}
