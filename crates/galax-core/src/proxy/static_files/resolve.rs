//! 站点 root 沙箱内的统一同步目标解析、受限打开与小文件直读。
//!
//! # 设计原理（Why）
//! 将路径解析、目录/SPA 回退、预压缩变体选择、自定义 404 打开、`fstat` 提取与
//! 小文件（`<= 64 KiB`）直读全部合并到单次 `spawn_blocking` 中，使常见小文件请求
//! 仅跨阻塞线程池调度 1 次即完成全部磁盘 IO；同时统一普通文件、内部符号链接变体与
//! 自定义 404 的沙箱判定逻辑，彻底消除快慢路径语义分叉。

use std::ffi::OsString;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use bytes::Bytes;
use galax_model::PrecompressedEncoding;

use super::super::static_http::{NegotiationHints, spa_fallback_allowed_with_hints};
use super::open::{
    OpenAttempt, OpenedStaticFile, is_unavailable_io, open_static_file_sync,
    supports_direct_open_fast_path, try_open_restricted_sync,
};
use super::stream::STATIC_CHUNK_SIZE;
use crate::static_site::StaticSiteRuntime;

/// 最终响应的文件表示：以枚举约束“有编码必为预压缩变体”，普通文件仅保存一份路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Representation {
    /// 直接服务基础文件（无预压缩编码）。
    Identity { path: PathBuf },
    /// 服务预压缩变体：基础路径用于 MIME 推导，变体路径用于日志定位。
    Encoded {
        base_path: PathBuf,
        variant_path: PathBuf,
        encoding: PrecompressedEncoding,
    },
}

impl Representation {
    /// 返回用于 MIME 类型推导的基础路径。
    pub(super) fn base_path(&self) -> &Path {
        match self {
            Self::Identity { path } => path,
            Self::Encoded { base_path, .. } => base_path,
        }
    }

    /// 返回实际读取文件的磁盘路径。
    pub(super) fn serve_path(&self) -> &Path {
        match self {
            Self::Identity { path } => path,
            Self::Encoded { variant_path, .. } => variant_path,
        }
    }

    /// 返回命中的预压缩编码（直接服务基础文件时为 `None`）。
    pub(super) fn encoding(&self) -> Option<PrecompressedEncoding> {
        match self {
            Self::Identity { .. } => None,
            Self::Encoded { encoding, .. } => Some(*encoding),
        }
    }
}

/// 文件响应校验所需的轻量元数据（仅修改时间与长度，避免在枚举/结构体中搬运完整 Metadata）。
#[derive(Debug, Clone, Copy)]
pub(super) struct FileStat {
    modified: Option<SystemTime>,
    len: u64,
}

impl FileStat {
    /// 从文件系统元数据提取响应校验所需字段。
    pub(super) fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        Self {
            modified: metadata.modified().ok(),
            len: metadata.len(),
        }
    }

    /// 返回文件修改时间（不可用时为 `None`）。
    pub(super) fn modified(self) -> Option<SystemTime> {
        self.modified
    }

    /// 返回文件字节长度。
    pub(super) fn len(self) -> u64 {
        self.len
    }
}

/// 已打开文件的响应体载荷：小文件单次阻塞直读内联，大文件或按需读取保留句柄流式写出。
pub(super) enum FilePayload {
    /// 已在阻塞阶段完整读入且长度 `<= STATIC_CHUNK_SIZE` 的零拷贝字节块。
    Inlined(Bytes),
    /// 待分块流式读取的普通文件句柄。
    Stream(std::fs::File),
}

/// 最终服务文件相对站点 root 的路径（用于 Cache-Control 规则匹配）。
///
/// 通过 `Arc<str>` 加起始偏移表示，普通基础文件可直接切片复用已解码请求路径，避免每请求
/// 额外复制一份相对路径字符串；目录 index 与 SPA 回退等派生路径使用拥有型字符串。
#[derive(Debug, Clone)]
pub(super) struct SiteRelativePath {
    text: Arc<str>,
    start: usize,
}

impl SiteRelativePath {
    /// 从已解码请求路径复用底层字符串并跳过前导斜杠。
    fn from_decoded(decoded: &Arc<str>) -> Self {
        let start = decoded
            .len()
            .saturating_sub(decoded.trim_start_matches('/').len());
        Self {
            text: Arc::clone(decoded),
            start,
        }
    }

    /// 由新构造的派生相对路径创建拥有型表示。
    fn from_owned(text: String) -> Self {
        Self {
            text: Arc::from(text),
            start: 0,
        }
    }

    /// 返回相对路径只读切片。
    pub(super) fn as_str(&self) -> &str {
        &self.text[self.start..]
    }
}

/// 已通过受限打开并确认为普通文件的句柄/直读载荷与元数据。
pub(super) struct OpenedFile {
    pub(super) representation: Representation,
    pub(super) payload: FilePayload,
    pub(super) stat: FileStat,
    /// 实际服务文件相对站点 root 的路径（目录 index / SPA 按实际 index 文件计算，用于缓存规则）。
    pub(super) relative_path: SiteRelativePath,
}

/// 已通过受限打开的自定义 404 页面句柄/直读载荷。
pub(super) struct NotFoundFile {
    pub(super) path: PathBuf,
    pub(super) payload: FilePayload,
    pub(super) stat: FileStat,
}

/// 路径解析与打开决策。
pub(super) enum TargetDecision {
    File(OpenedFile),
    RedirectTrailingSlash,
    NotFound(Option<NotFoundFile>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FsEntryKind {
    File,
    Directory,
    Other,
}

struct ResolvedFs {
    path: PathBuf,
    kind: FsEntryKind,
}

enum LocatedBase {
    Found {
        path: PathBuf,
        relative_path: SiteRelativePath,
        preopened: Option<(std::fs::File, FileStat)>,
    },
    RedirectTrailingSlash,
    NotFound,
}

/// 在 root 沙箱内解析目标：canonicalize 后校验路径前缀，阻止符号链接逃逸。
fn resolve_fs_sync(root: &Path, candidate: &Path) -> std::io::Result<Option<ResolvedFs>> {
    let canonical = match std::fs::canonicalize(candidate) {
        Ok(path) => path,
        Err(error) if is_unavailable_io(error.kind()) => return Ok(None),
        Err(error) => return Err(error),
    };
    if !canonical.starts_with(root) {
        return Ok(None);
    }
    match std::fs::metadata(&canonical) {
        Ok(metadata) => {
            let kind = if metadata.is_file() {
                FsEntryKind::File
            } else if metadata.is_dir() {
                FsEntryKind::Directory
            } else {
                FsEntryKind::Other
            };
            Ok(Some(ResolvedFs {
                path: canonical,
                kind,
            }))
        }
        Err(error) if is_unavailable_io(error.kind()) => Ok(None),
        Err(error) => Err(error),
    }
}

/// 在 root 沙箱内解析普通文件（目录或不存在返回 `None`）。
fn resolve_file_sync(root: &Path, candidate: &Path) -> std::io::Result<Option<PathBuf>> {
    Ok(resolve_fs_sync(root, candidate)?
        .filter(|resolved| resolved.kind == FsEntryKind::File)
        .map(|resolved| resolved.path))
}

/// 统一打开普通文件：先尝试 `O_NOFOLLOW` 快速受限打开；仅当遇到内部符号链接（`ELOOP`）时
/// 经 `canonicalize` + root 前缀校验再受限打开目标，消除对不存在文件的多余 `canonicalize`。
fn open_regular_in_sandbox_sync(
    site: &StaticSiteRuntime,
    candidate: &Path,
) -> std::io::Result<Option<(PathBuf, std::fs::File, FileStat)>> {
    let (resolved_path, file) = match try_open_restricted_sync(site, candidate)? {
        OpenAttempt::File(file) => (candidate.to_path_buf(), file),
        #[cfg(not(unix))]
        OpenAttempt::ResolvedFile { path, file } => (path, file),
        OpenAttempt::Symlink => {
            let Some(path) = resolve_file_sync(site.root(), candidate)? else {
                return Ok(None);
            };
            let OpenedStaticFile::File(file) = open_static_file_sync(site, &path)? else {
                return Ok(None);
            };
            (path, file)
        }
        OpenAttempt::Unavailable => return Ok(None),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Ok(None);
    }
    Ok(Some((
        resolved_path,
        file,
        FileStat::from_metadata(&metadata),
    )))
}

/// 对小文件（`0 < len <= STATIC_CHUNK_SIZE`）在阻塞阶段直接读入内存，消除异步侧额外读取调度；
/// 使用 `take` 上限保护防止并发写入导致读入无界内容。
fn prepare_file_payload(
    mut file: std::fs::File,
    mut stat: FileStat,
    skip_preload: bool,
) -> std::io::Result<(FilePayload, FileStat)> {
    let len = stat.len();
    if skip_preload || len == 0 || len > STATIC_CHUNK_SIZE as u64 {
        return Ok((FilePayload::Stream(file), stat));
    }
    let limit = STATIC_CHUNK_SIZE as u64 + 1;
    let mut buf = Vec::with_capacity(len as usize);
    (&mut file).take(limit).read_to_end(&mut buf)?;
    if buf.len() > STATIC_CHUNK_SIZE {
        file.seek(SeekFrom::Start(0))?;
        let refreshed = FileStat::from_metadata(&file.metadata()?);
        return Ok((FilePayload::Stream(file), refreshed));
    }
    stat.len = buf.len() as u64;
    Ok((FilePayload::Inlined(Bytes::from(buf)), stat))
}

/// 根据已安全校验的解码路径构造候选磁盘路径。
fn build_candidate_path(site: &StaticSiteRuntime, decoded: &str) -> PathBuf {
    let mut candidate = PathBuf::with_capacity(site.root().as_os_str().len() + decoded.len());
    candidate.push(site.root());
    for segment in decoded.split('/') {
        if !segment.is_empty() {
            candidate.push(segment);
        }
    }
    candidate
}

/// 定位基础普通文件或判定目录重定向 / 404（含目录默认文档与 SPA 回退）。
///
/// 当站点开启预压缩且客户端携带匹配编码时跳过预先打开基础 fd，避免命中 `.br`/`.gz` 后
/// 白白触发基础文件的 `open` + `/proc/self/fd` `readlink` + `close`。
fn locate_base_target_sync(
    site: &StaticSiteRuntime,
    decoded: &Arc<str>,
    ends_with_slash: bool,
    hints: &NegotiationHints,
) -> std::io::Result<LocatedBase> {
    let candidate = build_candidate_path(site, decoded.as_ref());
    let relative = decoded.trim_start_matches('/');
    // 带尾斜杠的请求只可能指向目录，跳过目录快速打开尝试并按目录路径解析。
    if !ends_with_slash
        && supports_direct_open_fast_path(site)
        && !hints.has_accepted_encodings()
        && let OpenAttempt::File(file) = try_open_restricted_sync(site, &candidate)?
    {
        let metadata = file.metadata()?;
        if metadata.is_file() {
            return Ok(LocatedBase::Found {
                path: candidate,
                relative_path: SiteRelativePath::from_decoded(decoded),
                preopened: Some((file, FileStat::from_metadata(&metadata))),
            });
        }
    }

    match resolve_fs_sync(site.root(), &candidate)? {
        Some(resolved) if resolved.kind == FsEntryKind::File => {
            if ends_with_slash {
                // 普通文件后追加尾斜杠不是合法目录请求（与 Nginx ENOTDIR -> 404 语义对齐）。
                Ok(LocatedBase::NotFound)
            } else {
                Ok(LocatedBase::Found {
                    path: resolved.path,
                    relative_path: SiteRelativePath::from_decoded(decoded),
                    preopened: None,
                })
            }
        }
        Some(resolved) if resolved.kind == FsEntryKind::Directory => {
            locate_directory_index_sync(site, &resolved.path, ends_with_slash, relative)
        }
        Some(_) => Ok(LocatedBase::NotFound),
        None => locate_spa_fallback_sync(site, decoded.as_ref(), hints),
    }
}

/// 解析目录请求：存在 index 时缺尾斜杠返回 301，带尾斜杠返回 index，否则 404。
fn locate_directory_index_sync(
    site: &StaticSiteRuntime,
    directory: &Path,
    ends_with_slash: bool,
    request_relative: &str,
) -> std::io::Result<LocatedBase> {
    let index_candidate = directory.join(site.index());
    let Some((index_path, file, stat)) = open_regular_in_sandbox_sync(site, &index_candidate)?
    else {
        return Ok(LocatedBase::NotFound);
    };
    if !ends_with_slash {
        return Ok(LocatedBase::RedirectTrailingSlash);
    }
    Ok(LocatedBase::Found {
        path: index_path,
        relative_path: SiteRelativePath::from_owned(join_site_relative(
            request_relative,
            site.index(),
        )),
        preopened: Some((file, stat)),
    })
}

/// 解析未命中时的 SPA index 回退。
fn locate_spa_fallback_sync(
    site: &StaticSiteRuntime,
    decoded: &str,
    hints: &NegotiationHints,
) -> std::io::Result<LocatedBase> {
    if site.spa_fallback() && spa_fallback_allowed_with_hints(decoded, hints) {
        let index_candidate = site.root().join(site.index());
        if let Some((index_path, file, stat)) =
            open_regular_in_sandbox_sync(site, &index_candidate)?
        {
            return Ok(LocatedBase::Found {
                path: index_path,
                relative_path: SiteRelativePath::from_owned(site.index().to_string()),
                preopened: Some((file, stat)),
            });
        }
    }
    Ok(LocatedBase::NotFound)
}

/// 拼接目录请求路径与默认文档相对路径，得到实际返回文件的站点相对路径。
fn join_site_relative(request_relative: &str, index: &str) -> String {
    let trimmed = request_relative.trim_matches('/');
    if trimmed.is_empty() {
        return index.to_string();
    }
    let mut relative = String::with_capacity(trimmed.len() + 1 + index.len());
    relative.push_str(trimmed);
    relative.push('/');
    relative.push_str(index);
    relative
}

/// 尝试打开预压缩变体；无论基础文件经何路径命中，均走同一预压缩逻辑。
fn try_open_precompressed_sync(
    site: &StaticSiteRuntime,
    base_path: &Path,
    hints: &NegotiationHints,
) -> std::io::Result<Option<(PrecompressedEncoding, PathBuf, std::fs::File, FileStat)>> {
    let mut variant_os = OsString::with_capacity(base_path.as_os_str().len() + ".gzip".len());
    for encoding in hints.accepted_encodings() {
        variant_os.clear();
        variant_os.push(base_path.as_os_str());
        variant_os.push(encoding.extension());
        let variant_candidate = Path::new(&variant_os);
        if let Some((variant_path, file, stat)) =
            open_regular_in_sandbox_sync(site, variant_candidate)?
        {
            return Ok(Some((encoding, variant_path, file, stat)));
        }
    }
    Ok(None)
}

/// 同步尝试打开自定义 404 文件（允许站点内部符号链接并做沙箱校验，与编译期校验语义一致）。
pub(super) fn open_not_found_sync(
    site: &StaticSiteRuntime,
    skip_preload: bool,
) -> Option<NotFoundFile> {
    let relative = site.not_found()?;
    let candidate = site.root().join(relative);
    match open_regular_in_sandbox_sync(site, &candidate) {
        Ok(Some((path, file, stat))) => match prepare_file_payload(file, stat, skip_preload) {
            Ok((payload, stat)) => Some(NotFoundFile {
                path,
                payload,
                stat,
            }),
            Err(error) => {
                log::debug!(
                    "静态站点 [{}] 预读自定义 404 文件 [{}] 失败，回退标准 404: {}",
                    site.id(),
                    candidate.display(),
                    error
                );
                None
            }
        },
        Ok(None) => None,
        Err(error) => {
            log::debug!(
                "静态站点 [{}] 打开自定义 404 文件 [{}] 失败，回退标准 404: {}",
                site.id(),
                candidate.display(),
                error
            );
            None
        }
    }
}

/// 统一同步解析静态请求目标、受限打开句柄并在条件允许时完成小文件直读（单次 `spawn_blocking`）。
pub(super) fn resolve_and_open_sync(
    site: &StaticSiteRuntime,
    decoded: &Arc<str>,
    ends_with_slash: bool,
    hints: &NegotiationHints,
) -> std::io::Result<TargetDecision> {
    match locate_base_target_sync(site, decoded, ends_with_slash, hints)? {
        LocatedBase::RedirectTrailingSlash => Ok(TargetDecision::RedirectTrailingSlash),
        LocatedBase::NotFound => Ok(TargetDecision::NotFound(open_not_found_sync(
            site,
            hints.skip_body_preload,
        ))),
        LocatedBase::Found {
            path,
            relative_path,
            preopened,
        } => {
            let (representation, file, stat) = if let Some((encoding, variant_path, file, stat)) =
                try_open_precompressed_sync(site, &path, hints)?
            {
                (
                    Representation::Encoded {
                        base_path: path,
                        variant_path,
                        encoding,
                    },
                    file,
                    stat,
                )
            } else if let Some((file, stat)) = preopened {
                (Representation::Identity { path }, file, stat)
            } else if let Some((resolved_path, file, stat)) =
                open_regular_in_sandbox_sync(site, &path)?
            {
                (
                    Representation::Identity {
                        path: resolved_path,
                    },
                    file,
                    stat,
                )
            } else {
                return Ok(TargetDecision::NotFound(open_not_found_sync(
                    site,
                    hints.skip_body_preload,
                )));
            };
            let (payload, stat) = prepare_file_payload(file, stat, hints.skip_body_preload)?;
            Ok(TargetDecision::File(OpenedFile {
                representation,
                payload,
                stat,
                relative_path,
            }))
        }
    }
}
