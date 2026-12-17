use crate::ServiceInstance;
use crate::client::InstanceSnapshot;
use crate::core::store::{send_snapshot_if_changed, to_snapshot};
use nacos_sdk::api::naming::{NamingChangeEvent, NamingEventListener};
use std::sync::Arc;
use tokio::sync::watch;

pub(super) struct NacosListener {
    pub(super) service_name: String,
    pub(super) group_name: String,
    pub(super) tx: watch::Sender<InstanceSnapshot>,
}

impl NamingEventListener for NacosListener {
    fn event(&self, event: Arc<NamingChangeEvent>) {
        log::debug!(
            "接收到 Nacos 实例变更 Push 事件，服务: {:?}",
            event.service_name
        );

        // SDK 在服务端返回异常响应时可能携带 `instances = None`：这类推送不是权威空快照，
        // 必须忽略而非清空已生效 LB 实例，避免瞬时网络/协议异常导致服务被误摘空。
        // 合法空列表或全部实例被 enabled/healthy 过滤后，会继续落为空快照并正常广播。
        let Some(nacos_insts) = event.instances.as_deref() else {
            log::warn!(
                "收到 Nacos 实例变更推送但实例列表缺失，已忽略本次异常推送: service={}",
                self.service_name
            );
            return;
        };

        let instances = to_snapshot(
            nacos_insts
                .iter()
                .filter(|inst| inst.enabled && inst.healthy)
                .filter_map(|inst| {
                    map_nacos_instance_ref(inst, &self.service_name, &self.group_name)
                })
                .collect(),
        );

        if !send_snapshot_if_changed(&self.tx, instances) {
            log::trace!(
                "Nacos 推送快照内容未变化，跳过广播: service={}",
                self.service_name
            );
        }
    }
}

// 辅助函数：将 Nacos SDK 的 ServiceInstance 结构体映射为网关定义的 ServiceInstance，规避代码重复。
//
// 返回 Option:port 非法(超出 u16 范围或为 0)时返回 None,由调用方 filter_map 跳过。
// nacos-sdk 的 port 类型为 i32,负值(如 -1 是 Nacos "未设置"惯例)或超 65535 的值
// 经 `as u16` 截断会产生错误端口号,导致连接到错误服务或不可达地址。
pub(super) fn map_nacos_instance(
    inst: nacos_sdk::api::naming::ServiceInstance,
    service_name: &str,
    group_name: &str,
) -> Option<ServiceInstance> {
    let port = u16::try_from(inst.port).ok().filter(|&p| p != 0)?;
    let weight = normalize_nacos_weight(inst.weight);
    let nacos_sdk::api::naming::ServiceInstance {
        instance_id,
        ip,
        metadata,
        ..
    } = inst;
    let instance_id = resolve_instance_id(instance_id, group_name, &ip, port, service_name);
    Some(ServiceInstance {
        instance_id,
        service_name: service_name.to_string(),
        ip,
        port,
        metadata,
        weight,
        sni_host: None,
    })
}

/// 借用映射 Nacos 推送事件中的实例，避免推送热路径先把整个事件实例表深拷贝一份再过滤。
///
/// 仅对通过 `enabled && healthy` 过滤的实例克隆字段；被过滤实例不产生任何分配。
pub(super) fn map_nacos_instance_ref(
    inst: &nacos_sdk::api::naming::ServiceInstance,
    service_name: &str,
    group_name: &str,
) -> Option<ServiceInstance> {
    let port = u16::try_from(inst.port).ok().filter(|&p| p != 0)?;
    let instance_id = resolve_instance_id(
        inst.instance_id.clone(),
        group_name,
        &inst.ip,
        port,
        service_name,
    );
    Some(ServiceInstance {
        instance_id,
        service_name: service_name.to_string(),
        ip: inst.ip.clone(),
        port,
        metadata: inst.metadata.clone(),
        weight: normalize_nacos_weight(inst.weight),
        sni_host: None,
    })
}

/// 解析实例 ID；缺省时生成含 group 的兜底 ID。
///
/// 多命名空间/多 group 下同名服务相同 ip:port 的实例属于不同实体，若按
/// `ip#port#service` 折叠会被 composite 合并当成同一实例互相覆盖，导致
/// 健康状态、权重状态与活跃连接计数串扰。
fn resolve_instance_id(
    instance_id: Option<String>,
    group_name: &str,
    ip: &str,
    port: u16,
    service_name: &str,
) -> String {
    instance_id.unwrap_or_else(|| format!("{}#{}#{}#{}", group_name, ip, port, service_name))
}

/// 归一化 Nacos 权重（f64 0..100，默认 1.0）为网关 u32 权重（默认对齐为 100）。
///
/// Nacos 权重为 0.0 代表实例被隔离/停用，保留 0 权重；NaN、负数或无穷大等非法值
/// 安全回退为基准权重 100。
fn normalize_nacos_weight(weight: f64) -> u32 {
    if weight.is_finite() && weight >= 0.0 {
        (weight * 100.0).round().clamp(0.0, 100000.0) as u32
    } else {
        100
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use nacos_sdk::api::naming::ServiceInstance as NacosInstance;

    fn nacos_instance(port: i32, weight: f64) -> NacosInstance {
        NacosInstance {
            instance_id: None,
            ip: "10.0.0.1".to_string(),
            port,
            weight,
            healthy: true,
            enabled: true,
            ephemeral: true,
            cluster_name: None,
            service_name: Some("svc".to_string()),
            metadata: HashMap::new(),
        }
    }

    #[test]
    fn map_nacos_instance_rejects_invalid_ports() {
        assert!(map_nacos_instance(nacos_instance(0, 1.0), "svc", "g").is_none());
        assert!(map_nacos_instance(nacos_instance(-1, 1.0), "svc", "g").is_none());
        assert!(map_nacos_instance(nacos_instance(65536, 1.0), "svc", "g").is_none());
        assert!(map_nacos_instance(nacos_instance(8080, 1.0), "svc", "g").is_some());
    }

    #[test]
    fn map_nacos_instance_normalizes_weight() {
        assert_eq!(
            map_nacos_instance(nacos_instance(8080, 1.5), "svc", "g")
                .expect("合法实例应映射成功")
                .weight,
            150
        );
        assert_eq!(
            map_nacos_instance(nacos_instance(8080, 0.0), "svc", "g")
                .expect("合法实例应映射成功")
                .weight,
            0
        );
        assert_eq!(
            map_nacos_instance(nacos_instance(8080, f64::NAN), "svc", "g")
                .expect("合法实例应映射成功")
                .weight,
            100
        );
        assert_eq!(
            map_nacos_instance(nacos_instance(8080, -1.0), "svc", "g")
                .expect("合法实例应映射成功")
                .weight,
            100
        );
    }

    #[test]
    fn map_nacos_instance_falls_back_to_group_prefixed_id() {
        let instance = map_nacos_instance(nacos_instance(8080, 1.0), "svc", "gray")
            .expect("合法实例应映射成功");
        assert_eq!(instance.instance_id, "gray#10.0.0.1#8080#svc");
    }

    fn event(instances: Vec<NacosInstance>) -> NamingChangeEvent {
        NamingChangeEvent {
            service_name: "svc".to_string(),
            group_name: "g".to_string(),
            clusters: String::new(),
            instances: Some(instances),
        }
    }

    #[test]
    fn listener_skips_duplicate_push() {
        let (tx, mut rx) = watch::channel(Vec::new().into());
        rx.borrow_and_update();
        let listener = NacosListener {
            service_name: "svc".to_string(),
            group_name: "g".to_string(),
            tx,
        };

        listener.event(Arc::new(event(vec![nacos_instance(8080, 1.0)])));
        assert!(
            rx.has_changed().expect("接收端应保持连接"),
            "首次推送必须唤醒接收端"
        );
        let _ = rx.borrow_and_update();

        listener.event(Arc::new(event(vec![nacos_instance(8080, 1.0)])));
        assert!(
            !rx.has_changed().expect("接收端应保持连接"),
            "内容未变化的重复推送不得唤醒接收端"
        );
    }

    #[test]
    fn listener_deduplicates_instances_by_id() {
        let (tx, rx) = watch::channel(Vec::new().into());
        let listener = NacosListener {
            service_name: "svc".to_string(),
            group_name: "g".to_string(),
            tx,
        };

        listener.event(Arc::new(event(vec![
            nacos_instance(8080, 1.0),
            nacos_instance(8080, 1.0),
        ])));
        assert_eq!(rx.borrow().len(), 1, "重复实例应在快照入口被去重");
    }

    fn snapshot_of(instances: Vec<NacosInstance>) -> InstanceSnapshot {
        to_snapshot(
            instances
                .into_iter()
                .filter_map(|inst| map_nacos_instance(inst, "svc", "g"))
                .collect(),
        )
    }

    #[test]
    fn listener_clears_snapshot_when_push_has_empty_instance_list() {
        let (tx, mut rx) = watch::channel(snapshot_of(vec![nacos_instance(8080, 1.0)]));
        rx.borrow_and_update();
        let listener = NacosListener {
            service_name: "svc".to_string(),
            group_name: "g".to_string(),
            tx,
        };

        listener.event(Arc::new(event(Vec::new())));
        assert!(
            rx.has_changed().expect("接收端应保持连接"),
            "空实例列表属于合法下线条数，必须唤醒接收端"
        );
        assert!(
            rx.borrow_and_update().is_empty(),
            "最后一个实例下线后快照必须清空，避免网关继续转发陈旧实例"
        );
    }

    #[test]
    fn listener_clears_snapshot_when_all_instances_are_filtered() {
        let mut unhealthy = nacos_instance(8080, 1.0);
        unhealthy.healthy = false;
        let mut disabled = nacos_instance(8081, 1.0);
        disabled.enabled = false;
        let (tx, mut rx) = watch::channel(snapshot_of(vec![nacos_instance(8080, 1.0)]));
        rx.borrow_and_update();
        let listener = NacosListener {
            service_name: "svc".to_string(),
            group_name: "g".to_string(),
            tx,
        };

        listener.event(Arc::new(event(vec![unhealthy, disabled])));
        assert!(
            rx.has_changed().expect("接收端应保持连接"),
            "全部实例不健康或被禁用时必须广播空快照"
        );
        assert!(
            rx.borrow_and_update().is_empty(),
            "过滤后无可用实例时快照应为空"
        );
    }

    #[test]
    fn listener_ignores_push_without_instances_field() {
        let (tx, mut rx) = watch::channel(snapshot_of(vec![nacos_instance(8080, 1.0)]));
        rx.borrow_and_update();
        let listener = NacosListener {
            service_name: "svc".to_string(),
            group_name: "g".to_string(),
            tx,
        };

        listener.event(Arc::new(NamingChangeEvent {
            service_name: "svc".to_string(),
            group_name: "g".to_string(),
            clusters: String::new(),
            instances: None,
        }));
        assert!(
            !rx.has_changed().expect("接收端应保持连接"),
            "异常推送 instances=None 不得误清空已有快照"
        );
        assert_eq!(rx.borrow().len(), 1, "异常推送后旧快照应保持不变");
    }
}
