//! 基于 `coordination.k8s.io/v1` `Lease` 的轻量多副本选主器。
//!
//! # 设计原理（Why）
//! 多副本部署时，多个网关 Pod 同时 PATCH Gateway API `/status` 会引发乐观锁冲突与写入风暴。
//! 本模块独立承载 Lease 抢占、续约与过期判定逻辑，使其在独立协程中以固定周期（5s）运行，
//! 彻底与 Status HTTP 回写解耦，杜绝大规模 Route 回写饿死 Lease 续约引发的多副本脑裂。

use galax_k8s_client::K8sHttpClient;
use jiff::Timestamp;
use serde_json::Value;

use super::model::{LeaseMeta, LeaseResource, LeaseSpec};

/// 默认 Lease 租约有效期（秒）。
const DEFAULT_LEASE_DURATION_SECS: i32 = 15;

/// 基于 `coordination.k8s.io/v1` `Lease` 的轻量多副本选主器。
pub(super) struct K8sLeaseElector {
    namespace: String,
    lease_name: String,
    holder_identity: String,
    lease_duration_secs: i32,
}

impl K8sLeaseElector {
    pub(super) fn new(namespace: String, lease_name: String, holder_identity: String) -> Self {
        Self {
            namespace,
            lease_name,
            holder_identity,
            lease_duration_secs: DEFAULT_LEASE_DURATION_SECS,
        }
    }

    /// 尝试获取或续约 Lease；返回 `true` 表示当前副本为 Leader，有权执行 Status 回写。
    pub(super) async fn try_acquire_or_renew(&self, k8s: &K8sHttpClient) -> bool {
        let base = k8s.base_url();
        let list_url = format!(
            "{base}/apis/coordination.k8s.io/v1/namespaces/{}/leases",
            self.namespace
        );
        let item_url = format!("{list_url}/{}", self.lease_name);
        let now_rfc3339 = format_rfc3339_utc_now();

        match k8s
            .get_json_opt::<LeaseResource>(&item_url, "Gateway API Leader Lease")
            .await
        {
            Ok(None) => {
                // Lease 尚不存在，尝试原子创建
                let new_lease = LeaseResource {
                    metadata: LeaseMeta {
                        name: self.lease_name.clone(),
                        namespace: self.namespace.clone(),
                        resource_version: None,
                    },
                    spec: LeaseSpec {
                        holder_identity: Some(self.holder_identity.clone()),
                        lease_duration_seconds: Some(self.lease_duration_secs),
                        acquire_time: Some(now_rfc3339.clone()),
                        renew_time: Some(now_rfc3339),
                        lease_transitions: Some(0),
                    },
                    ..LeaseResource::default()
                };
                match k8s
                    .post_json::<LeaseResource, Value>(
                        &list_url,
                        &new_lease,
                        "创建 Gateway API Leader Lease",
                    )
                    .await
                {
                    Ok(_) => true,
                    Err(err) => {
                        log::debug!("创建 Gateway API Leader Lease 未抢占成功: {err}");
                        false
                    }
                }
            }
            Ok(Some(mut existing)) => {
                let is_self =
                    existing.spec.holder_identity.as_deref() == Some(self.holder_identity.as_str());
                let expired = is_lease_expired(&existing.spec, self.lease_duration_secs);
                if !is_self && !expired {
                    return false;
                }

                let transitions = existing.spec.lease_transitions.unwrap_or(0);
                existing.spec.holder_identity = Some(self.holder_identity.clone());
                existing.spec.lease_duration_seconds = Some(self.lease_duration_secs);
                existing.spec.renew_time = Some(now_rfc3339.clone());
                if !is_self {
                    existing.spec.acquire_time = Some(now_rfc3339);
                    existing.spec.lease_transitions = Some(transitions.saturating_add(1));
                }

                match k8s
                    .put_json::<LeaseResource, Value>(
                        &item_url,
                        &existing,
                        "续约 Gateway API Leader Lease",
                    )
                    .await
                {
                    Ok(_) => true,
                    Err(err) => {
                        log::debug!("更新 Gateway API Leader Lease 冲突或失败: {err}");
                        false
                    }
                }
            }
            Err(err) => {
                log::warn!("读取 Gateway API Leader Lease 失败，本轮跳过 Status 回写: {err}");
                false
            }
        }
    }
}

/// 生成 UTC RFC3339 微秒时间戳（复用工作区 `jiff::Timestamp`，兼容 K8s MicroTime 与 Time）。
pub(super) fn format_rfc3339_utc_now() -> String {
    Timestamp::now().to_string()
}

/// 判断 Lease 是否已超过 `leaseDurationSeconds` 过期（复用 `jiff::Timestamp`，支持任意时区偏移且无 UTF-8 切片 panic）。
fn is_lease_expired(spec: &LeaseSpec, fallback_duration: i32) -> bool {
    let Some(renew_str) = spec.renew_time.as_deref() else {
        return true;
    };
    let Ok(renew_ts) = renew_str.parse::<Timestamp>() else {
        return true;
    };
    let duration = i64::from(
        spec.lease_duration_seconds
            .unwrap_or(fallback_duration)
            .max(1),
    );
    Timestamp::now()
        .as_second()
        .saturating_sub(renew_ts.as_second())
        > duration
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::Span;

    #[test]
    fn is_lease_expired_handles_non_ascii_and_timezone_offsets() {
        let bad = LeaseSpec {
            renew_time: Some("2026-01-01T00:00:中".to_string()),
            lease_duration_seconds: Some(15),
            ..LeaseSpec::default()
        };
        assert!(
            is_lease_expired(&bad, 15),
            "非 ASCII 输入不得 panic 并应判为过期"
        );

        let future = Timestamp::now()
            .checked_add(Span::new().seconds(60))
            .expect("构造未来时间戳应成功");
        let fresh = LeaseSpec {
            renew_time: Some(future.to_string()),
            lease_duration_seconds: Some(15),
            ..LeaseSpec::default()
        };
        assert!(!is_lease_expired(&fresh, 15));

        let offset_old = LeaseSpec {
            renew_time: Some("2020-01-01T08:00:00+08:00".to_string()),
            lease_duration_seconds: Some(15),
            ..LeaseSpec::default()
        };
        assert!(is_lease_expired(&offset_old, 15));
    }
}
