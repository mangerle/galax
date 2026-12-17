//! 平台文件系统安全能力探测：进程级缓存可用内核能力，避免按站点重复探测或误判。

#[cfg(target_os = "linux")]
use std::ffi::OsStr;
#[cfg(target_os = "linux")]
use std::sync::OnceLock;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicU8, Ordering};

/// 判断当前 Linux 环境是否支持基于 `/proc/self/fd/<fd>` 的已打开文件真实路径复核。
///
/// # 设计原理（Why）
/// 不能仅凭 `/proc/self/fd` 目录存在判断能力可用：容器 `hidepid`、挂载命名空间或安全策略可能
/// 禁止 `readlink`。这里在进程生命周期内执行一次真实探针（打开 `/proc/self/status` 并读取其
/// `/proc/self/fd/<fd>` 链接），成功后缓存结果；失败则回退到 canonicalize 兜底沙箱校验，
/// 避免运行期把全部静态资源误判为不可访问并返回 404。首次探测发生在配置代际编译阶段
/// （阻塞线程），不会占用异步工作线程。
pub(crate) fn linux_fd_path_verification_supported() -> bool {
    #[cfg(target_os = "linux")]
    {
        static SUPPORTED: OnceLock<bool> = OnceLock::new();
        *SUPPORTED.get_or_init(probe_proc_fd_readlink)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

#[cfg(target_os = "linux")]
fn probe_proc_fd_readlink() -> bool {
    use std::os::unix::io::AsRawFd;

    let Ok(probe_file) = std::fs::File::open("/proc/self/status") else {
        return false;
    };
    let fd = probe_file.as_raw_fd();
    if fd < 0 {
        return false;
    }
    let mut buf = [0u8; 32];
    let fd_path = proc_fd_link_path(&mut buf, fd);
    matches!(
        std::fs::read_link(fd_path),
        Ok(actual) if !actual.as_os_str().is_empty()
    )
}

/// 在栈缓冲区拼装 `/proc/self/fd/<fd>`，避免热路径格式化字符串分配。
#[cfg(target_os = "linux")]
pub(crate) fn proc_fd_link_path(buf: &mut [u8; 32], fd: std::os::unix::io::RawFd) -> &OsStr {
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    const PREFIX: &[u8] = b"/proc/self/fd/";
    let mut value = fd;
    let mut idx = buf.len();
    loop {
        idx -= 1;
        buf[idx] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 || idx == 0 {
            break;
        }
    }
    let start = idx.saturating_sub(PREFIX.len());
    let prefix_start = start;
    buf[prefix_start..prefix_start + PREFIX.len()].copy_from_slice(PREFIX);
    Path::new(OsStr::from_bytes(&buf[prefix_start..])).as_os_str()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn proc_fd_link_path_uses_stack_buffer_without_allocation() {
        let mut buf = [0u8; 32];
        assert_eq!(
            proc_fd_link_path(&mut buf, 42).to_str(),
            Some("/proc/self/fd/42")
        );
        assert_eq!(
            proc_fd_link_path(&mut buf, 0).to_str(),
            Some("/proc/self/fd/0")
        );
    }
}

#[cfg(target_os = "linux")]
const OPENAT2_STATE_UNKNOWN: u8 = 0;
#[cfg(target_os = "linux")]
const OPENAT2_STATE_SUPPORTED: u8 = 1;
#[cfg(target_os = "linux")]
const OPENAT2_STATE_UNSUPPORTED: u8 = 2;
#[cfg(target_os = "linux")]
static OPENAT2_STATE: AtomicU8 = AtomicU8::new(OPENAT2_STATE_UNKNOWN);

/// 判断当前内核是否已知不支持 `openat2`（用于避免每次请求重复触发 ENOSYS）。
#[cfg(target_os = "linux")]
pub(crate) fn linux_openat2_known_unsupported() -> bool {
    OPENAT2_STATE.load(Ordering::Relaxed) == OPENAT2_STATE_UNSUPPORTED
}

/// 缓存 `openat2` 可用结果（成功返回或已确认内核支持但路径级拒绝）。
#[cfg(target_os = "linux")]
pub(crate) fn mark_linux_openat2_supported() {
    OPENAT2_STATE.store(OPENAT2_STATE_SUPPORTED, Ordering::Relaxed);
}

/// 缓存当前内核不支持 `openat2`，后续请求走 canonicalize/`O_NOFOLLOW` 兼容路径。
#[cfg(target_os = "linux")]
pub(crate) fn mark_linux_openat2_unsupported() {
    OPENAT2_STATE.store(OPENAT2_STATE_UNSUPPORTED, Ordering::Relaxed);
}
