use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::SourceCore;
use super::backoff::{Jitter, RetryBackoff};

/// 启动拉取型发现源的周期刷新任务。
///
/// 正常路径按固定间隔刷新；单次失败后进入指数退避（上限 30 秒），成功后立即
/// 重置。任务持有 `SourceCore` 的弱引用，避免与生命周期管理器形成 `Arc` 环。
pub(crate) fn spawn_polling_task(core: &Arc<SourceCore>, interval: Duration) {
    if interval.is_zero() {
        return;
    }
    let token = core.lifecycle.token();
    let weak_core = Arc::downgrade(core);
    let max_delay = Duration::from_secs(30).max(interval);
    let jitter_max_ms = (interval.as_millis() / 5).min(1000) as u64;

    // 任务只持有 `SourceCore` 的弱引用，因此不会形成「core 持有 JoinSet、
    // JoinSet 持有 core」的 Arc 环。
    core.lifecycle.spawn(async move {
        let mut jitter = Jitter::from_entropy();
        let mut backoff = RetryBackoff::with_jitter(interval, max_delay, jitter_max_ms);
        let mut use_backoff = false;
        loop {
            let delay = if use_backoff {
                backoff.next_delay()
            } else {
                interval + Duration::from_millis(jitter.next_ms(jitter_max_ms))
            };
            if !sleep_or_shutdown(&token, delay).await {
                break;
            }
            let Some(core) = weak_core.upgrade() else {
                break;
            };
            match core.refresh().await {
                Ok(()) => {
                    use_backoff = false;
                    backoff.reset();
                }
                Err(error) => {
                    use_backoff = true;
                    log::warn!(
                        "服务发现源 [id={}] 周期刷新失败，进入退避重试: {:?}",
                        core.id(),
                        error
                    );
                }
            }
        }
        log::debug!("服务发现周期刷新任务已退出");
    });
}

/// 等待指定时长；收到停机信号时返回 `false`。
async fn sleep_or_shutdown(token: &CancellationToken, duration: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => true,
        _ = token.cancelled() => false,
    }
}
