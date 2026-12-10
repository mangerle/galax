use crate::client::{DiscoveryClient, InstanceSnapshot};
use crate::{DiscoveryError, DiscoveryResult, ServiceInstance};
use async_trait::async_trait;
use nacos_sdk::api::naming::{
    NamingChangeEvent, NamingEventListener, NamingService, NamingServiceBuilder,
};
use nacos_sdk::api::props::ClientProps;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::mem;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::watch;

/// 构造 Nacos 客户端公共属性（`ClientProps`）并返回是否需要启用 HTTP 认证插件。
pub fn build_nacos_client_props(
    server_addr: String,
    namespace: Option<String>,
    username: Option<String>,
    password: Option<String>,
) -> (ClientProps, bool) {
    let clean_addr = galax_model::nacos::clean_server_addr(&server_addr);
    let mut props = ClientProps::new().server_addr(clean_addr);
    if let Some(ns) = namespace {
        props = props.namespace(ns);
    }
    let has_auth = username.is_some() || password.is_some();
    if let Some(user) = username {
        props = props.auth_username(user);
    }
    if let Some(pass) = password {
        props = props.auth_password(pass);
    }
    (props, has_auth)
}

/// 单服务的已注册订阅条目：Nacos 监听器 + watch 发送端 + 自动退订监控状态。
struct NacosSubscription {
    listener: Arc<NacosListener>,
    tx: watch::Sender<InstanceSnapshot>,
    cleanup_started: AtomicBool,
}

type SubscribedEntry = Arc<NacosSubscription>;

/// 网络操作超时:SDK 内部 gRPC 连接重试(指数退避、无超时上限,见 [`NacosDiscoveryClient::new`]
/// 注释)同样作用于 subscribe/unsubscribe/get_service_list 等操作——服务端不可达时这些
/// 调用会无限挂起,阻塞数据面懒加载与控制面事件循环(表现为删除源后后台仍持续重试)。
const NACOS_OP_TIMEOUT: Duration = Duration::from_secs(5);

/// NacosDiscoveryClient 构造参数。
pub struct NacosDiscoveryParams {
    pub id: String,
    pub server_addr: String,
    pub namespace: Option<String>,
    pub group_name: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
}

/// Nacos 服务发现客户端。
pub struct NacosDiscoveryClient {
    /// 源唯一标识，对应 DiscoveryConfig 的 id
    id: String,
    naming_service: NamingService,
    group_name: String,
    /// 已注册的订阅:service_name -> OnceCell<SubscribedEntry>, 防止并发重复注册监听器。
    subscribed: Arc<Mutex<HashMap<String, Arc<tokio::sync::OnceCell<SubscribedEntry>>>>>,
    /// 接收端全部释放后的自动退订任务，统一纳管并在 dispose 时中止。
    cleanup_tasks: Mutex<tokio::task::JoinSet<()>>,
}

impl NacosDiscoveryClient {
    /// 异步初始化官方 Nacos Naming 客户端，支持用户名密码认证
    pub async fn new(params: NacosDiscoveryParams) -> DiscoveryResult<Self> {
        let NacosDiscoveryParams {
            id,
            server_addr,
            namespace,
            group_name,
            username,
            password,
        } = params;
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
        let naming_service = tokio::time::timeout(Duration::from_secs(5), builder.build())
            .await
            .map_err(|_| DiscoveryError::OperationFailed {
                source_id: id.clone(),
                operation: "初始化 Nacos 服务发现客户端".to_string(),
                details: "连接超时(5s),服务端不可达,请检查地址与网络".to_string(),
            })?
            .map_err(|error| DiscoveryError::OperationFailed {
                source_id: id.clone(),
                operation: "初始化 Nacos 服务发现客户端".to_string(),
                details: format!("{error:?}"),
            })?;
        Ok(Self {
            id,
            naming_service,
            group_name: group_name.unwrap_or_else(|| galax_model::nacos::DEFAULT_GROUP.to_string()),
            subscribed: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            cleanup_tasks: Mutex::new(tokio::task::JoinSet::new()),
        })
    }

    fn ensure_cleanup_monitor(&self, service_name: &str, entry: SubscribedEntry) {
        if entry
            .cleanup_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let subscribed = self.subscribed.clone();
        let naming = self.naming_service.clone();
        let group = self.group_name.clone();
        let id = self.id.clone();
        let svc = service_name.to_string();
        let listener = entry.listener.clone();
        let mut tasks = self.cleanup_tasks.lock();
        while tasks.try_join_next().is_some() {}
        tasks.spawn(async move {
            loop {
                entry.tx.closed().await;
                let mut map = subscribed.lock();
                let current_opt = map
                    .get(&svc)
                    .and_then(|cell| cell.get())
                    .filter(|current| Arc::ptr_eq(current, &entry));
                let Some(current) = current_opt else {
                    return;
                };
                // 唤醒加锁窗口内若有并发 watch_service 重新订阅，receiver_count > 0，继续监听下一轮关闭
                if current.tx.receiver_count() > 0 {
                    continue;
                }
                if map.remove(&svc).is_none() {
                    return;
                }
                break;
            }
            match tokio::time::timeout(
                NACOS_OP_TIMEOUT,
                naming.unsubscribe(svc.clone(), Some(group), Vec::new(), listener),
            )
            .await
            {
                Ok(Ok(())) => log::debug!("Nacos 源 [{}] 服务 [{}] 自动退订完成", id, svc),
                Ok(Err(e)) => {
                    log::warn!("Nacos 源 [{}] 服务 [{}] 自动退订失败: {:?}", id, svc, e)
                }
                Err(_) => log::warn!(
                    "Nacos 源 [{}] 服务 [{}] 自动退订超时({:?})",
                    id,
                    svc,
                    NACOS_OP_TIMEOUT
                ),
            }
        });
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

    /// 优雅释放:逐一 unsubscribe 已注册的服务监听,断开 Nacos 长连接侧的推送。
    async fn dispose(&self) -> DiscoveryResult<()> {
        self.cleanup_tasks.lock().abort_all();
        let subscribed = mem::take(&mut *self.subscribed.lock());
        if subscribed.is_empty() {
            return Ok(());
        }
        log::info!(
            "Nacos 源 [{}] dispose:取消 {} 个订阅",
            self.id,
            subscribed.len()
        );
        let mut tasks = Vec::with_capacity(subscribed.len());
        for (service_name, cell) in subscribed {
            let Some(entry) = cell.get() else {
                continue;
            };
            let listener = entry.listener.clone();
            let naming = self.naming_service.clone();
            let group = Some(self.group_name.clone());
            let id = self.id.clone();
            tasks.push(async move {
                match tokio::time::timeout(
                    NACOS_OP_TIMEOUT,
                    naming.unsubscribe(service_name.clone(), group, Vec::new(), listener),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        log::warn!(
                            "Nacos 源 [{}] 取消订阅 [{}] 返回错误: {:?}",
                            id,
                            service_name,
                            e
                        );
                    }
                    Err(e) => {
                        log::warn!(
                            "Nacos 源 [{}] 取消订阅 [{}] 超时({:?}),服务端不可达: {:?}",
                            id,
                            service_name,
                            NACOS_OP_TIMEOUT,
                            e
                        );
                    }
                }
            });
        }
        futures::future::join_all(tasks).await;
        Ok(())
    }

    async fn get_instances(&self, service_name: &str) -> DiscoveryResult<Vec<ServiceInstance>> {
        // 调用官方 SDK 的 select_instances 查询 healthy_only = true 的节点。
        // 与其他全部 SDK 调用一致包 NACOS_OP_TIMEOUT:SDK 内部 gRPC 连接重试
        // 无超时上限(见文件头注释),旧实现此处遗漏——作为独立客户端 API
        // 存在无限挂起风险,与自身防御策略不一致(现仅被 composite 的 1s
        // 超时掩盖)。
        let instances = tokio::time::timeout(
            NACOS_OP_TIMEOUT,
            self.naming_service.select_instances(
                service_name.to_string(),
                Some(self.group_name.clone()),
                Vec::new(),
                true,
                true,
            ),
        )
        .await
        .map_err(|_| {
            DiscoveryError::from_anyhow(
                self.id.clone(),
                "拉取实例",
                anyhow::anyhow!("Nacos 拉取实例超时(5s)"),
            )
        })?
        .map_err(|e| {
            DiscoveryError::from_anyhow(
                self.id.clone(),
                "拉取实例",
                anyhow::anyhow!("Nacos 拉取实例失败: {:?}", e),
            )
        })?;

        // 与推送回调(NacosListener::event)同一过滤口径:enabled + healthy。
        // select_instances 的 healthy_only 参数依赖 SDK 侧语义,显式过滤保证
        // 拉取与推送两条路径的实例集合一致——口径不一致时 update_instances
        // 会在两条路径间来回翻转(抖动)。
        let res = instances
            .into_iter()
            .filter(|inst| inst.enabled && inst.healthy)
            .filter_map(|inst| map_nacos_instance(inst, service_name, &self.group_name))
            .collect();

        Ok(res)
    }

    async fn get_services(&self) -> DiscoveryResult<Vec<String>> {
        // 调用官方 SDK 的 get_service_list 分页拉取当前组的所有微服务列表:
        // 每页最多 1000 条,返回条数不足一页即视为已拉完(总数恰为 1000 的整数倍时
        // 会多拉一页空页,以此保证不漏服务)。
        const PAGE_SIZE: i32 = 1000;
        let mut all = Vec::new();
        let mut page = 1;
        loop {
            let list = tokio::time::timeout(
                NACOS_OP_TIMEOUT,
                self.naming_service.get_service_list(
                    page,
                    PAGE_SIZE,
                    Some(self.group_name.clone()),
                ),
            )
            .await
            .map_err(|_| {
                DiscoveryError::from_anyhow(
                    self.id.clone(),
                    "拉取服务列表",
                    anyhow::anyhow!(
                        "Nacos 拉取服务列表超时({:?}),服务端不可达",
                        NACOS_OP_TIMEOUT
                    ),
                )
            })?
            .map_err(|e| {
                DiscoveryError::from_anyhow(
                    self.id.clone(),
                    "拉取服务列表",
                    anyhow::anyhow!("Nacos 拉取服务列表失败: {:?}", e),
                )
            })?;
            let names = list.0;
            all.extend(names.iter().cloned());
            if names.len() < PAGE_SIZE as usize {
                break;
            }
            page += 1;
        }
        Ok(all)
    }

    async fn watch_service(
        &self,
        service_name: &str,
    ) -> DiscoveryResult<watch::Receiver<InstanceSnapshot>> {
        if let Some(cell) = self.subscribed.lock().get(service_name).cloned()
            && let Some(entry) = cell.get()
        {
            let rx = entry.tx.subscribe();
            self.ensure_cleanup_monitor(service_name, entry.clone());
            return Ok(rx);
        }

        let cell = self
            .subscribed
            .lock()
            .entry(service_name.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
            .clone();

        let res = cell
            .get_or_try_init(|| async {
                let initial: InstanceSnapshot = self
                    .get_instances(service_name)
                    .await?
                    .into_iter()
                    .map(Arc::new)
                    .collect::<Vec<_>>()
                    .into();
                let (tx, _rx) = watch::channel(initial);
                let listener = Arc::new(NacosListener {
                    service_name: service_name.to_string(),
                    group_name: self.group_name.clone(),
                    tx: tx.clone(),
                });

                let sub_res = tokio::time::timeout(
                    NACOS_OP_TIMEOUT,
                    self.naming_service.subscribe(
                        service_name.to_string(),
                        Some(self.group_name.clone()),
                        Vec::new(),
                        listener.clone(),
                    ),
                )
                .await;

                match sub_res {
                    Ok(Ok(())) => Ok(Arc::new(NacosSubscription {
                        listener,
                        tx,
                        cleanup_started: AtomicBool::new(false),
                    })),
                    Ok(Err(e)) => Err(anyhow::anyhow!("Nacos 订阅服务变动失败: {:?}", e)),
                    Err(_) => Err(anyhow::anyhow!(
                        "Nacos 订阅服务 [{}] 超时({:?}),服务端不可达",
                        service_name,
                        NACOS_OP_TIMEOUT
                    )),
                }
            })
            .await;

        match res {
            Ok(entry) => {
                let rx = entry.tx.subscribe();
                self.ensure_cleanup_monitor(service_name, entry.clone());
                Ok(rx)
            }
            Err(e) => {
                let mut map = self.subscribed.lock();
                if map
                    .get(service_name)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &cell))
                {
                    map.remove(service_name);
                }
                Err(DiscoveryError::from_anyhow(self.id.clone(), "订阅服务", e))
            }
        }
    }

    async fn unwatch_service(&self, service_name: &str) -> DiscoveryResult<()> {
        let removed = {
            let mut map = self.subscribed.lock();
            let should_remove = map
                .get(service_name)
                .and_then(|cell| cell.get())
                .is_some_and(|entry| entry.tx.receiver_count() == 0);
            if should_remove {
                map.remove(service_name)
            } else {
                None
            }
        };
        if let Some(cell) = removed
            && let Some(entry) = cell.get()
        {
            let _ = tokio::time::timeout(
                NACOS_OP_TIMEOUT,
                self.naming_service.unsubscribe(
                    service_name.to_string(),
                    Some(self.group_name.clone()),
                    Vec::new(),
                    entry.listener.clone(),
                ),
            )
            .await;
        }
        Ok(())
    }
}

struct NacosListener {
    service_name: String,
    group_name: String,
    tx: watch::Sender<InstanceSnapshot>,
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
fn map_nacos_instance(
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
