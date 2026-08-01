use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Serialize;
use std::collections::HashMap;
use std::str::FromStr;

/// 统一的网关错误响应结构体，规范化返回字段。
#[derive(Serialize)]
pub struct GatewayErrorResponse {
    /// 错误码（Option，序列化时如果为 None 则不输出该字段）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// 错误类型描述
    pub error: String,
    /// 详细错误消息描述
    pub message: String,
}

impl GatewayErrorResponse {
    /// 构造一个新的 GatewayErrorResponse 实例
    pub fn new(code: Option<&str>, error: &str, message: &str) -> Self {
        Self {
            code: code.map(|c| c.to_string()),
            error: error.to_string(),
            message: message.to_string(),
        }
    }

    /// 统一生成结构化且经过正确转义的 JSON 错误文本，code 字段会排在 error 字段之前。
    pub fn new_json(code: Option<&str>, error: &str, message: &str) -> String {
        let resp = Self::new(code, error, message);
        serde_json::to_string(&resp).unwrap_or_else(|_| "{}".to_string())
    }
}

/// 统一的短路响应函数，支持携带自定义响应头，确保连接安全关闭。
pub async fn respond_short_circuit(
    session: &mut Session,
    status: u16,
    msg: &str,
    headers: Option<HashMap<String, String>>,
) -> anyhow::Result<()> {
    let mut resp = ResponseHeader::build(status, None)
        .map_err(|e| anyhow::anyhow!("构建响应头失败: {:?}", e))?;

    // 先插自定义头,后插 Content-Length/Content-Type:后者是 body 真实长度与
    // 类型的唯一权威,自定义头不得覆盖(否则插件传错头时产生畸形响应)。
    // 保留字段(Content-Length/Transfer-Encoding/Content-Type)在自定义头中直接拒绝。
    if let Some(h_map) = headers {
        for (k, v) in h_map {
            if matches!(
                k.to_ascii_lowercase().as_str(),
                "content-length" | "transfer-encoding" | "content-type"
            ) {
                log::warn!("跳过保留字段自定义响应头 [{}={}](由短路响应统一生成)", k, v);
                continue;
            }
            match (
                http::header::HeaderName::from_str(&k),
                http::header::HeaderValue::from_str(&v),
            ) {
                (Ok(h_name), Ok(h_val)) => {
                    resp.insert_header(h_name, h_val)
                        .map_err(|e| anyhow::anyhow!("插入自定义响应头失败: {:?}", e))?;
                }
                _ => log::warn!("跳过非法的自定义响应头 [{}={}]", k, v),
            }
        }
    }

    resp.insert_header("Content-Type", "application/json")
        .map_err(|e| anyhow::anyhow!("插入 Content-Type 失败: {:?}", e))?;
    resp.insert_header("Content-Length", msg.len().to_string())
        .map_err(|e| anyhow::anyhow!("插入 Content-Length 失败: {:?}", e))?;

    session
        .write_response_header(Box::new(resp), false)
        .await
        .map_err(|e| anyhow::anyhow!("写入响应头失败: {:?}", e))?;

    let body_bytes = bytes::Bytes::copy_from_slice(msg.as_bytes());
    session
        .write_response_body(Some(body_bytes), true)
        .await
        .map_err(|e| anyhow::anyhow!("写入响应体失败: {:?}", e))?;

    Ok(())
}
