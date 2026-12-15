mod admin;
mod application;
mod handlers;
mod models;
mod router;
pub mod runtime;
mod service;
mod static_files;

pub use galax_common::{
    McpRuntimeStatus, McpServiceSummary, NodeHeartbeat, NodeSelector, PortInfo,
    ServiceInstanceSummary, ServiceNameItem, ServiceSummary, SystemInfo, SystemMetrics, paths,
};
pub use service::{ConsoleMetrics, StandaloneConsoleConfig, run_standalone_console};

#[cfg(test)]
mod test_support {
    use std::path::Path;
    use std::sync::Arc;

    use galax_config::{CachedConfigStore, ConfigRuntime, FileChangeSource, FileConfigStore};

    /// 构造基于临时文件后端与权威快照装饰器的测试配置仓库。
    pub(crate) async fn cached_file_store(path: &Path) -> Arc<dyn ConfigRuntime> {
        let backend = Arc::new(FileConfigStore::new(path).expect("测试文件配置仓库应创建成功"));
        let source = Arc::new(FileChangeSource::new(path));
        CachedConfigStore::new(backend, source)
            .await
            .expect("测试缓存配置仓库应创建成功")
    }
}
