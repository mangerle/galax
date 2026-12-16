use super::model::{MediaType, OpenApiSpec, ResponseSpec};
use crate::tools::{ParamLocation, ParamMapping};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

const MAX_REF_DEPTH: usize = 64;
/// 单个顶层 Schema 展开允许访问的最大节点数，防止无环 DAG 指数爆炸（Billion Laughs）。
const MAX_EXPANDED_SCHEMA_NODES: usize = 10_000;

/// 在文档的 `components.schemas` 与 Swagger 2 `definitions` 中只读检索 `$ref` 目标（零克隆）。
pub(super) fn lookup_ref<'a>(spec: &'a OpenApiSpec, ref_path: &str) -> Option<&'a Value> {
    let name = ref_path
        .strip_prefix("#/components/schemas/")
        .or_else(|| ref_path.strip_prefix("#/definitions/"))
        .unwrap_or(ref_path);
    spec.components
        .as_ref()
        .and_then(|c| c.schemas.get(name))
        .or_else(|| spec.definitions.as_ref().and_then(|d| d.get(name)))
}

/// 递归解析 OpenAPI Schema（展开 `$ref`、合并 `allOf`、`properties`/`items`/`oneOf`/`anyOf`），
/// 附带深度与总展开节点双预算防止循环引用与无环 DAG 指数爆炸。
pub(super) fn resolve_schema(
    spec: &OpenApiSpec,
    schema: &Value,
    visited: &mut HashSet<String>,
    depth: usize,
) -> Value {
    let mut remaining_nodes = MAX_EXPANDED_SCHEMA_NODES;
    resolve_schema_inner(spec, schema, visited, depth, &mut remaining_nodes)
}

fn resolve_schema_inner(
    spec: &OpenApiSpec,
    schema: &Value,
    visited: &mut HashSet<String>,
    depth: usize,
    remaining_nodes: &mut usize,
) -> Value {
    if *remaining_nodes == 0 {
        log::warn!(
            "OpenAPI schema 展开节点数超出上限 {}，已截断为 object（防止无环 DAG 指数爆炸）",
            MAX_EXPANDED_SCHEMA_NODES
        );
        return serde_json::json!({ "type": "object" });
    }
    *remaining_nodes -= 1;

    if depth > MAX_REF_DEPTH {
        log::warn!(
            "OpenAPI schema 嵌套深度超过 {} 层(触发于第 {} 层),已截断为 object——\
             合法深规范请拆分 $ref,否则客户端将拿不到深层参数定义",
            MAX_REF_DEPTH,
            depth
        );
        return serde_json::json!({ "type": "object" });
    }
    if let Some(ref_path) = schema.get("$ref").and_then(|v| v.as_str()) {
        if !visited.insert(ref_path.to_string()) {
            log::warn!("OpenAPI schema 检测到循环 $ref 引用 [{ref_path}]，已截断为 object");
            return serde_json::json!({ "type": "object" });
        }
        let mut result = match lookup_ref(spec, ref_path) {
            Some(target) => resolve_schema_inner(spec, target, visited, depth + 1, remaining_nodes),
            None => {
                log::warn!("OpenAPI schema 未找到 $ref 目标 [{ref_path}]，已按空对象回退");
                serde_json::json!({})
            }
        };
        visited.remove(ref_path);
        if let (Some(result_obj), Some(schema_obj)) = (result.as_object_mut(), schema.as_object()) {
            for (k, v) in schema_obj {
                if k != "$ref" {
                    result_obj.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
        }
        return result;
    }

    let mut result = schema.clone();
    let Some(obj) = result.as_object_mut() else {
        return result;
    };

    if let Some(props) = obj.get_mut("properties").and_then(|v| v.as_object_mut()) {
        for prop_schema in props.values_mut() {
            *prop_schema =
                resolve_schema_inner(spec, prop_schema, visited, depth + 1, remaining_nodes);
        }
    }
    if let Some(items) = obj.get_mut("items") {
        *items = resolve_schema_inner(spec, items, visited, depth + 1, remaining_nodes);
    }
    if let Some(all_of) = obj.remove("allOf")
        && let Value::Array(sub_schemas) = all_of
    {
        merge_all_of_schemas(spec, obj, &sub_schemas, visited, depth, remaining_nodes);
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(arr) = obj.get_mut(key).and_then(|v| v.as_array_mut()) {
            for item in arr.iter_mut() {
                *item = resolve_schema_inner(spec, item, visited, depth + 1, remaining_nodes);
            }
        }
    }
    result
}

/// 合并 `allOf` 子 Schema 的属性与必填字段列表（对 `required` 去重保留首次出现顺序）。
fn merge_all_of_schemas(
    spec: &OpenApiSpec,
    obj: &mut Map<String, Value>,
    sub_schemas: &[Value],
    visited: &mut HashSet<String>,
    depth: usize,
    remaining_nodes: &mut usize,
) {
    let mut merged_props = match obj.remove("properties") {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let mut merged_req = Vec::new();
    let mut seen_req = HashSet::new();
    if let Some(Value::Array(existing_req)) = obj.remove("required") {
        for r in existing_req {
            if let Some(s) = r.as_str()
                && seen_req.insert(s.to_string())
            {
                merged_req.push(Value::String(s.to_string()));
            }
        }
    }

    for sub in sub_schemas {
        let resolved_sub = resolve_schema_inner(spec, sub, visited, depth + 1, remaining_nodes);
        if let Some(Value::Object(sub_props)) = resolved_sub.get("properties") {
            for (k, v) in sub_props {
                merged_props.insert(k.clone(), v.clone());
            }
        }
        if let Some(Value::Array(sub_req)) = resolved_sub.get("required") {
            for r in sub_req {
                if let Some(s) = r.as_str()
                    && seen_req.insert(s.to_string())
                {
                    merged_req.push(Value::String(s.to_string()));
                }
            }
        }
    }

    obj.insert("type".to_string(), Value::String("object".to_string()));
    if !merged_props.is_empty() {
        obj.insert("properties".to_string(), Value::Object(merged_props));
    }
    if !merged_req.is_empty() {
        obj.insert("required".to_string(), Value::Array(merged_req));
    }
}

/// 从 OpenAPI 成功响应定义中提取 JSON `outputSchema`（优先 `200`/`201`/`2XX`/`default`）。
pub(super) fn extract_output_schema(
    spec: &OpenApiSpec,
    responses: &BTreeMap<String, ResponseSpec>,
    visited: &mut HashSet<String>,
) -> Option<Map<String, Value>> {
    let selected = ["200", "201", "202", "2XX", "2xx"]
        .iter()
        .find_map(|code| responses.get(*code))
        .or_else(|| {
            responses
                .iter()
                .find(|(k, _)| k.starts_with('2'))
                .map(|(_, v)| v)
        })
        .or_else(|| responses.get("default"))?;

    let raw_schema = selected
        .content
        .as_ref()
        .and_then(pick_json_media_schema)
        .or(selected.schema.as_ref())?;

    match resolve_schema(spec, raw_schema, visited, 0) {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn pick_json_media_schema(content: &HashMap<String, MediaType>) -> Option<&Value> {
    content
        .get("application/json")
        .or_else(|| {
            content
                .iter()
                .find(|(k, _)| k.to_ascii_lowercase().contains("json"))
                .map(|(_, v)| v)
        })
        .and_then(|media| media.schema.as_ref())
}

/// 展开请求体 Schema 并将顶层属性映射为 `ParamLocation::Body` 参数。
pub(super) fn ingest_body_schema(
    spec: &OpenApiSpec,
    schema: &Value,
    visited: &mut HashSet<String>,
    properties: &mut Map<String, Value>,
    required: &mut Vec<String>,
    params_mapping: &mut Vec<ParamMapping>,
) {
    let mut resolved = resolve_schema(spec, schema, visited, 0);
    if let Some(Value::Object(props)) = resolved.get_mut("properties").map(Value::take) {
        let req_fields: HashSet<String> = resolved
            .get("required")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        for (name, mut sub) in props {
            if params_mapping.iter().any(|p| p.name == name) {
                log::warn!(
                    "OpenAPI 请求体字段 [{}] 与已声明的路径/查询/头参数同名，保留原位置参数映射并忽略同名请求体字段",
                    name
                );
                continue;
            }
            let is_required = req_fields.contains(&name);
            let raw_body = matches!(sub.get("x-gateway-raw-body"), Some(Value::Bool(true)));
            if raw_body && let Some(obj) = sub.as_object_mut() {
                obj.remove("x-gateway-raw-body");
            }
            params_mapping.push(ParamMapping {
                name: name.clone(),
                location: ParamLocation::Body,
                required: is_required,
                raw_body,
            });
            properties.insert(name.clone(), sub);
            if is_required {
                required.push(name);
            }
        }
    } else if !resolved.is_null() && !params_mapping.iter().any(|p| p.name == "body") {
        params_mapping.push(ParamMapping {
            name: "body".to_string(),
            location: ParamLocation::Body,
            required: true,
            raw_body: true,
        });
        properties.insert("body".to_string(), resolved);
        required.push("body".to_string());
    }
}
