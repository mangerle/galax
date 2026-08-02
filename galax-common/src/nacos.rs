use nacos_sdk::api::props::ClientProps;

/// Nacos 默认分组:配置中心与命名服务两侧的 group 缺省值必须一致,
/// 统一在此定义,避免两 crate 各自硬编码字面量后漂移。
pub const DEFAULT_GROUP: &str = "DEFAULT_GROUP";

/// 构造 Nacos 客户端公共属性（`ClientProps`）并返回是否需要启用 HTTP 认证插件。
///
/// 统一服务发现与配置中心的 Nacos 属性构造逻辑，避免地址清洗、命名空间、认证参数处理不一致。
pub fn build_nacos_client_props(
    server_addr: String,
    namespace: Option<String>,
    username: Option<String>,
    password: Option<String>,
) -> (ClientProps, bool) {
    // 剥离 http:// / https:// scheme 与末尾斜杠:Nacos SDK 把 server_addr 整体当作
    // "host:port" 解析,带 scheme 会导致 DNS 查找 "http://host" 失败(表现为 dns error)。
    let clean_addr = server_addr
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_string();
    let mut props = ClientProps::new().server_addr(clean_addr);
    if let Some(ns) = namespace {
        props = props.namespace(ns);
    }
    let has_auth = username.is_some() || password.is_some();
    if let Some(user) = username {
        props = props.auth_username(user);
    }
    if let Some(pass) = password {
        props = props.auth_password(pass);
    }
    (props, has_auth)
}
