//! 静态文件同步受限打开：最终段禁止符号链接并在 Linux 上栈缓冲复核 fd 真实路径。

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::static_site::StaticSiteRuntime;

/// 受限打开静态文件结果：最终路径段禁止跟随符号链接（`O_NOFOLLOW`），并在 Linux 上
/// 复核已打开 fd 的真实路径仍位于站点 root 沙箱内，缩小路径校验与打开之间的 TOCTOU 窗口。
pub(super) enum OpenedStaticFile {
    /// 已成功打开且通过沙箱复核的文件句柄（尚未保证为普通文件，需结合 fd 元数据判定）。
    File(std::fs::File),
    /// 资源不可访问（缺失/权限拒绝/符号链接拒绝/fd 越界复核失败），对外统一 404。
    Unavailable,
}

/// 底层受限打开的细粒度结果（区分 `ELOOP` 符号链接与真正不可用，避免对 `ENOENT` 重复 `canonicalize`）。
pub(super) enum OpenAttempt {
    /// 直接打开请求路径成功；`Requested path` 即实际路径。
    File(std::fs::File),
    /// 不支持最终段 `O_NOFOLLOW` 的平台已将请求规范化为受控绝对路径后打开。
    #[cfg(not(unix))]
    ResolvedFile {
        path: PathBuf,
        file: std::fs::File,
    },
    Symlink,
    Unavailable,
}

/// 判断 IO 错误是否统一语义化为“资源不可访问”（对外 404）。
///
/// # 设计原理（Why）
/// `NotFound` / `NotADirectory` 与 `PermissionDenied` 统一按 404 处理，避免未授权访问者
/// 通过 403 与 404 的差异探测宿主机路径是否存在（与语义矩阵登记的安全加固策略一致）。
#[inline]
pub(super) fn is_unavailable_io(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::PermissionDenied
    )
}

/// 无 fd 真实路径复核能力时的 Unix 兜底沙箱校验：规范化父目录并要求位于 root 内，
/// 保留最终段 `O_NOFOLLOW` 拒绝符号链接，避免直接打开未规范化路径造成沙箱逃逸。
#[cfg(unix)]
fn resolve_sandboxed_parent_sync(
    site: &StaticSiteRuntime,
    path: &Path,
) -> std::io::Result<Option<PathBuf>> {
    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    let canonical_parent = match std::fs::canonicalize(parent) {
        Ok(canonical) => canonical,
        Err(error) if is_unavailable_io(error.kind()) => return Ok(None),
        Err(error) => return Err(error),
    };
    if !canonical_parent.starts_with(site.root()) {
        return Ok(None);
    }
    let Some(file_name) = path.file_name() else {
        return Ok(None);
    };
    Ok(Some(canonical_parent.join(file_name)))
}

/// 不支持 `O_NOFOLLOW` 的平台的兜底沙箱打开：全路径 canonicalize 后校验 root 前缀，
/// 直接打开规范路径而不是原始路径，避免最终段符号链接指向 root 外部被跟随读取。
///
/// # 设计原理（Why）
/// 非 Unix 平台缺少 `O_NOFOLLOW` 与 fd 真实路径复核能力；先规范化完整目标并校验
/// `starts_with(root)`，再打开规范化后的真实路径，可阻断“root 内符号链接指向 root 外”
/// 的路径逃逸。相比父目录规范化后直接打开原路径，此方案不会把最终段符号链接交给内核跟随。
#[cfg(not(unix))]
fn open_canonical_sandboxed_sync(
    site: &StaticSiteRuntime,
    path: &Path,
) -> std::io::Result<OpenAttempt> {
    let canonical = match std::fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(error) if is_unavailable_io(error.kind()) => return Ok(OpenAttempt::Unavailable),
        Err(error) => return Err(error),
    };
    if !canonical.starts_with(site.root()) {
        return Ok(OpenAttempt::Unavailable);
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    let file = match options.open(&canonical) {
        Ok(file) => file,
        Err(error) if is_unavailable_io(error.kind()) => return Ok(OpenAttempt::Unavailable),
        Err(error) => return Err(error),
    };
    Ok(OpenAttempt::ResolvedFile {
        path: canonical,
        file,
    })
}

/// 在栈缓冲区构造 `/proc/self/fd/<fd>` 并复核已打开文件真实路径是否落在 `site.root()` 内。
#[cfg(target_os = "linux")]
fn verify_open_fd_in_sandbox(
    site: &StaticSiteRuntime,
    file: &std::fs::File,
) -> std::io::Result<bool> {
    use std::os::unix::io::AsRawFd;

    let fd = file.as_raw_fd();
    if fd < 0 {
        return Ok(false);
    }
    let mut buf = [0u8; 32];
    let fd_path = crate::fs_capabilities::proc_fd_link_path(&mut buf, fd);
    match std::fs::read_link(fd_path) {
        Ok(actual) => Ok(actual.starts_with(site.root())),
        Err(error) if is_unavailable_io(error.kind()) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Linux `openat2` 相对 root 目录句柄的沙箱打开：单次系统调用约束 `RESOLVE_BENEATH`
/// 与 `RESOLVE_NO_MAGICLINKS`，避免逐文件 `/proc/self/fd` 复核与全路径解析。
///
/// 返回 `Ok(None)` 表示当前内核不支持 `openat2` 或存在内核级回退原因（如绝对符号链接、
/// 竞态 EAGAIN），调用方继续走 canonicalize/`O_NOFOLLOW` 兼容路径。
#[cfg(target_os = "linux")]
fn try_openat2_sync(site: &StaticSiteRuntime, path: &Path) -> std::io::Result<Option<OpenAttempt>> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    if crate::fs_capabilities::linux_openat2_known_unsupported() {
        return Ok(None);
    }
    let Some(root_dir) = site.linux_root_dir() else {
        return Ok(None);
    };
    let Ok(relative) = path.strip_prefix(site.root()) else {
        return Ok(None);
    };
    let relative_bytes = relative.as_os_str().as_bytes();
    if relative_bytes.contains(&0) {
        return Ok(Some(OpenAttempt::Unavailable));
    }
    let path_bytes: &[u8] = if relative_bytes.is_empty() {
        b"."
    } else {
        relative_bytes
    };
    let result = if path_bytes.len() < 512 {
        let mut stack_path = [0u8; 512];
        stack_path[..path_bytes.len()].copy_from_slice(path_bytes);
        openat2_syscall(
            root_dir.as_raw_fd(),
            stack_path.as_ptr().cast::<libc::c_char>(),
        )
    } else {
        let Ok(c_path) = CString::new(path_bytes) else {
            return Ok(Some(OpenAttempt::Unavailable));
        };
        openat2_syscall(root_dir.as_raw_fd(), c_path.as_ptr())
    };
    if result.ret >= 0 {
        crate::fs_capabilities::mark_linux_openat2_supported();
        // SAFETY: `ret` 来自成功的 openat2 系统调用，是当前进程有效且未被其他所有者持有的
        // 文件描述符，移交 `std::fs::File` 后由 RAII 负责关闭。
        let file =
            unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(result.ret as i32) };
        return Ok(Some(OpenAttempt::File(file)));
    }
    match result.error.raw_os_error().unwrap_or(0) {
        libc::ENOSYS | libc::E2BIG | libc::EINVAL => {
            crate::fs_capabilities::mark_linux_openat2_unsupported();
            Ok(None)
        }
        libc::EXDEV | libc::ELOOP | libc::EAGAIN => {
            crate::fs_capabilities::mark_linux_openat2_supported();
            Ok(None)
        }
        libc::ENOENT | libc::ENOTDIR | libc::EACCES | libc::EPERM => {
            crate::fs_capabilities::mark_linux_openat2_supported();
            Ok(Some(OpenAttempt::Unavailable))
        }
        _ => {
            crate::fs_capabilities::mark_linux_openat2_supported();
            Err(result.error)
        }
    }
}

#[cfg(target_os = "linux")]
struct OpenAt2Result {
    ret: libc::c_long,
    error: std::io::Error,
}

/// 执行 `openat2` 系统调用并返回文件描述符结果或最后错误。
///
/// # Safety
/// 调用方必须保证 `path_ptr` 指向有效且以 NUL 结尾的路径字节串，且在本次调用期间保持有效。
#[cfg(target_os = "linux")]
fn openat2_syscall(root_fd: std::os::fd::RawFd, path_ptr: *const libc::c_char) -> OpenAt2Result {
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let how = OpenHow {
        flags: (libc::O_RDONLY | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve: libc::RESOLVE_BENEATH | libc::RESOLVE_NO_MAGICLINKS,
    };
    // SAFETY: `root_fd` 为站点编译期打开的有效 root 目录描述符；`path_ptr` 满足函数契约；
    // `OpenHow` 采用与内核 `struct open_how` 一致的 C 布局且长度为 3 个 u64。
    let ret = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root_fd,
            path_ptr,
            &how as *const OpenHow,
            std::mem::size_of::<OpenHow>() as libc::size_t,
        ) as libc::c_long
    };
    let error = if ret < 0 {
        std::io::Error::last_os_error()
    } else {
        std::io::Error::from_raw_os_error(0)
    };
    OpenAt2Result { ret, error }
}

/// 判断当前平台是否具备可用的“直接受限打开”快速路径（Linux `openat2` 或 fd 复核能力）。
pub(super) fn supports_direct_open_fast_path(site: &StaticSiteRuntime) -> bool {
    #[cfg(target_os = "linux")]
    if site.linux_root_dir().is_some() && !crate::fs_capabilities::linux_openat2_known_unsupported()
    {
        return true;
    }
    site.verify_open_fd_path()
}

/// 以 `O_NOFOLLOW` 同步受限打开指定路径并区分 `ELOOP` 与普通不可访问错误。
#[cfg(unix)]
pub(super) fn try_open_restricted_sync(
    site: &StaticSiteRuntime,
    path: &Path,
) -> std::io::Result<OpenAttempt> {
    #[cfg(target_os = "linux")]
    if let Some(attempt) = try_openat2_sync(site, path)? {
        return Ok(attempt);
    }
    let fallback_path = if site.verify_open_fd_path() {
        None
    } else {
        match resolve_sandboxed_parent_sync(site, path)? {
            Some(sandboxed) => Some(sandboxed),
            None => return Ok(OpenAttempt::Unavailable),
        }
    };
    let target_path = fallback_path.as_deref().unwrap_or(path);
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    use std::os::unix::fs::OpenOptionsExt;
    options.custom_flags(libc::O_NOFOLLOW);
    let file = match options.open(target_path) {
        Ok(file) => file,
        Err(error) if is_unavailable_io(error.kind()) => return Ok(OpenAttempt::Unavailable),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Ok(OpenAttempt::Symlink);
        }
        Err(error) => return Err(error),
    };
    #[cfg(target_os = "linux")]
    if site.verify_open_fd_path() && !verify_open_fd_in_sandbox(site, &file)? {
        return Ok(OpenAttempt::Unavailable);
    }
    Ok(OpenAttempt::File(file))
}

/// 非 Unix 平台的受限打开：经完整路径规范化与 root 前缀校验后打开真实路径。
#[cfg(not(unix))]
pub(super) fn try_open_restricted_sync(
    site: &StaticSiteRuntime,
    path: &Path,
) -> std::io::Result<OpenAttempt> {
    open_canonical_sandboxed_sync(site, path)
}

/// 以 `O_NOFOLLOW` 同步受限打开指定路径（符号链接均收敛为 `Unavailable`）。
pub(super) fn open_static_file_sync(
    site: &StaticSiteRuntime,
    path: &Path,
) -> std::io::Result<OpenedStaticFile> {
    match try_open_restricted_sync(site, path)? {
        OpenAttempt::File(file) => Ok(OpenedStaticFile::File(file)),
        #[cfg(not(unix))]
        OpenAttempt::ResolvedFile { file, .. } => Ok(OpenedStaticFile::File(file)),
        OpenAttempt::Symlink | OpenAttempt::Unavailable => Ok(OpenedStaticFile::Unavailable),
    }
}
