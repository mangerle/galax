use super::model::{MediaType, OpenApiSpec, Operation, Parameter, ResponseSpec};
use crate::tools::{McpRouteMetaInfo, ParamLocation, ParamMapping};
use anyhow::{Result, anyhow};
use http::Method;
use rmcp::model::{Tool, ToolAnnotations};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// 单个 OpenAPI Operation 解析出的双重产物。
#[derive(Debug, Clone)]
pub struct ParsedToolPair {
    /// 暴露给 MCP 客户端与控制台的协议模型。
    pub protocol_tool: rmcp::model::Tool,
    /// 用于网关内部 HTTP 数据面转发的元数据。
    pub route_meta: McpRouteMetaInfo,
}

/// 按最大字符数截断(字符边界安全,不破坏多字节 UTF-8)。
pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// 净化工具名称,遵循 MCP 规范 `^[a-zA-Z0-9_-]{1,64}$`。
pub fn sanitize_tool_name(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let mut prev_underscore = false;

    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
            if c == '_' {
                if !prev_underscore {
                    cleaned.push('_');
                    prev_underscore = true;
                }
            } else {
                cleaned.push(c);
                prev_underscore = false;
            }
        } else if !prev_underscore {
            cleaned.push('_');
            prev_underscore = true;
        }
    }

    let trimmed = cleaned.trim_matches('_');
    let res = if trimmed.is_empty() {
        "tool".to_string()
    } else {
        trimmed.to_string()
    };

    if res.len() > 64 {
        truncate_chars(&res, 64).trim_end_matches('_').to_string()
    } else {
        res
    }
}

/// 解析 OpenAPI 规范内容,生成 MCP 工具双重产物列表。
pub fn parse_openapi(
    content: &str,
    include: &[String],
    exclude: &[String],
) -> Result<Vec<ParsedToolPair>> {
    let spec: OpenApiSpec = serde_json::from_str(content)
        .or_else(|_| yaml_serde::from_str(content))
        .map_err(|e| anyhow!("解析 OpenAPI 规范失败(JSON/YAML 均不可用): {e}"))?;

    if let Some(v) = &spec.openapi {
        if !v.starts_with("3.") {
            log::warn!("OpenAPI 版本非 3.x [version={v}]，部分特性可能不兼容");
        }
    } else if let Some(v) = &spec.swagger {
        log::info!("检测到 Swagger [version={v}] 规范，部分特性可能不兼容");
    }

    let include_set: Option<HashMap<&str, ()>> = if include.is_empty() {
        None
    } else {
        Some(include.iter().map(|s| (s.as_str(), ())).collect())
    };
    let exclude_set: HashMap<&str, ()> = exclude.iter().map(|s| (s.as_str(), ())).collect();

    let mut tools = Vec::new();
    let mut used_names: HashSet<String> = HashSet::new();
    for (path, item) in &spec.paths {
        let path_params: &[Parameter] = item.parameters.as_deref().unwrap_or(&[]);
        for (op, method) in [
            (&item.get, Method::GET),
            (&item.post, Method::POST),
            (&item.put, Method::PUT),
            (&item.delete, Method::DELETE),
            (&item.patch, Method::PATCH),
            (&item.head, Method::HEAD),
            (&item.options, Method::OPTIONS),
            (&item.trace, Method::TRACE),
        ] {
            let Some(op) = op else { continue };
            let raw_tool_name = op
                .operation_id
                .clone()
                .unwrap_or_else(|| generate_tool_name(method.as_str(), path));

            if let Some(include_map) = &include_set {
                if !include_map.contains_key(raw_tool_name.as_str()) {
                    continue;
                }
            } else if exclude_set.contains_key(raw_tool_name.as_str()) {
                continue;
            }

            let base_name = sanitize_tool_name(&raw_tool_name);
            let mut unique_name = base_name.clone();
            let mut seq = 2usize;
            while used_names.contains(&unique_name) {
                let suffix = format!("_{seq}");
                let max_base_len = 64usize.saturating_sub(suffix.len());
                let truncated_base = truncate_chars(&base_name, max_base_len).trim_end_matches('_');
                unique_name = format!("{truncated_base}{suffix}");
                seq += 1;
            }
            used_names.insert(unique_name.clone());

            let pair = build_tool_pair(&spec, path, method.clone(), op, path_params, unique_name);
            tools.push(pair);
        }
    }
    Ok(tools)
}

fn build_tool_pair(
    spec: &OpenApiSpec,
    path: &str,
    method: Method,
    op: &Operation,
    path_level_params: &[Parameter],
    tool_name: String,
) -> ParsedToolPair {
    let description = op
        .description
        .clone()
        .or_else(|| op.summary.clone())
        .unwrap_or_else(|| format!("{} {}", method, path));

    let mut properties = Map::new();
    let mut required = Vec::new();
    let mut params_mapping = Vec::new();
    let mut visited = HashSet::new();

    let mut all_params: Vec<Parameter> = Vec::new();
    for p in path_level_params {
        if let Some(resolved) = resolve_parameter(spec, p) {
            all_params.push(resolved);
        }
    }
    if let Some(op_params) = &op.parameters {
        for p in op_params {
            if let Some(resolved) = resolve_parameter(spec, p) {
                if let Some(pos) = all_params
                    .iter()
                    .position(|x| x.name == resolved.name && x.in_location == resolved.in_location)
                {
                    all_params[pos] = resolved;
                } else {
                    all_params.push(resolved);
                }
            }
        }
    }

    for param in all_params {
        let Some(name) = param.name else {
            log::warn!("OpenAPI 规范中参数缺失 name 字段，已跳过 [path={path}]");
            continue;
        };
        let Some(in_loc_str) = param.in_location.as_deref() else {
            log::warn!("OpenAPI 规范中参数 [{name}] 缺失 in 字段，已跳过 [path={path}]");
            continue;
        };

        if in_loc_str == "body" {
            if let Some(schema) = &param.schema {
                ingest_body_schema(
                    spec,
                    schema,
                    &mut visited,
                    &mut properties,
                    &mut required,
                    &mut params_mapping,
                );
            }
            continue;
        }

        let loc = match in_loc_str {
            "path" => ParamLocation::Path,
            "query" => ParamLocation::Query,
            "header" => ParamLocation::Header,
            _ => continue,
        };

        let is_req = param.required.unwrap_or(loc == ParamLocation::Path);
        params_mapping.push(ParamMapping {
            name: name.clone(),
            location: loc,
            required: is_req,
            raw_body: false,
        });

        let mut param_schema = if let Some(s) = &param.schema {
            resolve_schema(spec, s, &mut visited, 0)
        } else {
            serde_json::json!({ "type": "string" })
        };

        if let Some(desc) = param.description
            && let Some(obj) = param_schema.as_object_mut()
        {
            obj.entry("description".to_string())
                .or_insert(Value::String(desc));
        }

        properties.insert(name.clone(), param_schema);
        if is_req {
            required.push(name);
        }
    }

    if let Some(req_body) = &op.request_body {
        let json_media = req_body
            .content
            .as_ref()
            .and_then(|c| c.get("application/json").or_else(|| c.get("*/*")));
        if let Some(media) = json_media
            && let Some(schema) = &media.schema
        {
            ingest_body_schema(
                spec,
                schema,
                &mut visited,
                &mut properties,
                &mut required,
                &mut params_mapping,
            );
        }
    }

    let route_meta = McpRouteMetaInfo {
        tool_name: tool_name.clone(),
        description: description.clone(),
        method: method.clone(),
        uri: path.to_string(),
        params_mapping,
        headers: Vec::new(),
    };

    let mut full_input_schema = Map::new();
    full_input_schema.insert("type".to_string(), Value::String("object".to_string()));
    if !properties.is_empty() {
        full_input_schema.insert("properties".to_string(), Value::Object(properties));
    }
    if !required.is_empty() {
        full_input_schema.insert(
            "required".to_string(),
            Value::Array(required.into_iter().map(Value::String).collect()),
        );
    }

    let mut protocol_tool = Tool::new(tool_name, description, Arc::new(full_input_schema))
        .with_annotations(build_tool_annotations(&method));
    if let Some(summary) = op
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        protocol_tool = protocol_tool.with_title(summary);
    }
    if let Some(output_schema) = extract_output_schema(spec, &op.responses, &mut visited) {
        protocol_tool = protocol_tool.with_raw_output_schema(Arc::new(output_schema));
    }

    ParsedToolPair {
        protocol_tool,
        route_meta,
    }
}

/// 基于 HTTP 语义推导 MCP `ToolAnnotations`（供客户端区分只读/幂等/破坏性操作）。
fn build_tool_annotations(method: &Method) -> ToolAnnotations {
    let mut ann = ToolAnnotations::new();
    match *method {
        Method::GET | Method::HEAD | Method::OPTIONS => {
            ann.read_only_hint = Some(true);
            ann.destructive_hint = Some(false);
            ann.idempotent_hint = Some(true);
        }
        Method::PUT => {
            ann.read_only_hint = Some(false);
            ann.destructive_hint = Some(false);
            ann.idempotent_hint = Some(true);
        }
        Method::DELETE => {
            ann.read_only_hint = Some(false);
            ann.destructive_hint = Some(true);
            ann.idempotent_hint = Some(true);
        }
        _ => {
            ann.read_only_hint = Some(false);
            ann.destructive_hint = Some(true);
            ann.idempotent_hint = Some(false);
        }
    }
    ann
}

/// 从 OpenAPI 成功响应定义中提取 JSON `outputSchema`（优先 `200`/`201`/`2XX`/`default`）。
fn extract_output_schema(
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

    let resolved = resolve_schema(spec, raw_schema, visited, 0);
    resolved.as_object().cloned()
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

fn ingest_body_schema(
    spec: &OpenApiSpec,
    schema: &Value,
    visited: &mut HashSet<String>,
    properties: &mut Map<String, Value>,
    required: &mut Vec<String>,
    params_mapping: &mut Vec<ParamMapping>,
) {
    let resolved = resolve_schema(spec, schema, visited, 0);
    if let Some(props) = resolved
        .get("properties")
        .and_then(|v| v.as_object())
        .cloned()
    {
        let req_fields: HashSet<String> = resolved
            .get("required")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        for (name, sub) in props {
            if params_mapping.iter().any(|p| p.name == name) {
                continue;
            }
            let is_required = req_fields.contains(&name);
            let raw_body = matches!(sub.get("x-gateway-raw-body"), Some(Value::Bool(true)));
            let mut sub = sub;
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
                required.push(name.clone());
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

fn resolve_parameter(spec: &OpenApiSpec, param: &Parameter) -> Option<Parameter> {
    let Some(ref_path) = param.ref_path.as_deref() else {
        return Some(param.clone());
    };
    let name = ref_path
        .strip_prefix("#/components/parameters/")
        .unwrap_or(ref_path);
    let raw = spec
        .components
        .as_ref()
        .and_then(|c| c.parameters.get(name))?;
    serde_json::from_value(raw.clone()).ok()
}

fn lookup_ref(spec: &OpenApiSpec, ref_path: &str) -> Value {
    let name = ref_path
        .strip_prefix("#/components/schemas/")
        .or_else(|| ref_path.strip_prefix("#/definitions/"))
        .unwrap_or(ref_path);
    spec.components
        .as_ref()
        .and_then(|c| c.schemas.get(name))
        .or_else(|| spec.definitions.as_ref().and_then(|d| d.get(name)))
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}))
}

const MAX_REF_DEPTH: usize = 64;

fn resolve_schema(
    spec: &OpenApiSpec,
    schema: &Value,
    visited: &mut HashSet<String>,
    depth: usize,
) -> Value {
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
        if visited.contains(ref_path) {
            return serde_json::json!({ "type": "object" });
        }
        visited.insert(ref_path.to_string());
        let resolved = lookup_ref(spec, ref_path);
        let mut result = resolve_schema(spec, &resolved, visited, depth + 1);
        visited.remove(ref_path);
        if let (Some(result_obj), Some(schema_obj)) = (result.as_object_mut(), schema.as_object()) {
            for (k, v) in schema_obj {
                if k != "$ref" {
                    result_obj.entry(k.clone()).or_insert(v.clone());
                }
            }
        }
        return result;
    }

    let mut result = schema.clone();
    if let Some(obj) = result.as_object_mut() {
        if let Some(props) = obj.get_mut("properties").and_then(|v| v.as_object_mut()) {
            for (_, prop_schema) in props.iter_mut() {
                *prop_schema = resolve_schema(spec, prop_schema, visited, depth + 1);
            }
        }
        if let Some(items) = obj.get_mut("items") {
            *items = resolve_schema(spec, items, visited, depth + 1);
        }
        if let Some(all_of) = obj.get("allOf").and_then(|v| v.as_array()).cloned() {
            let mut merged_props = obj
                .get("properties")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            let mut merged_req = obj
                .get("required")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            for sub in &all_of {
                let resolved_sub = resolve_schema(spec, sub, visited, depth + 1);
                if let Some(sub_props) = resolved_sub.get("properties").and_then(|v| v.as_object())
                {
                    for (k, v) in sub_props {
                        merged_props.insert(k.clone(), v.clone());
                    }
                }
                if let Some(sub_req) = resolved_sub.get("required").and_then(|v| v.as_array()) {
                    for r in sub_req {
                        if let Some(s) = r.as_str() {
                            merged_req.push(Value::String(s.to_string()));
                        }
                    }
                }
            }
            obj.remove("allOf");
            obj.insert("type".to_string(), Value::String("object".to_string()));
            if !merged_props.is_empty() {
                obj.insert("properties".to_string(), Value::Object(merged_props));
            }
            if !merged_req.is_empty() {
                obj.insert("required".to_string(), Value::Array(merged_req));
            }
        }
        for key in ["oneOf", "anyOf"] {
            if let Some(arr) = obj.get_mut(key).and_then(|v| v.as_array_mut()) {
                for item in arr.iter_mut() {
                    *item = resolve_schema(spec, item, visited, depth + 1);
                }
            }
        }
    }
    result
}

fn generate_tool_name(method: &str, path: &str) -> String {
    let cleaned: String = path
        .chars()
        .map(|c| match c {
            '/' | '{' | '}' | '-' | '.' => '_',
            _ => c,
        })
        .collect();
    let segments: Vec<&str> = cleaned.split('_').filter(|s| !s.is_empty()).collect();
    format!("{}_{}", method.to_lowercase(), segments.join("_"))
}
