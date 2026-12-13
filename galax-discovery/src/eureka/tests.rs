use super::client::{EurekaDiscoveryClient, parse_eureka_json};
use crate::ServiceInstance;
use crate::client::DiscoveryClient;
use std::collections::HashMap;
use std::sync::Arc;

#[test]
fn test_parse_eureka_json() {
    let json_data = r#"{
        "applications": {
            "apps_hashcode": "UP_2_DOWN_0_",
            "application": [
                {
                    "name": "USER-SERVICE",
                    "instance": [
                        {
                            "instanceId": "192.168.1.10:user-service:8080",
                            "ipAddr": "192.168.1.10",
                            "port": { "$": 8080, "@enabled": "true" },
                            "status": "UP",
                            "metadata": {
                                "version": "1.0",
                                "env": "gray",
                                "weight": "150"
                            }
                        }
                    ]
                },
                {
                    "name": "ORDER-SERVICE",
                    "instance": [
                        {
                            "instanceId": "192.168.1.11:order-service:9090",
                            "ipAddr": "192.168.1.11",
                            "port": { "$": 9090, "@enabled": "true" },
                            "status": "DOWN",
                            "metadata": {}
                        }
                    ]
                }
            ]
        }
    }"#;

    let (hashcode, map) = parse_eureka_json(json_data).expect("解析 Eureka JSON 应该成功");
    assert_eq!(hashcode.as_deref(), Some("UP_2_DOWN_0_"));
    assert_eq!(map.len(), 1);

    let user_insts = map.get("user-service").expect("应该包含 user-service");
    assert_eq!(user_insts.len(), 1);
    let inst = &user_insts[0];
    assert_eq!(inst.ip, "192.168.1.10");
    assert_eq!(inst.port, 8080);
    assert_eq!(inst.weight, 150);
    assert_eq!(inst.metadata.get("env").map(|s| s.as_str()), Some("gray"));
}

#[test]
fn test_parse_eureka_single_instance_object() {
    let json_data = r#"{
        "applications": {
            "apps_hashcode": "UP_1_DOWN_0_",
            "application": {
                "name": "PAYMENT-SERVICE",
                "instance": {
                    "instanceId": "192.168.1.20:payment-service:7070",
                    "ipAddr": "192.168.1.20",
                    "port": { "$": 7070, "@enabled": "true" },
                    "status": "UP",
                    "metadata": {}
                }
            }
        }
    }"#;

    let (hashcode, map) = parse_eureka_json(json_data).expect("解析单对象形态应该成功");
    assert_eq!(hashcode.as_deref(), Some("UP_1_DOWN_0_"));
    assert_eq!(map.len(), 1);
    assert!(map.contains_key("payment-service"));
}

#[tokio::test]
async fn test_subscribe_immediate_initial_callback() {
    let client = EurekaDiscoveryClient::new(crate::EurekaDiscoveryParams {
        id: "test-eureka".to_string(),
        service_urls: vec!["http://127.0.0.1:8761/eureka".to_string()],
        refresh_interval_secs: 0,
        username: None,
        password: None,
    })
    .await
    .expect("Eureka 客户端应可构建");

    let mut mock_map = HashMap::new();
    let inst = ServiceInstance {
        instance_id: "192.168.1.50#8080#demo-service".to_string(),
        service_name: "demo-service".to_string(),
        ip: "192.168.1.50".to_string(),
        port: 8080,
        metadata: HashMap::new(),
        weight: 100,
        sni_host: None,
    };
    mock_map.insert("demo-service".to_string(), Arc::from([Arc::new(inst)]));
    client.instances_cache.store(Arc::new(mock_map));

    let rx = client.watch_service("demo-service").await.unwrap();
    let insts = rx.borrow().clone();
    assert_eq!(insts.len(), 1);
    assert_eq!(insts[0].ip, "192.168.1.50");
    drop(rx);
    client.unwatch_service("demo-service").await.unwrap();
}

#[test]
fn test_parse_eureka_secure_port_only() {
    let json_data = r#"{
        "applications": {
            "apps_hashcode": "UP_1_DOWN_0_",
            "application": {
                "name": "SECURE-SERVICE",
                "instance": {
                    "instanceId": "192.168.1.30:secure-service:8443",
                    "ipAddr": "192.168.1.30",
                    "port": { "$": 8080, "@enabled": "false" },
                    "securePort": { "$": 8443, "@enabled": "true" },
                    "status": "UP",
                    "metadata": {}
                }
            }
        }
    }"#;

    let (_, map) = parse_eureka_json(json_data).expect("解析 securePort 应该成功");
    assert_eq!(map.len(), 1);
    let insts = map.get("secure-service").expect("应解析出 secure-service");
    assert_eq!(insts.len(), 1);
    assert_eq!(insts[0].port, 8443);
}

#[test]
fn test_parse_eureka_null_enabled_uses_default_port() {
    let json_data = r#"{
        "applications": {
            "apps_hashcode": "UP_1_DOWN_0_",
            "application": {
                "name": "DEFAULT-PORT-SERVICE",
                "instance": {
                    "instanceId": "192.168.1.45:default-port-service:8080",
                    "ipAddr": "192.168.1.45",
                    "port": { "$": 8080, "@enabled": null },
                    "status": "UP",
                    "metadata": {}
                }
            }
        }
    }"#;

    let (_, map) = parse_eureka_json(json_data).expect("空启用状态应保持默认端口语义");
    let insts = map
        .get("default-port-service")
        .expect("应解析出 default-port-service");
    assert_eq!(insts.len(), 1);
    assert_eq!(insts[0].port, 8080);
}

#[test]
fn test_parse_eureka_lenient_metadata() {
    let json_data = r#"{
        "applications": {
            "apps_hashcode": "UP_1_DOWN_0_",
            "application": {
                "name": "MIXED-SERVICE",
                "instance": {
                    "instanceId": "192.168.1.40:mixed-service:7070",
                    "ipAddr": "192.168.1.40",
                    "port": { "$": 7070, "@enabled": "true" },
                    "status": "UP",
                    "metadata": {
                        "version": "1.0",
                        "weight": 150,
                        "canary": true,
                        "nested": { "k": "v" },
                        "list": [1, 2]
                    }
                }
            }
        }
    }"#;

    let (_, map) = parse_eureka_json(json_data).expect("含非字符串 metadata 也应解析成功");
    let insts = map.get("mixed-service").expect("应解析出 mixed-service");
    assert_eq!(insts.len(), 1);
    let metadata = &insts[0].metadata;
    assert_eq!(metadata.get("version").map(|s| s.as_str()), Some("1.0"));
    assert_eq!(metadata.get("weight").map(|s| s.as_str()), Some("150"));
    assert_eq!(metadata.get("canary").map(|s| s.as_str()), Some("true"));
    assert!(
        !metadata.contains_key("nested") && !metadata.contains_key("list"),
        "嵌套对象/数组应被丢弃"
    );
}

#[test]
fn test_parse_eureka_string_port_and_hostname_fallback() {
    let json_data = r#"{
        "applications": {
            "apps_hashcode": "UP_1_DOWN_0_",
            "application": {
                "name": "PY-SERVICE",
                "instance": {
                    "instanceId": "py-host:py-service:8080",
                    "hostName": "py-host.internal",
                    "port": { "$": "8080", "@enabled": "true" },
                    "status": "UP",
                    "metadata": {}
                }
            }
        }
    }"#;

    let (_, map) = parse_eureka_json(json_data).expect("解析字符串端口与 hostName 应成功");
    assert_eq!(map.len(), 1);
    let insts = map.get("py-service").expect("应解析出 py-service");
    assert_eq!(insts.len(), 1);
    assert_eq!(insts[0].ip, "py-host.internal");
    assert_eq!(insts[0].port, 8080);
}
