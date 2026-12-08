use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use nacos_sdk::api::config::{
    ConfigChangeListener, ConfigResponse, ConfigService, ConfigServiceBuilder,
};
use nacos_sdk::api::error::Error as NacosError;
use nacos_sdk::api::props::ClientProps;
use tokio::sync::{Mutex, broadcast};

use galax_common::store::{ConfigEvent, ConfigModify, ConfigStore, diff_configs};

use crate::dynamic::DynamicConfig;
use crate::dynamic::parse_dynamic_config;

/// 构造 Nacos 配置中心客户端公共属性（`ClientProps`）并返回是否启用认证插件。
fn build_nacos_client_props(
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

/// Nacos 网络操作超时。modify_all 持锁横跨网络(get + publish),
/// 服务端响应慢会阻塞并发写入,统一加 5s 超时(设计文档 §10)。
const NACOS_OP_TIMEOUT: Duration = Duration::from_secs(5);

/// 基于 Nacos 配置中心的动态配置。
///
/// 一个 `dataId` 对应一份完整的 [`DynamicConfig`] YAML 字符串。
/// 构造时通过 [`ConfigService::add_listener`] 注册监听(随 store 生命周期存活);
/// Nacos 服务端经长连接推送变更(含本仓库 publish 后的回推)时,
/// 监听回调 diff 新旧配置,向 [`broadcast`](broadcast) 通道广播细粒度 [`ConfigEvent`]。
///
/// 写操作经 [`ConfigStore::modify_all`]:本地写锁保护下
/// 「get_config → 闭包 → validate → publish_config」全程原子(进程内串行化)。
/// 注意本地锁不能阻止外部写者(另一进程/人工在 Nacos 控制台直发同一 data_id),
/// 部署要求上约定单写者(设计文档 §10)。
///
/// **客户端生命周期**:内部持有的 [`ConfigService`] 维护与服务端的长连接,
/// 必须长期存活直至应用停止。本结构由上层 `Arc<dyn ConfigStore>` 持有,
/// 与网关生命周期一致,符合官方「一个应用仅一个 Config 客户端且长期持有」的建议。
pub struct NacosConfigStore {
    config_service: ConfigService,
    data_id: String,
    group: String,
    /// 写操作互斥锁,保证 read-modify-publish 原子性(进程内串行化)
    write_lock: Mutex<()>,
    /// 事件广播通道(构造时创建一次,subscribe 复用)
    event_tx: broadcast::Sender<Vec<ConfigEvent>>,
    /// 后台配置监听消费任务句柄（Drop 时中止，防孤儿任务泄漏）
    consumer_handle: tokio::task::JoinHandle<()>,
}

impl Drop for NacosConfigStore {
    fn drop(&mut self) {
        self.consumer_handle.abort();
    }
}

impl NacosConfigStore {
    /// 异步初始化 Nacos 配置中心客户端并注册变更监听。
    ///
    /// 参数语义与 [`galax_discovery::NacosDiscoveryClient::new`] 保持一致,
    /// 额外接受 `data_id` 指定要监听的配置项。
    /// 客户端属性构造复用 [`build_nacos_client_props`],与服务发现侧统一,避免漂移。
    pub async fn new(
        server_addr: String,
        namespace: Option<String>,
        group: Option<String>,
        data_id: String,
        username: Option<String>,
        password: Option<String>,
    ) -> Result<Self> {
        let (props, has_auth) =
            build_nacos_client_props(server_addr, namespace, username, password);
        let mut builder = ConfigServiceBuilder::new(props);
        if has_auth {
            // 启用 Nacos HTTP 认证插件(官方 SDK 要求显式开启,否则用户名密码不生效)
            builder = builder.enable_auth_plugin_http();
        }
        // Nacos 服务端不可达时,SDK 内部连接重试(指数退避、无超时上限)会使 build()
        // 长时间挂起,阻塞启动流程 fail-fast。此处加 5s 超时,超时即视为不可达返回 Err,
        // 与 galax-discovery 侧 Naming 客户端防护一致。
        let config_service = tokio::time::timeout(NACOS_OP_TIMEOUT, builder.build())
            .await
            .map_err(|_| {
                anyhow::anyhow!("初始化 Nacos 配置中心客户端超时(5s),服务端不可达,请检查地址与网络")
            })?
            .map_err(|e| anyhow::anyhow!("初始化 Nacos 配置中心客户端失败: {:?}", e))?;

        let group = group.unwrap_or_else(|| galax_common::nacos::DEFAULT_GROUP.to_string());
        let (event_tx, _rx) = broadcast::channel(64);

        // 监听器随 store 生命周期注册(设计文档 §4.4 契约变更:不再随接收端 drop 注销)。
        // 事件串行化:notify 只写入合并邮箱,唯一消费任务串行处理
        // 解析 → diff → 广播。乱序处理会让 diff 基线回退到更旧的配置,
        // 后续增量事件漏报维度(数据面停留在旧路由/旧插件状态)。
        let listener = Arc::new(NacosConfigListener {
            prev: Arc::new(parking_lot::Mutex::new(None)),
            pending: Arc::new(parking_lot::Mutex::new(None)),
            wake: Arc::new(tokio::sync::Notify::new()),
        });
        tokio::time::timeout(
            NACOS_OP_TIMEOUT,
            config_service.add_listener(data_id.clone(), group.clone(), listener.clone()),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "注册 Nacos 配置监听超时(5s,data_id={}, group={}),服务端不可达",
                data_id,
                group
            )
        })?
        .map_err(|e| {
            anyhow::anyhow!(
                "注册 Nacos 配置监听失败(data_id={}, group={}): {:?}",
                data_id,
                group,
                e
            )
        })?;

        // 消费任务在 add_listener **成功之后**再启动:add_listener 失败时
        // 不会残留阻塞在邮箱上的孤儿任务与通道(此前先 spawn 后注册,失败路径泄漏)。
        let consumer_handle = {
            let handle = tokio::runtime::Handle::current();
            let prev = listener.prev.clone();
            let pending = listener.pending.clone();
            let wake = listener.wake.clone();
            let event_tx_clone = event_tx.clone();
            handle.spawn(async move {
                loop {
                    // 标准 Notify 防漏唤醒模式:先创建 notified future 再检查邮箱,
                    // 避免「检查后、await 前」notify_one 到达导致永久挂起
                    // (permit 已存入 Notify,await 立即返回)。
                    let notified = wake.notified();
                    // 先 let 绑定再 match:match 的 scrutinee 临时值存活到整个
                    // match 结束,直接 match pending.lock() 会让守卫跨 await 存活
                    // (parking_lot 守卫非 Send,跨 await 使任务失去 Send 性);
                    // let 绑定在语句结束即释放守卫。
                    let content = pending.lock().take();
                    let content = match content {
                        Some(c) => c,
                        None => {
                            notified.await;
                            continue;
                        }
                    };
                    // 解析 + diff 是 CPU 密集工作(大配置可达数秒),移到
                    // spawn_blocking,不在 runtime worker 上同步执行(阻塞整个 worker)。
                    let event_tx_clone = event_tx_clone.clone();
                    let prev_clone = prev.clone();
                    if let Err(e) = tokio::task::spawn_blocking(move || {
                        NacosConfigListener::process_content(&event_tx_clone, &prev_clone, content);
                    })
                    .await
                    {
                        // 解析任务 panic/取消:基线不更新,下次推送按累积变更 diff
                        log::error!("Nacos 配置解析任务执行失败: {e}");
                    }
                }
            })
        };

        log::info!(
            "Nacos 动态配置监听已启动 [data_id={}, group={}]",
            data_id,
            group
        );

        Ok(Self {
            config_service,
            data_id,
            group,
            write_lock: Mutex::new(()),
            event_tx,
            consumer_handle,
        })
    }

    /// 拉取配置原始内容(带超时与友好错误映射)。
    async fn fetch_content(&self) -> Result<String> {
        let resp = tokio::time::timeout(
            NACOS_OP_TIMEOUT,
            self.config_service
                .get_config(self.data_id.clone(), self.group.clone()),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "从 Nacos 拉取配置超时({:?},data_id={}, group={})",
                NACOS_OP_TIMEOUT,
                self.data_id,
                self.group
            )
        })?
        .map_err(|e| match &e {
            NacosError::ConfigNotFound(_) => anyhow::anyhow!(
                "Nacos 配置不存在(data_id={}, group={}),请先在 Nacos 控制台发布该配置",
                self.data_id,
                self.group
            ),
            _ => anyhow::anyhow!(
                "从 Nacos 拉取配置失败(data_id={}, group={}): {:?}",
                self.data_id,
                self.group,
                e
            ),
        })?;
        log::info!(
            "已从 Nacos 加载动态配置 [data_id={}, group={}, len={}]",
            self.data_id,
            self.group,
            resp.content().len()
        );
        Ok(resp.content().to_string())
    }
}

#[async_trait]
impl ConfigStore for NacosConfigStore {
    async fn load_config(&self) -> Result<DynamicConfig> {
        let content = self.fetch_content().await?;
        let data_id = self.data_id.clone();
        let group = self.group.clone();
        tokio::task::spawn_blocking(move || {
            parse_dynamic_config(&content)
                .with_context(|| format!("从 Nacos 加载配置失败(data_id={data_id}, group={group})"))
        })
        .await
        .context("读取 Nacos 配置解析任务 join 失败")?
    }

    async fn modify_all(&self, modify: ConfigModify<'_>) -> Result<()> {
        // 本地写锁:串行化进程内的 read-modify-publish
        let _guard = self.write_lock.lock().await;
        let content = self.fetch_content().await?;
        // 大配置的「YAML 反序列化」与「YAML 序列化」是同步 CPU 密集工作,
        // 移入 spawn_blocking 不阻塞 async worker(与 File 后端同口径);
        // 修改闭包是轻量用户代码且可能借用调用方栈(ConfigModify<'_>),
        // 留在 worker 上执行;网络拉取与发布仍走 async。
        let data_id = self.data_id.clone();
        let group = self.group.clone();
        let mut config = tokio::task::spawn_blocking(move || {
            parse_dynamic_config(&content)
                .with_context(|| format!("从 Nacos 加载配置失败(data_id={data_id}, group={group})"))
        })
        .await
        .context("读取配置任务 join 失败")??;
        modify(&mut config).context("修改配置失败")?;
        config.validate().context("修改后配置语义校验失败")?;
        let new_content = tokio::task::spawn_blocking(move || {
            serde_yaml::to_string(&config).context("序列化配置内容为 YAML 失败")
        })
        .await
        .context("序列化配置任务 join 失败")??;

        let success = tokio::time::timeout(
            NACOS_OP_TIMEOUT,
            self.config_service.publish_config(
                self.data_id.clone(),
                self.group.clone(),
                new_content,
                Some("yaml".to_string()),
            ),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "发布配置到 Nacos 超时({:?},data_id={}, group={})",
                NACOS_OP_TIMEOUT,
                self.data_id,
                self.group
            )
        })?
        .map_err(|e| {
            anyhow::anyhow!(
                "发布配置到 Nacos 失败(data_id={}, group={}): {:?}",
                self.data_id,
                self.group,
                e
            )
        })?;
        if !success {
            anyhow::bail!(
                "发布配置到 Nacos 失败:服务端返回 false(data_id={}, group={})",
                self.data_id,
                self.group
            );
        }
        log::info!(
            "已发布动态配置到 Nacos [data_id={}, group={}]",
            self.data_id,
            self.group
        );
        // 不直接广播事件:Nacos 会把发布内容回推给 listener,
        // 由 listener diff 新旧配置产出细粒度事件,保证事件与「实际生效的配置」一致。
        Ok(())
    }

    async fn subscribe(&self) -> Result<broadcast::Receiver<Vec<ConfigEvent>>> {
        Ok(self.event_tx.subscribe())
    }

    // CRUD 方法无需覆盖:默认实现全部委托 modify_all,
    // 在本地写锁保护下天然具备 read-modify-publish 原子性。
}

/// Nacos 配置变更监听器。
///
/// SDK 在长连接收到变更时回调 [`ConfigChangeListener::notify`](同步上下文):
/// 重新解析 + 校验后,与缓存的上一份配置 diff,产出细粒度事件批次广播。
/// 解析失败时仅记录日志(回调签名不返回 Result,无法向上传播),基线不更新,
/// 下次成功推送时 diff 的是累积变更,事件仍正确。
struct NacosConfigListener {
    /// 上一份成功处理的配置(diff 基线)。None 表示基线未建立,
    /// 首次推送退化为 FullReload,避免把整份配置误报为「全部新增」。
    /// 仅被串行消费任务访问(见 [`Self::process_content`])。
    prev: Arc<parking_lot::Mutex<Option<DynamicConfig>>>,
    /// 合并邮箱:未消费的最新推送(notify 持锁写,消费任务持锁取)。
    /// 配置推送是「整份配置」语义,最新内容即最终状态,中间态可安全合并;
    /// 相比有界通道满则丢弃,邮箱保证最新推送**必然**被消费——
    /// 否则「最新推送被丢、旧推送被处理」,数据面停留在过期配置且此后
    /// 无任何事件驱动收敛(永久陈旧)。
    pending: Arc<parking_lot::Mutex<Option<String>>>,
    /// 唤醒消费任务(notify_one 带 permit 语义,与邮箱配套防漏唤醒)。
    wake: Arc<tokio::sync::Notify>,
}

impl ConfigChangeListener for NacosConfigListener {
    fn notify(&self, config_resp: ConfigResponse) {
        log::info!(
            "收到 Nacos 配置变更推送 [data_id={}, group={}, md5={}]",
            config_resp.data_id(),
            config_resp.group(),
            config_resp.md5()
        );
        // 回调运行在 SDK 同步线程:仅覆盖邮箱 + 唤醒,不做任何解析。
        // 解析 + diff + 广播由唯一消费任务串行处理(spawn_blocking),
        // 既避免大配置的 YAML 解析阻塞 SDK 回调线程,又保证两次推送的
        // 处理顺序与到达顺序一致(覆盖只影响未消费的最新条目)。
        let content = config_resp.content().to_string();
        *self.pending.lock() = Some(content);
        self.wake.notify_one();
    }
}

impl NacosConfigListener {
    /// 串行消费一次推送:解析 → 与基线 diff → 更新基线 → 广播事件。
    ///
    /// 注意必须保持调用顺序与推送到达顺序一致(由 mpsc 单消费者保证):
    /// 若两个推送并发处理,后到者可能先取得 prev 锁,把 diff 基线回退到
    /// 更旧的配置,此后增量事件漏报两次推送间变化的维度。
    fn process_content(
        event_tx: &broadcast::Sender<Vec<ConfigEvent>>,
        prev: &Arc<parking_lot::Mutex<Option<DynamicConfig>>>,
        content: String,
    ) {
        match parse_dynamic_config(&content) {
            Ok(new) => {
                let mut guard = prev.lock();
                let events = match guard.as_ref() {
                    Some(p) => diff_configs(p, &new),
                    None => vec![ConfigEvent::FullReload(new.clone())],
                };
                *guard = Some(new);
                if !events.is_empty() {
                    // send 返回 Err 仅表示当前没有接收方,丢弃本批即可
                    // (消费方 subscribe 后会 load_config 全量恢复)
                    let _ = event_tx.send(events);
                }
            }
            Err(e) => log::error!("Nacos 动态配置热重载解析失败: {:?}", e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_common::{Predicates, RouteDefinition};

    /// 纯单元测试(不连网):模拟 modify_all 的序列化路径
    /// (闭包修改 → validate → serde_yaml::to_string → parse_dynamic_config),
    /// 与 file.rs 的序列化路径对齐,验证序列化产物能被无损还原。
    #[test]
    fn test_modify_all_serialize_roundtrip() {
        let mut config = DynamicConfig {
            routes: vec![RouteDefinition::new("user-api", "lb://user-service")],
            ..Default::default()
        };
        // 模拟 modify_all 的修改闭包
        config
            .routes
            .push(RouteDefinition::new("order-api", "lb://order-service"));
        config.validate().expect("修改后配置应通过语义校验");

        let content = serde_yaml::to_string(&config).expect("序列化配置内容为 YAML 应成功");
        let restored = parse_dynamic_config(&content).expect("解析回读应成功");
        // DynamicConfig 未实现 PartialEq,用 Debug 全量对比(BTreeMap 按键序迭代,
        // 输出确定):任何字段的序列化/反序列化偏差都会在此暴露
        assert_eq!(
            format!("{restored:?}"),
            format!("{config:?}"),
            "序列化往返必须无损还原"
        );
    }

    /// 直接构造 DynamicConfig → 序列化 → 解析的纯单元测试(不连网)。
    #[test]
    fn test_construct_serialize_parse_roundtrip() {
        let config = DynamicConfig {
            routes: vec![RouteDefinition {
                id: "user-api".to_string(),
                uri: "lb://user-service".to_string(),
                order: 0,
                predicates: Predicates {
                    path: Some(vec!["/user/**".to_string()]),
                    host: Some(vec!["api.example.com".to_string()]),
                    ..Default::default()
                },
                plugins: vec![],
                strip_prefix: None,
                strip_index: None,
                timeout: None,
            }],
            ..Default::default()
        };
        let yaml = serde_yaml::to_string(&config).expect("序列化应成功");
        let restored = parse_dynamic_config(&yaml).expect("解析应成功");
        // 同上:DynamicConfig 未实现 PartialEq,用 Debug 全量对比
        assert_eq!(
            format!("{restored:?}"),
            format!("{config:?}"),
            "构造 → 序列化 → 解析 往返必须无损"
        );
    }

    /// diff_configs 行为:新增/更新/删除路由产生对应细粒度事件;内容不变不产生事件。
    #[test]
    fn test_diff_configs_events() {
        let prev = DynamicConfig {
            routes: vec![
                RouteDefinition::new("a", "lb://a"),
                RouteDefinition::new("b", "lb://b"),
            ],
            ..Default::default()
        };
        let mut new = prev.clone();
        new.routes[0].uri = "lb://a-v2".to_string(); // 更新 a
        new.routes.push(RouteDefinition::new("c", "lb://c")); // 新增 c
        new.routes.retain(|r| r.id != "b"); // 删除 b

        let events = diff_configs(&prev, &new);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::RouteUpdated(r) if r.id == "a")),
            "应产出 RouteUpdated(a),实际: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::RouteCreated(r) if r.id == "c")),
            "应产出 RouteCreated(c),实际: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::RouteDeleted(id) if id == "b")),
            "应产出 RouteDeleted(b),实际: {events:?}"
        );

        // 内容完全一致 → 无事件
        assert!(diff_configs(&prev, &prev).is_empty());
    }

    /// 回归:纯路由重排(内容不变)必须产生事件驱动路由树重建——等 order 路由
    /// 的匹配优先级以配置列表序为 tie-breaker,重排静默改变匹配结果。
    #[test]
    fn test_diff_configs_route_reorder_emits_event() {
        let prev = DynamicConfig {
            routes: vec![
                RouteDefinition::new("a", "lb://a"),
                RouteDefinition::new("b", "lb://b"),
            ],
            ..Default::default()
        };
        let mut new = prev.clone();
        // 纯重排:内容不变,仅交换列表序
        new.routes.swap(0, 1);
        let events = diff_configs(&prev, &new);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::RouteOrderChanged(_))),
            "纯重排必须产出 RouteOrderChanged 驱动重建,实际: {events:?}"
        );

        // 内容变更 + 重排并存:既有 RouteUpdated 时不再重复标记
        let mut new2 = prev.clone();
        new2.routes[0].uri = "lb://a-v2".to_string();
        new2.routes.swap(0, 1);
        let events = diff_configs(&prev, &new2);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, ConfigEvent::RouteUpdated(_)))
                .count(),
            1,
            "内容变更已触发重建时不得重复标记重排,实际: {events:?}"
        );
    }

    #[test]
    fn test_parse_dynamic_config_valid() {
        let content = r#"
routes:
  - id: user-api
    uri: "lb://user-service"
    predicates:
      path:
        - "/user/**"
global_plugins: []
services: {}
"#;
        let cfg = parse_dynamic_config(content).expect("合法 YAML 应解析成功");
        assert_eq!(cfg.routes.len(), 1);
        assert_eq!(cfg.routes[0].id, "user-api");
    }

    #[test]
    fn test_parse_dynamic_config_rejects_invalid() {
        let content = "routes: \"not-a-list\"\n";
        assert!(
            parse_dynamic_config(content).is_err(),
            "非法 YAML 应解析失败"
        );
    }
}
