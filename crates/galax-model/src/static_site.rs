use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 静态资源路由的路径挂载语义。
///
/// # 设计原理（Why）
/// 对齐 Nginx `root` 与 `alias` 两种经典语义并提供显式模型，避免依赖隐含约定：
/// - [`Root`](Self::Root)：文件路径 = 完整请求 URI 路径（或经显式 `strip_prefix`/
///   `strip_index` 改写后的路径）拼接到站点 `root` 下，等价于 Nginx `root`；
/// - [`Alias`](Self::Alias)：先自动裁剪路由路径谓词匹配到的挂载前缀，再将剩余路径
///   拼接到站点 `root` 下，等价于 Nginx `alias`（例如路由 `/test/**` + `alias`
///   时 `/test` 映射为站点根 `/`，`/test/a.js` 映射为 `/a.js`）。
///
/// 该语义属于“URL 到文件路径的映射规则”，因此建模在路由上而非站点上，
/// 同一站点可同时被根路径路由（root）和子路径路由（alias）复用。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StaticMountMode {
    /// 根语义：按完整请求路径映射（默认）。
    #[default]
    Root,
    /// 别名语义：自动裁剪匹配到的路由挂载前缀后映射。
    Alias,
}

/// 静态资源预压缩编码类型。
///
/// # 设计原理（Why）
/// 前端构建产物通常同时输出 `.br` 与 `.gz` 预压缩副本，由网关按客户端
/// `Accept-Encoding` 直接选择对应变体返回，避免运行期动态压缩消耗 CPU。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PrecompressedEncoding {
    /// Brotli 编码（对应 `.br` 预压缩文件）。
    Br,
    /// Gzip 编码（对应 `.gz` 预压缩文件）。
    Gzip,
}

impl PrecompressedEncoding {
    /// 预压缩文件扩展名。
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Br => ".br",
            Self::Gzip => ".gz",
        }
    }

    /// `Content-Encoding` / `Accept-Encoding` 使用的编码标识。
    pub const fn http_token(self) -> &'static str {
        match self {
            Self::Br => "br",
            Self::Gzip => "gzip",
        }
    }
}

/// 静态站点缓存头规则：按最终服务的静态文件相对路径（相对于站点 `root`、`/` 分隔、
/// 不含前导斜杠）的字符串前缀匹配。
///
/// 目录默认文档与 SPA 回退按实际返回的 `index` 文件路径参与匹配（例如请求 `/users/42`
/// 回退到 `index.html` 时使用 `index.html` 匹配规则），与响应实体保持同一语义。
/// 规则按声明顺序评估，首个命中生效；空前缀可作为兜底规则匹配全部文件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticCacheRule {
    /// 路径前缀，空字符串表示匹配所有路径。
    #[serde(default)]
    pub prefix: String,
    /// `Cache-Control` 响应头值。
    pub value: String,
}

/// 静态资源站点配置，随动态配置热更新。
///
/// # 设计原理（Why）
/// 将站点建模为独立资源（而非常规路由内联字段或插件），路由通过 `static://<site-id>`
/// 引用：root 目录、index、SPA 回退、预压缩与缓存规则集中校验与管理，多个路由或域名
/// 可复用同一站点，避免将文件系统参数塞入路由定义导致重复配置。
///
/// 磁盘文件内容变化不进入配置快照，读取时即时生效；仅站点定义本身变更会触发
/// 运行代际编译与原子切换。
///
/// # 代价与局限
/// `root` 在运行代际编译期完成 canonicalize，符号链接切换目标不会自动感知，发布新版本
/// 目录需通过热更新 `root` 配置完成切换。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticSiteConfig {
    /// 站点唯一标识，路由通过 `static://<id>` 引用。
    pub id: String,
    /// 站点根目录，相对路径按进程当前工作目录解析，编译期必须为存在的目录。
    pub root: String,
    /// 目录默认首页文件名（相对于站点根目录）。
    #[serde(default = "default_index")]
    pub index: String,
    /// 是否启用 SPA history 路由回退：未命中文件且符合回退判定时返回 index 文件。
    #[serde(default)]
    pub spa_fallback: bool,
    /// 启用的预压缩编码，按声明顺序优先选择首个客户端可接受且存在的编码变体。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub precompressed: Vec<PrecompressedEncoding>,
    /// `Cache-Control` 规则列表，按声明顺序首个前缀命中生效。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cache_control: Vec<StaticCacheRule>,
    /// 静态响应附加头；框架控制的保留头（Content-Length/ETag/Cache-Control 等）禁止覆盖。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// 自定义 404 页面文件名（相对于站点根目录），缺省时返回标准错误响应。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_found: Option<String>,
}

fn default_index() -> String {
    "index.html".to_string()
}

impl Default for StaticSiteConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            root: String::new(),
            index: default_index(),
            spa_fallback: false,
            precompressed: Vec::new(),
            cache_control: Vec::new(),
            headers: BTreeMap::new(),
            not_found: None,
        }
    }
}
