pub mod file;
pub mod nacos;

/// 配置推送通道容量。设置较大缓冲以容忍下游消费的瞬时延迟,
/// 但限制大小防止极端场景下(高频变更 + 消费者卡死)内存无限增长。
/// 通道满时新事件会被丢弃——反正下一波新事件马上来,丢一次不致命。
pub(crate) const CONFIG_CHANNEL_CAPACITY: usize = 128;