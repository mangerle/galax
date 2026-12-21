//! ACME 运行时状态收口：并发签发互斥守卫与 HTTP-01 挑战 TTL 跟踪。
//!
//! # 设计原理（Why）
//! 将原本散落在全局函数中的两个 `OnceLock<Mutex<...>>` 收敛为内聚的 [`AcmeRuntimeState`]，
//! 支持单元测试构造独立实例做并发与过期清扫验证，生产路径通过单一进程级单例复用。

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use parking_lot::Mutex;

/// HTTP-01 挑战 token 最大存活时长，防止异常中断后残留永久条目。
pub(super) const HTTP01_CHALLENGE_TTL: Duration = Duration::from_secs(15 * 60);

/// ACME 签发互斥与 HTTP-01 过期表状态容器。
#[derive(Default)]
pub(super) struct AcmeRuntimeState {
    inflight_cert_issues: Mutex<HashSet<String>>,
    http01_deadlines: Mutex<HashMap<String, SystemTime>>,
}

impl AcmeRuntimeState {
    /// 获取进程级共享状态实例。
    pub(super) fn global() -> &'static Self {
        static STATE: OnceLock<AcmeRuntimeState> = OnceLock::new();
        STATE.get_or_init(Self::default)
    }

    /// 占用指定证书的签发互斥锁；若正在签发中则返回冲突错误。
    pub(super) fn acquire_issue_guard(&self, cert_id: &str) -> anyhow::Result<CertIssueGuard<'_>> {
        let mut guard = self.inflight_cert_issues.lock();
        if !guard.insert(cert_id.to_string()) {
            anyhow::bail!("证书 [{cert_id}] 正在签发或续签中，请勿并发重复提交");
        }
        Ok(CertIssueGuard {
            state: self,
            cert_id: cert_id.to_string(),
        })
    }

    /// 登记或移除活跃 HTTP-01 挑战 token 的过期时刻。
    pub(super) fn track_http01_deadline(&self, token: &str, active: bool) {
        let mut deadlines = self.http01_deadlines.lock();
        if active {
            deadlines.insert(token.to_string(), SystemTime::now() + HTTP01_CHALLENGE_TTL);
        } else {
            deadlines.remove(token);
        }
    }

    /// 原子摘除并返回所有已超过 TTL 的过期 HTTP-01 挑战 token。
    pub(super) fn drain_expired_http01(&self, now: SystemTime) -> Vec<String> {
        let mut deadlines = self.http01_deadlines.lock();
        let expired: Vec<String> = deadlines
            .iter()
            .filter(|(_, exp)| **exp <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for token in &expired {
            deadlines.remove(token);
        }
        expired
    }
}

/// 证书签发互斥 RAII 守卫（Drop 自动归还）。
pub(super) struct CertIssueGuard<'a> {
    state: &'a AcmeRuntimeState,
    cert_id: String,
}

impl Drop for CertIssueGuard<'_> {
    fn drop(&mut self) {
        self.state.inflight_cert_issues.lock().remove(&self.cert_id);
    }
}
