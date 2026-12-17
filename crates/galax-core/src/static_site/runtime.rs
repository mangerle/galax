//! 静态站点运行期不可变视图。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use galax_model::PrecompressedEncoding;
use http::header::{HeaderName, HeaderValue};

/// 静态站点代际编译产物（由编译模块一次性构造后冻结为不可变运行期视图）。
pub(super) struct StaticSiteRuntimeInit {
    pub(super) id: Arc<str>,
    pub(super) configured_root: String,
    pub(super) root: PathBuf,
    pub(super) index: String,
    pub(super) spa_fallback: bool,
    pub(super) precompressed: Vec<PrecompressedEncoding>,
    pub(super) cache_control: Vec<(String, HeaderValue)>,
    pub(super) headers: Vec<(HeaderName, HeaderValue)>,
    pub(super) not_found: Option<String>,
    pub(super) verify_open_fd_path: bool,
    /// Linux 下打开的站点 root 目录句柄，供 `openat2(RESOLVE_BENEATH)` 相对打开复用。
    #[cfg(target_os = "linux")]
    pub(super) root_dir: Option<std::fs::File>,
}

/// 静态资源站点不可变运行期视图（随路由代际快照发布）。
///
/// 字段全部私有化并通过只读访问方法暴露，防止数据面模块绕过编译期校验直接修改策略；
/// 磁盘文件内容不在快照中缓存，请求时直接读取最新文件，仅站点定义变更才会触发重编译。
pub(crate) struct StaticSiteRuntime {
    id: Arc<str>,
    configured_root: String,
    root: PathBuf,
    index: String,
    spa_fallback: bool,
    precompressed: Vec<PrecompressedEncoding>,
    cache_control: Vec<(String, HeaderValue)>,
    headers: Vec<(HeaderName, HeaderValue)>,
    not_found: Option<String>,
    verify_open_fd_path: bool,
    #[cfg(target_os = "linux")]
    root_dir: Option<std::fs::File>,
}

impl StaticSiteRuntime {
    /// 由编译阶段产物构造不可变运行期视图。
    pub(super) fn from_compiled(init: StaticSiteRuntimeInit) -> Self {
        Self {
            id: init.id,
            configured_root: init.configured_root,
            root: init.root,
            index: init.index,
            spa_fallback: init.spa_fallback,
            precompressed: init.precompressed,
            cache_control: init.cache_control,
            headers: init.headers,
            not_found: init.not_found,
            verify_open_fd_path: init.verify_open_fd_path,
            #[cfg(target_os = "linux")]
            root_dir: init.root_dir,
        }
    }

    /// 站点唯一标识。
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// 配置声明的 root 原值（用于发布状态对比）。
    pub(crate) fn configured_root(&self) -> &str {
        &self.configured_root
    }

    /// canonicalize 后的站点根目录绝对路径。
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// 目录默认首页相对路径。
    pub(crate) fn index(&self) -> &str {
        &self.index
    }

    /// 是否启用 SPA history 路由回退。
    pub(crate) fn spa_fallback(&self) -> bool {
        self.spa_fallback
    }

    /// 预压缩编码优先级列表（按配置声明顺序）。
    pub(crate) fn precompressed(&self) -> &[PrecompressedEncoding] {
        &self.precompressed
    }

    /// 预编译的附加响应头。
    pub(crate) fn headers(&self) -> &[(HeaderName, HeaderValue)] {
        &self.headers
    }

    /// 自定义 404 页面相对路径。
    pub(crate) fn not_found(&self) -> Option<&str> {
        self.not_found.as_deref()
    }

    /// 是否启用 Linux `/proc/self/fd` 打开后真实路径复核。
    pub(crate) fn verify_open_fd_path(&self) -> bool {
        self.verify_open_fd_path
    }

    /// Linux 下已打开的 root 目录句柄（用于 `openat2` 相对沙箱打开）。
    #[cfg(target_os = "linux")]
    pub(crate) fn linux_root_dir(&self) -> Option<&std::fs::File> {
        self.root_dir.as_ref()
    }

    /// 按声明顺序返回首个前缀命中的 Cache-Control 响应头值。
    pub(crate) fn cache_control_for(&self, relative_path: &str) -> Option<&HeaderValue> {
        self.cache_control
            .iter()
            .find(|(prefix, _)| relative_path.starts_with(prefix.as_str()))
            .map(|(_, value)| value)
    }
}
