use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use galax_model::{DiscoveryConfig, HeaderMatch};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::startup::{DynamicConfigSpec, PollPolicyConfig};
use crate::store::contracts::StoreError;

const SAMPLE_GATEWAYS_V1: &str = r#"{
  "apiVersion": "gateway.networking.k8s.io/v1",
  "kind": "GatewayList",
  "metadata": { "resourceVersion": "100" },
  "items": [
    {
      "metadata": { "name": "galax-main", "namespace": "prod" },
      "spec": {
        "gatewayClassName": "galax",
        "listeners": [
          { "name": "http", "hostname": "*.example.com" }
        ]
      }
    },
    {
      "metadata": { "name": "other-gw", "namespace": "prod" },
      "spec": {
        "gatewayClassName": "envoy",
        "listeners": []
      }
    }
  ]
}"#;

const SAMPLE_HTTPROUTES_V1: &str = r#"{
  "apiVersion": "gateway.networking.k8s.io/v1",
  "kind": "HTTPRouteList",
  "metadata": { "resourceVersion": "200" },
  "items": [
    {
      "metadata": { "name": "order-api", "namespace": "prod" },
      "spec": {
        "parentRefs": [
          { "name": "galax-main" }
        ],
        "hostnames": ["api.example.com"],
        "rules": [
          {
            "matches": [
              {
                "path": { "type": "PathPrefix", "value": "/v1/orders" },
                "method": "GET",
                "headers": [
                  { "type": "Exact", "name": "X-Tenant", "value": "vip" }
                ],
                "queryParams": [
                  { "type": "Exact", "name": "region", "value": "cn" }
                ]
              }
            ],
            "filters": [
              {
                "type": "RequestHeaderModifier",
                "requestHeaderModifier": {
                  "set": [{ "name": "X-Gateway", "value": "galax" }],
                  "remove": ["X-Debug"]
                }
              },
              {
                "type": "URLRewrite",
                "urlRewrite": {
                  "path": { "type": "ReplacePrefixMatch", "replacePrefixMatch": "/" }
                }
              },
              {
                "type": "RequestMirror",
                "requestMirror": {
                  "backendRef": { "name": "order-shadow", "port": 8088 },
                  "percent": 25
                }
              }
            ],
            "backendRefs": [
              { "name": "order-canary", "port": 8080, "weight": 10 },
              { "name": "order-svc", "port": 8080, "weight": 90 }
            ]
          }
        ]
      }
    },
    {
      "metadata": { "name": "ignored-route", "namespace": "prod" },
      "spec": {
        "parentRefs": [
          { "name": "other-gw" }
        ],
        "rules": [
          {
            "backendRefs": [{ "name": "other-svc", "port": 80 }]
          }
        ]
      }
    }
  ]
}"#;

const SAMPLE_HTTPROUTES_V2: &str = r#"{
  "apiVersion": "gateway.networking.k8s.io/v1",
  "kind": "HTTPRouteList",
  "metadata": { "resourceVersion": "201" },
  "items": [
    {
      "metadata": { "name": "order-api", "namespace": "prod" },
      "spec": {
        "parentRefs": [
          { "name": "galax-main" }
        ],
        "hostnames": ["api.example.com"],
        "rules": [
          {
            "matches": [
              {
                "path": { "type": "Exact", "value": "/v2/orders" }
              }
            ],
            "backendRefs": [
              { "name": "order-v2", "port": 8081, "weight": 100 }
            ]
          }
        ]
      }
    }
  ]
}"#;

#[tokio::test]
async fn k8s_gateway_store_loads_compiles_and_hot_reloads_from_mock_api_server() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定本地 Mock K8s API 端口失败");
    let addr = listener.local_addr().unwrap();
    let route_version = Arc::new(AtomicUsize::new(1));
    let rv_clone = Arc::clone(&route_version);

    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let first_line = req.lines().next().unwrap_or("");
            let body = if first_line.contains("/gateways") {
                SAMPLE_GATEWAYS_V1
            } else if rv_clone.load(Ordering::Acquire) == 1 {
                SAMPLE_HTTPROUTES_V1
            } else {
                SAMPLE_HTTPROUTES_V2
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let spec = DynamicConfigSpec::Kubernetes {
        namespace: Some("prod".to_string()),
        gateway_class_name: "galax".to_string(),
        gateway_name: None,
        api_server: Some(format!("http://{addr}")),
        bearer_token: None,
        ca_cert_path: None,
        insecure_skip_tls_verify: false,
        auto_register_discovery: true,
        poll: PollPolicyConfig {
            interval_ms: 120,
            jitter_ms: 0,
        },
    };
    spec.validate()
        .expect("合法 Kubernetes 配置源规格应通过校验");

    let store = spec
        .build()
        .await
        .expect("构建 K8s Gateway API 配置仓库应成功");
    let snap1 = store.snapshot();
    galax_config_validate_check(&snap1);
    assert_eq!(snap1.routes.len(), 1, "其他 GatewayClass 的路由必须被过滤");
    let r = &snap1.routes[0];
    assert_eq!(r.id, "k8s-prod-order-api-r0-m0");
    assert_eq!(r.uri, "lb://prod/order-svc:8080");
    assert_eq!(
        r.predicates.path.as_deref(),
        Some(&["/v1/orders/**".to_string()][..])
    );
    assert_eq!(
        r.predicates.host.as_deref(),
        Some(&["api.example.com".to_string()][..])
    );
    assert_eq!(
        r.predicates.method.as_deref(),
        Some(&["GET".to_string()][..])
    );
    assert_eq!(
        r.predicates.header.as_ref().and_then(|m| m.get("X-Tenant")),
        Some(&HeaderMatch::Exact("vip".to_string()))
    );
    assert_eq!(
        r.predicates.query.as_ref().and_then(|m| m.get("region")),
        Some(&HeaderMatch::Exact("cn".to_string()))
    );
    assert_eq!(r.strip_prefix, Some(2));
    assert_eq!(r.plugins.len(), 2);
    assert!(r.plugins.iter().any(|p| p.name == "Header"));
    let mirror = r
        .plugins
        .iter()
        .find(|p| p.name == "TrafficMirror")
        .expect("RequestMirror 过滤器应翻译为 TrafficMirror 插件");
    assert_eq!(
        mirror
            .args
            .as_ref()
            .and_then(|v| v.get("target"))
            .and_then(|v| v.as_str()),
        Some("lb://prod/order-shadow:8088")
    );
    assert_eq!(
        mirror
            .args
            .as_ref()
            .and_then(|v| v.get("sample_rate"))
            .and_then(|v| v.as_f64()),
        Some(0.25)
    );

    // 验证自动注入了 Kubernetes EndpointSlice 发现源
    assert_eq!(snap1.discovery_sources.len(), 1);
    assert!(matches!(
        &snap1.discovery_sources[0],
        DiscoveryConfig::Kubernetes { namespace: Some(ns), .. } if ns == "prod"
    ));

    // 只读源调用 modify_all 必须返回明确的 Validation 错误
    let write_err = store
        .modify_all(Box::new(|_| Ok(())))
        .await
        .expect_err("K8s 只读源不应允许 modify_all");
    assert!(matches!(write_err, StoreError::Validation(_)));

    // 触发 Mock K8s API 变更，验证 PollingSource 推送热更新通知
    let mut sub = store.subscribe().await.expect("订阅配置通知应成功");
    route_version.store(2, Ordering::Release);

    let notification = tokio::time::timeout(Duration::from_secs(3), sub.recv())
        .await
        .expect("应在轮询窗口内收到 K8s HTTPRoute 热更新通知")
        .expect("通知通道不应关闭");

    assert_eq!(notification.config.routes.len(), 1);
    assert_eq!(notification.config.routes[0].uri, "lb://prod/order-v2:8081");
    assert_eq!(
        notification.config.routes[0].predicates.path.as_deref(),
        Some(&["/v2/orders".to_string()][..])
    );

    store.shutdown_gracefully().await;
    server.abort();
}

fn galax_config_validate_check(config: &galax_model::DynamicConfig) {
    let mut cloned = config.clone();
    crate::store::validate_dynamic_config(&mut cloned)
        .expect("Gateway API 编译产物必须完全通过 DynamicConfig 语义校验");
}

#[test]
fn gateway_api_compiler_rejects_empty_host_intersection_and_unknown_section() {
    use super::compiler::{CompileOptions, compile_gateway_api_to_config};
    use super::model::{
        GatewayListener, GatewayResource, GatewaySpec, HttpBackendRef, HttpRouteResource,
        HttpRouteRule, HttpRouteSpec, ObjectMeta, ParentReference,
    };

    let gateways = vec![GatewayResource {
        metadata: ObjectMeta {
            name: "main-gw".to_string(),
            namespace: "prod".to_string(),
        },
        spec: GatewaySpec {
            gateway_class_name: "galax".to_string(),
            listeners: vec![GatewayListener {
                name: "https".to_string(),
                hostname: Some("api.example.com".to_string()),
            }],
        },
    }];

    let base_rule = HttpRouteRule {
        matches: vec![],
        filters: vec![],
        backend_refs: vec![HttpBackendRef {
            name: "svc-a".to_string(),
            namespace: None,
            port: Some(8080),
            weight: Some(1),
        }],
    };

    let httproutes = vec![
        // 1. 域名与 Gateway 无交集，不得绑定
        HttpRouteResource {
            metadata: ObjectMeta {
                name: "mismatch-host".to_string(),
                namespace: "prod".to_string(),
            },
            spec: HttpRouteSpec {
                parent_refs: vec![ParentReference {
                    name: "main-gw".to_string(),
                    namespace: None,
                    section_name: Some("https".to_string()),
                }],
                hostnames: vec!["other.corp.local".to_string()],
                rules: vec![base_rule.clone()],
            },
        },
        // 2. sectionName 指向不存在的 listener，不得误判通配放行
        HttpRouteResource {
            metadata: ObjectMeta {
                name: "missing-section".to_string(),
                namespace: "prod".to_string(),
            },
            spec: HttpRouteSpec {
                parent_refs: vec![ParentReference {
                    name: "main-gw".to_string(),
                    namespace: None,
                    section_name: Some("nonexistent".to_string()),
                }],
                hostnames: vec!["api.example.com".to_string()],
                rules: vec![base_rule.clone()],
            },
        },
        // 3. 反向通配：Route 声明 *.example.com，Gateway 声明 api.example.com -> 交集应为 api.example.com
        HttpRouteResource {
            metadata: ObjectMeta {
                name: "reverse-wildcard".to_string(),
                namespace: "prod".to_string(),
            },
            spec: HttpRouteSpec {
                parent_refs: vec![ParentReference {
                    name: "main-gw".to_string(),
                    namespace: None,
                    section_name: Some("https".to_string()),
                }],
                hostnames: vec!["*.example.com".to_string()],
                rules: vec![base_rule],
            },
        },
    ];

    let cfg = compile_gateway_api_to_config(
        &gateways,
        &httproutes,
        &CompileOptions {
            gateway_class_name: "galax".to_string(),
            gateway_name: None,
            namespace: Some("prod".to_string()),
            api_server: None,
            bearer_token: None,
            ca_cert_path: None,
            insecure_skip_tls_verify: false,
            auto_register_discovery: false,
        },
    );
    assert_eq!(cfg.routes.len(), 1, "仅反向通配交集路由应生效");
    assert_eq!(cfg.routes[0].id, "k8s-prod-reverse-wildcard-r0-m0");
    assert_eq!(
        cfg.routes[0].predicates.host.as_deref(),
        Some(&["api.example.com".to_string()][..])
    );
}
