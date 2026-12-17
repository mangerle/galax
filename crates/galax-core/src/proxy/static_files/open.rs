//! 静态文件受限打开：最终段禁止符号链接并在 Linux 上复核已打开 fd 真实路径位于 root 内。

use std::path::{Path, PathBuf};

use super::resolve::is_unavailable_io;
use crate::static_site::StaticSiteRuntime;

/// 受限打开静态文件：最终路径段禁止跟随符号链接，并在 Linux 上复核已打开 fd 的真实路径
/// 仍位于站点 root 沙箱内，缩小 canonicalize 校验与 `open` 之间的 TOCTOU 窗口。
///
/// 打开结果显式区分“已打开”与“按不可访问语义化为 404”：权限拒绝、符号链接拒绝、
/// fd 越界复核失败等均归入 `Unavailable`，不泄漏路径存在性。
pub(super) enum OpenedStaticFile {
    /// 已成功打开且通过沙箱复核的普通文件句柄。
    File(tokio::fs::File),
    /// 资源不可访问（缺失/权限拒绝/符号链接逃逸/fd 复核失败），对外统一 404。
    Unavailable,
}

/// 无 fd 真实路径复核能力时的兜底沙箱校验：规范化父目录并要求位于 root 内，
/// 同时保留最终段 `O_NOFOLLOW` 拒绝符号链接，避免直接打开未规范化路径造成沙箱逃逸。
async fn resolve_sandboxed_parent(
    site: &StaticSiteRuntime,
    path: &Path,
) -> std::io::Result<Option<PathBuf>> {
    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    let canonical_parent = match tokio::fs::canonicalize(parent).await {
        Ok(canonical) => canonical,
        Err(error) if is_unavailable_io(error.kind()) => return Ok(None),
        Err(error) => return Err(error),
    };
    if !canonical_parent.starts_with(&site.root) {
        return Ok(None);
    }
    let Some(file_name) = path.file_name() else {
        return Ok(None);
    };
    Ok(Some(canonical_parent.join(file_name)))
}

pub(super) async fn open_static_file(
    site: &StaticSiteRuntime,
    path: &Path,
) -> std::io::Result<OpenedStaticFile> {
    let fallback_path = if site.verify_open_fd_path {
        None
    } else {
        match resolve_sandboxed_parent(site, path).await? {
            Some(sandboxed) => Some(sandboxed),
            None => return Ok(OpenedStaticFile::Unavailable),
        }
    };
    let target_path = fallback_path.as_deref().unwrap_or(path);
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = match options.open(target_path).await {
        Ok(file) => file,
        Err(error) if is_unavailable_io(error.kind()) => return Ok(OpenedStaticFile::Unavailable),
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Ok(OpenedStaticFile::Unavailable);
        }
        Err(error) => return Err(error),
    };
    #[cfg(target_os = "linux")]
    if site.verify_open_fd_path {
        use std::os::unix::io::AsRawFd;
        let fd_link = format!("/proc/self/fd/{}", file.as_raw_fd());
        match tokio::fs::read_link(&fd_link).await {
            Ok(actual) if actual.starts_with(&site.root) => {}
            Ok(_) => return Ok(OpenedStaticFile::Unavailable),
            Err(error) if is_unavailable_io(error.kind()) => {
                return Ok(OpenedStaticFile::Unavailable);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(OpenedStaticFile::File(file))
}
