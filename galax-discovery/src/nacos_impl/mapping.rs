use crate::ServiceInstance;
use crate::client::InstanceSnapshot;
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
        let instances: InstanceSnapshot = nacos_insts
            .into_iter()
            .filter(|inst| inst.enabled && inst.healthy)
            .filter_map(|inst| map_nacos_instance(inst, &self.service_name, &self.group_name))
            .map(Arc::new)
            .collect::<Vec<_>>()
            .into();

        self.tx.send_replace(instances);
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
