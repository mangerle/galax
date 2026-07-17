//! OpenAPI 规范解析,将每个 Operation 转换为一个 MCP 工具。
//!
//! 详见设计文档 §8。支持 OpenAPI 3.x 与 Swagger 2.0,JSON 与 YAML 两种格式。
//! 每个 `Operation` 生成一个 [`McpRouteMetaInfo`],工具名为 `operationId`
//! (缺失时由 path+method 生成),`inputSchema` 由 `Parameter` 与 `RequestBody`
//! 的 JSON Schema 合成。

use crate::tools::{McpRouteMetaInfo, ParamLocation, ParamMapping, ToolInputSchema};
use anyhow::{Result, anyhow};
use http::Method;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

/// OpenAPI 规范的解析视图(仅提取生成 MCP 工具所需的字段)。
#[derive(Debug, Deserialize)]
struct OpenApiSpec {
    openapi: Option<String>,
    swagger: Option<String>,
    paths: BTreeMap<String, PathItem>,
    components: Option<Components>,
    /// Swagger 2.0 的 schema 定义(`#/definitions/` 引用目标)。
    #[serde(default)]
    definitions: Option<HashMap<String, Value>>,
}

#[derive(Debug, Deserialize)]
struct Components {
    schemas: HashMap<String, Value>,
}

#[derive(Debug, Deserialize)]
struct PathItem {
    get: Option<Operation>,
    post: Option<Operation>,
    put: Option<Operation>,
    delete: Option<Operation>,
    patch: Option<Operation>,
    head: Option<Operation>,
    options: Option<Operation>,
    trace: Option<Operation>,
    #[serde(default)]
    parameters: Option<Vec<Parameter>>,
}

#[derive(Debug, Deserialize)]
struct Operation {
    #[serde(rename = "operationId")]
    operation_id: Option<String>,
    summary: Option<String>,
    description: Option<String>,
    #[serde(default)]
    parameters: Option<Vec<Parameter>>,
    #[serde(rename = "requestBody")]
    request_body: Option<RequestBody>,
}

#[derive(Debug, Deserialize)]
struct Parameter {
    name: String,
    #[serde(rename = "in")]
    in_location: String,
    required: Option<bool>,
    description: Option<String>,
    schema: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct RequestBody {
    #[serde(default)]
    content: Option<HashMap<String, MediaType>>,
}

#[derive(Debug, Deserialize)]
struct MediaType {
    schema: Option<Value>,
}

/// 解析 OpenAPI 规范内容,生成 MCP 工具元信息列表。
///
/// - 支持 JSON 与 YAML 两种格式(先按 JSON 解析,失败再按 YAML)。
/// - `include` 非空时仅保留指定 operationId;`exclude` 排除指定 operationId;`include` 优先。
/// - operationId 缺失时由 method + path 生成工具名。
pub fn parse_openapi(
    content: &str,
    include: &[String],
    exclude: &[String],
) -> Result<Vec<McpRouteMetaInfo>> {
    let spec: OpenApiSpec = serde_json::from_str(content)
        .or_else(|_| serde_yaml::from_str(content))
        .map_err(|e| anyhow!("解析 OpenAPI 规范失败(JSON/YAML 均不可用): {e}"))?;

    if let Some(v) = &spec.openapi {
        if !v.starts_with("3.") {
            log::warn!("OpenAPI 版本非 3.x: {v},部分特性可能不兼容");
        }
    } else if let Some(v) = &spec.swagger {
        log::info!("检测到 Swagger {v} 规范,部分特性可能不兼容");
    }

    let include_set: Option<HashMap<&str, ()>> = if include.is_empty() {
        None
    } else {
        Some(include.iter().map(|s| (s.as_str(), ())).collect())
    };
    let exclude_set: HashMap<&str, ()> = exclude.iter().map(|s| (s.as_str(), ())).collect();

    let mut tools = Vec::new();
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
            let tool_name = op
                .operation_id
                .clone()
                .unwrap_or_else(|| generate_tool_name(method.as_str(), path));

            // include/exclude 过滤(include 优先)
            if let Some(set) = &include_set {
                if !set.contains_key(tool_name.as_str()) {
                    continue;
                }
            } else if exclude_set.contains_key(tool_name.as_str()) {
                continue;
            }

            tools.push(build_meta_info(
                &spec,
                op,
                path,
                method,
                path_params,
                tool_name,
            ));
        }
    }
    Ok(tools)
}

/// 由单个 Operation 构建工具元信息(含 inputSchema)。
fn build_meta_info(
    spec: &OpenApiSpec,
    op: &Operation,
    path: &str,
    method: Method,
    path_params: &[Parameter],
    tool_name: String,
) -> McpRouteMetaInfo {
    let mut properties: Map<String, Value> = Map::new();
    let mut required: Vec<String> = Vec::new();
    let mut params_mapping: Vec<ParamMapping> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();

    // path 级 + operation 级参数:按 in 位置标注,递归解引用生成 inputSchema property
    for param in path_params.iter().chain(op.parameters.iter().flatten()) {
        let location = match param.in_location.as_str() {
            "path" => ParamLocation::Path,
            "query" => ParamLocation::Query,
            "header" => ParamLocation::Header,
            _ => continue, // cookie 等不支持,跳过
        };
        let is_required = param.required == Some(true) || param.in_location == "path";
        params_mapping.push(ParamMapping {
            name: param.name.clone(),
            location,
            required: is_required,
        });

        let schema_val = param
            .schema
            .clone()
            .unwrap_or_else(|| serde_json::json!({ "type": "string" }));
        let mut resolved = resolve_schema(spec, &schema_val, &mut visited);
        if let Some(desc) = &param.description {
            if let Some(obj) = resolved.as_object_mut() {
                obj.insert("description".to_string(), Value::String(desc.clone()));
            }
        }
        properties.insert(param.name.clone(), resolved);
        if is_required {
            required.push(param.name.clone());
        }
    }

    // requestBody:优先 application/json,其次任意 content type;顶层 properties 标注为 Body 位置
    if let Some(body) = &op.request_body {
        let media = body
            .content
            .as_ref()
            .and_then(|c| c.get("application/json").or_else(|| c.values().next()));
        if let Some(media) = media {
            if let Some(schema) = &media.schema {
                let schema_val = schema.clone();
                let resolved = resolve_schema(spec, &schema_val, &mut visited);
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
                        let is_required = req_fields.contains(&name);
                        params_mapping.push(ParamMapping {
                            name: name.clone(),
                            location: ParamLocation::Body,
                            required: is_required,
                        });
                        properties.insert(name.clone(), sub);
                        if is_required {
                            required.push(name.clone());
                        }
                    }
                }
            }
        }
    }

    let description = match (&op.summary, &op.description) {
        (Some(s), Some(d)) if s != d => format!("{s}\n{d}"),
        (Some(s), _) => s.clone(),
        (_, Some(d)) => d.clone(),
        _ => String::new(),
    };

    McpRouteMetaInfo {
        tool_name,
        description,
        input_schema: ToolInputSchema {
            schema_type: "object".to_string(),
            properties,
            required,
        },
        method,
        uri: path.to_string(),
        params_mapping,
        headers: Vec::new(),
    }
}

/// 按 `$ref` 路径查找原始 Schema Value。
///
/// 支持 OpenAPI 3 的 `#/components/schemas/` 与 Swagger 2.0 的 `#/definitions/`;
/// 找不到时返回空对象(不阻塞工具生成)。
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

/// 递归解引用 `$ref` 并保留嵌套结构,生成自包含的 JSON Schema 片段。
///
/// - `$ref` 经 [`lookup_ref`] 解析后递归(支持 OpenAPI 3 与 Swagger 2.0),并合并 `$ref`
///   旁的字段(OpenAPI 3.1 允许 `$ref` 与 `description` 等共存);
/// - `properties`/`items` 递归处理,保留嵌套对象与数组结构,避免降维为 string;
/// - `allOf` 合并各子 schema 为单一 object(properties/required 合并,OpenAPI 常用 allOf 组合模型);
/// - `oneOf`/`anyOf` 递归解引用但保留数组结构(语义为"择一",不可合并);
/// - 用 `visited` 跟踪当前解引用路径,遇循环引用回退为空 object,防止无限递归。
fn resolve_schema(spec: &OpenApiSpec, schema: &Value, visited: &mut HashSet<String>) -> Value {
    if let Some(ref_path) = schema.get("$ref").and_then(|v| v.as_str()) {
        if visited.contains(ref_path) {
            return serde_json::json!({ "type": "object" });
        }
        visited.insert(ref_path.to_string());
        let resolved = lookup_ref(spec, ref_path);
        let mut result = resolve_schema(spec, &resolved, visited);
        visited.remove(ref_path);
        // 合并 $ref 旁的字段(OpenAPI 3.1 允许 $ref 与 description 等共存)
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
    let Some(obj) = result.as_object_mut() else {
        return result;
    };
    if let Some(props) = schema.get("properties").and_then(|v| v.as_object()) {
        let mut resolved_props = serde_json::Map::new();
        for (k, v) in props {
            resolved_props.insert(k.clone(), resolve_schema(spec, v, visited));
        }
        obj.insert("properties".to_string(), Value::Object(resolved_props));
    }
    if let Some(items) = schema.get("items") {
        obj.insert("items".to_string(), resolve_schema(spec, items, visited));
    }
    // allOf/oneOf/anyOf 递归解引用(OpenAPI 常用 allOf 组合 schema)
    for key in ["allOf", "oneOf", "anyOf"] {
        if let Some(arr) = schema.get(key).and_then(|v| v.as_array()) {
            let resolved_arr: Vec<Value> = arr
                .iter()
                .map(|v| resolve_schema(spec, v, visited))
                .collect();
            obj.insert(key.to_string(), Value::Array(resolved_arr.clone()));

            // 扁平化合并 properties/required 仅对 allOf 生效 (问题 15)
            if key == "allOf" {
                let mut merged_props = serde_json::Map::new();
                let mut merged_required = Vec::new();

                if let Some(p) = obj.get("properties").and_then(|v| v.as_object()) {
                    merged_props.extend(p.clone());
                }
                if let Some(r) = obj.get("required").and_then(|v| v.as_array()) {
                    for item in r {
                        if let Some(s) = item.as_str() {
                            merged_required.push(s.to_string());
                        }
                    }
                }

                for item in &resolved_arr {
                    if let Some(sub_obj) = item.as_object() {
                        if let Some(p) = sub_obj.get("properties").and_then(|v| v.as_object()) {
                            merged_props.extend(p.clone());
                        }
                        if let Some(r) = sub_obj.get("required").and_then(|v| v.as_array()) {
                            for req_val in r {
                                if let Some(s) = req_val.as_str() {
                                    merged_required.push(s.to_string());
                                }
                            }
                        }
                    }
                }

                if !merged_props.is_empty() {
                    obj.insert("properties".to_string(), Value::Object(merged_props));
                }
                if !merged_required.is_empty() {
                    merged_required.sort();
                    merged_required.dedup();
                    obj.insert(
                        "required".to_string(),
                        Value::Array(merged_required.into_iter().map(Value::String).collect()),
                    );
                }
                if obj.get("type").is_none() {
                    obj.insert("type".to_string(), Value::String("object".to_string()));
                }
            }
        }
    }
    result
}

/// operationId 缺失时,由 method + path 生成工具名。
///
/// 规则:将 path 中的 `/`、`{`、`}`、`-`、`.` 替换为 `_`,去首尾与连续下划线,
/// 以 method 为前缀。例如 `GET /pet/{petId}` -> `get_pet_petId`。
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_minimal_openapi() {
        let spec = r#"
openapi: "3.0.0"
paths:
  /pet/{petId}:
    get:
      operationId: getPetById
      summary: 查询宠物
      parameters:
        - name: petId
          in: path
          required: true
          schema:
            type: integer
"#;
        let tools = parse_openapi(spec, &[], &[]).expect("解析应成功");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].tool_name, "getPetById");
        assert_eq!(tools[0].method, Method::GET);
        assert_eq!(tools[0].uri, "/pet/{petId}");
        assert!(
            tools[0]
                .input_schema
                .required
                .contains(&"petId".to_string())
        );
    }

    #[test]
    fn include_filter() {
        let spec = r#"
openapi: "3.0.0"
paths:
  /a:
    get: { operationId: getA }
  /b:
    get: { operationId: getB }
"#;
        let tools = parse_openapi(spec, &["getA".to_string()], &[]).expect("解析应成功");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].tool_name, "getA");
    }

    #[test]
    fn exclude_filter() {
        let spec = r#"
openapi: "3.0.0"
paths:
  /a:
    get: { operationId: getA }
  /b:
    get: { operationId: getB }
"#;
        let tools = parse_openapi(spec, &[], &["getA".to_string()]).expect("解析应成功");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].tool_name, "getB");
    }

    #[test]
    fn generate_name_when_operation_id_missing() {
        let spec = r#"
openapi: "3.0.0"
paths:
  /pet/{petId}:
    get: { summary: 无 operationId }
"#;
        let tools = parse_openapi(spec, &[], &[]).expect("解析应成功");
        assert_eq!(tools[0].tool_name, "get_pet_petId");
    }

    #[test]
    fn invalid_content_returns_error() {
        let result = parse_openapi("not a valid spec", &[], &[]);
        assert!(result.is_err());
    }

    #[test]
    fn allof_merges_member_properties() {
        // allOf 组合两个 schema,应扁平化为单一 object:properties 合并、required 拼接,
        // 不残留 allOf 数组(回归问题 15)
        let spec = r#"
openapi: "3.0.0"
paths:
  /pet:
    post:
      operationId: createPet
      requestBody:
        required: true
        content:
          application/json:
            schema:
              allOf:
                - $ref: '#/components/schemas/Base'
                - $ref: '#/components/schemas/Extra'
components:
  schemas:
    Base:
      type: object
      properties:
        id: { type: integer }
      required: [id]
    Extra:
      type: object
      properties:
        name: { type: string }
      required: [name]
"#;
        let tools = parse_openapi(spec, &[], &[]).expect("解析应成功");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].method, Method::POST);
        // 两个成员的 properties 均合并到 Body 参数
        assert_eq!(tools[0].input_schema.properties.len(), 2);
        assert!(tools[0].input_schema.properties.contains_key("id"));
        assert!(tools[0].input_schema.properties.contains_key("name"));
        // required 去重拼接
        assert!(tools[0].input_schema.required.contains(&"id".to_string()));
        assert!(tools[0].input_schema.required.contains(&"name".to_string()));
    }

    #[test]
    fn head_options_trace_operations_parsed() {
        // 回归问题 16:HEAD/OPTIONS/TRACE 不再被静默忽略
        let spec = r#"
openapi: "3.0.0"
paths:
  /res:
    head: { operationId: headRes }
    options: { operationId: optionsRes }
    trace: { operationId: traceRes }
"#;
        let tools = parse_openapi(spec, &[], &[]).expect("解析应成功");
        let names: Vec<&str> = tools.iter().map(|t| t.tool_name.as_str()).collect();
        assert!(names.contains(&"headRes"));
        assert!(names.contains(&"optionsRes"));
        assert!(names.contains(&"traceRes"));
    }
}
