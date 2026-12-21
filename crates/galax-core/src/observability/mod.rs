//! 网关可观测性子域：收敛 Prometheus 指标体系、低基数分片路由指标、W3C 链路追踪上下文与 OTLP 批量导出器。
//!
//! # 设计原理（Why）
//! 将近 2,500 行可观测性基础设施从 `galax-core` 顶层收口至独立子域模块，
//! 明确「数据面代理 / 控制面编排 / 可观测性基础设施」三层边界，为后续按需拆分为独立 crate 奠定清晰接口。

pub(crate) mod metrics;
pub(crate) mod otlp_exporter;
pub(crate) mod route_metrics;
pub(crate) mod sharded_metrics;
pub(crate) mod tracing_ctx;
