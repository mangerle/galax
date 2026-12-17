//! 静态站点运行期不可变视图。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use galax_model::PrecompressedEncoding;
use http::header::{HeaderName, HeaderValue};

/// 站点 Cache-Control 前缀规则索引：编译期构建字节前缀树，热路径按路径字节 O(len) 匹配。
///
/// # 设计原理（Why）
/// 规则语义要求“按声明顺序首个命中的前缀生效”，而非最长前缀优先。线性遍历在规则数量增长时
/// 会增加每请求比较成本；前缀树在每个终端节点记录最小声明序号，查询路径经过的全部前缀节点
/// 并取最小序号，即可在保持声明顺序语义的同时消除对规则总数的线性依赖。
/// # 代价与局限
/// 构建阶段需要按规则前缀长度建立节点；站点规则数量通常较小，内存增量远低于热路径收益。
#[derive(Debug, Default)]
struct CacheControlRules {
    values: Vec<HeaderValue>,
    nodes: Vec<CacheControlNode>,
}

#[derive(Debug, Default)]
struct CacheControlNode {
    rule_index: Option<usize>,
    children: Vec<(u8, usize)>,
}

impl CacheControlRules {
    /// 编译声明顺序的缓存规则列表。
    fn from_rules(rules: Vec<(String, HeaderValue)>) -> Self {
        let mut index = Self {
            values: Vec::with_capacity(rules.len()),
            nodes: vec![CacheControlNode::default()],
        };
        for (prefix, value) in rules {
            let rule_index = index.values.len();
            index.values.push(value);
            index.insert_prefix(&prefix, rule_index);
        }
        index
    }

    fn insert_prefix(&mut self, prefix: &str, rule_index: usize) {
        let mut node = 0usize;
        for &byte in prefix.as_bytes() {
            let position = self.nodes[node]
                .children
                .binary_search_by_key(&byte, |(edge, _)| *edge);
            let next = match position {
                Ok(found) => self.nodes[node].children[found].1,
                Err(insert_at) => {
                    let new_node = self.nodes.len();
                    self.nodes.push(CacheControlNode::default());
                    self.nodes[node]
                        .children
                        .insert(insert_at, (byte, new_node));
                    new_node
                }
            };
            node = next;
        }
        let slot = &mut self.nodes[node].rule_index;
        *slot = Some(slot.map_or(rule_index, |current| current.min(rule_index)));
    }

    /// 返回声明顺序首个前缀命中的 Cache-Control 值。
    fn match_path(&self, relative_path: &str) -> Option<&HeaderValue> {
        let mut node = 0usize;
        let mut best = self.nodes[0].rule_index;
        for &byte in relative_path.as_bytes() {
            let Ok(found) = self.nodes[node]
                .children
                .binary_search_by_key(&byte, |(edge, _)| *edge)
            else {
                break;
            };
            node = self.nodes[node].children[found].1;
            if let Some(index) = self.nodes[node].rule_index {
                best = Some(best.map_or(index, |current| current.min(index)));
            }
        }
        best.and_then(|index| self.values.get(index))
    }
}

/// 静态站点代际编译产物（由编译模块一次性构造后冻结为不可变运行期视图）。
pub(super) struct StaticSiteRuntimeInit {
    pub(super) id: Arc<str>,
    pub(super) configured_root: String,
    pub(super) root: PathBuf,
    pub(super) index: String,
    pub(super) spa_fallback: bool,
    pub(super) precompressed: Vec<PrecompressedEncoding>,
    pub(super) cache_control: Vec<(String, HeaderValue)>,
    pub(super) headers: Vec<(HeaderName, HeaderValue)>,
    pub(super) not_found: Option<String>,
    pub(super) verify_open_fd_path: bool,
    /// Linux 下打开的站点 root 目录句柄，供 `openat2(RESOLVE_BENEATH)` 相对打开复用。
    #[cfg(target_os = "linux")]
    pub(super) root_dir: Option<std::fs::File>,
}

/// 静态资源站点不可变运行期视图（随路由代际快照发布）。
///
/// 字段全部私有化并通过只读访问方法暴露，防止数据面模块绕过编译期校验直接修改策略；
/// 磁盘文件内容不在快照中缓存，请求时直接读取最新文件，仅站点定义变更才会触发重编译。
pub(crate) struct StaticSiteRuntime {
    id: Arc<str>,
    configured_root: String,
    root: PathBuf,
    index: String,
    spa_fallback: bool,
    precompressed: Vec<PrecompressedEncoding>,
    cache_control: CacheControlRules,
    headers: Vec<(HeaderName, HeaderValue)>,
    not_found: Option<String>,
    verify_open_fd_path: bool,
    #[cfg(target_os = "linux")]
    root_dir: Option<std::fs::File>,
    /// 自定义 404 文件运行期首次打开失败告警标记，避免配置探测重复 IO 与日志风暴。
    not_found_warned: AtomicBool,
}

impl StaticSiteRuntime {
    /// 由编译阶段产物构造不可变运行期视图。
    pub(super) fn from_compiled(init: StaticSiteRuntimeInit) -> Self {
        Self {
            id: init.id,
            configured_root: init.configured_root,
            root: init.root,
            index: init.index,
            spa_fallback: init.spa_fallback,
            precompressed: init.precompressed,
            cache_control: CacheControlRules::from_rules(init.cache_control),
            headers: init.headers,
            not_found: init.not_found,
            verify_open_fd_path: init.verify_open_fd_path,
            #[cfg(target_os = "linux")]
            root_dir: init.root_dir,
            not_found_warned: AtomicBool::new(false),
        }
    }

    /// 站点唯一标识。
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// 配置声明的 root 原值（用于发布状态对比）。
    pub(crate) fn configured_root(&self) -> &str {
        &self.configured_root
    }

    /// canonicalize 后的站点根目录绝对路径。
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// 目录默认首页相对路径。
    pub(crate) fn index(&self) -> &str {
        &self.index
    }

    /// 是否启用 SPA history 路由回退。
    pub(crate) fn spa_fallback(&self) -> bool {
        self.spa_fallback
    }

    /// 预压缩编码优先级列表（按配置声明顺序）。
    pub(crate) fn precompressed(&self) -> &[PrecompressedEncoding] {
        &self.precompressed
    }

    /// 预编译的附加响应头。
    pub(crate) fn headers(&self) -> &[(HeaderName, HeaderValue)] {
        &self.headers
    }

    /// 自定义 404 页面相对路径。
    pub(crate) fn not_found(&self) -> Option<&str> {
        self.not_found.as_deref()
    }

    /// 是否启用 Linux `/proc/self/fd` 打开后真实路径复核。
    pub(crate) fn verify_open_fd_path(&self) -> bool {
        self.verify_open_fd_path
    }

    /// Linux 下已打开的 root 目录句柄（用于 `openat2` 相对沙箱打开）。
    #[cfg(target_os = "linux")]
    pub(crate) fn linux_root_dir(&self) -> Option<&std::fs::File> {
        self.root_dir.as_ref()
    }

    /// 按声明顺序返回首个前缀命中的 Cache-Control 响应头值。
    pub(crate) fn cache_control_for(&self, relative_path: &str) -> Option<&HeaderValue> {
        self.cache_control.match_path(relative_path)
    }

    /// 自定义 404 文件运行期首次打开失败时输出一次告警（原子交换保证每代际仅一条日志）。
    pub(crate) fn warn_not_found_unavailable_once(&self) {
        if !self.not_found_warned.swap(true, Ordering::Relaxed)
            && let Some(relative) = self.not_found()
        {
            log::warn!(
                "静态站点 [{}] 配置的 not_found 文件 [{}] 不存在、不是普通文件或越出站点根目录，404 时将回退标准 JSON 响应",
                self.id(),
                relative
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(entries: &[(&str, &str)]) -> CacheControlRules {
        CacheControlRules::from_rules(
            entries
                .iter()
                .map(|(prefix, value)| {
                    (
                        (*prefix).to_string(),
                        HeaderValue::from_str(value).expect("测试缓存头合法"),
                    )
                })
                .collect(),
        )
    }

    #[test]
    fn cache_rule_matcher_preserves_declaration_order_over_prefix_length() {
        let table = rules(&[
            ("assets/", "first"),
            ("assets/js/", "second"),
            ("", "fallback"),
        ]);
        assert_eq!(
            table
                .match_path("assets/js/app.js")
                .and_then(|v| v.to_str().ok()),
            Some("first"),
            "声明在前的短前缀必须优先于声明在后的长前缀"
        );
        assert_eq!(
            table.match_path("other.txt").and_then(|v| v.to_str().ok()),
            Some("fallback")
        );
        assert_eq!(
            table.match_path("").and_then(|v| v.to_str().ok()),
            Some("fallback")
        );
    }

    #[test]
    fn cache_rule_matcher_handles_duplicate_and_byte_prefix_semantics() {
        let table = rules(&[("a", "first"), ("a", "duplicate-later"), ("api/", "second")]);
        assert_eq!(
            table.match_path("api/x").and_then(|v| v.to_str().ok()),
            Some("first"),
            "重复前缀取最早声明，且保持原始字符串前缀语义"
        );
        assert_eq!(table.match_path("b"), None);
    }
}
