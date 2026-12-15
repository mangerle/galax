use super::*;
use crate::parse_dynamic_config;
use galax_model::{Predicates, RouteDefinition, RuntimeConfig};

/// 纯单元测试(不连网):模拟 modify_all 的序列化路径
/// (闭包修改 → validate → yaml_serde::to_string → parse_dynamic_config),
/// 与 file.rs 的序列化路径对齐,验证序列化产物能被无损还原。
#[test]
fn test_modify_all_serialize_roundtrip() {
    let mut config = DynamicConfig::from_runtime(RuntimeConfig {
        routes: vec![RouteDefinition::new("user-api", "lb://user-service")],
        ..Default::default()
    });
    // 模拟 modify_all 的修改闭包
    config
        .routes
        .push(RouteDefinition::new("order-api", "lb://order-service"));
    config.validate().expect("修改后配置应通过语义校验");

    let content = yaml_serde::to_string(&config).expect("序列化配置内容为 YAML 应成功");
    let restored = parse_dynamic_config(&content).expect("解析回读应成功");
    // DynamicConfig 未实现 PartialEq,用 Debug 全量对比(BTreeMap 按键序迭代,
    // 输出确定):任何字段的序列化/反序列化偏差都会在此暴露
    assert_eq!(
        format!("{restored:?}"),
        format!("{config:?}"),
        "序列化往返必须无损还原"
    );
}

/// 直接构造 DynamicConfig → 序列化 → 解析的纯单元测试(不连网)。
#[test]
fn test_construct_serialize_parse_roundtrip() {
    let config = DynamicConfig::from_runtime(RuntimeConfig {
        routes: vec![RouteDefinition {
            id: "user-api".to_string(),
            uri: "lb://user-service".to_string(),
            order: 0,
            predicates: Predicates {
                path: Some(vec!["/user/**".to_string()]),
                host: Some(vec!["api.example.com".to_string()]),
                ..Default::default()
            },
            plugins: vec![],
            strip_prefix: None,
            strip_index: None,
            timeout: None,
        }],
        ..Default::default()
    });
    let yaml = yaml_serde::to_string(&config).expect("序列化应成功");
    let restored = parse_dynamic_config(&yaml).expect("解析应成功");
    // 同上:DynamicConfig 未实现 PartialEq,用 Debug 全量对比
    assert_eq!(
        format!("{restored:?}"),
        format!("{config:?}"),
        "构造 → 序列化 → 解析 往返必须无损"
    );
}

#[test]
fn test_parse_dynamic_config_valid() {
    let content = r#"
routes:
  - id: user-api
    uri: "lb://user-service"
    predicates:
      path:
        - "/user/**"
global_plugins: []
services: {}
"#;
    let cfg = parse_dynamic_config(content).expect("合法 YAML 应解析成功");
    assert_eq!(cfg.routes.len(), 1);
    assert_eq!(cfg.routes[0].id, "user-api");
}

#[test]
fn test_parse_dynamic_config_rejects_invalid() {
    let content = "routes: \"not-a-list\"\n";
    assert!(
        parse_dynamic_config(content).is_err(),
        "非法 YAML 应解析失败"
    );
}
