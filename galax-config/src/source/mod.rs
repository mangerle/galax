pub mod file;
pub mod nacos;

pub use file::FileConfigSource;
pub use nacos::NacosConfigSource;

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::watch;

use crate::dynamic::DynamicConfig;
use crate::startup::DynamicConfigSpec;

/// 动态配置源抽象。
///
/// 数据面(网关)启动时通过 [`load_config`](ConfigSource::load_config)
/// 拉取初始配置并构建内部状态,然后通过 [`watch`](ConfigSource::watch)
/// 拿到变更推送通道的接收端,持续接收最新的完整配置内容。
/// 上层统一执行原子替换,以此屏蔽底层是文件还是配置中心的差异。
///
/// **初始快照语义**:[`watch`](ConfigSource::watch) **不保证**推送一次初始快照,
/// 调用方应先调用 [`load_config`](ConfigSource::load_config) 拿到初始配置并 apply,
/// 再进入 `watch` 的变更消费循环。底层(如 Nacos SDK)若在注册监听时立即回调一次
/// 最新配置,会被视作一次幂等的重复 apply,不影响正确性。
///
/// **通道语义**:返回 [`watch::Receiver`],天然只保留最新一份配置——慢消费者跳过
/// 中间值直接看到最新,无需讨论背压/丢弃策略。接收端全部 `drop` 后,实现应主动
/// 退出后台监听并清理底层资源(见各实现)。
#[async_trait]
pub trait ConfigSource: Send + Sync {
    /// 拉取最新的完整动态配置内容。
    ///
    /// 任何读取或解析错误都应显式向上抛——用户的"路径错/写错/漏字段"
    /// 必须被立刻看到,避免出现"配置少了 0 条路由但日志一片安静"的排坑灾难。
    async fn load_config(&self) -> anyhow::Result<DynamicConfig>;

    /// 启动后台变更监听,返回配置推送通道的接收端。
    ///
    /// 实现内部应自行创建后台任务(或线程)、挂接底层通知机制
    /// (notify / 长轮询 / server-sent events 等)、并做必要的防抖处理,
    /// 然后通过 [`watch::Sender::send`] 推送最新的完整配置。
    ///
    /// 采用"粗粒度"推送(整份配置)以简化上层原子替换逻辑,后续可视情况演化为细粒度事件。
    ///
    /// **调用约束**:应只调用一次。重复调用是否允许多路复用由实现决定,
    /// 调用方不应依赖该行为。
    ///
    /// **失败语义**:监听器启动失败时(如路径不可访问、底层通知机制不可用),
    /// 必须直接返回错误,严禁出现"返回 Ok 但实际没监听"的静默不一致。
    async fn watch(&self) -> anyhow::Result<watch::Receiver<DynamicConfig>>;

    /// 将更新后的完整动态配置持久化写回到配置源。
    ///
    /// 默认实现直接返回“不支持”错误。只有可写源（如文件、配置中心）会予以覆盖实现。
    async fn save_config(&self, _config: &DynamicConfig) -> anyhow::Result<()> {
        anyhow::bail!("当前配置源不支持写入操作")
    }
}

impl DynamicConfigSpec {
    /// 根据规格描述构造对应的 [`ConfigSource`] 实例。
    ///
    /// 异步签名:部分实现(如 Nacos)需在构造阶段初始化与服务端的长连接。
    ///
    /// 新增配置源(如 `Etcd`)只需在本 match 增加一处分支,不必改动 `startup` 模块
    /// 的数据定义;配置源类型集中在此处 switch,便于审阅与维护。
    pub async fn build(&self) -> anyhow::Result<Arc<dyn ConfigSource>> {
        match self {
            DynamicConfigSpec::File { path } => {
                log::info!("正在初始化本地文件动态配置源,配置文件路径:{}", path);
                Ok(Arc::new(FileConfigSource::new(path)) as Arc<dyn ConfigSource>)
            }
            DynamicConfigSpec::Nacos {
                server_addr,
                namespace,
                group,
                data_id,
                username,
                password,
            } => {
                log::info!(
                    "正在初始化 Nacos 动态配置源:地址={}, data_id={}, group={:?}",
                    server_addr,
                    data_id,
                    group
                );
                let source = NacosConfigSource::new(
                    server_addr.clone(),
                    namespace.clone(),
                    group.clone(),
                    data_id.clone(),
                    username.clone(),
                    password.clone(),
                )
                .await?;
                Ok(Arc::new(source) as Arc<dyn ConfigSource>)
            }
        }
    }
}
