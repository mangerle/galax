//! MCP 传输层:SSE 与 Streamable HTTP。
//!
//! 传输层的协议常量与端点识别见 [`crate::protocol`];本模块承载与传输形态强相关的
//! 工具(如 SSE 消息端点 URL 构建)。SSE 长连接的读写由 `galax-core` 在生命周期切面驱动。

pub mod sse;
