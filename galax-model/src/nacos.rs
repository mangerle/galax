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
