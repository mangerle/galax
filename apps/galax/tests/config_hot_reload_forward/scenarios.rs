use super::*;
// ============================ 主测试 ============================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_config_store_hot_reload_and_forward() -> Result<()> {
    let env = setup().await?;

    // ============================================================
    // 1. 路由 CRUD:新增 / 修改(predicates 切换) / 删除
    // ============================================================
    println!("== [1/6] 路由 CRUD ==");

    // 新增:GET /echo/1 -> 200,route_count 0 -> 1
    {
        let mut route = RouteDefinition::new("echo-route", "lb://echo-svc");
        route.predicates = Predicates {
            path: Some(vec!["/echo/**".into()]),
            ..Default::default()
        };
        route.strip_prefix = Some(1);
        assert!(env.store.upsert_route(route).await?, "路由新增应返回 true");
    }
    wait_route_count(&env, 1, "路由新增后 route_count==1").await?;
    wait_status(
        &env,
        "/echo/1",
        200,
        Duration::from_secs(10),
        "路由新增后 /echo/1 -> 200",
    )
    .await?;
    // 验证增量日志格式:输出「重建维度」与「增量应用」,而非全量统计
    wait_log_contains(
        &env,
        "重建维度[路由树+插件缓存]",
        "路由新增后日志含重建维度",
    )
    .await?;
    wait_log_contains(&env, "增量应用", "路由新增后日志含增量应用").await?;

    // 修改:断言路径改为 /echo2/**,/echo/1 -> 404,/echo2/1 -> 200
    {
        let mut route = RouteDefinition::new("echo-route", "lb://echo-svc");
        route.predicates = Predicates {
            path: Some(vec!["/echo2/**".into()]),
            ..Default::default()
        };
        route.strip_prefix = Some(1);
        assert!(
            !env.store.upsert_route(route).await?,
            "路由修改应返回 false"
        );
    }
    wait_status(
        &env,
        "/echo/1",
        404,
        Duration::from_secs(10),
        "路由修改后 /echo/1 -> 404",
    )
    .await?;
    wait_status(
        &env,
        "/echo2/1",
        200,
        Duration::from_secs(10),
        "路由修改后 /echo2/1 -> 200",
    )
    .await?;

    // 删除:所有路由 404,route_count -> 0
    env.store.delete_route("echo-route").await?;
    wait_route_count(&env, 0, "路由删除后 route_count==0").await?;
    wait_status(
        &env,
        "/echo2/1",
        404,
        Duration::from_secs(10),
        "路由删除后 /echo2/1 -> 404",
    )
    .await?;

    // ============================================================
    // 2. 全局插件 CRUD:Header 插件 add response header
    // ============================================================
    println!("== [2/6] 全局插件 CRUD ==");
    ensure_echo_route(&env).await?;

    // 新增:全局 Header 插件 add X-Test=on
    env.store
        .upsert_global_plugin(PluginDefinition {
            name: "Header".into(),
            args: Some(serde_json::json!({
                "rules": [{ "action": "add", "target": "response", "name": "X-Test", "value": "on" }]
            })),
            order: -100,
        })
        .await?;
    wait_header(
        &env,
        "/echo/1",
        "X-Test",
        "on",
        "全局插件新增后响应含 X-Test: on",
    )
    .await?;

    // 修改:value 改为 off
    env.store
        .upsert_global_plugin(PluginDefinition {
            name: "Header".into(),
            args: Some(serde_json::json!({
                "rules": [{ "action": "add", "target": "response", "name": "X-Test", "value": "off" }]
            })),
            order: -100,
        })
        .await?;
    wait_header(
        &env,
        "/echo/1",
        "X-Test",
        "off",
        "全局插件修改后响应含 X-Test: off",
    )
    .await?;

    // 删除:响应不再含 X-Test
    env.store.delete_global_plugin("Header").await?;
    wait_no_header(&env, "/echo/1", "X-Test", "全局插件删除后响应不含 X-Test").await?;

    // ============================================================
    // 3. 服务配置 CRUD:健康检查 path 切换驱动实例健康/不健康
    // ============================================================
    // 服务配置 protocol/tls 仅作用于 dynamic_route 衍生的兜底路由(本场景关闭),
    // 故选用 health_check 作为可观测字段:echo 对 /sick 直接断开连接,
    // 配 path=/sick -> 实例不健康 -> 转发 503;配 path=/health -> 恢复 -> 转发 200。
    println!("== [3/6] 服务配置 CRUD ==");

    let fast_check = HealthCheckConfig {
        check_type: HealthCheckType::Http,
        path: "/sick".into(),
        interval_secs: 1,
        timeout_ms: 1000,
        consecutive_success: 1,
        consecutive_failure: 1,
        parallel: false,
    };

    // 新增:health_check path=/sick -> 实例被标记不健康 -> 转发 503(无健康实例)
    env.store
        .upsert_service(
            "echo-svc".into(),
            ServiceConfig {
                lb_policy: LbPolicy::RoundRobin,
                protocol: UpstreamProtocol::Http,
                tls: false,
                health_check: Some(fast_check.clone()),
                timeout: None,
                retry: None,
                upstream_tls: None,
            },
        )
        .await?;
    // 健康检查由 5s tick 驱动,给予较长等待窗口
    wait_status(
        &env,
        "/echo/1",
        503,
        Duration::from_secs(25),
        "服务配置新增 health_check=/sick 后转发 -> 503(无健康实例)",
    )
    .await?;

    // 修改:path 改回 /health -> 实例恢复健康 -> 转发 200
    let mut recover = fast_check.clone();
    recover.path = "/health".into();
    env.store
        .upsert_service(
            "echo-svc".into(),
            ServiceConfig {
                lb_policy: LbPolicy::RoundRobin,
                protocol: UpstreamProtocol::Http,
                tls: false,
                health_check: Some(recover),
                timeout: None,
                retry: None,
                upstream_tls: None,
            },
        )
        .await?;
    wait_status(
        &env,
        "/echo/1",
        200,
        Duration::from_secs(25),
        "服务配置修改 health_check=/health 后转发 -> 200",
    )
    .await?;

    // 删除:无 health_check -> 实例恢复默认健康 -> 转发 200
    env.store
        .upsert_service(
            "echo-svc".into(),
            ServiceConfig {
                lb_policy: LbPolicy::RoundRobin,
                protocol: UpstreamProtocol::Http,
                tls: false,
                health_check: None,
                timeout: None,
                retry: None,
                upstream_tls: None,
            },
        )
        .await?;
    wait_status(
        &env,
        "/echo/1",
        200,
        Duration::from_secs(15),
        "服务配置删除 health_check 后转发 -> 200",
    )
    .await?;

    // ============================================================
    // 4. 证书 CRUD:HTTP 模式下验证持久化 + 重建不失败 + 转发维持
    // ============================================================
    // 证书影响 TLS 握手(HTTP 模式不直接经转发链路体现),故「配置生效」断言为:
    // load_config 反映变更 + apply_dynamic 重建成功(rebuild_failures 不增,即
    // TlsCertificateManager 成功加载证书)+ 核心 HTTP 转发链路不受影响。
    println!("== [4/6] 证书 CRUD ==");
    // 应用 crate 位于 apps/galax，仓库根目录在两级父目录处。
    let certs_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("configs")
        .join("certs");
    let cert_file = certs_dir.join("server.crt");
    let key_file = certs_dir.join("server.key");

    let rebuild_before = health_field(&env, "rebuild_failures").await?;
    // 新增:用文件路径形式
    env.store
        .upsert_certificate(CertificateConfig {
            id: "cert-1".into(),
            cert: cert_file.to_string_lossy().to_string(),
            key: key_file.to_string_lossy().to_string().into(),
        })
        .await?;
    wait_for(
        "证书新增后重建不失败 + 持久化",
        Duration::from_secs(10),
        || {
            let env_health = env.health_url.clone();
            async move {
                let r = http_get(&env_health).await?;
                let v: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
                Ok(v["rebuild_failures"].as_i64() == Some(rebuild_before))
            }
        },
    )
    .await?;
    assert!(
        env.store
            .load_config()
            .await?
            .certificates
            .iter()
            .any(|c| c.id == "cert-1")
    );
    wait_status(
        &env,
        "/echo/1",
        200,
        Duration::from_secs(10),
        "证书新增后转发仍 200",
    )
    .await?;

    // 修改:改用 PEM 内容形式(读文件内容),触发 diff 事件,仍为有效证书
    let cert_pem = std::fs::read_to_string(&cert_file)?;
    let key_pem = std::fs::read_to_string(&key_file)?;
    env.store
        .upsert_certificate(CertificateConfig {
            id: "cert-1".into(),
            cert: cert_pem,
            key: key_pem.into(),
        })
        .await?;
    wait_for(
        "证书修改后重建不失败",
        Duration::from_secs(10),
        || {
            let env_health = env.health_url.clone();
            async move {
                let r = http_get(&env_health).await?;
                let v: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
                Ok(v["rebuild_failures"].as_i64() == Some(rebuild_before))
            }
        },
    )
    .await?;
    // 证书 cert 字段应为 PEM 内容(以 -----BEGIN 开头)
    assert!(
        env.store
            .load_config()
            .await?
            .certificates
            .iter()
            .find(|c| c.id == "cert-1")
            .map(|c| c.cert.starts_with("-----BEGIN"))
            .unwrap_or(false)
    );
    wait_status(
        &env,
        "/echo/1",
        200,
        Duration::from_secs(10),
        "证书修改后转发仍 200",
    )
    .await?;

    // 删除
    env.store.delete_certificate("cert-1").await?;
    wait_for(
        "证书删除后重建不失败",
        Duration::from_secs(10),
        || {
            let env_health = env.health_url.clone();
            async move {
                let r = http_get(&env_health).await?;
                let v: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
                Ok(v["rebuild_failures"].as_i64() == Some(rebuild_before))
            }
        },
    )
    .await?;
    assert!(env.store.load_config().await?.certificates.is_empty());
    wait_status(
        &env,
        "/echo/1",
        200,
        Duration::from_secs(10),
        "证书删除后转发仍 200",
    )
    .await?;

    // ============================================================
    // 5. 域名 CRUD:同证书,验证持久化 + 重建不失败 + 转发维持
    // ============================================================
    println!("== [5/6] 域名 CRUD ==");
    let rebuild_before = health_field(&env, "rebuild_failures").await?;

    // 新增:域名 api.test,无证书绑定,https_mode=Off
    env.store
        .upsert_domain(DomainConfig {
            host: "api.test".into(),
            certificate_id: None,
            https_mode: HttpsMode::Off,
            client_auth: None,
        })
        .await?;
    wait_for(
        "域名新增后重建不失败",
        Duration::from_secs(10),
        || {
            let env_health = env.health_url.clone();
            async move {
                let r = http_get(&env_health).await?;
                let v: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
                Ok(v["rebuild_failures"].as_i64() == Some(rebuild_before))
            }
        },
    )
    .await?;
    assert!(
        env.store
            .load_config()
            .await?
            .domains
            .iter()
            .any(|d| d.host == "api.test")
    );
    wait_status(
        &env,
        "/echo/1",
        200,
        Duration::from_secs(10),
        "域名新增后转发仍 200",
    )
    .await?;

    // 修改:https_mode 改为 On
    env.store
        .upsert_domain(DomainConfig {
            host: "api.test".into(),
            certificate_id: None,
            https_mode: HttpsMode::On,
            client_auth: None,
        })
        .await?;
    wait_for(
        "域名修改后重建不失败",
        Duration::from_secs(10),
        || {
            let env_health = env.health_url.clone();
            async move {
                let r = http_get(&env_health).await?;
                let v: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
                Ok(v["rebuild_failures"].as_i64() == Some(rebuild_before))
            }
        },
    )
    .await?;
    assert_eq!(
        env.store
            .load_config()
            .await?
            .domains
            .iter()
            .find(|d| d.host == "api.test")
            .map(|d| d.https_mode)
            .unwrap_or(HttpsMode::Off),
        HttpsMode::On
    );
    wait_status(
        &env,
        "/echo/1",
        200,
        Duration::from_secs(10),
        "域名修改后转发仍 200",
    )
    .await?;

    // 删除
    env.store.delete_domain("api.test").await?;
    wait_for(
        "域名删除后重建不失败",
        Duration::from_secs(10),
        || {
            let env_health = env.health_url.clone();
            async move {
                let r = http_get(&env_health).await?;
                let v: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
                Ok(v["rebuild_failures"].as_i64() == Some(rebuild_before))
            }
        },
    )
    .await?;
    assert!(env.store.load_config().await?.domains.is_empty());
    wait_status(
        &env,
        "/echo/1",
        200,
        Duration::from_secs(10),
        "域名删除后转发仍 200",
    )
    .await?;

    // ============================================================
    // 6. MCP 服务 CRUD:验证持久化 + catch-all 路由展开(route_count 增减)+ 重建不失败
    // ============================================================
    // MCP 转发依赖 MCP 协议握手 + OpenAPI 异步刷新,完整 SSE 转发验证超出本测试核心目标
    // (验证动态配置 CRUD -> 热更新 -> 转发链路重建)。此处以 route_count 随
    // mcp_services 非空展开 catch-all 路由增减,作为「转发链路重构」的可观测证据。
    println!("== [6/6] MCP 服务 CRUD ==");
    // 前置:service echo-svc 必须存在(MCP upstream 引用完整性校验)
    env.store
        .upsert_service(
            "echo-svc".into(),
            ServiceConfig {
                lb_policy: LbPolicy::RoundRobin,
                protocol: UpstreamProtocol::Http,
                tls: false,
                health_check: None,
                timeout: None,
                retry: None,
                upstream_tls: None,
            },
        )
        .await?;
    ensure_echo_route(&env).await?; // 确保基线路由 route_count==1
    let mcp_base_count = health_field(&env, "route_count").await?; // 1
    let rebuild_before = health_field(&env, "rebuild_failures").await?;
    let openapi_path = env.tmp_dir.join("echo-openapi.yaml");

    // 新增:MCP 服务 echo,route_count +1(catch-all 展开)
    let mcp_svc = McpServiceConfig {
        id: "echo".into(),
        enabled: true,
        description: None,
        base_path: None,
        openapi: OpenapiConfig {
            source: OpenapiLocation::Local {
                path: openapi_path.to_string_lossy().to_string(),
            },
            include: vec![],
            exclude: vec![],
        },
        upstream: Some("lb://echo-svc".into()),
        tool_governance: Default::default(),
    };
    env.store.upsert_mcp_service(mcp_svc.clone()).await?;
    wait_for(
        "MCP 新增后 route_count+1 + 重建不失败",
        Duration::from_secs(10),
        || {
            let env_health = env.health_url.clone();
            async move {
                let r = http_get(&env_health).await?;
                let v: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
                Ok(v["route_count"].as_i64() == Some(mcp_base_count + 1)
                    && v["rebuild_failures"].as_i64() == Some(rebuild_before))
            }
        },
    )
    .await?;
    assert!(
        env.store
            .load_config()
            .await?
            .mcp_services
            .iter()
            .any(|s| s.id == "echo")
    );

    // 修改:description 变更,route_count 不变(仍非空),验证持久化 + 重建不失败
    let mut mcp_svc2 = mcp_svc.clone();
    mcp_svc2.description = Some("updated".into());
    env.store.upsert_mcp_service(mcp_svc2).await?;
    // 持久化:load_config 读文件,upsert 已原子落盘,直接断言
    let cfg = env.store.load_config().await?;
    assert!(
        cfg.mcp_services
            .iter()
            .any(|s| s.id == "echo" && s.description.as_deref() == Some("updated"))
    );
    // 网关热更新:rebuild_failures 不增(apply_dynamic 成功重建 state)
    wait_for(
        "MCP 修改后 rebuild_failures 不增",
        Duration::from_secs(10),
        || {
            let env_health = env.health_url.clone();
            async move {
                let r = http_get(&env_health).await?;
                let v: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
                Ok(v["rebuild_failures"].as_i64() == Some(rebuild_before))
            }
        },
    )
    .await?;

    // MCP 数据面回归:tools/call 转发(改写后的请求体必须到达上游)。
    // 回归背景:请求体在 request_filter 阶段被全量读取(JSON-RPC 解析),
    // 若未开启 retry buffering,pingora 转发管道拿不到 body,上游收到
    // Content-Length: N 却 0 字节 body,必现 504(历史 bug)。
    println!("== [6.5/6] MCP tools/call 转发回归 ==");
    {
        // 小 body:Forward 成功,上游回显的 body 经 JSON-RPC envelope 返回
        let mcp_base = env.gateway_base.clone();
        let r = http_post(
            &format!("{}/mcp-servers/echo", mcp_base),
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echoPost","arguments":{"msg":"hi"}}}"#,
        )
        .await?;
        assert_eq!(
            r.status, 200,
            "tools/call 小 body 转发应返回 200,实际: {}\nbody={}",
            r.status, r.body
        );
        assert!(
            r.body.contains("echo-") && r.body.contains("|") && r.body.contains("msg"),
            "JSON-RPC 响应应包含上游回显的改写请求体,实际 body: {}",
            r.body
        );
    }
    {
        // >64KB body:pingora retry buffer(BODY_BUF_LIMIT=64KB)截断,
        // 转发管道无法送达请求体,必须显式 413 而非挂到上游读超时(504)
        let mcp_base = env.gateway_base.clone();
        let big_msg = "x".repeat(70 * 1024);
        let payload = format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"echoPost","arguments":{{"msg":"{}"}}}}}}"#,
            big_msg
        );
        let r = http_post(&format!("{}/mcp-servers/echo", mcp_base), &payload).await?;
        assert_eq!(
            r.status, 413,
            ">64KB tools/call 应返回 413,实际: {}\nbody={}",
            r.status, r.body
        );
        assert!(
            r.body.contains("\"error\""),
            "413 响应应为 JSON-RPC 错误体,实际 body: {}",
            r.body
        );
    }

    // 删除:route_count -1(catch-all 收回)
    env.store.delete_mcp_service("echo").await?;
    wait_for(
        "MCP 删除后 route_count-1 + 重建不失败",
        Duration::from_secs(10),
        || {
            let env_health = env.health_url.clone();
            async move {
                let r = http_get(&env_health).await?;
                let v: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
                Ok(v["route_count"].as_i64() == Some(mcp_base_count)
                    && v["rebuild_failures"].as_i64() == Some(rebuild_before))
            }
        },
    )
    .await?;
    assert!(env.store.load_config().await?.mcp_services.is_empty());

    println!("配置存储热更新与服务转发集成测试全部通过");
    TEST_PASSED.store(true, Ordering::SeqCst);
    Ok(())
}
