//! 静态站点控制台路由权限、跨实体引用与 CRUD 契约测试。

use super::*;

#[tokio::test]
async fn console_static_sites_enforce_admin_rbac_references_and_crud() {
    let (_dir, addr, server_handle) = spawn_test_console().await;
    let base = format!("http://{addr}/api");
    let client = reqwest::Client::new();
    let (admin_token, user_token) = create_admin_and_user_tokens(&base, &client).await;

    // 4.1 静态站点完整 CRUD 仅 admin 可用（root 指向任意目录属敏感能力），
    // 普通用户只能读取名称列表用于路由目标选择；跨实体引用校验与删除保护生效。
    assert_eq!(
        client
            .get(format!("{base}/static-sites"))
            .bearer_auth(&user_token)
            .send()
            .await
            .expect("请求应完成")
            .status(),
        StatusCode::FORBIDDEN
    );
    let site_payload = serde_json::json!({
        "id": "web",
        "root": "./dist",
        "spa_fallback": true
    });
    assert_eq!(
        client
            .post(format!("{base}/static-sites"))
            .bearer_auth(&user_token)
            .json(&site_payload)
            .send()
            .await
            .expect("请求应完成")
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .post(format!("{base}/static-sites"))
            .bearer_auth(&admin_token)
            .json(&site_payload)
            .send()
            .await
            .expect("创建静态站点请求应完成")
            .status(),
        StatusCode::CREATED
    );
    assert_eq!(
        client
            .post(format!("{base}/static-sites"))
            .bearer_auth(&admin_token)
            .json(&site_payload)
            .send()
            .await
            .expect("重复创建静态站点请求应完成")
            .status(),
        StatusCode::CONFLICT
    );
    let names_resp = client
        .get(format!("{base}/static-sites/names"))
        .bearer_auth(&user_token)
        .send()
        .await
        .expect("站点名称列表请求应完成");
    assert_eq!(names_resp.status(), StatusCode::OK);
    let names_json: serde_json::Value = names_resp.json().await.expect("名称列表应为 JSON");
    assert_eq!(names_json["data"], serde_json::json!(["web"]));

    assert_eq!(
        client
            .put(format!("{base}/static-sites/web"))
            .bearer_auth(&admin_token)
            .json(&serde_json::json!({
                "id": "web",
                "root": "./dist-v2"
            }))
            .send()
            .await
            .expect("更新静态站点请求应完成")
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .put(format!("{base}/static-sites/web"))
            .bearer_auth(&admin_token)
            .json(&serde_json::json!({
                "id": "renamed",
                "root": "./dist-v2"
            }))
            .send()
            .await
            .expect("改名静态站点请求应完成")
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .post(format!("{base}/routes"))
            .bearer_auth(&user_token)
            .json(&serde_json::json!({
                "id": "dangling-static",
                "uri": "static://missing",
                "predicates": { "path": ["/dangling/**"] }
            }))
            .send()
            .await
            .expect("悬空静态站点路由请求应完成")
            .status(),
        StatusCode::BAD_REQUEST
    );
    let static_route_payload = serde_json::json!({
        "id": "front-web",
        "uri": "static://web",
        "predicates": { "path": ["/**"] }
    });
    assert_eq!(
        client
            .post(format!("{base}/routes"))
            .bearer_auth(&user_token)
            .json(&static_route_payload)
            .send()
            .await
            .expect("静态路由创建请求应完成")
            .status(),
        StatusCode::CREATED
    );
    assert_eq!(
        client
            .delete(format!("{base}/static-sites/web"))
            .bearer_auth(&user_token)
            .send()
            .await
            .expect("普通用户删除静态站点请求应完成")
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .delete(format!("{base}/static-sites/web"))
            .bearer_auth(&admin_token)
            .send()
            .await
            .expect("被引用静态站点删除请求应完成")
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        client
            .delete(format!("{base}/routes/front-web"))
            .bearer_auth(&admin_token)
            .send()
            .await
            .expect("解绑路由删除请求应完成")
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .delete(format!("{base}/static-sites/web"))
            .bearer_auth(&admin_token)
            .send()
            .await
            .expect("解除引用后删除静态站点请求应完成")
            .status(),
        StatusCode::OK
    );

    server_handle.abort();
}
