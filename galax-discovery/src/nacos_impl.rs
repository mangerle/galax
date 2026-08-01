use crate::ServiceInstance;
use crate::client::DiscoveryClient;
use anyhow::Result;
use async_trait::async_trait;
use nacos_sdk::api::naming::{
    NamingChangeEvent, NamingEventListener, NamingService, NamingServiceBuilder,
};
use std::collections::HashMap;
use std::sync::Arc;

use galax_common::nacos::build_nacos_client_props;

/// Nacos 服务发现客户端。
pub struct NacosDiscoveryClient {
    /// 源唯一标识，对应 DiscoveryConfig 的 id
    id: String,
    naming_service: NamingService,
    group_name: String,
    /// 已注册的订阅:service_name -> listener,dispose 时逐一 unsubscribe。
    /// 用 parking_lot Mutex(锁不跨 await,仅保护 HashMap 短暂读写)。
    subscribed: parking_lot::Mutex<HashMap<String, Arc<NacosListener>>>,
}

impl NacosDiscoveryClient {
    /// 异步初始化官方 Nacos Naming 客户端，支持用户名密码认证
    pub async fn new(
        id: String,
        server_addr: String,
        namespace: Option<String>,
        group_name: Option<String>,
        username: Option<String>,
        password: Option<String>,
    ) -> Result<Self> {
        let (props, has_auth) =
            build_nacos_client_props(server_addr, namespace, username, password);
        let mut builder = NamingServiceBuilder::new(props);
        if has_auth {
            // 启用 Nacos HTTP 认证插件(官方 SDK 要求显式开启,否则用户名密码不生效)
            builder = builder.enable_auth_plugin_http();
        }
        // Nacos 服务端不可达时,SDK 内部 gRPC 连接重试(指数退避、无超时上限)会使
        // build() 长时间挂起,阻塞 ConfigStoreService 事件循环,导致后续删除等变更事件
        // 无法被消费(表现为:删除源后后台仍持续重试)。此处加 5s 超时,超时即视为不可达
        // 返回 Err,避免阻塞数据面事件循环。
        let naming_service =
            tokio::time::timeout(std::time::Duration::from_secs(5), builder.build())
                .await
                .map_err(|_| {
                    anyhow::anyhow!("初始化 Nacos 超时(5s),Nacos 服务端不可达,请检查地址与网络")
                })?
                .map_err(|e| anyhow::anyhow!("初始化 Nacos 失败: {:?}", e))?;
        Ok(Self {
            id,
            naming_service,
            group_name: group_name.unwrap_or_else(|| "DEFAULT_GROUP".to_string()),
            subscribed: parking_lot::Mutex::new(HashMap::new()),
        })
    }
}

#[async_trait]
impl DiscoveryClient for NacosDiscoveryClient {
    fn client_name(&self) -> &str {
        "Nacos"
    }

    fn client_id(&self) -> &str {
        &self.id
    }

    async fn get_instances(&self, service_name: &str) -> Result<Vec<ServiceInstance>> {
        // 调用官方 SDK 的 select_instances 查询 healthy_only = true 的节点
        let instances = self
            .naming_service
            .select_instances(
                service_name.to_string(),
                Some(self.group_name.clone()),
                Vec::new(),
                true,
                true,
            )
            .await
            .map_err(|e| anyhow::anyhow!("Nacos 拉取实例失败: {:?}", e))?;

        let res = instances
            .into_iter()
            .filter(|inst| inst.enabled)
            .filter_map(|inst| map_nacos_instance(inst, service_name))
            .collect();

        Ok(res)
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        // 调用官方 SDK 的 get_service_list 分页拉取当前组的所有微服务列表:
        // 每页最多 1000 条,返回条数不足一页即视为已拉完(总数恰为 1000 的整数倍时
        // 会多拉一页空页,以此保证不漏服务)。
        const PAGE_SIZE: i32 = 1000;
        let mut all = Vec::new();
        let mut page = 1;
        loop {
            let list = self
                .naming_service
                .get_service_list(page, PAGE_SIZE, Some(self.group_name.clone()))
                .await
                .map_err(|e| anyhow::anyhow!("Nacos 拉取服务列表失败: {:?}", e))?;
            let names = list.0;
            all.extend(names.iter().cloned());
            if names.len() < PAGE_SIZE as usize {
                break;
            }
            page += 1;
        }
        Ok(all)
    }

    async fn subscribe(
        &self,
        service_name: &str,
        callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
    ) -> Result<()> {
        let listener = Arc::new(NacosListener {
            service_name: service_name.to_string(),
            callback,
        });

        self.naming_service
            .subscribe(
                service_name.to_string(),
                Some(self.group_name.clone()),
                Vec::new(),
                listener.clone(),
            )
            .await
            .map_err(|e| anyhow::anyhow!("Nacos 订阅服务变动失败: {:?}", e))?;

        // 保存 listener,供 dispose 时 unsubscribe
        self.subscribed
            .lock()
            .insert(service_name.to_string(), listener);
        Ok(())
    }

    /// 取消单个服务的订阅(LB 策略驱逐重建时调用,防止旧回调被保活泄漏)。
    async fn unsubscribe(&self, service_name: &str) -> Result<()> {
        let listener = self.subscribed.lock().remove(service_name);
        let Some(listener) = listener else {
            return Ok(()); // 未订阅过,幂等返回
        };
        match self
            .naming_service
            .unsubscribe(
                service_name.to_string(),
                Some(self.group_name.clone()),
                Vec::new(),
                listener.clone(),
            )
            .await
        {
            Ok(()) => {
                log::info!(
                    "Nacos 源 [{}] 已取消服务 [{}] 的订阅",
                    self.id,
                    service_name
                );
                Ok(())
            }
            Err(e) => {
                // 注销失败:仅当该服务尚未被新的 subscribe 占用时,把旧 listener
                // 放回 map(dispose 时仍会再尝试一次);若直接丢弃,SDK 侧监听永久
                // 留存,被驱逐 LB 的回调被永久保活。无条件 insert 会覆盖并发
                // 新订阅的 listener,导致新订阅在 SDK 侧永久留存无法注销。
                let mut map = self.subscribed.lock();
                if !map.contains_key(service_name) {
                    map.insert(service_name.to_string(), listener);
                }
                drop(map);
                Err(anyhow::anyhow!(
                    "Nacos 取消订阅 [{}] 失败: {:?}",
                    service_name,
                    e
                ))
            }
        }
    }

    /// 优雅释放:逐一 unsubscribe 已注册的服务监听,断开 Nacos 长连接侧的推送。
    async fn dispose(&self) -> Result<()> {
        let subscribed = std::mem::take(&mut *self.subscribed.lock());
        if subscribed.is_empty() {
            return Ok(());
        }
        log::info!(
            "Nacos 源 [{}] dispose:取消 {} 个订阅",
            self.id,
            subscribed.len()
        );
        for (service_name, listener) in subscribed {
            if let Err(e) = self
                .naming_service
                .unsubscribe(
                    service_name.clone(),
                    Some(self.group_name.clone()),
                    Vec::new(),
                    listener,
                )
                .await
            {
                log::warn!(
                    "Nacos 源 [{}] 取消订阅 [{}] 失败: {:?}",
                    self.id,
                    service_name,
                    e
                );
            }
        }
        Ok(())
    }
}

struct NacosListener {
    service_name: String,
    callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
}

impl NamingEventListener for NacosListener {
    fn event(&self, event: Arc<NamingChangeEvent>) {
        log::info!(
            "接收到 Nacos 实例变更 Push 事件，服务: {:?}",
            event.service_name
        );

        let nacos_insts = event.instances.clone().unwrap_or_default();
        let instances: Vec<ServiceInstance> = nacos_insts
            .into_iter()
            .filter(|inst| inst.enabled && inst.healthy)
            .filter_map(|inst| map_nacos_instance(inst, &self.service_name))
            .collect();

        (self.callback)(instances);
    }
}

// 辅助函数：将 Nacos SDK 的 ServiceInstance 结构体映射为网关定义的 ServiceInstance，规避代码重复。
//
// 返回 Option:port 非法(超出 u16 范围或为 0)时返回 None,由调用方 filter_map 跳过。
// nacos-sdk 的 port 类型为 i32,负值(如 -1 是 Nacos "未设置"惯例)或超 65535 的值
// 经 `as u16` 截断会产生错误端口号,导致连接到错误服务或不可达地址。
fn map_nacos_instance(
    inst: nacos_sdk::api::naming::ServiceInstance,
    service_name: &str,
) -> Option<ServiceInstance> {
    // try_from 拒绝负值与超范围值;filter 拒绝 0(未分配端口)
    let port = u16::try_from(inst.port).ok().filter(|&p| p != 0)?;
    let instance_id = inst
        .instance_id
        .clone()
        .unwrap_or_else(|| format!("{}#{}#{}", inst.ip, port, service_name));

    Some(ServiceInstance {
        instance_id,
        service_name: service_name.to_string(),
        ip: inst.ip,
        port,
        metadata: inst.metadata,
        weight: (inst.weight * 100.0) as u32,
        active_conns: Default::default(),
    })
}
