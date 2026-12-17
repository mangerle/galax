//! 共享令牌鉴权原语。
//!
//! # 设计原理（Why）
//! 数据面节点内部接口与管理端心跳接口共用同一节点令牌，直接使用 `==` 比较会在首个
//! 不等字节提前返回并隐含长度差异，攻击者可通过响应耗时差异猜测令牌。先对双方计算
//! SHA-256 定长摘要，再固定遍历 32 字节按位异或累积比较，使摘要比较阶段不因输入长度
//! 差异或匹配位置提前返回；哈希计算本身的耗时随输入长度线性变化，但不会泄漏期望令牌内容。

use sha2::{Digest, Sha256};

/// 基于 SHA-256 定长摘要的恒定时间令牌比较。
///
/// 摘要比较阶段固定遍历 32 字节且无提前返回，避免因输入长度或匹配位置产生时序侧信道；
/// 哈希计算耗时随输入长度线性变化，但不暴露期望令牌内容。期望令牌为空时一律拒绝，
/// 防止未配置令牌的实例被任意空值放行。
#[inline]
pub fn constant_time_token_eq(provided: &str, expected: &str) -> bool {
    if expected.is_empty() {
        return false;
    }
    let lhs = Sha256::digest(provided.as_bytes());
    let rhs = Sha256::digest(expected.as_bytes());
    let mut diff = 0u8;
    for (a, b) in lhs.iter().zip(rhs.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_token_eq_accepts_match_and_rejects_mismatch() {
        assert!(constant_time_token_eq("shared-token", "shared-token"));
        assert!(!constant_time_token_eq("shared-token", "shared-tokeN"));
        assert!(!constant_time_token_eq("short", "shared-token"));
    }

    #[test]
    fn constant_time_token_eq_rejects_empty_expected() {
        assert!(!constant_time_token_eq("", ""));
        assert!(!constant_time_token_eq("anything", ""));
    }
}
