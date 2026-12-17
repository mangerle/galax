//! 静态文件受限打开：最终段禁止符号链接并在 Linux 上复核已打开 fd 真实路径位于 root 内。

use std::path::Path;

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

pub(super) async fn open_static_file(
    site: &StaticSiteRuntime,
    path: &Path,
) -> std::io::Result<OpenedStaticFile> {
    #[cfg(not(target_os = "linux"))]
    let _ = site;
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = match options.open(path).await {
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
