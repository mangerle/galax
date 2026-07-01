use serde::{Deserialize, Serialize};

/// 路由断言枚举，定义了不同的路由匹配条件。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "args")]
pub enum Predicate {
    /// 路径匹配，例如 "/api/v1/*path"
    Path(String),
    /// 请求方法匹配，例如 "GET"、"POST"
    Method(String),
    /// 请求头匹配，匹配指定的键值对
    Header { name: String, value: String },
}
