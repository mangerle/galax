use crate::ServiceInstance;
use crate::client::{DiscoveryCallback, DiscoveryClient, InstanceSnapshot, SubscriptionToken};
use anyhow::Result;
use async_trait::async_trait;
use nacos_sdk::api::naming::{
    NamingChangeEvent, NamingEventListener, NamingService, NamingServiceBuilder,
};
use nacos_sdk::api::props::ClientProps;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::mem;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// 构造 Nacos 客户端公共属性（`ClientProps`）并返回是否需要启用 HTTP 认证插件。
pub fn build_nacos_client_props(
    server_addr: String,
    namespace: Option<String>,
    username: Option<String>,
    password: Option<String>,
) -> (ClientProps, bool) {
    let clean_addr = galax_common::nacos::clean_server_addr(&server_addr);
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

/// 单服务的已注册订阅条目:身份句柄 + listener。
type SubscribedListener = (SubscriptionToken, Arc<NacosListener>);

/// 网络操作超时:SDK 内部 gRPC 连接重试(指数退避、无超时上限,见 [`NacosDiscoveryClient::new`]
/// 注释)同样作用于 subscribe/unsubscribe/get_service_list 等操作——服务端不可达时这些
/// 调用会无限挂起,阻塞数据面懒加载与控制面事件循环(表现为删除源后后台仍持续重试)。
const NACOS_OP_TIMEOUT: Duration = Duration::from_secs(5);

/// Nacos 服务发现客户端。
pub struct NacosDiscoveryClient {
    /// 源唯一标识，对应 DiscoveryConfig 的 id
    id: String,
    naming_service: NamingService,
    group_name: String,
    /// 已注册的订阅:service_name -> [(订阅句柄, listener)],dispose 时逐一 unsubscribe。
    /// 回调按句柄身份存储:退订只注销匹配句柄的 listener,并发新订阅不受影响。
    /// 用 parking_lot Mutex(锁不跨 await,仅保护 HashMap 短暂读写)。
    subscribed: Mutex<HashMap<String, Vec<SubscribedListener>>>,
    /// 客户端根停机令牌，统一取消所有 listener 异步分发协程
    shutdown_token: CancellationToken,
}

impl Drop for NacosDiscoveryClient {
    fn drop(&mut self) {
        self.shutdown_token.cancel();
    }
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
        let naming_service = tokio::time::timeout(Duration::from_secs(5), builder.build())
            .await
            .map_err(|_| {
                anyhow::anyhow!("初始化 Nacos 超时(5s),Nacos 服务端不可达,请检查地址与网络")
            })?
            .map_err(|e| anyhow::anyhow!("初始化 Nacos 失败: {:?}", e))?;
        Ok(Self {
            id,
            naming_service,
            group_name: group_name
                .unwrap_or_else(|| galax_common::nacos::DEFAULT_GROUP.to_string()),
            subscribed: parking_lot::Mutex::new(HashMap::new()),
            shutdown_token: CancellationToken::new(),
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

    /// 优雅释放:取消停机令牌并逐一 unsubscribe 已注册的服务监听,断开 Nacos 长连接侧的推送。
    async fn dispose(&self) -> Result<()> {
        self.shutdown_token.cancel();
        let subscribed = mem::take(&mut *self.subscribed.lock());
        if subscribed.is_empty() {
            return Ok(());
        }
        log::info!(
            "Nacos 源 [{}] dispose:取消 {} 个订阅",
            self.id,
            subscribed.len()
        );
        let mut tasks = Vec::new();
        for (service_name, listeners) in subscribed {
            for (_, listener) in listeners {
                let naming = self.naming_service.clone();
                let group = Some(self.group_name.clone());
                let id = self.id.clone();
                let service_name = service_name.clone();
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
        }
        futures::future::join_all(tasks).await;
        Ok(())
    }

    async fn get_instances(&self, service_name: &str) -> Result<Vec<ServiceInstance>> {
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
        .map_err(|_| anyhow::anyhow!("Nacos 拉取实例超时(5s)"))?
        .map_err(|e| anyhow::anyhow!("Nacos 拉取实例失败: {:?}", e))?;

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

    async fn get_services(&self) -> Result<Vec<String>> {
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
                anyhow::anyhow!(
                    "Nacos 拉取服务列表超时({:?}),服务端不可达",
                    NACOS_OP_TIMEOUT
                )
            })?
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
        callback: DiscoveryCallback,
    ) -> Result<SubscriptionToken> {
        let token = SubscriptionToken::new();
        let listener = Arc::new(NacosListener::spawn(
            service_name.to_string(),
            self.group_name.clone(),
            callback,
            self.shutdown_token.child_token(),
        ));

        let res = tokio::time::timeout(
            NACOS_OP_TIMEOUT,
            self.naming_service.subscribe(
                service_name.to_string(),
                Some(self.group_name.clone()),
                Vec::new(),
                listener.clone(),
            ),
        )
        .await;

        match res {
            Ok(Ok(())) => {
                // 订阅成功：保存 listener 与句柄,供 dispose / unsubscribe 按身份注销
                self.subscribed
                    .lock()
                    .entry(service_name.to_string())
                    .or_default()
                    .push((token, listener));
                Ok(token)
            }
            Ok(Err(e)) => Err(anyhow::anyhow!("Nacos 订阅服务变动失败: {:?}", e)),
            Err(_) => {
                listener.shutdown.cancel();
                // 超时：SDK 内部可能已在后台建立连接，异步发送 unsubscribe 兜底清理孤儿 listener
                let naming_service = self.naming_service.clone();
                let s_name = service_name.to_string();
                let g_name = self.group_name.clone();
                let l = listener;
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(
                        NACOS_OP_TIMEOUT,
                        naming_service.unsubscribe(s_name, Some(g_name), Vec::new(), l),
                    )
                    .await;
                });
                Err(anyhow::anyhow!(
                    "Nacos 订阅服务 [{}] 超时({:?}),服务端不可达",
                    service_name,
                    NACOS_OP_TIMEOUT
                ))
            }
        }
    }

    /// 取消单个服务的订阅(LB 策略驱逐重建时调用,防止旧回调被保活泄漏)。
    /// 只注销与句柄匹配的 listener:并发新订阅(新句柄)在 SDK 侧不受影响。
    async fn unsubscribe(&self, service_name: &str, token: &SubscriptionToken) -> Result<()> {
        let listener = {
            let mut map = self.subscribed.lock();
            let mut removed = None;
            let mut empty = false;
            if let Some(list) = map.get_mut(service_name) {
                if let Some(idx) = list.iter().position(|(t, _)| t == token) {
                    removed = Some(list.swap_remove(idx).1);
                }
                empty = list.is_empty();
            }
            if empty {
                map.remove(service_name);
            }
            removed
        };
        let Some(listener) = listener else {
            return Ok(()); // 句柄不存在,幂等返回
        };
        match tokio::time::timeout(
            NACOS_OP_TIMEOUT,
            self.naming_service.unsubscribe(
                service_name.to_string(),
                Some(self.group_name.clone()),
                Vec::new(),
                listener.clone(),
            ),
        )
        .await
        {
            Err(_) => {
                log::warn!(
                    "Nacos 源 [{}] 取消服务 [{}] 的订阅超时({:?}),服务端不可达",
                    self.id,
                    service_name,
                    NACOS_OP_TIMEOUT
                );
                // 超时视为注销失败:按下方 Err 分支的约定把 listener 放回订阅表,
                // dispose 时仍会再尝试一次,防止 SDK 侧监听永久留存。
                let mut map = self.subscribed.lock();
                let list = map.entry(service_name.to_string()).or_default();
                if !list.iter().any(|(t, _)| t == token) {
                    list.push((*token, listener));
                }
                drop(map);
                Err(anyhow::anyhow!(
                    "Nacos 取消订阅 [{}] 超时({:?}),服务端不可达",
                    service_name,
                    NACOS_OP_TIMEOUT
                ))
            }
            Ok(result) => match result {
                Ok(()) => {
                    listener.shutdown.cancel();
                    log::info!(
                        "Nacos 源 [{}] 已取消服务 [{}] 的订阅",
                        self.id,
                        service_name
                    );
                    Ok(())
                }
                Err(e) => {
                    // 注销失败:仅当订阅表中还没有同句柄条目时,把旧 listener 放回
                    // (dispose 时仍会再尝试一次);若直接丢弃,SDK 侧监听永久留存,
                    // 被驱逐 LB 的回调被永久保活。按句柄判定而非按服务名覆盖,并发
                    // 新订阅的条目不受影响。
                    let mut map = self.subscribed.lock();
                    let list = map.entry(service_name.to_string()).or_default();
                    if !list.iter().any(|(t, _)| t == token) {
                        list.push((*token, listener));
                    }
                    drop(map);
                    Err(anyhow::anyhow!(
                        "Nacos 取消订阅 [{}] 失败: {:?}",
                        service_name,
                        e
                    ))
                }
            },
        }
    }
}

struct NacosListener {
    service_name: String,
    group_name: String,
    pending: Arc<Mutex<Option<InstanceSnapshot>>>,
    wake: Arc<Notify>,
    shutdown: CancellationToken,
}

impl NacosListener {
    fn spawn(
        service_name: String,
        group_name: String,
        callback: DiscoveryCallback,
        shutdown: CancellationToken,
    ) -> Self {
        let pending = Arc::new(Mutex::new(None::<InstanceSnapshot>));
        let wake = Arc::new(Notify::new());

        let task_pending = pending.clone();
        let task_wake = wake.clone();
        let task_shutdown = shutdown.clone();
        tokio::spawn(async move {
            loop {
                let notified = task_wake.notified();
                let batch = task_pending.lock().take();
                match batch {
                    Some(instances) => callback(instances),
                    None => {
                        tokio::select! {
                            _ = notified => {}
                            _ = task_shutdown.cancelled() => break,
                        }
                    }
                }
            }
        });

        Self {
            service_name,
            group_name,
            pending,
            wake,
            shutdown,
        }
    }
}

impl NamingEventListener for NacosListener {
    fn event(&self, event: Arc<NamingChangeEvent>) {
        // 仅在 SDK 事件线程做轻量映射与邮箱覆写，不阻塞 SDK 内部回调线程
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

        *self.pending.lock() = Some(instances);
        self.wake.notify_one();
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
        active_conns: Default::default(),
    })
}
