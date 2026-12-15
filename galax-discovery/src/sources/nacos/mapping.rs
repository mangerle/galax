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

        let nacos_insts = event.instances.clone().unwrap_or_default();
        let instances = to_snapshot(
            nacos_insts
                .into_iter()
                .filter(|inst| inst.enabled && inst.healthy)
                .filter_map(|inst| map_nacos_instance(inst, &self.service_name, &self.group_name))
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
    // try_from 拒绝负值与超范围值;filter 拒绝 0(未分配端口)
    let port = u16::try_from(inst.port).ok().filter(|&p| p != 0)?;
    // 兜底 id 含 group:多命名空间/多 group 下同名服务的同 ip:port 实例
    // 是不同实体,若按 ip#port#service 折叠,composite 合并会当成同一实例
    // 互相覆盖(health_map/SWRR 状态/active_conns 迁移串扰)。
    let instance_id = inst
        .instance_id
        .clone()
        .unwrap_or_else(|| format!("{}#{}#{}#{}", group_name, inst.ip, port, service_name));

    Some(ServiceInstance {
        instance_id,
        service_name: service_name.to_string(),
        ip: inst.ip,
        port,
        metadata: inst.metadata,
        // 权重比例:Nacos 权重为 f64 0..100(默认 1.0),网关权重为 u32(Static 默认 100)。
        // ×100 使两源默认值对齐(Nacos 1.0 ↔ Static 100);round 消除截断误差。
        // Nacos 权重为 0.0 时代表实例被隔离/停用(不分发流量)，保留 0 权重；
        // 若权重为 NaN、负数或无穷大等非法数值，安全回退为基准权重 100。
        weight: if inst.weight.is_finite() && inst.weight >= 0.0 {
            (inst.weight * 100.0).round().clamp(0.0, 100000.0) as u32
        } else {
            100
        },
        sni_host: None,
    })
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
}
