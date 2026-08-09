use crate::ServiceInstance;
use crate::client::{DiscoveryClient, SubscriptionToken};
use anyhow::Result;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

/// 单源实例拉取超时:防止慢/挂死的子客户端阻塞 [`CompositeDiscoveryClient::get_instances`]
/// 与 `subscribe` 初始拉取。取值 1s,可用性优先--单源超时不影响其他源并发返回。
/// 超时/失败后的实例缺口由 [`spawn_initial_fetch_retry`] 后台有界重试补齐。
const INSTANCE_FETCH_TIMEOUT: Duration = Duration::from_secs(1);

/// 首拉失败/超时后的后台重试上限:任务至多存活数秒,不随源持续不可用而无限重试。
const INITIAL_FETCH_MAX_RETRIES: usize = 4;

/// 首次拉取失败/超时的源:后台有界重试,直到成功或达到重试上限。
///
/// 订阅建立后实例列表只能由变更推送更新;「慢但存活」的源(如 Nacos 冷启动
/// 响应 >1s)若首拉超时且此后无变更事件,其实例将永久缺席于合并结果,
/// 该服务持续 503(与「失败即 Err 不缓存」的处理不同:此处订阅已建立,
/// 不能整体失败,只能自愈补齐)。重试成功写回订阅 cache 并重新触发合并回调;
/// 重试期间源被移除时(order 快照不再含该 id)丢弃结果,不残留已删源实例。
#[allow(clippy::too_many_arguments)]
fn spawn_initial_fetch_retry(
    client: Arc<dyn DiscoveryClient>,
    clients_ref: Arc<ArcSwap<Vec<Arc<dyn DiscoveryClient>>>>,
    service_name: String,
    sub: Arc<ServiceSubscription>,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
) {
    tokio::spawn(async move {
        let cid = client.client_id().to_string();
        let mut delay = Duration::from_millis(500);
        for attempt in 1..=INITIAL_FETCH_MAX_RETRIES {
            tokio::time::sleep(delay).await;
            // 订阅已整体回滚(subscribe 全部子源失败):本重试服务的订阅已撤下,
            // 结果不再有消费方,继续执行只产生对已丢弃 LB 回调的无效推送
            // (违背「Err → 不缓存」契约)与日志噪声,直接放弃。
            if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            match tokio::time::timeout(INSTANCE_FETCH_TIMEOUT, client.get_instances(&service_name))
                .await
            {
                Ok(Ok(insts)) => {
                    {
                        let mut cache = sub.cache.lock();
                        let order = sub.order.lock();
                        // 源可能已被 remove_client 移除:order 快照已剔除该 id。
                        // 先校验再写回,避免重试结果把已删源实例残留进合并结果
                        // (remove_client 的 dispose 后复查无法覆盖此晚到的写入)。
                        if !order.contains(&cid) {
                            return;
                        }
                        // 同 id 源更新(add_client 替换)后,旧源的重试结果不得
                        // 覆盖新源刚写入的实例:校验当前注册的仍是发起重试的
                        // 客户端(Arc 身份),否则丢弃旧结果(新源自有其首拉)。
                        let still_current = clients_ref
                            .load_full()
                            .iter()
                            .any(|c| c.client_id() == cid && Arc::ptr_eq(c, &client));
                        if !still_current {
                            return;
                        }
                        cache.insert(cid.clone(), insts);
                    }
                    log::info!(
                        "服务发现客户端 [id={}] 首次拉取重试成功(第 {} 次),服务 [{}] 实例已补齐",
                        cid,
                        attempt,
                        service_name
                    );
                    (sub.callback)(sub.merge_cache());
                    return;
                }
                _ => {
                    log::warn!(
                        "服务发现客户端 [id={}] 首次拉取第 {} 次重试仍失败,{:?} 后再次重试",
                        cid,
                        attempt,
                        delay
                    );
                    delay = (delay * 2).min(Duration::from_secs(5));
                }
            }
        }
        // 重试耗尽:源实例在合并结果中永久缺席(订阅建立后实例只能由变更推送
        // 更新,该源此后若无推送事件则不可自愈)。逐次 warn 无法区分「还在
        // 重试」与「已放弃」,此处输出明确的最终错误日志供运维告警。
        log::error!(
            "服务发现客户端 [id={}] 首次拉取重试 {} 次全部失败,已放弃补齐;该源实例在合并结果中缺席,等待实例变更推送",
            cid,
            INITIAL_FETCH_MAX_RETRIES
        );
    });
}

/// 复合服务发现客户端,支持本地配置与动态注册中心的多源共存。
///
/// 子客户端列表以 `ArcSwap<Vec<Arc<dyn DiscoveryClient>>>` 持有,支持运行期通过
/// [`add_client`](Self::add_client) / [`remove_client`](Self::remove_client) 动态增删,
/// 配合 ConfigStore 的 `DiscoverySource*` 事件实现服务发现源的热更新。
pub struct CompositeDiscoveryClient {
    clients: Arc<ArcSwap<Vec<Arc<dyn DiscoveryClient>>>>,
    /// 已建立订阅的服务:service_name -> 订阅上下文(子源 cache + 合并回调)。
    /// 源替换/移除时据此维护 cache 并重放订阅,保证已懒加载的 LB 持续收到实例变更。
    subscriptions: Mutex<HashMap<String, Arc<ServiceSubscription>>>,
    /// 已被新订阅替换、但尚未被 unsubscribe 的旧订阅:service_name -> 旧订阅列表。
    /// 订阅替换后旧子源回调仍存活在子客户端中,须保留其句柄——驱逐的异步
    /// unsubscribe 到达时,按句柄在退役列表里精确注销旧回调,不误删新订阅。
    retired: Mutex<HashMap<String, Vec<Arc<ServiceSubscription>>>>,
}

/// 单服务的订阅上下文:各子源最新实例 cache + 合并回调。
struct ServiceSubscription {
    /// 本次订阅的身份句柄:subscribe 返回给调用方,unsubscribe 按此精确注销。
    token: SubscriptionToken,
    /// client_id -> 最新实例列表
    cache: Mutex<BTreeMap<String, Vec<ServiceInstance>>>,
    /// 子源 client_id 的配置列表序快照:merge_cache 按此顺序去重,
    /// 保证与 [`get_instances`](CompositeDiscoveryClient::get_instances) 的
    /// 「配置列表序首现胜出」完全一致。subscribe 时快照,add_client/remove_client
    /// 时同步维护,缓存写入方(初始拉取/推送/重放)的 key 恒在快照内。
    order: Mutex<Vec<String>>,
    /// 子源订阅句柄列表:(client_id, 句柄)。unsubscribe 时按句柄精确注销
    /// 各子源回调,不碰并发新订阅注册的回调。
    child_tokens: Mutex<Vec<(String, SubscriptionToken)>>,
    /// 合并回调(LB 实例刷新)
    callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
}

impl ServiceSubscription {
    /// 合并所有子源实例并去重。
    ///
    /// 按配置列表序遍历(与 get_instances 一致):多源提供相同 instance_id 时,
    /// 配置列表中靠前的源胜出。若仍按 client_id 字典序(BTreeMap)遍历,首拉
    /// 与推送数据的胜者会互相翻转,weight/metadata 静默突变。
    fn merge_cache(&self) -> Vec<ServiceInstance> {
        let guard = self.cache.lock();
        let order = self.order.lock();
        let mut merged_instances = Vec::new();
        // 借用 instance_id 去重:推送/重试路径的调用频率随实例变更走,
        // 大实例表下旧实现每实例一次 String 克隆,借用零分配。
        let mut merged_seen_ids: HashSet<&str> = HashSet::new();
        for id in order.iter() {
            if let Some(list) = guard.get(id) {
                for inst in list {
                    if merged_seen_ids.insert(inst.instance_id.as_str()) {
                        merged_instances.push(inst.clone());
                    }
                }
            }
        }
        merged_instances
    }
}

impl CompositeDiscoveryClient {
    pub fn new(clients: Vec<Arc<dyn DiscoveryClient>>) -> Self {
        Self {
            clients: Arc::new(ArcSwap::new(Arc::new(clients))),
            subscriptions: Mutex::new(HashMap::new()),
            retired: Mutex::new(HashMap::new()),
        }
    }

    /// 运行期新增子客户端;若 id 已存在则视为更新(先移除旧的再压入新的)。
    ///
    /// 替换时对旧客户端执行 [`DiscoveryClient::dispose`](注销订阅/断连),
    /// 并**为新客户端重放所有已订阅服务的变更推送**——否则旧订阅随 dispose 消失后,
    /// 已懒加载的 LB 收不到实例变更(仅剩首次拉取快照),直到策略变更驱逐 LB 才会恢复。
    pub async fn add_client(&self, client: Arc<dyn DiscoveryClient>) {
        let replaced = {
            let current = self.clients.load_full();
            current
                .iter()
                .find(|c| c.client_id() == client.client_id())
                .cloned()
        };
        self.clients.rcu(|existing| {
            let mut next: Vec<Arc<dyn DiscoveryClient>> = (**existing).clone();
            next.retain(|c| c.client_id() != client.client_id());
            next.push(client.clone());
            Arc::new(next)
        });

        if let Some(old) = replaced {
            // 优雅释放旧客户端(注销订阅/断连),防止订阅与连接随更新循环累积泄漏
            if let Err(e) = old.dispose().await {
                log::warn!(
                    "服务发现客户端 [id={}] 销毁失败: {:?}",
                    client.client_id(),
                    e
                );
            }
            // 为新客户端重放已订阅服务的推送
            let subscriptions: Vec<(String, Arc<ServiceSubscription>)> = self
                .subscriptions
                .lock()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            for (svc, sub) in subscriptions {
                // 顺序快照**先**并入再注册:register_one_source 在首拉失败时会
                // spawn 后台重试任务(500ms 起),重试按 order 快照判定「源是否仍
                // 有效」。若顺序并入发生在慢 subscribe(网络调用)完成之后,重试
                // 会在 500ms 唤醒时误判「源已被移除」而放弃,该源实例在无变更
                // 推送的情况下永久缺失(Static/DNS 源尤其不可自愈)。
                let cid = client.client_id().to_string();
                // retain+push 必须同一把锁内完成:分开加锁与并发 remove_client
                // 的 retain 交错时,可能「先 retain 后 push」落在 remove 之后,
                // order 残留已删源的 cid(单独无害,但与晚到推送组合时会让
                // 已删源实例重新进入合并结果)。
                {
                    let mut order = sub.order.lock();
                    order.retain(|x| x != &cid);
                    order.push(cid);
                }
                Self::register_one_source(&client, &self.clients, &svc, &sub).await;
                // 新源实例并入后下发一次合并快照
                (sub.callback)(sub.merge_cache());
            }
        }
    }

    /// 运行期按 id 移除子客户端,并对其执行 [`DiscoveryClient::dispose`]。
    /// 返回是否找到并移除。
    pub async fn remove_client(&self, id: &str) -> bool {
        // 1. 先取出目标 client 的 Arc clone(用于后续 dispose)
        let target = {
            let current = self.clients.load_full();
            current.iter().find(|c| c.client_id() == id).cloned()
        };
        let target = match target {
            Some(c) => c,
            None => return false,
        };

        // 2. 从列表移除
        self.clients.rcu(|existing| {
            let next: Vec<Arc<dyn DiscoveryClient>> = (*existing)
                .iter()
                .filter(|c| c.client_id() != id)
                .cloned()
                .collect();
            Arc::new(next)
        });

        // 3. 清理该源在订阅 cache 中的条目并触发合并:
        //    已删除源的实例必须即时从合并结果中消失,而不是残留在 cache 直到下次推送。
        //    顺序快照同步移除该 id,避免残留条目继续参与去重顺序;
        //    子源句柄同步移除,该源 dispose 已注销全部订阅,句柄不再有效。
        //    先快照 subscriptions 的 Arc 再释放锁:回调是 LB 层传入的任意闭包,
        //    持锁执行会在回调反向调用 subscribe/unsubscribe 时自死锁(parking_lot
        //    不可重入),慢回调也会阻塞所有并发订阅操作(与 add_client 的
        //    「先 collect 再调用」约定一致,见 static_impl.rs 的同类注释)。
        let subscriptions: Vec<Arc<ServiceSubscription>> =
            self.subscriptions.lock().values().cloned().collect();
        for sub in subscriptions {
            sub.order.lock().retain(|x| x != id);
            sub.child_tokens.lock().retain(|(cid, _)| cid != id);
            if sub.cache.lock().remove(id).is_some() {
                (sub.callback)(sub.merge_cache());
            }
        }

        // 4. 优雅释放(断连/注销订阅)
        if let Err(e) = target.dispose().await {
            log::warn!("服务发现客户端 [id={}] 销毁失败: {:?}", id, e);
        }

        // 5. dispose 完成后复查并清理:dispose 等待期间在途推送可能把已删除源的
        //    实例重新插回 cache,而源已移除、此后不再有推送,不复查将永久残留。
        //    再次 remove 幂等:正常情况(无在途推送)为 no-op,不触发合并回调。
        //    同样先快照再调用回调,避免持 subscriptions 锁执行任意回调(见步骤 3)。
        let subscriptions: Vec<Arc<ServiceSubscription>> =
            self.subscriptions.lock().values().cloned().collect();
        for sub in subscriptions {
            if sub.cache.lock().remove(id).is_some() {
                (sub.callback)(sub.merge_cache());
            }
        }

        true
    }

    /// 返回当前所有子客户端的 id 列表。
    pub fn client_ids(&self) -> Vec<String> {
        self.clients
            .load_full()
            .iter()
            .map(|c| c.client_id().to_string())
            .collect()
    }

    /// 为单个子源建立订阅:拉取初始实例写入订阅 cache(1s 超时防阻塞),
    /// 并注册变更回调。add_client 源替换重放时使用(单源,无需并行)。
    async fn register_one_source(
        client: &Arc<dyn DiscoveryClient>,
        clients_ref: &Arc<ArcSwap<Vec<Arc<dyn DiscoveryClient>>>>,
        service_name: &str,
        sub: &Arc<ServiceSubscription>,
    ) {
        use tokio::time::timeout;

        let initial =
            match timeout(INSTANCE_FETCH_TIMEOUT, client.get_instances(service_name)).await {
                Ok(Ok(insts)) => insts,
                _ => {
                    // 首拉失败/超时:后台有界重试补齐,防止该源实例在无变更事件
                    // 的情况下永久缺席(见 spawn_initial_fetch_retry)。
                    // 重放路径无「整体回滚」语义,取消标志恒为 false。
                    spawn_initial_fetch_retry(
                        client.clone(),
                        clients_ref.clone(),
                        service_name.to_string(),
                        sub.clone(),
                        Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    );
                    vec![]
                }
            };
        let client_id = client.client_id().to_string();
        sub.cache.lock().insert(client_id, initial);

        // 重放路径单源失败只告警,不阻断其他源(与 subscribe 的「全部失败才整体失败」不同);
        // 成功时记录子源句柄,保证后续 unsubscribe 能精确注销重放注册的回调。
        match Self::register_callback(client, clients_ref, service_name, sub).await {
            Ok(token) => {
                sub.child_tokens
                    .lock()
                    .push((client.client_id().to_string(), token));
            }
            Err(e) => log::warn!("{}", e),
        }
    }

    /// 为单个子源注册变更回调(写 cache 后合并触发上层回调)。初始实例由调用方预填。
    /// 返回子源订阅句柄,或 Err(该子源订阅注册失败,由调用方负责告警与失败统计)。
    async fn register_callback(
        client: &Arc<dyn DiscoveryClient>,
        clients_ref: &Arc<ArcSwap<Vec<Arc<dyn DiscoveryClient>>>>,
        service_name: &str,
        sub: &Arc<ServiceSubscription>,
    ) -> Result<SubscriptionToken> {
        // 使用 parking_lot 同步锁，无任何 async 挂起及内存分配开销，0 协程调度延迟
        let sub_clone = sub.clone();
        let cid = client.client_id().to_string();
        let cid_for_callback = cid.clone();
        // 捕获发起订阅的客户端 Arc:推送回调据此做身份校验——同 id 源被替换
        // (add_client)或移除(remove_client)后,旧客户端的晚到推送不得覆盖
        // 新客户端刚写入的 cache 条目(与 spawn_initial_fetch_retry 的
        // Arc::ptr_eq 校验同口径,见其注释;Nacos dispose 超时后 SDK 侧
        // listener 存活,晚到推送同样被本校验拦截)。
        let client_for_callback = client.clone();
        // 回调闭包须为 'static:clients_ref 借用参数 clone 为 owned Arc 后捕获
        let clients_ref_owned = clients_ref.clone();
        // 闭包按 move 捕获 cid_for_callback(外层 register_callback 仍需用 cid 做
        // 注册后的 still_current 复查,不能把 cid 本体移入闭包)
        let cid_for_identity = cid_for_callback.clone();
        let sub_callback = Arc::new(move |new_insts: Vec<ServiceInstance>| {
            // 源可能已被移除/替换:校验当前注册的仍是发起订阅的客户端
            // (Arc 身份),否则丢弃晚到推送(新源自有其首拉与后续推送)。
            let still_current = clients_ref_owned
                .load_full()
                .iter()
                .any(|c| c.client_id() == cid_for_identity && Arc::ptr_eq(c, &client_for_callback));
            if !still_current {
                log::debug!(
                    "服务发现客户端 [id={}] 的晚到推送已被丢弃(源已被移除或替换)",
                    cid_for_identity
                );
                return;
            }
            sub_clone
                .cache
                .lock()
                .insert(cid_for_callback.clone(), new_insts);
            // 在当前执行线程内直接触发回调更新负载均衡器缓存
            (sub_clone.callback)(sub_clone.merge_cache());
        });

        let token = client
            .subscribe(service_name, sub_callback)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "子服务发现客户端 {} 订阅服务 [{}] 失败: {:?}",
                    client.client_name(),
                    service_name,
                    e
                )
            })?;

        // 注册期间源可能已被并发 remove_client 移除并 dispose:此时 SDK 侧回调
        // 已注册,而 remove_client 的 dispose 先于本注册完成、无法注销它——
        // 回调链被永久保活(sub 持有 LB 回调的 Arc)。立即按句柄注销并返回 Err,
        // 使本次订阅结果不进入热路径;unsubscribe 按 client_id 定位不到已删源
        // 时的跳过逻辑(见 unsubscribe 步骤 2)无法覆盖此晚到的注册,必须在此自愈。
        let still_current = clients_ref
            .load_full()
            .iter()
            .any(|c| c.client_id() == cid && Arc::ptr_eq(c, client));
        if !still_current {
            if let Err(e) = client.unsubscribe(service_name, &token).await {
                log::warn!(
                    "子服务发现客户端 {} 在注册期间已被移除,注销晚到的订阅失败: {:?}",
                    client.client_name(),
                    e
                );
            }
            return Err(anyhow::anyhow!(
                "子服务发现客户端 {} 订阅服务 [{}] 在注册期间已被移除,已注销晚到的订阅",
                client.client_name(),
                service_name
            ));
        }
        Ok(token)
    }
}

#[async_trait]
impl DiscoveryClient for CompositeDiscoveryClient {
    fn client_name(&self) -> &str {
        "Composite"
    }

    fn client_id(&self) -> &str {
        "composite"
    }

    async fn get_instances(&self, service_name: &str) -> Result<Vec<ServiceInstance>> {
        let clients = self.clients.load_full();
        if clients.is_empty() {
            return Ok(Vec::new());
        }

        // 并发拉取各子客户端(与 subscribe 初始拉取一致),单源 INSTANCE_FETCH_TIMEOUT 超时
        // 防阻塞:慢/挂死的源不拖累其他源。超时与错误均计为该源失败,全部失败时聚合返回。
        let futures: Vec<_> = clients
            .iter()
            .cloned()
            .map(|client| {
                let svc = service_name.to_string();
                async move {
                    let id = client.client_id().to_string();
                    let name = client.client_name().to_string();
                    let res =
                        tokio::time::timeout(INSTANCE_FETCH_TIMEOUT, client.get_instances(&svc))
                            .await;
                    let outcome = match res {
                        Ok(Ok(instances)) => Ok(instances),
                        Ok(Err(e)) => Err(e),
                        Err(_) => Err(anyhow::anyhow!("拉取超时({:?})", INSTANCE_FETCH_TIMEOUT)),
                    };
                    (id, name, outcome)
                }
            })
            .collect();
        let results = futures::future::join_all(futures).await;

        let mut all_instances = Vec::new();
        // 去重:inst 为循环内 owned 值,借用引用不能存入跨迭代存活的集合,
        // 先 contains 借用判定、仅对**新实例**克隆一次——重复实例(多源提供
        // 相同 instance_id 的常见形态)跳过克隆,旧实现每实例无条件克隆。
        let mut seen_ids = HashSet::new();
        let mut errors = Vec::new();
        let mut success_count = 0;

        for (id, name, outcome) in results {
            match outcome {
                Ok(instances) => {
                    success_count += 1;
                    for inst in instances {
                        if !seen_ids.contains(inst.instance_id.as_str()) {
                            seen_ids.insert(inst.instance_id.clone());
                            all_instances.push(inst);
                        }
                    }
                }
                Err(e) => {
                    log::warn!(
                        "服务发现客户端 [id={}] 获取服务 [service={}] 实例失败: {:?}",
                        id,
                        service_name,
                        e
                    );
                    errors.push(format!("{}: {:?}", name, e));
                }
            }
        }

        if success_count == 0 {
            return Err(anyhow::anyhow!(
                "复合服务发现客户端获取服务实例全部失败: {}",
                errors.join("; ")
            ));
        }

        Ok(all_instances)
    }

    /// 获取全部子客户端的服务名并集。
    ///
    /// 任一子客户端失败时整体返回 `Err`(而非返回部分集合):本方法唯一的运行期
    /// 调用方是动态路由轮询(dynamic_route.rs),部分集合会被当作权威服务集
    /// 全量替换,瞬时故障(如 Nacos 抖动)会让该源贡献的服务兜底路由被误删
    /// (5 秒内该服务全部 404),源恢复后再重建——路由抖动。调用方(轮询循环)
    /// 对 `Err` 直接 `continue` 保留旧基线,由下一轮重试。控制台展示用
    /// [`Self::get_services_with_source`],其对失败容忍、不共享本语义。
    async fn get_services(&self) -> Result<Vec<String>> {
        let clients = self.clients.load_full();
        let mut all_services = HashSet::new();
        let mut errors: Vec<String> = Vec::new();
        for client in clients.iter() {
            match client.get_services().await {
                Ok(services) => {
                    all_services.extend(services);
                }
                Err(e) => {
                    log::warn!(
                        "服务发现客户端 [id={}] 获取服务列表失败: {:?}",
                        client.client_id(),
                        e
                    );
                    errors.push(format!("{}: {:?}", client.client_id(), e));
                }
            }
        }
        if !errors.is_empty() {
            return Err(anyhow::anyhow!(
                "复合服务发现客户端获取服务列表部分失败,不返回不完整集合: {}",
                errors.join("; ")
            ));
        }
        Ok(all_services.into_iter().collect())
    }

    /// 重写:遍历子客户端,以每个服务首次出现的子客户端名称标记其来源类型,
    /// 使控制台能在多源共存时区分单服务的发现来源(Static/Nacos)。
    async fn get_services_with_source(&self) -> Result<Vec<(String, String)>> {
        let clients = self.clients.load_full();
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        for client in clients.iter() {
            if let Ok(services) = client.get_services().await {
                for svc in services {
                    if seen.insert(svc.clone()) {
                        result.push((svc, client.client_name().to_string()));
                    }
                }
            }
        }
        Ok(result)
    }

    async fn subscribe(
        &self,
        service_name: &str,
        callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
    ) -> Result<SubscriptionToken> {
        // 0. 快照当前子源列表,并按配置列表序固化顺序(merge_cache 去重依据)。
        let clients = self.clients.load_full();
        let subscription = Arc::new(ServiceSubscription {
            token: SubscriptionToken::new(),
            cache: Mutex::new(BTreeMap::new()),
            order: Mutex::new(clients.iter().map(|c| c.client_id().to_string()).collect()),
            child_tokens: Mutex::new(Vec::new()),
            callback,
        });
        // 允许重复订阅:LB 策略变更驱逐后重建会再次 subscribe 同一服务。
        // 旧订阅移入 retired 列表并保留其子源句柄:驱逐的异步 unsubscribe 到达时
        // 按句柄精确注销旧子源回调,不误删本次注册的新回调。
        {
            let mut map = self.subscriptions.lock();
            if let Some(old) = map.insert(service_name.to_string(), subscription.clone()) {
                self.retired
                    .lock()
                    .entry(service_name.to_string())
                    .or_default()
                    .push(old);
            }
        }

        // 1. 并发拉取所有子源初始实例(单源 1s 超时):串行拉取会使多源懒加载
        //    首请求延迟退化为 N×1s。统计各源拉取成败,供末尾的失败判定使用。
        //    取消标志:全部子源失败触发整体回滚时置位,中止已 spawn 的首拉
        //    重试任务(见步骤 3 与 spawn_initial_fetch_retry)。
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut failed_fetch: Vec<String> = Vec::new();
        {
            use futures::future::join_all;
            use tokio::time::timeout;
            let futures: Vec<_> = clients
                .iter()
                .cloned()
                .map(|client| {
                    let svc = service_name.to_string();
                    async move {
                        let id = client.client_id().to_string();
                        let name = client.client_name().to_string();
                        let res = timeout(INSTANCE_FETCH_TIMEOUT, client.get_instances(&svc)).await;
                        let (insts, ok) = match res {
                            Ok(Ok(i)) => (i, true),
                            _ => (vec![], false),
                        };
                        (id, name, insts, ok)
                    }
                })
                .collect();
            for (id, name, insts, ok) in join_all(futures).await {
                if !ok {
                    failed_fetch.push(name);
                    // 首拉失败/超时的源:后台有界重试补齐实例(见 spawn_initial_fetch_retry),
                    // 防止「慢但存活」的源在订阅建立后因无变更事件而永久缺席。
                    if let Some(client) = clients.iter().find(|c| c.client_id() == id) {
                        spawn_initial_fetch_retry(
                            client.clone(),
                            self.clients.clone(),
                            service_name.to_string(),
                            subscription.clone(),
                            cancelled.clone(),
                        );
                    }
                }
                subscription.cache.lock().insert(id, insts);
            }
        }

        // 2. 逐个注册变更回调(SDK 注册调用,串行),统计订阅注册成败,
        //    记录各子源返回的订阅句柄(供 unsubscribe 精确注销)。
        let mut failed_subscribe: Vec<String> = Vec::new();
        for client in clients.iter() {
            match Self::register_callback(client, &self.clients, service_name, &subscription).await
            {
                Ok(token) => subscription
                    .child_tokens
                    .lock()
                    .push((client.client_id().to_string(), token)),
                Err(e) => {
                    log::warn!(
                        "子服务发现客户端 {} 订阅服务 [{}] 失败: {:?}",
                        client.client_name(),
                        service_name,
                        e
                    );
                    failed_subscribe.push(client.client_name().to_string());
                }
            }
        }

        // 3. 失败判定:初始拉取与订阅注册对**全部**子源都失败时,本次订阅整体失败。
        //    此时返回 Err 让 LB 层不缓存空实例列表(OnceCell 保持未初始化,下个请求
        //    重试),否则「首请求空实例 → 缓存进 OnceCell → 恢复后无变更事件」会
        //    造成该服务永久 503。部分成功(任一源拉取或订阅成功)保持原行为不变。
        if !clients.is_empty()
            && failed_fetch.len() == clients.len()
            && failed_subscribe.len() == clients.len()
        {
            // 撤下刚插入的订阅:全部子源均未注册成功,不残留空转条目;
            // 若它替换过旧订阅,把旧订阅恢复为当前订阅(等价于本次订阅从未发生)。
            let mut map = self.subscriptions.lock();
            let is_current = map
                .get(service_name)
                .map(|s| Arc::ptr_eq(s, &subscription))
                .unwrap_or(false);
            if is_current {
                map.remove(service_name);
                if let Some(old) = self
                    .retired
                    .lock()
                    .get_mut(service_name)
                    .and_then(|v| v.pop())
                {
                    map.insert(service_name.to_string(), old);
                }
            }
            drop(map);
            // 取消已 spawn 的首拉重试:订阅已撤下,重试结果不再有消费方,
            // 继续执行会对已丢弃的 LB 回调做无效推送(违背「Err → 不缓存」契约)。
            cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
            return Err(anyhow::anyhow!(
                "复合服务发现客户端订阅服务 [{}] 失败:全部 {} 个子源初始拉取与订阅注册均失败(拉取失败源: {},订阅失败源: {})",
                service_name,
                clients.len(),
                failed_fetch.join(", "),
                failed_subscribe.join(", ")
            ));
        }

        // 4. 下发初始合并快照:子源(尤其 Static)subscribe 后不会主动回推当前状态,
        //    若不主动下发,「初始拉取 → 订阅注册」窗口期内的实例变更将永久丢失。
        (subscription.callback)(subscription.merge_cache());

        Ok(subscription.token)
    }

    /// 取消指定服务的订阅:按身份句柄精确注销,并移除订阅注册表。
    /// 由 LB 策略驱逐重建时调用,防止旧回调(持有被驱逐 LB 的 Arc)被保活泄漏。
    ///
    /// 驱逐的异步退订与懒加载新订阅并发时,旧句柄命中「退役订阅」列表,只注销
    /// 旧订阅注册的子源回调;新订阅(新句柄)的回调不受影响。
    async fn unsubscribe(&self, service_name: &str, token: &SubscriptionToken) -> Result<()> {
        // 1. 在「当前订阅」与「退役订阅」中定位该句柄对应的订阅并移除。
        let removed = {
            let mut map = self.subscriptions.lock();
            let from_current = map.get(service_name).filter(|s| s.token == *token).cloned();
            match from_current {
                Some(s) => {
                    map.remove(service_name);
                    Some(s)
                }
                None => {
                    let mut retired = self.retired.lock();
                    let mut removed = None;
                    if let Some(list) = retired.get_mut(service_name) {
                        if let Some(idx) = list.iter().position(|s| s.token == *token) {
                            removed = Some(list.remove(idx));
                        }
                    }
                    if removed.is_some()
                        && retired
                            .get(service_name)
                            .map(|list| list.is_empty())
                            .unwrap_or(false)
                    {
                        retired.remove(service_name);
                    }
                    removed
                }
            }
        };
        let Some(subscription) = removed else {
            return Ok(()); // 句柄不存在,幂等返回
        };

        // 2. 按子源句柄精确注销回调:只注销本订阅注册的,不碰并发新订阅的。
        let child_tokens: Vec<(String, SubscriptionToken)> =
            subscription.child_tokens.lock().clone();
        let clients = self.clients.load_full();
        for (cid, token) in child_tokens {
            // 按 client_id 定位子客户端:源可能已被 remove_client 移除
            // (其 dispose 已注销全部订阅),跳过即可。
            let Some(client) = clients.iter().find(|c| c.client_id() == cid) else {
                continue;
            };
            if let Err(e) = client.unsubscribe(service_name, &token).await {
                log::warn!(
                    "子服务发现客户端 {} 取消订阅服务 [{}] 失败: {:?}",
                    client.client_name(),
                    service_name,
                    e
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServiceInstance;

    type DiscoveryCallback = Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>;

    struct MockDiscoveryClient {
        id: String,
        name: String,
        instances: Result<Vec<ServiceInstance>>,
    }

    impl MockDiscoveryClient {
        fn new_arc(
            id: &str,
            name: &str,
            instances: Vec<ServiceInstance>,
        ) -> Arc<dyn DiscoveryClient> {
            Arc::new(Self {
                id: id.to_string(),
                name: name.to_string(),
                instances: Ok(instances),
            })
        }
    }

    #[async_trait]
    impl DiscoveryClient for MockDiscoveryClient {
        fn client_name(&self) -> &str {
            &self.name
        }

        fn client_id(&self) -> &str {
            &self.id
        }

        async fn get_instances(&self, _service_name: &str) -> Result<Vec<ServiceInstance>> {
            match &self.instances {
                Ok(insts) => Ok(insts.clone()),
                Err(e) => Err(anyhow::anyhow!("{}", e)),
            }
        }

        async fn get_services(&self) -> Result<Vec<String>> {
            Ok(vec![])
        }

        async fn subscribe(
            &self,
            _service_name: &str,
            _callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
        ) -> Result<SubscriptionToken> {
            Ok(SubscriptionToken::new())
        }
    }

    fn inst(id: &str, svc: &str, port: u16) -> ServiceInstance {
        ServiceInstance {
            instance_id: id.to_string(),
            service_name: svc.to_string(),
            ip: "127.0.0.1".to_string(),
            port,
            weight: 100,
            metadata: std::collections::HashMap::new(),
            active_conns: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    #[tokio::test]
    async fn test_composite_discovery_all_success() {
        let client1 = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "test", 8080)]);
        let client2 = MockDiscoveryClient::new_arc("n1", "Nacos", vec![inst("2", "test", 8081)]);

        let composite = CompositeDiscoveryClient::new(vec![client1, client2]);
        let res = composite.get_instances("test").await.unwrap();
        assert_eq!(res.len(), 2);
    }

    #[tokio::test]
    async fn test_composite_discovery_partial_failure() {
        let client1 = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "test", 8080)]);
        let client2 = Arc::new(MockDiscoveryClient {
            id: "n1".to_string(),
            name: "Nacos".to_string(),
            instances: Err(anyhow::anyhow!("Nacos connection failed")),
        }) as Arc<dyn DiscoveryClient>;

        let composite = CompositeDiscoveryClient::new(vec![client1, client2]);
        let res = composite.get_instances("test").await.unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].instance_id, "1");
    }

    /// get_services 专用的失败 mock:验证「任一子源失败 → 整体 Err」语义。
    /// (MockDiscoveryClient 的 get_services 恒 Ok(空),无法覆盖失败分支。)
    struct MockServicesFailureClient {
        id: String,
        fail_services: bool,
    }

    #[async_trait]
    impl DiscoveryClient for MockServicesFailureClient {
        fn client_name(&self) -> &str {
            "Static"
        }

        fn client_id(&self) -> &str {
            &self.id
        }

        async fn get_instances(&self, _service_name: &str) -> Result<Vec<ServiceInstance>> {
            Ok(vec![])
        }

        async fn get_services(&self) -> Result<Vec<String>> {
            if self.fail_services {
                Err(anyhow::anyhow!("nacos down"))
            } else {
                Ok(vec!["svc-a".to_string(), "svc-b".to_string()])
            }
        }
    }

    #[tokio::test]
    async fn test_get_services_any_client_failure_returns_err() {
        // 全部成功:并集返回
        let ok1 = Arc::new(MockServicesFailureClient {
            id: "s1".to_string(),
            fail_services: false,
        }) as Arc<dyn DiscoveryClient>;
        let ok2 = Arc::new(MockServicesFailureClient {
            id: "s2".to_string(),
            fail_services: false,
        }) as Arc<dyn DiscoveryClient>;
        let composite = CompositeDiscoveryClient::new(vec![ok1.clone(), ok2]);
        let mut svcs = composite.get_services().await.expect("全部成功应返回并集");
        svcs.sort();
        assert_eq!(svcs, vec!["svc-a".to_string(), "svc-b".to_string()]);

        // 任一子源失败:整体 Err,不得返回部分集合(动态路由轮询依赖此语义防路由抖动)
        let bad = Arc::new(MockServicesFailureClient {
            id: "n1".to_string(),
            fail_services: true,
        }) as Arc<dyn DiscoveryClient>;
        let composite = CompositeDiscoveryClient::new(vec![ok1.clone(), bad]);
        let err = composite
            .get_services()
            .await
            .expect_err("任一子源失败应整体返回 Err");
        assert!(
            format!("{err}").contains("n1"),
            "错误信息应指明失败的源 id,实际: {err}"
        );
    }

    #[tokio::test]
    async fn test_composite_discovery_all_failure() {
        let client1 = Arc::new(MockDiscoveryClient {
            id: "s1".to_string(),
            name: "Static".to_string(),
            instances: Err(anyhow::anyhow!("Static config error")),
        }) as Arc<dyn DiscoveryClient>;
        let client2 = Arc::new(MockDiscoveryClient {
            id: "n1".to_string(),
            name: "Nacos".to_string(),
            instances: Err(anyhow::anyhow!("Nacos timeout")),
        }) as Arc<dyn DiscoveryClient>;

        let composite = CompositeDiscoveryClient::new(vec![client1, client2]);
        let res = composite.get_instances("test").await;
        assert!(res.is_err());
        let err_msg = format!("{:?}", res.err().unwrap());
        assert!(err_msg.contains("Static config error"));
        assert!(err_msg.contains("Nacos timeout"));
    }

    /// 首次 get_instances 失败、之后成功的 mock:模拟「慢但存活」的源首拉超时后恢复。
    struct FlakyFetchClient {
        id: String,
        fail_first: std::sync::atomic::AtomicUsize,
        instances: Vec<ServiceInstance>,
    }

    #[async_trait]
    impl DiscoveryClient for FlakyFetchClient {
        fn client_name(&self) -> &str {
            "Nacos"
        }

        fn client_id(&self) -> &str {
            &self.id
        }

        async fn get_instances(&self, _service_name: &str) -> Result<Vec<ServiceInstance>> {
            if self
                .fail_first
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                == 0
            {
                return Err(anyhow::anyhow!("Nacos 暂不可达"));
            }
            Ok(self.instances.clone())
        }

        async fn get_services(&self) -> Result<Vec<String>> {
            Ok(vec![])
        }

        async fn subscribe(
            &self,
            _service_name: &str,
            _callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
        ) -> Result<SubscriptionToken> {
            Ok(SubscriptionToken::new())
        }
    }

    #[tokio::test]
    async fn test_subscribe_initial_fetch_failure_is_backfilled_by_retry() {
        // 回归:某源首拉失败/超时,但订阅整体因其余源成功而建立——此后实例只能
        // 由变更推送更新,失败源若无变更事件将永久缺席,服务持续 503。
        // 首拉失败源必须由后台有界重试补齐并重新触发合并回调。
        let fast = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "test", 8080)]);
        let flaky = Arc::new(FlakyFetchClient {
            id: "n1".to_string(),
            fail_first: std::sync::atomic::AtomicUsize::new(0),
            instances: vec![inst("2", "test", 8081)],
        }) as Arc<dyn DiscoveryClient>;
        let composite = CompositeDiscoveryClient::new(vec![fast, flaky]);

        let received: Arc<Mutex<Vec<Vec<ServiceInstance>>>> = Arc::new(Mutex::new(vec![]));
        let received_clone = received.clone();
        composite
            .subscribe(
                "test",
                Arc::new(move |insts| {
                    received_clone.lock().push(insts);
                }),
            )
            .await
            .unwrap();

        // 初始快照不含失败源实例(仅 s1);重试成功后合并结果补齐 n1 实例
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let last = {
                let got = received.lock();
                got.last().map(|v| v.len()).unwrap_or(0)
            };
            if last >= 2 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "重试应在 10s 内补齐失败源的实例,当前合并结果: {:?}",
                received.lock().iter().map(|v| v.len()).collect::<Vec<_>>()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let got = received.lock();
        let last = got.last().expect("应有合并回调");
        assert_eq!(last.len(), 2, "重试成功后合并结果应含两个源的实例");
        let ids: Vec<&str> = last.iter().map(|i| i.instance_id.as_str()).collect();
        assert!(ids.contains(&"1") && ids.contains(&"2"));
    }

    /// 回归:同 id 源更新(add_client 替换)后,旧源的后台重试结果必须丢弃
    /// (Arc 身份校验),不得覆盖新源刚写入的实例——否则实例表停留在旧源
    /// 数据,自愈依赖新源下一次推送。
    #[tokio::test]
    async fn test_retry_result_discarded_after_same_id_replacement() {
        let old = Arc::new(FlakyFetchClient {
            id: "n1".to_string(),
            fail_first: std::sync::atomic::AtomicUsize::new(0), // 首拉失败,触发重试
            instances: vec![inst("old", "test", 8080)],
        }) as Arc<dyn DiscoveryClient>;
        let composite = CompositeDiscoveryClient::new(vec![old]);

        let received: Arc<Mutex<Vec<Vec<ServiceInstance>>>> = Arc::new(Mutex::new(vec![]));
        let received_clone = received.clone();
        composite
            .subscribe(
                "test",
                Arc::new(move |insts| {
                    received_clone.lock().push(insts);
                }),
            )
            .await
            .unwrap();

        // 订阅建立后立即同 id 替换:新源首拉成功并写入新实例
        let new = MockDiscoveryClient::new_arc("n1", "Nacos", vec![inst("new", "test", 8081)]);
        composite.add_client(new).await;

        // 旧源重试(0.5s 后)成功:结果必须被 Arc 身份校验丢弃,merged 保持新源实例。
        // 等待超过旧源首次重试间隔,断言最终合并结果不含旧实例。
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let got = received.lock();
        let last = got.last().expect("应有合并回调");
        assert!(
            last.iter().any(|i| i.instance_id == "new"),
            "合并结果应含新源实例,实际: {:?}",
            last.iter()
                .map(|i| i.instance_id.as_str())
                .collect::<Vec<_>>()
        );
        assert!(
            !last.iter().any(|i| i.instance_id == "old"),
            "同 id 替换后旧源的重试结果必须被丢弃,实际: {:?}",
            last.iter()
                .map(|i| i.instance_id.as_str())
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn test_subscribe_dedup_wins_by_config_order() {
        // 回归:多源提供相同 instance_id 时,去重胜者必须与 get_instances 一致
        // (配置列表序首现胜出),不能按 client_id 字典序(BTreeMap)翻转,否则
        // weight/metadata 在首拉与推送之间静默突变。
        // 配置序 s1 在前、n1 在后;若按字典序则是 n1 在前,可验证不再按字典序。
        let mut inst_s1 = inst("dup", "test", 8080);
        inst_s1.metadata.insert("src".to_string(), "s1".to_string());
        let mut inst_n1 = inst("dup", "test", 8081);
        inst_n1.metadata.insert("src".to_string(), "n1".to_string());
        let client1 = MockDiscoveryClient::new_arc("s1", "Static", vec![inst_s1]);
        let client2 = MockDiscoveryClient::new_arc("n1", "Nacos", vec![inst_n1]);
        let composite = CompositeDiscoveryClient::new(vec![client1, client2]);

        // 首拉(get_instances)与订阅推送(merge_cache)的胜者必须同为配置序靠前的 s1
        let pulled = composite.get_instances("test").await.unwrap();
        assert_eq!(pulled.len(), 1);
        assert_eq!(
            pulled[0].metadata.get("src").map(|s| s.as_str()),
            Some("s1")
        );

        let received: Arc<Mutex<Vec<Vec<ServiceInstance>>>> = Arc::new(Mutex::new(vec![]));
        let received_clone = received.clone();
        composite
            .subscribe(
                "test",
                Arc::new(move |insts| {
                    received_clone.lock().push(insts);
                }),
            )
            .await
            .unwrap();
        let got = received.lock();
        assert_eq!(got.len(), 1, "subscribe 应下发一次初始合并快照");
        assert_eq!(got[0].len(), 1);
        assert_eq!(
            got[0][0].metadata.get("src").map(|s| s.as_str()),
            Some("s1"),
            "订阅去重胜者必须与 get_instances 一致(配置列表序),而非 client_id 字典序"
        );
    }

    /// dispose 时回推一次实例的 mock:模拟 remove_client 等待 dispose 期间,
    /// 已删源的在途推送把实例重新插回订阅 cache 的竞态。
    struct PushOnDisposeClient {
        id: String,
        instances: Result<Vec<ServiceInstance>>,
        callback: Mutex<Option<DiscoveryCallback>>,
    }

    #[async_trait]
    impl DiscoveryClient for PushOnDisposeClient {
        fn client_name(&self) -> &str {
            "Static"
        }

        fn client_id(&self) -> &str {
            &self.id
        }

        async fn get_instances(&self, _service_name: &str) -> Result<Vec<ServiceInstance>> {
            match &self.instances {
                Ok(insts) => Ok(insts.clone()),
                Err(e) => Err(anyhow::anyhow!("{}", e)),
            }
        }

        async fn get_services(&self) -> Result<Vec<String>> {
            Ok(vec![])
        }

        async fn subscribe(
            &self,
            _service_name: &str,
            callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
        ) -> Result<SubscriptionToken> {
            *self.callback.lock() = Some(callback);
            Ok(SubscriptionToken::new())
        }

        async fn dispose(&self) -> Result<()> {
            // 模拟 dispose 等待期间的在途推送:把实例重新推回订阅 cache
            if let Some(cb) = self.callback.lock().take() {
                cb(self.instances.as_ref().cloned().unwrap_or_default());
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_remove_client_cleans_inflight_push_during_dispose() {
        // 回归:remove_client 先删 cache 再 await dispose,dispose 完成前在途推送
        // 会把已删源的实例重新插回 cache,且之后不再有推送 → 永久残留。
        // dispose 完成后必须复查清理,最终合并结果不得残留已删源实例。
        let client = Arc::new(PushOnDisposeClient {
            id: "s1".to_string(),
            instances: Ok(vec![inst("1", "test", 8080)]),
            callback: Mutex::new(None),
        }) as Arc<dyn DiscoveryClient>;
        let composite = CompositeDiscoveryClient::new(vec![client]);

        let received: Arc<Mutex<Vec<Vec<ServiceInstance>>>> = Arc::new(Mutex::new(vec![]));
        let received_clone = received.clone();
        composite
            .subscribe(
                "test",
                Arc::new(move |insts| {
                    received_clone.lock().push(insts);
                }),
            )
            .await
            .unwrap();

        assert!(composite.remove_client("s1").await);

        let got = received.lock();
        let last = got.last().expect("dispose 后应触发最终合并回调");
        assert!(
            last.is_empty(),
            "dispose 期间在途推送重新插回的实例必须被复查清理,不得永久残留"
        );
    }

    /// 可捕获回调并手动触发推送的 mock,用于验证替换后旧客户端的晚到推送被丢弃。
    struct ManualPushClient {
        id: String,
        instances: Vec<ServiceInstance>,
        callback: Mutex<Option<DiscoveryCallback>>,
    }

    #[async_trait]
    impl DiscoveryClient for ManualPushClient {
        fn client_name(&self) -> &str {
            "Static"
        }

        fn client_id(&self) -> &str {
            &self.id
        }

        async fn get_instances(&self, _service_name: &str) -> Result<Vec<ServiceInstance>> {
            Ok(self.instances.clone())
        }

        async fn get_services(&self) -> Result<Vec<String>> {
            Ok(vec![])
        }

        async fn subscribe(
            &self,
            _service_name: &str,
            callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
        ) -> Result<SubscriptionToken> {
            *self.callback.lock() = Some(callback);
            Ok(SubscriptionToken::new())
        }
    }

    /// 回归:同 id 源替换(add_client)后,旧客户端(如 Nacos dispose 超时后
    /// 仍存活的 listener)的晚到推送必须被丢弃——身份校验缺失时,旧推送会
    /// 覆盖新客户端刚写入的 cache 条目,实例稳定无新推送时数据永久停留在
    /// 旧实例(流量打到已下线节点)。
    #[tokio::test]
    async fn test_late_push_from_replaced_client_discarded() {
        let old_concrete = Arc::new(ManualPushClient {
            id: "n1".to_string(),
            instances: vec![inst("old", "test", 8080)],
            callback: Mutex::new(None),
        });
        let old: Arc<dyn DiscoveryClient> = old_concrete.clone();
        let composite = CompositeDiscoveryClient::new(vec![old]);

        let received: Arc<Mutex<Vec<Vec<ServiceInstance>>>> = Arc::new(Mutex::new(vec![]));
        let received_clone = received.clone();
        composite
            .subscribe(
                "test",
                Arc::new(move |insts| {
                    received_clone.lock().push(insts);
                }),
            )
            .await
            .unwrap();

        // 同 id 替换:新客户端首拉写入新实例
        let new = ManualPushClient {
            id: "n1".to_string(),
            instances: vec![inst("new", "test", 8081)],
            callback: Mutex::new(None),
        };
        composite.add_client(Arc::new(new)).await;

        // 旧客户端手动推送旧实例:身份校验必须丢弃,合并结果保持新实例
        let old_cb = old_concrete.callback.lock().clone();
        old_cb.expect("旧客户端应已注册回调")(vec![inst("old", "test", 8080)]);
        tokio::task::yield_now().await;

        let got = received.lock();
        let last = got.last().expect("应有合并回调");
        assert!(
            last.iter().any(|i| i.instance_id == "new"),
            "合并结果应含新客户端实例,实际: {:?}",
            last.iter()
                .map(|i| i.instance_id.as_str())
                .collect::<Vec<_>>()
        );
        assert!(
            !last.iter().any(|i| i.instance_id == "old"),
            "旧客户端的晚到推送必须被丢弃,实际: {:?}",
            last.iter()
                .map(|i| i.instance_id.as_str())
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn test_composite_add_remove_client() {
        let client1 = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "test", 8080)]);
        let composite = CompositeDiscoveryClient::new(vec![client1]);
        assert_eq!(composite.client_ids(), vec!["s1".to_string()]);

        // 新增 s2
        let client2 = MockDiscoveryClient::new_arc("s2", "Static", vec![inst("2", "test", 8081)]);
        composite.add_client(client2).await;
        assert_eq!(
            composite.client_ids(),
            vec!["s1".to_string(), "s2".to_string()]
        );
        let res = composite.get_instances("test").await.unwrap();
        assert_eq!(res.len(), 2);

        // 同 id 视为更新:s2 内容替换
        let client2_update =
            MockDiscoveryClient::new_arc("s2", "Static", vec![inst("3", "test", 8082)]);
        composite.add_client(client2_update).await;
        assert_eq!(
            composite.client_ids(),
            vec!["s1".to_string(), "s2".to_string()]
        );
        let res = composite.get_instances("test").await.unwrap();
        assert!(res.iter().any(|i| i.instance_id == "3"));
        assert!(!res.iter().any(|i| i.instance_id == "2"));

        // 移除 s1
        assert!(composite.remove_client("s1").await);
        assert_eq!(composite.client_ids(), vec!["s2".to_string()]);
        let res = composite.get_instances("test").await.unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].instance_id, "3");

        // 移除不存在的 id
        assert!(!composite.remove_client("nope").await);
    }
}
