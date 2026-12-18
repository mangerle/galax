//! 统一 JSON 请求体提取器：将 Axum 默认拒绝响应转换为控制台统一 ApiResponse 契约。

use axum::{
    extract::{FromRequest, Json, Request, rejection::JsonRejection},
    response::Response,
};
use serde::de::DeserializeOwned;

use super::error_response;

/// 控制台 JSON 请求体提取包装器。
///
/// # 设计原理（Why）
/// Axum `Json<T>` 的默认拒绝响应是纯文本 400/415/422，前端统一按
/// `{code, data, message}` 解析错误文案，纯文本会导致用户只能看到通用失败提示。
/// 本包装器保留原始 HTTP 状态码并输出统一 JSON 结构，不泄露内部堆栈。
pub(crate) struct ApiJson<T>(pub T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(map_json_rejection(rejection)),
        }
    }
}

fn map_json_rejection(rejection: JsonRejection) -> Response {
    let status = rejection.status();
    let message = format!("请求体格式非法: {}", rejection.body_text());
    error_response(status, status.as_u16(), message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::{Method, StatusCode, header};

    #[tokio::test]
    async fn invalid_json_maps_to_unified_api_response_contract() {
        let request = Request::builder()
            .method(Method::POST)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{not-json"))
            .expect("构造测试请求失败");
        let response = match ApiJson::<serde_json::Value>::from_request(request, &()).await {
            Ok(_) => panic!("非法 JSON 必须被拒绝"),
            Err(response) => response,
        };
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("读取拒绝响应体失败");
        let value: serde_json::Value =
            serde_json::from_slice(&body).expect("拒绝响应必须是统一 JSON 契约");
        assert_eq!(value["code"], 400);
        assert!(
            value["message"]
                .as_str()
                .is_some_and(|message| message.contains("请求体格式非法"))
        );

        let missing_type_request = Request::builder()
            .method(Method::POST)
            .body(Body::from("{}"))
            .expect("构造测试请求失败");
        let response =
            match ApiJson::<serde_json::Value>::from_request(missing_type_request, &()).await {
                Ok(_) => panic!("缺少 Content-Type 必须被拒绝"),
                Err(response) => response,
            };
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let body = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("读取拒绝响应体失败");
        let value: serde_json::Value =
            serde_json::from_slice(&body).expect("拒绝响应必须是统一 JSON 契约");
        assert_eq!(value["code"], 415);
    }
}
