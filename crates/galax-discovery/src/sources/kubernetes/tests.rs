use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::fetch::parse_endpointslices_json;
use super::{KubernetesDiscoveryClient, KubernetesDiscoveryParams};
use crate::client::{DiscoveryClient, DiscoveryQuery};

const SAMPLE_ENDPOINT_SLICES: &str = r#"{
  "apiVersion": "discovery.k8s.io/v1",
  "kind": "EndpointSliceList",
  "items": [
    {
      "metadata": {
        "name": "order-svc-abc12",
        "namespace": "prod",
        "labels": {
          "kubernetes.io/service-name": "order-svc"
        }
      },
      "addressType": "IPv4",
      "ports": [
        { "name": "http", "protocol": "TCP", "port": 8080 },
        { "name": "grpc", "protocol": "TCP", "port": 9090 },
        { "name": "dns", "protocol": "UDP", "port": 53 }
      ],
      "endpoints": [
        {
          "addresses": ["10.244.1.10"],
          "conditions": { "ready": true, "serving": true, "terminating": false },
          "nodeName": "node-1",
          "zone": "cn-east-1a",
          "targetRef": { "kind": "Pod", "name": "order-svc-0" }
        },
        {
          "addresses": ["10.244.1.11"],
          "conditions": { "ready": false, "serving": false },
          "nodeName": "node-2"
        },
        {
          "addresses": ["10.244.1.12"],
          "conditions": { "ready": true, "terminating": true }
        }
      ]
    }
  ]
}"#;

#[test]
fn parse_endpointslices_filters_unready_and_registers_ports_and_metadata() {
    let map = parse_endpointslices_json("k8s-test", SAMPLE_ENDPOINT_SLICES, true)
        .expect("解析合法 EndpointSlice 应成功");

    let fq = map
        .get("prod/order-svc")
        .expect("应注册带命名空间的主服务名");
    assert_eq!(fq.len(), 1, "未就绪与正在终止的端点必须被过滤");
    assert_eq!(fq[0].ip, "10.244.1.10");
    assert_eq!(fq[0].port, 8080);
    assert_eq!(
        fq[0].metadata.get("k8s.zone").map(String::as_str),
        Some("cn-east-1a")
    );
    assert_eq!(
        fq[0].metadata.get("k8s.pod").map(String::as_str),
        Some("order-svc-0")
    );

    // 单命名空间模式同时支持短名
    assert_eq!(map.get("order-svc").map(Vec::len), Some(1));
    // 具名端口与数字端口均应注册，UDP 端口被忽略
    assert_eq!(map.get("prod/order-svc:grpc").unwrap()[0].port, 9090);
    assert_eq!(map.get("prod/order-svc:9090").unwrap()[0].port, 9090);
    assert!(!map.contains_key("prod/order-svc:dns"));
}

#[tokio::test]
async fn mock_k8s_api_server_pulls_and_pushes_watch_updates() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定本地 Mock 端口失败");
    let addr = listener.local_addr().unwrap();
    let call_count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&call_count);

    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let n = counter.fetch_add(1, Ordering::Relaxed);
            let mut req_buf = [0u8; 2048];
            let _ = stream.read(&mut req_buf).await;
            let body = if n == 0 {
                SAMPLE_ENDPOINT_SLICES.to_string()
            } else {
                SAMPLE_ENDPOINT_SLICES.replace("10.244.1.10", "10.244.1.20")
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let client = KubernetesDiscoveryClient::new(KubernetesDiscoveryParams {
        id: "k8s-mock".to_string(),
        namespace: Some("prod".to_string()),
        label_selector: Some("app=order".to_string()),
        api_server: Some(format!("http://{addr}")),
        bearer_token: Some("mock-token".to_string()),
        ca_cert_path: None,
        insecure_skip_tls_verify: false,
        refresh_interval_secs: 1,
    })
    .await
    .expect("初始化 K8s 发现客户端应成功");

    let initial = client
        .get_instances("prod/order-svc")
        .await
        .expect("查询初始实例应成功");
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].ip, "10.244.1.10");

    let mut rx = client
        .watch_service("prod/order-svc")
        .await
        .expect("订阅服务变更应成功");

    tokio::time::timeout(Duration::from_secs(3), rx.changed())
        .await
        .expect("应在刷新周期内收到 EndpointSlice 变更推送")
        .expect("watch 通道不应提前关闭");

    let updated = rx.borrow().clone();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].ip, "10.244.1.20");

    client.dispose().await.expect("优雅释放应成功");
    server.abort();
}
