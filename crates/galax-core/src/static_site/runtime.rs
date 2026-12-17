//! 静态站点运行期不可变视图。

use std::path::PathBuf;
use std::sync::Arc;

use galax_model::PrecompressedEncoding;
use http::header::{HeaderName, HeaderValue};

/// 静态资源站点不可变运行期视图（随路由代际快照发布）。
///
/// 磁盘文件内容不在快照中缓存，请求时直接读取最新文件；仅站点定义变更才会触发重编译。
pub(crate) struct StaticSiteRuntime {
    /// 站点唯一标识，用于访问日志与错误上下文标注。
    pub(crate) id: Arc<str>,
    /// 配置声明的 root 原值（用于发布状态中对比配置与规范化路径）。
    pub(crate) configured_root: String,
    /// canonicalize 后的站点根目录绝对路径，所有请求路径必须落在该前缀内。
    pub(crate) root: PathBuf,
    /// 目录默认首页相对路径。
    pub(crate) index: String,
    /// 未命中时是否回退到 index 文件（SPA history 路由）。
    pub(crate) spa_fallback: bool,
    /// 预压缩编码优先级列表（按配置声明顺序）。
    pub(crate) precompressed: Vec<PrecompressedEncoding>,
    /// 预编译的 Cache-Control 前缀规则，按声明顺序首个命中生效。
    pub(crate) cache_control: Vec<(String, HeaderValue)>,
    /// 预编译的附加响应头。
    pub(crate) headers: Vec<(HeaderName, HeaderValue)>,
    /// 自定义 404 页面相对路径。
    pub(crate) not_found: Option<String>,
    /// 是否启用打开后基于 `/proc/self/fd` 的真实路径复核（Linux 且 procfs 可用时开启）。
    pub(crate) verify_open_fd_path: bool,
}

impl StaticSiteRuntime {
    /// 按声明顺序返回首个前缀命中的 Cache-Control 响应头值。
    pub(crate) fn cache_control_for(&self, relative_path: &str) -> Option<&HeaderValue> {
        self.cache_control
            .iter()
            .find(|(prefix, _)| relative_path.starts_with(prefix.as_str()))
            .map(|(_, value)| value)
    }
}
