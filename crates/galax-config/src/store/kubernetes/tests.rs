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
            let rv_inner = Arc::clone(&rv_clone);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (status_line, body) = if first_line.contains("watch=true") {
                    ("HTTP/1.1 404 Not Found", "{}")
                } else if first_line.contains("/gateways") && !first_line.contains("/status") {
                    ("HTTP/1.1 200 OK", SAMPLE_GATEWAYS_V1)
                } else if first_line.contains("/httproutes") && !first_line.contains("/status") {
                    if rv_inner.load(Ordering::Acquire) == 1 {
                        ("HTTP/1.1 200 OK", SAMPLE_HTTPROUTES_V1)
                    } else {
                        ("HTTP/1.1 200 OK", SAMPLE_HTTPROUTES_V2)
                    }
                } else {
                    ("HTTP/1.1 404 Not Found", "{}")
                };
                let resp = format!(
                    "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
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
            ..ObjectMeta::default()
        },
        spec: GatewaySpec {
            gateway_class_name: "galax".to_string(),
            listeners: vec![GatewayListener {
                name: "https".to_string(),
                hostname: Some("api.example.com".to_string()),
                ..GatewayListener::default()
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
            ..HttpBackendRef::default()
        }],
    };

    let httproutes = vec![
        // 1. 域名与 Gateway 无交集，不得绑定
        HttpRouteResource {
            metadata: ObjectMeta {
                name: "mismatch-host".to_string(),
                namespace: "prod".to_string(),
                ..ObjectMeta::default()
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
                ..ObjectMeta::default()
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
                ..ObjectMeta::default()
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

#[test]
fn gateway_api_snapshot_enforces_reference_grant_compiles_tls_grpc_and_status_plan() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use std::collections::HashMap;

    use super::compiler::{CompileOptions, GatewayApiSnapshot, compile_gateway_api_snapshot};
    use super::model::{
        GatewayClassResource, GatewayClassSpec, GatewayListener, GatewayResource, GatewaySpec,
        GatewayTlsConfig, GrpcMethodMatch, GrpcRouteMatch, GrpcRouteResource, GrpcRouteRule,
        GrpcRouteSpec, HttpBackendRef, HttpRouteResource, HttpRouteRule, HttpRouteSpec, ObjectMeta,
        ParentReference, ReferenceGrantFrom, ReferenceGrantResource, ReferenceGrantSpec,
        ReferenceGrantTo, SecretObjectReference, SecretResource, TlsRouteResource, TlsRouteRule,
        TlsRouteSpec,
    };

    let gateway_classes = vec![GatewayClassResource {
        metadata: ObjectMeta {
            name: "galax".to_string(),
            generation: Some(2),
            ..ObjectMeta::default()
        },
        spec: GatewayClassSpec {
            controller_name: "galax.io/gateway-controller".to_string(),
        },
    }];

    let gateways = vec![GatewayResource {
        metadata: ObjectMeta {
            name: "edge-gw".to_string(),
            namespace: "edge".to_string(),
            generation: Some(3),
        },
        spec: GatewaySpec {
            gateway_class_name: "galax".to_string(),
            listeners: vec![GatewayListener {
                name: "https".to_string(),
                hostname: Some("api.example.com".to_string()),
                port: 8443,
                tls: Some(GatewayTlsConfig {
                    certificate_refs: vec![SecretObjectReference {
                        group: None,
                        kind: Some("Secret".to_string()),
                        name: "edge-cert".to_string(),
                        namespace: Some("certs".to_string()),
                    }],
                }),
            }],
        },
    }];

    let mut secret_data = HashMap::new();
    secret_data.insert(
        "tls.crt".to_string(),
        STANDARD.encode("-----BEGIN CERTIFICATE-----\nFAKE\n-----END CERTIFICATE-----\n"),
    );
    secret_data.insert(
        "tls.key".to_string(),
        STANDARD.encode("-----BEGIN PRIVATE KEY-----\nFAKE\n-----END PRIVATE KEY-----\n"),
    );
    let secrets = vec![SecretResource {
        metadata: ObjectMeta {
            name: "edge-cert".to_string(),
            namespace: "certs".to_string(),
            ..ObjectMeta::default()
        },
        data: secret_data,
    }];

    // 仅授权 edge/Gateway -> certs/Secret(edge-cert)，不授权 app/HTTPRoute -> backend/Service
    let reference_grants = vec![ReferenceGrantResource {
        metadata: ObjectMeta {
            name: "allow-cert".to_string(),
            namespace: "certs".to_string(),
            ..ObjectMeta::default()
        },
        spec: ReferenceGrantSpec {
            from: vec![ReferenceGrantFrom {
                group: "gateway.networking.k8s.io".to_string(),
                kind: "Gateway".to_string(),
                namespace: "edge".to_string(),
            }],
            to: vec![ReferenceGrantTo {
                group: "".to_string(),
                kind: "Secret".to_string(),
                name: Some("edge-cert".to_string()),
            }],
        },
    }];

    let httproutes = vec![HttpRouteResource {
        metadata: ObjectMeta {
            name: "cross-ns-denied".to_string(),
            namespace: "app".to_string(),
            generation: Some(1),
        },
        spec: HttpRouteSpec {
            parent_refs: vec![ParentReference {
                name: "edge-gw".to_string(),
                namespace: Some("edge".to_string()),
                section_name: Some("https".to_string()),
            }],
            hostnames: vec!["api.example.com".to_string()],
            rules: vec![HttpRouteRule {
                matches: vec![],
                filters: vec![],
                backend_refs: vec![HttpBackendRef {
                    name: "secret-svc".to_string(),
                    namespace: Some("backend".to_string()),
                    port: Some(8080),
                    weight: Some(1),
                    ..HttpBackendRef::default()
                }],
            }],
        },
    }];

    let grpcroutes = vec![GrpcRouteResource {
        metadata: ObjectMeta {
            name: "orders-grpc".to_string(),
            namespace: "edge".to_string(),
            generation: Some(1),
        },
        spec: GrpcRouteSpec {
            parent_refs: vec![ParentReference {
                name: "edge-gw".to_string(),
                namespace: None,
                section_name: Some("https".to_string()),
            }],
            hostnames: vec!["api.example.com".to_string()],
            rules: vec![GrpcRouteRule {
                matches: vec![GrpcRouteMatch {
                    method: Some(GrpcMethodMatch {
                        service: Some("orders.v1.OrderService".to_string()),
                        method: Some("CreateOrder".to_string()),
                    }),
                    headers: vec![],
                }],
                backend_refs: vec![HttpBackendRef {
                    name: "orders-svc".to_string(),
                    namespace: None,
                    port: Some(50051),
                    weight: Some(1),
                    ..HttpBackendRef::default()
                }],
            }],
        },
    }];

    let tlsroutes = vec![TlsRouteResource {
        metadata: ObjectMeta {
            name: "passthru-tls".to_string(),
            namespace: "edge".to_string(),
            generation: Some(1),
        },
        spec: TlsRouteSpec {
            parent_refs: vec![ParentReference {
                name: "edge-gw".to_string(),
                namespace: None,
                section_name: Some("https".to_string()),
            }],
            hostnames: vec!["api.example.com".to_string()],
            rules: vec![TlsRouteRule {
                backend_refs: vec![HttpBackendRef {
                    name: "tls-backend".to_string(),
                    namespace: None,
                    port: Some(8443),
                    weight: Some(1),
                    ..HttpBackendRef::default()
                }],
            }],
        },
    }];

    let compiled = compile_gateway_api_snapshot(
        &GatewayApiSnapshot {
            gateway_classes: &gateway_classes,
            gateways: &gateways,
            httproutes: &httproutes,
            grpcroutes: &grpcroutes,
            tlsroutes: &tlsroutes,
            reference_grants: &reference_grants,
            secrets: &secrets,
        },
        &CompileOptions {
            gateway_class_name: "galax".to_string(),
            gateway_name: None,
            namespace: None,
            api_server: None,
            bearer_token: None,
            ca_cert_path: None,
            insecure_skip_tls_verify: false,
            auto_register_discovery: false,
        },
    );

    // 1. 经 ReferenceGrant 授权的跨命名空间 Secret TLS 应成功编译为证书与域名绑定
    assert_eq!(compiled.config.certificates.len(), 1);
    assert_eq!(
        compiled.config.certificates[0].id,
        "k8s-secret-certs-edge-cert"
    );
    assert_eq!(compiled.config.domains.len(), 1);
    assert_eq!(compiled.config.domains[0].host, "api.example.com");

    // 2. 未授权跨命名空间 HTTPRoute 被拒绝挂载，GRPCRoute 编译为 1 条 L7 路由，TLSRoute 编译为 1 条原生 L4 透传路由
    assert_eq!(compiled.config.routes.len(), 1);
    assert_eq!(
        compiled.config.routes[0].id,
        "k8s-grpc-edge-orders-grpc-r0-m0"
    );
    assert_eq!(
        compiled.config.routes[0].predicates.path.as_deref(),
        Some(&["/orders.v1.OrderService/CreateOrder".to_string()][..])
    );
    assert_eq!(compiled.config.l4_routes.len(), 1);
    assert_eq!(
        compiled.config.l4_routes[0].id,
        "k8s-tls-edge-passthru-tls-r0"
    );
    assert_eq!(
        compiled.config.l4_routes[0].protocol,
        galax_model::L4Protocol::TlsPassthrough
    );
    assert_eq!(
        compiled.config.l4_routes[0].upstream,
        "lb://edge/tls-backend:8443"
    );

    // 3. StatusPlan 正确记录 GatewayClass/Gateway attachedRoutes=2 以及 HTTPRoute RefNotPermitted
    assert_eq!(compiled.status_plan.gateway_classes.len(), 1);
    assert_eq!(
        compiled.status_plan.gateways[0].listeners[0].attached_routes,
        2
    );
    let http_status = compiled
        .status_plan
        .routes
        .iter()
        .find(|r| r.name == "cross-ns-denied")
        .expect("应产出跨命名空间被拒 HTTPRoute 的 Status");
    assert!(!http_status.parents[0].resolved_refs_ok);
    assert_eq!(
        http_status.parents[0].resolved_refs_reason,
        "RefNotPermitted"
    );
}
