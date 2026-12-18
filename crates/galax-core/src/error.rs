use bytes::Bytes;
use galax_plugin::ShortCircuitHeader;
use http::HeaderValue;
use http::header::{CONTENT_LENGTH, CONTENT_TYPE, TRANSFER_ENCODING};
use pingora::Error;
use pingora::ErrorType;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Serialize;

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

#[derive(Serialize)]
struct GatewayErrorResponseView<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'a str>,
    error: &'a str,
    message: &'a str,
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
        let view = GatewayErrorResponseView {
            code,
            error,
            message,
        };
        serde_json::to_string(&view).unwrap_or_else(|_| "{}".to_string())
    }
}

/// 将无符号整数直接编码到栈上 ASCII 缓冲并返回 [`HeaderValue`]（零堆分配）。
fn content_length_header_value(len: usize) -> Option<HeaderValue> {
    let mut buf = [0u8; 20];
    let mut n = len;
    let mut idx = buf.len();
    loop {
        idx -= 1;
        buf[idx] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    HeaderValue::from_bytes(&buf[idx..]).ok()
}

/// 统一的短路响应函数，支持零拷贝 `Bytes` 载荷与自定义响应头，确保连接安全关闭。
///
/// # Errors
/// 当响应头构建、响应头写入或响应体写入失败时返回带上下文的 Pingora 错误。
pub async fn respond_short_circuit(
    session: &mut Session,
    status: u16,
    body: impl Into<Bytes>,
    headers: Option<&[ShortCircuitHeader]>,
) -> pingora::Result<()> {
    let body = body.into();
    let resp = build_short_circuit_response_header(status, &body, headers)
        .map_err(|error| Error::because(ErrorType::InternalError, "构建网关短路响应失败", error))?;
    write_short_circuit_response_with_header(session, resp, body)
        .await
        .map_err(|error| Error::because(ErrorType::InternalError, "写入网关短路响应失败", error))
}

/// 构造短路响应头（供本地响应插件在写出前统一装饰 CORS 等响应头）。
pub(crate) fn build_short_circuit_response_header(
    status: u16,
    body: &Bytes,
    headers: Option<&[ShortCircuitHeader]>,
) -> anyhow::Result<ResponseHeader> {
    let mut resp = ResponseHeader::build(status, None)
        .map_err(|e| anyhow::anyhow!("构建响应头失败: {:?}", e))?;

    let mut custom_content_type: Option<&HeaderValue> = None;
    if let Some(h_list) = headers {
        for (k, v) in h_list {
            if *k == CONTENT_LENGTH || *k == TRANSFER_ENCODING {
                log::warn!(
                    "跳过保留字段自定义响应头 [{}={}](由短路响应统一生成)",
                    k,
                    v.to_str().unwrap_or("<non-utf8>")
                );
                continue;
            }
            if *k == CONTENT_TYPE {
                custom_content_type = Some(v);
                continue;
            }
            resp.append_header(k.clone(), v.clone())
                .map_err(|e| anyhow::anyhow!("插入自定义响应头失败: {:?}", e))?;
        }
    }

    // 优先使用插件显式指定的 Content-Type(如 Mock 的 text/html、ResponseCache 的原上游类型);
    // 仅在未指定且具有响应体(非 204 No Content / 304 Not Modified / 205 Reset Content 且 body 非空)时才默认回退到 application/json
    if let Some(ct) = custom_content_type {
        let _ = resp.insert_header(CONTENT_TYPE, ct.clone());
    } else if status != 204 && status != 304 && status != 205 && !body.is_empty() {
        let _ = resp.insert_header(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }

    // RFC 9110 规范：204 No Content / 304 Not Modified / 1xx 响应严禁发送实体 Body
    // 且 204/1xx 不应包含 Content-Length；304 仅在未显式传递时不注入虚假的 Content-Length: 0
    let is_no_body_status = status == 204 || status == 304 || (100..200).contains(&status);

    if !is_no_body_status && let Some(cl) = content_length_header_value(body.len()) {
        resp.insert_header(CONTENT_LENGTH, cl)
            .map_err(|e| anyhow::anyhow!("插入 Content-Length 失败: {:?}", e))?;
    }

    Ok(resp)
}

/// 按已构造并装饰完成的响应头写回短路响应。
pub(crate) async fn write_short_circuit_response_with_header(
    session: &mut Session,
    resp: ResponseHeader,
    body: Bytes,
) -> anyhow::Result<()> {
    let status = resp.status.as_u16();
    let is_no_body_status = status == 204 || status == 304 || (100..200).contains(&status);
    if is_no_body_status || body.is_empty() {
        session
            .write_response_header(Box::new(resp), true)
            .await
            .map_err(|e| anyhow::anyhow!("写入响应头失败: {:?}", e))?;
    } else {
        session
            .write_response_header(Box::new(resp), false)
            .await
            .map_err(|e| anyhow::anyhow!("写入响应头失败: {:?}", e))?;

        session
            .write_response_body(Some(body), true)
            .await
            .map_err(|e| anyhow::anyhow!("写入响应体失败: {:?}", e))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gateway_error_response_json() {
        let json_str =
            GatewayErrorResponse::new_json(Some("UNAUTHORIZED"), "Unauthorized", "Missing token");
        let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["code"], "UNAUTHORIZED");
        assert_eq!(parsed["error"], "Unauthorized");
        assert_eq!(parsed["message"], "Missing token");
    }

    #[tokio::test]
    async fn test_respond_short_circuit_propagates_write_failure() {
        let (client, server) = tokio::io::duplex(1024);
        drop(client);
        let stream: pingora::protocols::Stream = Box::new(server);
        let mut session = Session::new_h1(stream);

        let result =
            respond_short_circuit(&mut session, 200, Bytes::from_static(b"body"), None).await;
        assert!(result.is_err(), "下游写失败必须传播为 Pingora 错误");
    }

    #[tokio::test]
    async fn test_respond_short_circuit_204_and_304_headers() {
        let (_client, server) = tokio::io::duplex(1024);
        let stream: pingora::protocols::Stream = Box::new(server);
        let mut session = Session::new_h1(stream);

        // 测试 204 No Content
        let res = respond_short_circuit(&mut session, 204, Bytes::new(), None).await;
        assert!(res.is_ok());

        // 测试 304 Not Modified
        let res_304 = respond_short_circuit(&mut session, 304, Bytes::new(), None).await;
        assert!(res_304.is_ok());
    }
}
