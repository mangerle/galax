//! Kubernetes Watch 长连接流解析与事件消费。

use crate::K8sHttpError;

/// 单行 Watch JSON 事件最大字节上限（4 MiB，防异常大对象触发内存放大）。
const MAX_WATCH_LINE_BYTES: usize = 4 * 1024 * 1024;

/// 单次 K8s Watch 流消费结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum K8sWatchOutcome {
    /// 收到 ADDED / MODIFIED / DELETED 变更事件，附带最新 resourceVersion。
    Changed { resource_version: Option<String> },
    /// 仅收到 BOOKMARK 心跳或正常超时结束，无资源内容变更。
    Idle { resource_version: Option<String> },
    /// resourceVersion 已过期（HTTP 410 或 ERROR 410），调用方须重新 List。
    Expired,
}

/// 持续消费整个 Watch 流：每收到 `ADDED`/`MODIFIED`/`DELETED` 事件立即触发 `on_change` 回调，
/// 仅在流正常结束（超时/EOF）或收到 `ERROR 410` 时返回，避免单事件即断流引发高频重建。
pub(crate) async fn consume_watch_stream_continuous<F>(
    resp: &mut reqwest::Response,
    resource_label: &str,
    mut on_change: F,
) -> Result<K8sWatchOutcome, K8sHttpError>
where
    F: FnMut(Option<&str>),
{
    let mut line_buf: Vec<u8> = Vec::with_capacity(1024);
    let mut latest_rv: Option<String> = None;
    let mut saw_change = false;

    while let Some(chunk) = resp.chunk().await.map_err(|err| {
        K8sHttpError::Other(format!(
            "读取 Kubernetes {resource_label} Watch 流失败: {err}"
        ))
    })? {
        for &byte in &chunk {
            if byte == b'\n' {
                if let Some(outcome) =
                    parse_watch_event_line(&line_buf, &mut latest_rv, resource_label)
                {
                    match outcome {
                        K8sWatchOutcome::Expired => return Ok(K8sWatchOutcome::Expired),
                        K8sWatchOutcome::Changed { resource_version } => {
                            saw_change = true;
                            on_change(resource_version.as_deref());
                        }
                        K8sWatchOutcome::Idle { .. } => {}
                    }
                }
                line_buf.clear();
            } else if line_buf.len() < MAX_WATCH_LINE_BYTES {
                line_buf.push(byte);
            } else {
                return Err(K8sHttpError::Other(format!(
                    "Kubernetes {resource_label} Watch 事件单行超过 {MAX_WATCH_LINE_BYTES} 字节上限，终止当前流以触发全量重新同步"
                )));
            }
        }
    }

    if !line_buf.is_empty()
        && let Some(outcome) = parse_watch_event_line(&line_buf, &mut latest_rv, resource_label)
    {
        match outcome {
            K8sWatchOutcome::Expired => return Ok(K8sWatchOutcome::Expired),
            K8sWatchOutcome::Changed { resource_version } => {
                saw_change = true;
                on_change(resource_version.as_deref());
            }
            K8sWatchOutcome::Idle { .. } => {}
        }
    }

    if saw_change {
        Ok(K8sWatchOutcome::Changed {
            resource_version: latest_rv,
        })
    } else {
        Ok(K8sWatchOutcome::Idle {
            resource_version: latest_rv,
        })
    }
}

/// 消费 Watch 流直至收到首个变更事件、410 过期或流结束（兼容旧单次等待语义）。
pub(crate) async fn consume_watch_stream_once(
    resp: &mut reqwest::Response,
    resource_label: &str,
) -> Result<K8sWatchOutcome, K8sHttpError> {
    let mut line_buf: Vec<u8> = Vec::with_capacity(1024);
    let mut latest_rv: Option<String> = None;

    while let Some(chunk) = resp.chunk().await.map_err(|err| {
        K8sHttpError::Other(format!(
            "读取 Kubernetes {resource_label} Watch 流失败: {err}"
        ))
    })? {
        for &byte in &chunk {
            if byte == b'\n' {
                if let Some(outcome) =
                    parse_watch_event_line(&line_buf, &mut latest_rv, resource_label)
                {
                    return Ok(outcome);
                }
                line_buf.clear();
            } else if line_buf.len() < MAX_WATCH_LINE_BYTES {
                line_buf.push(byte);
            } else {
                return Err(K8sHttpError::Other(format!(
                    "Kubernetes {resource_label} Watch 事件单行超过 {MAX_WATCH_LINE_BYTES} 字节上限，终止当前流以触发全量重新同步"
                )));
            }
        }
    }

    if !line_buf.is_empty()
        && let Some(outcome) = parse_watch_event_line(&line_buf, &mut latest_rv, resource_label)
    {
        return Ok(outcome);
    }

    Ok(K8sWatchOutcome::Idle {
        resource_version: latest_rv,
    })
}

fn parse_watch_event_line(
    line: &[u8],
    latest_rv: &mut Option<String>,
    resource_label: &str,
) -> Option<K8sWatchOutcome> {
    let Ok(text) = std::str::from_utf8(line) else {
        log::warn!("Kubernetes {resource_label} Watch 流包含非法 UTF-8 行，已跳过");
        return None;
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val = match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(v) => v,
        Err(err) => {
            log::warn!("解析 Kubernetes {resource_label} Watch 事件 JSON 失败: {err}");
            return None;
        }
    };
    let event_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if let Some(rv) = val
        .get("object")
        .and_then(|o| o.get("metadata"))
        .and_then(|m| m.get("resourceVersion"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        *latest_rv = Some(rv.to_string());
    }

    match event_type {
        "ADDED" | "MODIFIED" | "DELETED" => Some(K8sWatchOutcome::Changed {
            resource_version: latest_rv.clone(),
        }),
        "ERROR" => {
            let code = val
                .get("object")
                .and_then(|o| o.get("code"))
                .and_then(|c| c.as_u64());
            if code == Some(410) {
                Some(K8sWatchOutcome::Expired)
            } else {
                let msg = val
                    .get("object")
                    .and_then(|o| o.get("message"))
                    .and_then(|m| m.as_str())
                    .unwrap_or("未知错误");
                log::warn!(
                    "Kubernetes {resource_label} Watch 流返回 ERROR 事件 (code={code:?}): {msg}"
                );
                None
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_watch_event_line_handles_change_bookmark_and_410_error() {
        let mut rv = None;
        let changed = parse_watch_event_line(
            br#"{"type":"MODIFIED","object":{"metadata":{"resourceVersion":"42"}}}"#,
            &mut rv,
            "HTTPRoute",
        );
        assert_eq!(
            changed,
            Some(K8sWatchOutcome::Changed {
                resource_version: Some("42".to_string())
            })
        );
        assert_eq!(rv.as_deref(), Some("42"));

        let bookmark = parse_watch_event_line(
            br#"{"type":"BOOKMARK","object":{"metadata":{"resourceVersion":"43"}}}"#,
            &mut rv,
            "HTTPRoute",
        );
        assert_eq!(bookmark, None);
        assert_eq!(rv.as_deref(), Some("43"));

        let expired = parse_watch_event_line(
            br#"{"type":"ERROR","object":{"code":410,"message":"too old resource version"}}"#,
            &mut rv,
            "HTTPRoute",
        );
        assert_eq!(expired, Some(K8sWatchOutcome::Expired));
    }
}
