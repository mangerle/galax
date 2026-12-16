use super::model::{OpenApiSpec, Operation, Parameter};
use super::schema::{extract_output_schema, ingest_body_schema, resolve_schema};
use crate::tools::{McpRouteMetaInfo, ParamLocation, ParamMapping};
use anyhow::{Result, anyhow};
use http::Method;
use rmcp::model::{Tool, ToolAnnotations};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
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

fn collect_merged_parameters(
    spec: &OpenApiSpec,
    path_level_params: &[Parameter],
    op_params: Option<&Vec<Parameter>>,
) -> Vec<Parameter> {
    let mut all_params: Vec<Parameter> = Vec::new();
    for p in path_level_params {
        if let Some(resolved) = resolve_parameter(spec, p) {
            all_params.push(resolved);
        }
    }
    if let Some(params) = op_params {
        for p in params {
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
    all_params
}

struct ToolSchemaState {
    properties: Map<String, Value>,
    required: Vec<String>,
    params_mapping: Vec<ParamMapping>,
    visited: HashSet<String>,
}

fn ingest_operation_parameters(
    spec: &OpenApiSpec,
    path: &str,
    all_params: Vec<Parameter>,
    state: &mut ToolSchemaState,
) {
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
                    &mut state.visited,
                    &mut state.properties,
                    &mut state.required,
                    &mut state.params_mapping,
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
        state.params_mapping.push(ParamMapping {
            name: name.clone(),
            location: loc,
            required: is_req,
            raw_body: false,
        });

        let mut param_schema = if let Some(s) = &param.schema {
            resolve_schema(spec, s, &mut state.visited, 0)
        } else {
            serde_json::json!({ "type": "string" })
        };

        if let Some(desc) = param.description
            && let Some(obj) = param_schema.as_object_mut()
        {
            obj.entry("description".to_string())
                .or_insert(Value::String(desc));
        }

        state.properties.insert(name.clone(), param_schema);
        if is_req {
            state.required.push(name);
        }
    }
}

fn assemble_input_schema(
    properties: Map<String, Value>,
    required: Vec<String>,
) -> Map<String, Value> {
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
    full_input_schema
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

    let mut state = ToolSchemaState {
        properties: Map::new(),
        required: Vec::new(),
        params_mapping: Vec::new(),
        visited: HashSet::new(),
    };

    let all_params = collect_merged_parameters(spec, path_level_params, op.parameters.as_ref());
    ingest_operation_parameters(spec, path, all_params, &mut state);

    if let Some(req_body) = &op.request_body
        && let Some(media) = req_body
            .content
            .as_ref()
            .and_then(|c| c.get("application/json").or_else(|| c.get("*/*")))
        && let Some(schema) = &media.schema
    {
        ingest_body_schema(
            spec,
            schema,
            &mut state.visited,
            &mut state.properties,
            &mut state.required,
            &mut state.params_mapping,
        );
    }

    let route_meta = McpRouteMetaInfo {
        tool_name: tool_name.clone(),
        description: description.clone(),
        method: method.clone(),
        uri: path.to_string(),
        params_mapping: state.params_mapping,
        headers: Vec::new(),
    };

    let full_input_schema = assemble_input_schema(state.properties, state.required);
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
    if let Some(output_schema) = extract_output_schema(spec, &op.responses, &mut state.visited) {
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

fn resolve_parameter(spec: &OpenApiSpec, param: &Parameter) -> Option<Parameter> {
    let Some(ref_path) = param.ref_path.as_deref() else {
        return Some(param.clone());
    };
    let name = ref_path
        .strip_prefix("#/components/parameters/")
        .unwrap_or(ref_path);
    let Some(raw) = spec
        .components
        .as_ref()
        .and_then(|c| c.parameters.get(name))
    else {
        log::warn!("OpenAPI 规范中未找到参数 $ref 引用 [{ref_path}]，已跳过");
        return None;
    };
    match serde_json::from_value(raw.clone()) {
        Ok(resolved) => Some(resolved),
        Err(error) => {
            log::warn!("OpenAPI 参数 $ref [{ref_path}] 反序列化失败，已跳过: {error}");
            None
        }
    }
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
