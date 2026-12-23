//! 路由定义与插件序列规范化指纹计算（纯函数无副作用）。
//!
//! # 设计原理（Why）
//! 将规范化结构哈希与路由表编译主干分离：
//! - 浮点参数按 JSON 语义以位模式哈希，谓词中的 `HashMap` 按键排序后哈希，
//!   确保同一配置在任意哈希表迭代顺序下产生稳定一致的 `u64` 指纹；
//! - 增量重建阶段只需 O(1) 比对指纹即可跳过未变更路由，避免逐字段深比较 JSON 与 `HashMap`。

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use galax_model::{
    HeaderMatch, PluginDefinition, Predicates, RetryConfig, RouteDefinition, StaticMountMode,
    TimeoutConfig,
};
use galax_router::Route;

/// 计算规范化插件定义序列的哈希指纹（含名称、顺序与参数内容）。
pub(super) fn plugin_defs_fingerprint(defs: &[&PluginDefinition]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for def in defs {
        def.name.hash(&mut hasher);
        def.order.hash(&mut hasher);
        match def.args.as_ref() {
            None => 0u8.hash(&mut hasher),
            Some(value) => {
                1u8.hash(&mut hasher);
                hash_json_value(value, &mut hasher);
            }
        }
    }
    hasher.finish()
}

/// 计算未编译 [`RouteDefinition`] 的规范化指纹。
pub(super) fn route_definition_fingerprint(def: &RouteDefinition) -> u64 {
    let mut hasher = DefaultHasher::new();
    hash_route_fields(
        &RouteFingerprintFields {
            uri: &def.uri,
            order: def.order,
            predicates: &def.predicates,
            plugins: &def.plugins,
            strip_prefix: def.strip_prefix,
            strip_index: def.strip_index,
            static_mount: def.static_mount,
            timeout: def.timeout.as_ref(),
            retry: def.retry.as_ref(),
            grpc_web: def.grpc_web,
        },
        &mut hasher,
    );
    hasher.finish()
}

/// 计算已编译 [`Route`] 的规范化指纹。
pub(super) fn route_fingerprint_from_route(route: &Route) -> u64 {
    let mut hasher = DefaultHasher::new();
    hash_route_fields(
        &RouteFingerprintFields {
            uri: &route.uri,
            order: route.order,
            predicates: &route.predicates,
            plugins: &route.plugins,
            strip_prefix: route.strip_prefix,
            strip_index: route.strip_index,
            static_mount: route.static_mount,
            timeout: route.timeout.as_ref(),
            retry: route.retry.as_ref(),
            grpc_web: route.grpc_web,
        },
        &mut hasher,
    );
    hasher.finish()
}

/// 路由指纹计算所需字段集合（收敛参数列表，统一来自 `RouteDefinition` 或已编译 `Route`）。
struct RouteFingerprintFields<'a> {
    uri: &'a str,
    order: i32,
    predicates: &'a Predicates,
    plugins: &'a [PluginDefinition],
    strip_prefix: Option<usize>,
    strip_index: Option<usize>,
    static_mount: Option<StaticMountMode>,
    timeout: Option<&'a TimeoutConfig>,
    retry: Option<&'a RetryConfig>,
    grpc_web: bool,
}

/// 对 JSON 参数做结构化哈希，避免序列化临时字符串；对象键在默认 `BTreeMap` 下有序遍历。
fn hash_json_value<H: Hasher>(value: &serde_json::Value, hasher: &mut H) {
    use serde_json::Value;
    match value {
        Value::Null => 0u8.hash(hasher),
        Value::Bool(value) => {
            1u8.hash(hasher);
            value.hash(hasher);
        }
        Value::Number(number) => {
            2u8.hash(hasher);
            if let Some(value) = number.as_i64() {
                0u8.hash(hasher);
                value.hash(hasher);
            } else if let Some(value) = number.as_u64() {
                1u8.hash(hasher);
                value.hash(hasher);
            } else if let Some(value) = number.as_f64() {
                2u8.hash(hasher);
                value.to_bits().hash(hasher);
            } else {
                3u8.hash(hasher);
                number.to_string().hash(hasher);
            }
        }
        Value::String(value) => {
            3u8.hash(hasher);
            value.hash(hasher);
        }
        Value::Array(items) => {
            4u8.hash(hasher);
            items.len().hash(hasher);
            for item in items {
                hash_json_value(item, hasher);
            }
        }
        Value::Object(map) => {
            5u8.hash(hasher);
            map.len().hash(hasher);
            for (key, value) in map {
                key.hash(hasher);
                hash_json_value(value, hasher);
            }
        }
    }
}

/// 计算路由定义规范化指纹的公共字段哈希实现。
fn hash_route_fields<H: Hasher>(fields: &RouteFingerprintFields<'_>, hasher: &mut H) {
    fields.uri.hash(hasher);
    fields.order.hash(hasher);
    hash_predicates(fields.predicates, hasher);
    fields.plugins.len().hash(hasher);
    for def in fields.plugins {
        def.name.hash(hasher);
        def.order.hash(hasher);
        match def.args.as_ref() {
            None => 0u8.hash(hasher),
            Some(value) => {
                1u8.hash(hasher);
                hash_json_value(value, hasher);
            }
        }
    }
    fields.strip_prefix.hash(hasher);
    fields.strip_index.hash(hasher);
    match fields.static_mount {
        None => 0u8.hash(hasher),
        Some(StaticMountMode::Root) => 1u8.hash(hasher),
        Some(StaticMountMode::Alias) => 2u8.hash(hasher),
    }
    match fields.timeout {
        None => 0u8.hash(hasher),
        Some(tc) => {
            1u8.hash(hasher);
            tc.connect.hash(hasher);
            tc.read.hash(hasher);
            tc.write.hash(hasher);
            tc.idle.hash(hasher);
            match tc.tcp_keepalive.as_ref() {
                None => 0u8.hash(hasher),
                Some(keepalive) => {
                    1u8.hash(hasher);
                    keepalive.idle.hash(hasher);
                    keepalive.interval.hash(hasher);
                    keepalive.count.hash(hasher);
                }
            }
        }
    }
    match fields.retry {
        None => 0u8.hash(hasher),
        Some(retry) => {
            1u8.hash(hasher);
            retry.enabled.hash(hasher);
            retry.max_retries.hash(hasher);
            hash_string_list(retry.methods.as_deref(), hasher);
            retry.on_connect.hash(hasher);
            retry.on_timeout.hash(hasher);
            retry.on_status.hash(hasher);
            retry.on_grpc_status.hash(hasher);
            retry.backoff_ms.hash(hasher);
            retry.max_backoff_ms.hash(hasher);
            retry.total_budget_ms.hash(hasher);
        }
    }
    fields.grpc_web.hash(hasher);
}

fn hash_predicates<H: Hasher>(predicates: &Predicates, hasher: &mut H) {
    hash_string_list(predicates.path.as_deref(), hasher);
    hash_string_list(predicates.method.as_deref(), hasher);
    hash_string_list(predicates.host.as_deref(), hasher);
    hash_match_map(predicates.header.as_ref(), hasher);
    hash_match_map(predicates.query.as_ref(), hasher);
    predicates.expr.as_ref().map(|e| e.source()).hash(hasher);
}

fn hash_string_list<H: Hasher>(values: Option<&[String]>, hasher: &mut H) {
    match values {
        None => 0u8.hash(hasher),
        Some(values) => {
            1u8.hash(hasher);
            values.len().hash(hasher);
            for value in values {
                value.hash(hasher);
            }
        }
    }
}

fn hash_match_map<H: Hasher>(map: Option<&HashMap<String, HeaderMatch>>, hasher: &mut H) {
    match map {
        None => 0u8.hash(hasher),
        Some(map) => {
            1u8.hash(hasher);
            let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
            keys.sort_unstable();
            keys.len().hash(hasher);
            for key in keys {
                key.hash(hasher);
                if let Some(matcher) = map.get(key) {
                    match matcher {
                        HeaderMatch::Exact(value) => {
                            1u8.hash(hasher);
                            value.hash(hasher);
                        }
                        HeaderMatch::Prefix(value) => {
                            2u8.hash(hasher);
                            value.hash(hasher);
                        }
                        HeaderMatch::Regex(spec) => {
                            3u8.hash(hasher);
                            spec.pattern().hash(hasher);
                        }
                    }
                }
            }
        }
    }
}
