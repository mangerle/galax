use async_trait::async_trait;
use tokio::sync::mpsc::Receiver;

use crate::config::DynamicConfig;

/// 动态配置源抽象。
///
/// 数据面(网关)启动时通过 [`load_config`](ConfigSource::load_config)
/// 拉取初始配置并构建内部状态,然后通过 [`watch`](ConfigSource::watch)
/// 拿到变更推送通道的接收端,持续接收最新的完整配置内容。
/// 上层统一执行原子替换,以此屏蔽底层是文件还是配置中心的差异。
#[async_trait]
pub trait ConfigSource: Send + Sync {
    /// 拉取最新的完整动态配置内容。
    ///
    /// 任何读取或解析错误都应显式向上抛——用户的"路径错/写错/漏字段"
    /// 必须被立刻看到,避免出现"配置少了 0 条路由但日志一片安静"的排坑灾难。
    async fn load_config(&self) -> anyhow::Result<DynamicConfig>;

    /// 启动后台变更监听,并返回配置推送通道的接收端。
    ///
    /// 实现内部应自行创建后台任务(或线程)、挂接底层通知机制
    /// (notify / 长轮询 / server-sent events 等)、并做必要的防抖处理,
    /// 然后推送完整的最新配置。
    ///
    /// 第一版采用"粗粒度"推送(整份配置)以简化上层原子替换逻辑,
    /// 后续可视情况演化为细粒度事件。
    ///
    /// 返回的 [`Receiver`] 应为有界通道,以防止高频变更 + 消费者卡死时
    /// 内存无限增长;通道满时的丢弃/背压策略由实现自行决定。
    ///
    /// 期望被持续消费;若接收端被 `drop`,实现内部应据此
    /// 主动退出后台任务(避免空转)。
    ///
    /// **调用约束**:应只调用一次。重复调用是否允许多路复用由实现决定,
    /// 调用方不应依赖该行为。
    ///
    /// **失败语义**:监听器启动失败时(如路径不可访问、底层通知机制不可用),
    /// 必须直接返回错误,严禁出现"返回 Ok 但实际没监听"的静默不一致。
    async fn watch(&self) -> anyhow::Result<Receiver<DynamicConfig>>;
}
