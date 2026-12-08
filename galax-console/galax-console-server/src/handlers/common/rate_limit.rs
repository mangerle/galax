//! 登录失败限流器：按用户名 + 客户端 IP 双维度限流，防暴力破解与随机用户名洪泛。

use parking_lot::Mutex;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// 登录失败限流器:按用户名 + 客户端 IP 双维度限制滑动窗口内连续失败次数,防暴力破解。
/// 成功登录后清除记录。阈值 30 次/5 分钟(用户名)、20 次/5 分钟(IP)。
pub(crate) struct LoginRateLimiter {
    attempts: Mutex<HashMap<String, Vec<Instant>>>,
    ip_attempts: Mutex<HashMap<String, Vec<Instant>>>,
    max_attempts: usize,
    ip_max_attempts: usize,
    window: Duration,
}

/// 最多追踪的用户名/IP 数,超限即清理,防止攻击者用大量一次性随机用户名
/// 轰炸登录接口导致 HashMap 无限膨胀。
const MAX_TRACKED_USERS: usize = 8192;
/// 超限时单次批量淘汰的 key 数(约 1/8 上限):单次 O(n) 扫描排序的代价
/// 摊还到批量新增的 key 上,持续洪泛下开销收敛为常数。
const EVICT_BATCH: usize = MAX_TRACKED_USERS / 8;

impl LoginRateLimiter {
    pub(crate) fn new() -> Self {
        Self {
            attempts: Mutex::new(HashMap::new()),
            ip_attempts: Mutex::new(HashMap::new()),
            max_attempts: 30,
            ip_max_attempts: 20,
            window: Duration::from_secs(300),
        }
    }

    /// 检查该用户名或 IP 是否已被限流(不记录本次尝试)。
    ///
    /// 注意用 get 而非 entry().or_default():is_limited 是纯查询,插入空条目
    /// 会让每个被探测的用户名在表里留下垃圾 key(直到某次超限清理才移除),
    /// 攻击者探测用户名的流量即可撑满跟踪表。
    /// 用户名 key 统一归一化为小写:登录匹配用 `eq_ignore_ascii_case`(auth.rs),
    /// 限流 key 若不归一化,"Admin"/"admin"/"ADMIN" 会落入不同桶,攻击者可对同一
    /// 账号按大小写变体各刷满 30 次阈值,绕过按用户名限流。归一化后与匹配语义一致。
    fn normalized_username(username: &str) -> String {
        username.to_ascii_lowercase()
    }

    pub(crate) fn is_limited(&self, username: &str, ip: Option<&str>) -> bool {
        let now = Instant::now();
        if let Some(ip) = ip {
            let mut map = self.ip_attempts.lock();
            if let Some(entries) = map.get_mut(ip) {
                entries.retain(|t| now.duration_since(*t) < self.window);
                if entries.len() >= self.ip_max_attempts {
                    return true;
                }
            }
        }
        let username = Self::normalized_username(username);
        let mut map = self.attempts.lock();
        if let Some(entries) = map.get_mut(&username) {
            entries.retain(|t| now.duration_since(*t) < self.window);
            entries.len() >= self.max_attempts
        } else {
            false
        }
    }

    /// 记录一次失败尝试(用户名 + IP 双维度)。
    pub(crate) fn record_failure(&self, username: &str, ip: Option<&str>) {
        let now = Instant::now();
        if let Some(ip) = ip {
            self.record_one(&self.ip_attempts, ip, now, self.ip_max_attempts);
        }
        self.record_one(
            &self.attempts,
            &Self::normalized_username(username),
            now,
            self.max_attempts,
        );
    }

    /// 单个维度表:清理过期条目;超跟踪上限时按 LRU 批量淘汰最久未活动的 key,
    /// 保证 key 数恒 ≤ `MAX_TRACKED_USERS`(硬上限)。
    ///
    /// **绝不整表 clear,也不淘汰任意 key**:攻击者刷随机用户名时,若受害账号
    /// 恰在被淘汰者中,其失败计数清零后可被继续爆破。LRU 只淘汰最久未活动的
    /// key——被攻击的账号/受害 IP 持续产生新失败记录、last_access 保持新鲜,
    /// 不会成为淘汰目标;被淘汰的 key 本就长期闲置,其计数过期与否影响可忽略。
    fn record_one(
        &self,
        table: &Mutex<HashMap<String, Vec<Instant>>>,
        key: &str,
        now: Instant,
        keep: usize,
    ) {
        let mut map = table.lock();
        // 先清理过期条目(尽力而为,洪泛下可能无果)
        if map.len() > MAX_TRACKED_USERS {
            map.retain(|_, entries| {
                entries.retain(|t| now.duration_since(*t) < self.window);
                !entries.is_empty()
            });
        }
        // 仍超限:批量淘汰最久未活动的 EVICT_BATCH 个 key。
        // 单次 O(n) 扫描 + 排序,摊还到该批次新增的 key 上,持续洪泛下
        // 每请求均摊开销为常数;entries 截断(keep)不再需要——key 数被
        // 硬上限约束后,单 key 条目上限(max_attempts)本身已封顶内存。
        if map.len() > MAX_TRACKED_USERS {
            // 先收集待淘汰 key(owned,批次上限 EVICT_BATCH),释放对 map 的
            // 借用后再移除,避免迭代器与 remove 的可变借用冲突。
            let mut candidates: Vec<(String, Instant)> = map
                .iter()
                .filter_map(|(k, entries)| entries.last().map(|t| (k.clone(), *t)))
                .collect();
            candidates.sort_unstable_by_key(|(_, t)| *t);
            let to_evict: Vec<String> = candidates
                .into_iter()
                .take(EVICT_BATCH)
                .map(|(k, _)| k)
                .collect();
            for k in to_evict {
                map.remove(&k);
            }
        }
        let entries = map.entry(key.to_string()).or_default();
        entries.retain(|t| now.duration_since(*t) < self.window);
        entries.push(now);
        // 单 key 条目保留上限:防止极端情况下单 key 无限增长
        if entries.len() > keep {
            entries.drain(..entries.len() - keep);
        }
    }

    /// 成功登录后清除该用户名的失败记录。
    pub(crate) fn clear(&self, username: &str) {
        let mut map = self.attempts.lock();
        map.remove(&Self::normalized_username(username));
    }

    /// 成功登录后清除该 IP 的失败记录:IP 桶只增不减时,共享出口 IP 下任一用户
    /// 累计 20 次失败(如改密期反复输错)会把整个网段锁登录 5 分钟(可用性 DoS 面)。
    pub(crate) fn clear_ip(&self, ip: &str) {
        let mut map = self.ip_attempts.lock();
        map.remove(ip);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归:随机用户名洪泛不得让跟踪表无界增长(原清理只移除过期条目,
    /// 洪泛下所有条目都在窗口内,key 数持续膨胀直至 OOM)。
    #[test]
    fn test_login_limiter_key_count_bounded_under_flood() {
        let limiter = LoginRateLimiter::new();
        // 洪泛 MAX_TRACKED_USERS * 3 个一次性用户名(未达限流阈值,不触发短路)
        for i in 0..MAX_TRACKED_USERS * 3 {
            limiter.record_failure(&format!("flood-user-{}", i), Some("1.2.3.4"));
        }
        let map = limiter.attempts.lock();
        assert!(
            map.len() <= MAX_TRACKED_USERS + 1,
            "洪泛后跟踪表必须收敛于上限附近,实际 {} 个(上限 {})",
            map.len(),
            MAX_TRACKED_USERS
        );
        // 单 key 条目数也被截断到 max_attempts
        assert!(
            map.values()
                .all(|entries| entries.len() <= limiter.max_attempts),
            "单 key 条目不得超过 max_attempts"
        );
    }

    /// 回归:is_limited 是纯查询,不得在表中插入空条目(探测用户名的流量
    /// 不得撑满跟踪表)。
    #[test]
    fn test_is_limited_does_not_insert() {
        let limiter = LoginRateLimiter::new();
        assert!(!limiter.is_limited("probe-user", Some("5.6.7.8")));
        let map = limiter.attempts.lock();
        assert!(!map.contains_key("probe-user"), "is_limited 不得插入新 key");
    }

    /// 回归:用户名大小写变体必须共享同一限流桶(登录匹配用 eq_ignore_ascii_case,
    /// 限流 key 若不归一化,"admin"/"Admin"/"ADMIN" 各刷满阈值即可绕过按账号限流)。
    #[test]
    fn test_login_limiter_case_insensitive_key() {
        let limiter = LoginRateLimiter::new();
        // 小写刷满阈值
        for _ in 0..limiter.max_attempts {
            limiter.record_failure("admin", Some("1.2.3.4"));
        }
        // 不同大小写变体必须命中同一桶被限流(IP 换掉以排除 IP 维度干扰)
        assert!(limiter.is_limited("Admin", Some("5.6.7.8")));
        assert!(limiter.is_limited("ADMIN", Some("5.6.7.8")));
        // 跟踪表只应存在归一化后的小写 key(清空前)
        {
            let map = limiter.attempts.lock();
            assert!(map.contains_key("admin"));
            assert!(!map.contains_key("Admin") && !map.contains_key("ADMIN"));
        }
        // 成功登录清除同样按归一化 key:任意大小写都能清掉桶
        limiter.clear("ADMIN");
        assert!(!limiter.is_limited("admin", Some("5.6.7.8")));
        {
            let map = limiter.attempts.lock();
            assert!(!map.contains_key("admin"), "clear 后桶应被移除");
        }
    }
}
