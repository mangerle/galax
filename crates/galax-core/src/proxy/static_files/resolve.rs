//! 站点 root 沙箱内的目标解析：普通文件、目录默认文档、SPA 回退与预压缩变体选择。

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use galax_model::PrecompressedEncoding;

use super::super::static_http::{self, RequestNegotiation};
use super::Representation;
use super::path::ParsedRequestPath;
use crate::static_site::StaticSiteRuntime;

/// 解析阶段文件系统条目类型（完整元数据在受限打开后从文件描述符读取）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FsEntryKind {
    File,
    Directory,
    Other,
}

/// 已确认落在站点 root 内的文件系统条目。
pub(super) struct ResolvedFs {
    pub(super) path: PathBuf,
    kind: FsEntryKind,
}

/// 路径解析决策。
pub(super) enum TargetDecision {
    /// 命中普通文件或目录默认文档；`relative_path` 为相对站点 root 的实际资源路径，
    /// 用于 Cache-Control 前缀规则匹配（目录 index 与 SPA 回退均按真实返回的 index 文件计算）。
    File {
        file: ResolvedFs,
        relative_path: String,
    },
    RedirectTrailingSlash,
    NotFound,
}

/// 在 root 沙箱内解析目标：canonicalize 后校验路径前缀，阻止符号链接逃逸。
async fn resolve_fs(root: &Path, candidate: &Path) -> std::io::Result<Option<ResolvedFs>> {
    let canonical = match tokio::fs::canonicalize(candidate).await {
        Ok(path) => path,
        Err(error) if is_unavailable_io(error.kind()) => return Ok(None),
        Err(error) => return Err(error),
    };
    if !canonical.starts_with(root) {
        return Ok(None);
    }
    match tokio::fs::metadata(&canonical).await {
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

/// 判断 IO 错误是否统一语义化为“资源不可访问”（对外 404）。
///
/// # 设计原理（Why）
/// `NotFound` / `NotADirectory` 与 `PermissionDenied` 统一按 404 处理，避免未授权访问者
/// 通过 403 与 404 的差异探测宿主机路径是否存在（Nginx 默认对权限错误返回 403，此处为
/// 有意的安全加固策略，已在语义矩阵登记）。
pub(super) fn is_unavailable_io(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::PermissionDenied
    )
}

/// 在 root 沙箱内解析普通文件（目录或不存在返回 `None`）。
pub(super) async fn resolve_file(
    root: &Path,
    candidate: &Path,
) -> std::io::Result<Option<ResolvedFs>> {
    Ok(resolve_fs(root, candidate)
        .await?
        .filter(|resolved| resolved.kind == FsEntryKind::File))
}

/// 根据安全校验后的路径分段构造候选磁盘路径。
fn build_candidate_path(site: &StaticSiteRuntime, segments: &[String]) -> PathBuf {
    let mut candidate = site.root.clone();
    for segment in segments {
        candidate.push(segment);
    }
    candidate
}

/// 解析请求目标：普通文件、目录 index（含尾斜杠重定向）或 SPA 回退。
pub(super) async fn resolve_target(
    site: &StaticSiteRuntime,
    parsed: &ParsedRequestPath,
    negotiation: &RequestNegotiation,
) -> std::io::Result<TargetDecision> {
    let candidate = build_candidate_path(site, &parsed.segments);
    match resolve_fs(&site.root, &candidate).await? {
        Some(resolved) if resolved.kind == FsEntryKind::File => Ok(TargetDecision::File {
            file: resolved,
            relative_path: parsed.relative.clone(),
        }),
        Some(resolved) if resolved.kind == FsEntryKind::Directory => {
            resolve_directory(site, resolved, parsed.ends_with_slash, &parsed.relative).await
        }
        Some(_) => Ok(TargetDecision::NotFound),
        None => resolve_miss(site, parsed, negotiation).await,
    }
}

/// 目录请求：存在 index 时缺尾斜杠返回 301，带尾斜杠返回 index，否则 404。
async fn resolve_directory(
    site: &StaticSiteRuntime,
    directory: ResolvedFs,
    ends_with_slash: bool,
    request_relative: &str,
) -> std::io::Result<TargetDecision> {
    let index_candidate = directory.path.join(&site.index);
    let Some(index) = resolve_file(&site.root, &index_candidate).await? else {
        return Ok(TargetDecision::NotFound);
    };
    if !ends_with_slash {
        return Ok(TargetDecision::RedirectTrailingSlash);
    }
    Ok(TargetDecision::File {
        file: index,
        relative_path: join_site_relative(request_relative, &site.index),
    })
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

/// 文件未命中：按 SPA 回退判定返回根 index 或 404。
async fn resolve_miss(
    site: &StaticSiteRuntime,
    parsed: &ParsedRequestPath,
    negotiation: &RequestNegotiation,
) -> std::io::Result<TargetDecision> {
    if site.spa_fallback && static_http::spa_fallback_allowed(&parsed.decoded, negotiation) {
        let index_candidate = site.root.join(&site.index);
        if let Some(index) = resolve_file(&site.root, &index_candidate).await? {
            return Ok(TargetDecision::File {
                file: index,
                relative_path: site.index.clone(),
            });
        }
    }
    Ok(TargetDecision::NotFound)
}

/// 选择最终返回的表示：按配置顺序匹配客户端可接受且存在的预压缩变体。
pub(super) async fn select_representation(
    site: &StaticSiteRuntime,
    base: ResolvedFs,
    negotiation: &RequestNegotiation,
) -> std::io::Result<Representation> {
    if !site.precompressed.is_empty() {
        for encoding in &site.precompressed {
            if !negotiation.accepts_encoding(encoding.http_token()) {
                continue;
            }
            if let Some(variant) = resolve_precompressed(site, &base.path, *encoding).await? {
                return Ok(Representation {
                    base_path: base.path.clone(),
                    serve_path: variant.path,
                    encoding: Some(*encoding),
                });
            }
        }
    }
    Ok(Representation {
        base_path: base.path.clone(),
        serve_path: base.path,
        encoding: None,
    })
}

/// 解析 `<base_path>.<ext>` 预压缩变体，并确保其仍位于 root 沙箱内。
async fn resolve_precompressed(
    site: &StaticSiteRuntime,
    base_path: &Path,
    encoding: PrecompressedEncoding,
) -> std::io::Result<Option<ResolvedFs>> {
    let mut os = base_path.as_os_str().to_os_string();
    os.push(encoding.extension());
    resolve_file(&site.root, &PathBuf::from(os)).await
}
