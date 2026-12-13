/// Nacos 默认分组:配置中心与命名服务两侧的 group 缺省值必须一致,
/// 统一在此定义,避免两 crate 各自硬编码字面量后漂移。
pub const DEFAULT_GROUP: &str = "DEFAULT_GROUP";

/// 清洗 Nacos 服务端地址，剥离 `http://` / `https://` scheme 与末尾斜杠。
///
/// Nacos SDK 将 `server_addr` 整体当作 `host:port` 解析，带 scheme 会导致 DNS 查找失败。
pub fn clean_server_addr(server_addr: &str) -> String {
    server_addr
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_string()
}

/// Nacos 客户端通用连接规格（配置中心与服务发现共用），收敛地址清洗、默认分组与认证标记逻辑。
#[derive(Debug, Clone, Copy)]
pub struct NacosClientSpec<'a> {
    pub server_addr: &'a str,
    pub namespace: Option<&'a str>,
    pub group: Option<&'a str>,
    pub username: Option<&'a str>,
    pub password: Option<&'a str>,
}

impl<'a> NacosClientSpec<'a> {
    /// 返回去除协议前缀与末尾斜杠的规范服务端地址。
    pub fn cleaned_server_addr(&self) -> String {
        clean_server_addr(self.server_addr)
    }

    /// 返回生效的分组名称（缺省回退 [`DEFAULT_GROUP`]）。
    pub fn effective_group(&self) -> String {
        self.group
            .filter(|g| !g.trim().is_empty())
            .unwrap_or(DEFAULT_GROUP)
            .to_string()
    }

    /// 是否配置了用户名或密码，需要开启 Nacos HTTP 认证插件。
    pub fn has_auth(&self) -> bool {
        self.username.is_some() || self.password.is_some()
    }
}
