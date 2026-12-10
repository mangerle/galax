//! Galax 基础设施工具。
//!
//! 本 crate 只保留跨领域复用但不携带业务语义的运行时工具；配置、路由、插件、服务发现等
//! 纯领域类型已迁移到 `galax-model`。

pub mod url_util;

use std::sync::atomic::{AtomicUsize, Ordering};

/// 对原子计数器执行饱和减 1（不低于 0），并返回更新前的旧值。
///
/// 基于 `compare_exchange_weak` 实现，同时兼容 MSRV 1.85.0 与新版工具链
/// （规避 `fetch_update` 弃用警告与 `try_update` 的 MSRV 冲突）。
pub fn atomic_saturating_dec(atom: &AtomicUsize, order: Ordering) -> usize {
    let mut curr = atom.load(Ordering::Relaxed);
    loop {
        if curr == 0 {
            return 0;
        }
        match atom.compare_exchange_weak(curr, curr - 1, order, Ordering::Relaxed) {
            Ok(prev) => return prev,
            Err(next) => curr = next,
        }
    }
}
