//! OpenAPI 规范解析,将每个 Operation 转换为 MCP 工具。
//!
//! 详见设计文档 §8。支持 OpenAPI 3.x 与 Swagger 2.0,JSON 与 YAML 两种格式。
//! 每个 `Operation` 并行生成：
//! 1. [`rmcp::model::Tool`]：暴露给客户端 tools/list 和控制台；
//! 2. [`McpRouteMetaInfo`]：用于网关 tools/call 数据面转发。

use crate::tools::{McpRouteMetaInfo, ParamLocation, ParamMapping, ToolInputSchema};
use anyhow::{Result, anyhow};
use http::Method;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

/// 单个 OpenAPI Operation 解析出的双重产物。
#[derive(Debug, Clone)]
pub struct ParsedToolPair {
    /// 暴露给 MCP 客户端与控制台的协议模型。
    pub protocol_tool: rmcp::model::Tool,
    /// 用于网关内部 HTTP 数据面转发的元数据。
    pub route_meta: McpRouteMetaInfo,
}

/// 按最大字符数截断(字符边界安全,不破坏多字节 UTF-8)。
fn truncate_chars(s: &str, max_chars: usize) -> &str {
    // nth(max_chars) 返回第 (max_chars+1) 个字符的字节起始位置。
    // 若不存在,说明字符数 <= max_chars,返回完整字符串。
    // 旧实现用 take_while(|(idx, _)| idx < max_chars) 把字节索引当字符序号比较,
    // 多字节 UTF-8 下截断点偏前(如 "你好" max_chars=2 时只取到第 1 个字符)。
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
    #[serde(default)]
    schemas: HashMap<String, Value>,
    /// OpenAPI 3 可复用的参数定义(`#/components/parameters/` 引用目标)。
    #[serde(default)]
    parameters: HashMap<String, Value>,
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

#[derive(Debug, Deserialize, Clone)]
struct Parameter {
    /// 宽容解析:OpenAPI 3 允许参数条目为 `{"$ref": "#/components/parameters/X"}` 引用,
    /// 若 name/in 为必填,单个引用条目会使整份规范反序列化失败,整个 MCP 服务
    /// 退化为空工具表。此处放宽为 Option,引用条目在 [`resolve_parameter`] 解引用,
    /// 缺失字段的条目跳过并告警,不阻塞其余工具生成。
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "in", default)]
    in_location: Option<String>,
    #[serde(rename = "$ref")]
    ref_path: Option<String>,
    #[serde(default)]
    required: Option<bool>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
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

/// 解析 OpenAPI 规范内容,生成 MCP 工具双重产物列表。
///
/// - 支持 JSON 与 YAML 两种格式(先按 JSON 解析,失败再按 YAML)。
/// - `include` 非空时仅保留指定 operationId;`exclude` 排除指定 operationId;`include` 优先。
/// - operationId 缺失时由 method + path 生成工具名。
/// - 自动对工具名进行 `^[a-zA-Z0-9_-]{1,64}$` 净化校验。
pub fn parse_openapi(
    content: &str,
    include: &[String],
    exclude: &[String],
) -> Result<Vec<ParsedToolPair>> {
    let spec: OpenApiSpec = serde_json::from_str(content)
        .or_else(|_| serde_yaml::from_str(content))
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

            // include/exclude 过滤(以原始或净化前的名称比对,include 优先)
            if let Some(set) = &include_set {
                if !set.contains_key(raw_tool_name.as_str()) {
                    continue;
                }
            } else if exclude_set.contains_key(raw_tool_name.as_str()) {
                continue;
            }

            let sanitized_name = sanitize_tool_name(&raw_tool_name);
            let mut final_name = sanitized_name.clone();
            let mut counter = 2;
            while used_names.contains(&final_name) {
                // 去重后缀同样受 64 字符上限约束:64 字符基名直接追加 _N 会超限,
                // 严格 MCP 校验器会拒绝 tools/list 载荷。按后缀长度预留基名余量
                // (直接截断到 64 会把后缀截掉、回到原基名,造成死循环)。
                let suffix = format!("_{counter}");
                let base = truncate_chars(&sanitized_name, 64usize.saturating_sub(suffix.len()));
                final_name = format!("{base}{suffix}");
                counter += 1;
            }
            used_names.insert(final_name.clone());

            tools.push(build_tool_pair(
                &spec,
                op,
                path,
                method,
                path_params,
                final_name,
            ));
        }
    }
    Ok(tools)
}

/// 由单个 Operation 构建工具双重产物 (Tool + McpRouteMetaInfo)。
fn build_tool_pair(
    spec: &OpenApiSpec,
    op: &Operation,
    path: &str,
    method: Method,
    path_params: &[Parameter],
    tool_name: String,
) -> ParsedToolPair {
    let mut properties: Map<String, Value> = Map::new();
    let mut required: Vec<String> = Vec::new();
    let mut params_mapping: Vec<ParamMapping> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();

    // path 级 + operation 级参数:按 in 位置标注,递归解引用生成 inputSchema property
    for param in path_params.iter().chain(op.parameters.iter().flatten()) {
        // $ref 参数条目(OpenAPI 3 `#/components/parameters/`)解引用;
        // 解引用失败仅跳过该参数并告警,不阻塞其余工具生成。
        let Some(param) = resolve_parameter(spec, param) else {
            log::warn!(
                "参数 $ref 无法解析,已跳过该参数(不阻塞工具生成): tool={}",
                tool_name
            );
            continue;
        };
        // 缺少 name / in 的畸形条目:跳过并告警(此前直接使整份规范解析失败)
        let Some(param_name) = param.name.as_deref() else {
            log::warn!("参数条目缺少 name 字段,已跳过该参数: tool={}", tool_name);
            continue;
        };
        // Swagger 2.0 的 in: body 参数:整个 schema 即请求体(不包一层 name),
        // 语义等价 OAS3 requestBody。必须在 location 匹配前处理——否则落入
        // _ => continue 被静默丢弃,POST 工具向上游转发空请求体(残缺请求)。
        if param.in_location.as_deref() == Some("body") {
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
        let location = match param.in_location.as_deref() {
            Some("path") => ParamLocation::Path,
            Some("query") => ParamLocation::Query,
            Some("header") => ParamLocation::Header,
            _ => continue, // cookie 等不支持,跳过
        };
        // 防重按 (名, 位置) 判定:PathItem 级与 Operation 级同位置同名参数重复时才跳过;
        // 同名 path 与 query 参数并存是合法 OpenAPI(如 /pet/{status}?status=xxx),
        // 此前按名去重会把后出现的 query 参数静默丢弃,其值无法传递。
        if params_mapping
            .iter()
            .any(|p| p.name == param_name && p.location == location)
        {
            continue;
        }
        let is_required =
            param.required == Some(true) || param.in_location.as_deref() == Some("path");
        params_mapping.push(ParamMapping {
            name: param_name.to_string(),
            location,
            required: is_required,
            raw_body: false,
        });

        let schema_val = param
            .schema
            .clone()
            .unwrap_or_else(|| serde_json::json!({ "type": "string" }));
        let mut resolved = resolve_schema(spec, &schema_val, &mut visited, 0);
        if let Some(desc) = &param.description {
            if let Some(obj) = resolved.as_object_mut() {
                obj.insert("description".to_string(), Value::String(desc.clone()));
            }
        }
        properties.insert(param_name.to_string(), resolved);
        if is_required {
            required.push(param_name.to_string());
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
    }

    let description = match (&op.summary, &op.description) {
        (Some(s), Some(d)) if s != d => format!("{s}\n{d}"),
        (Some(s), _) => s.clone(),
        (_, Some(d)) => d.clone(),
        _ => String::new(),
    };

    let input_schema = ToolInputSchema {
        schema_type: "object".to_string(),
        properties: properties.clone(),
        required: required.clone(),
    };

    let route_meta = McpRouteMetaInfo {
        tool_name: tool_name.clone(),
        description: description.clone(),
        input_schema,
        method,
        uri: path.to_string(),
        params_mapping,
        headers: Vec::new(),
    };

    let mut full_input_schema = Map::new();
    full_input_schema.insert("type".to_string(), Value::String("object".to_string()));
    if !properties.is_empty() {
        full_input_schema.insert("properties".to_string(), Value::Object(properties.clone()));
    }
    if !required.is_empty() {
        full_input_schema.insert(
            "required".to_string(),
            Value::Array(required.iter().cloned().map(Value::String).collect()),
        );
    }

    let protocol_tool = rmcp::model::Tool::new(
        tool_name,
        description,
        std::sync::Arc::new(full_input_schema),
    );

    ParsedToolPair {
        protocol_tool,
        route_meta,
    }
}

/// 把 body schema 装载为 Body 位参数:顶层 `properties` 逐个铺开为独立参数,
/// 非对象类型(数组/标量)整体包装为 raw_body 的 `body` 字段(§3.20)。
///
/// OAS3 `requestBody` 与 Swagger 2.0 `in: body` 参数共用同一装载语义,
/// 保证两种规范的 tools/call 转发行为一致。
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
            // 防重:若参数名已在 Path/Query/Header 参数中出现过,说明参数已归属于 URI/Header,不重复往 Body 位置映射
            if params_mapping.iter().any(|p| p.name == name) {
                continue;
            }
            let is_required = req_fields.contains(&name);
            // x-gateway-raw-body 扩展:该字段值整体作为请求体(不包一层对象)
            let raw_body = matches!(sub.get("x-gateway-raw-body"), Some(Value::Bool(true)));
            // 内部路由元数据扩展键不得泄漏进客户端可见的 inputSchema:
            // 它是网关数据面指令,客户端无需感知(泄漏会让客户端看到非规范字段)。
            let mut sub = sub;
            if raw_body {
                if let Some(obj) = sub.as_object_mut() {
                    obj.remove("x-gateway-raw-body");
                }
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
    } else if !resolved.is_null() {
        // 顶层非 object 类型(如 array 或 标量):统一包装为 "body" 字段 (§3.20),
        // raw_body=true 使该字段值整体作为请求体(数组/原始 JSON 不再包一层)
        if !params_mapping.iter().any(|p| p.name == "body") {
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
}

/// 解引用 `$ref` 参数条目(OpenAPI 3 `#/components/parameters/`)。
///
/// 非引用条目原样克隆返回;引用条目在 components.parameters 中查找并解析;
/// 引用缺失或解析失败返回 `None`(调用方跳过该参数,不阻塞整份规范)。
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

/// $ref 解引用的最大嵌套深度:超过即截断(防深嵌套/恶意规范递归击穿栈)。
/// visited 集合只能防循环引用,无法防数万层非循环深链的栈溢出。
/// 64 层对应约 32 段 $ref 链(每跳 2 层),对合法深规范更宽容,同时仍远低于
/// 默认栈能承载的递归层数;恶意规范的最坏 CPU 受输入大小上限约束。
const MAX_REF_DEPTH: usize = 64;

/// 递归解引用 `$ref` 并保留嵌套结构,生成自包含的 JSON Schema 片段。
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
    if let Some(obj) = result.as_object_mut() {
        if let Some(props) = obj.get_mut("properties").and_then(|v| v.as_object_mut()) {
            for (_, prop_schema) in props.iter_mut() {
                *prop_schema = resolve_schema(spec, prop_schema, visited, depth + 1);
            }
        }
        if let Some(items) = obj.get_mut("items") {
            *items = resolve_schema(spec, items, visited, depth + 1);
        }
        // 先取出对象自身的 properties/required 作为 allOf 合并的基(借用约束:
        // all_of 的 get_mut 持有 obj 的可变借用,基值须在此前克隆)。
        // JSON Schema 中 allOf 与同层字段是「合取」关系,两者都生效;旧实现从空
        // Map 开始并入 allOf 成员,自身 properties(上方已解析)被整体覆盖丢弃,
        // 合法契约字段静默丢失(客户端 schema 不展示,转发请求也被剥掉)。
        let own_props = obj
            .get("properties")
            .and_then(|v| v.as_object())
            .cloned();
        let own_req = obj.get("required").and_then(|v| v.as_array()).cloned();
        if let Some(all_of) = obj.get_mut("allOf").and_then(|v| v.as_array()) {
            let mut merged_props = own_props.unwrap_or_default();
            let mut merged_req = own_req.unwrap_or_default();
            for sub in all_of {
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

/// operationId 缺失时,由 method + path 生成工具名。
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
    fn truncate_chars_ascii() {
        assert_eq!(truncate_chars("abcdef", 3), "abc");
        assert_eq!(truncate_chars("ab", 3), "ab");
        assert_eq!(truncate_chars("", 3), "");
    }

    #[test]
    fn truncate_chars_multibyte() {
        // 多字节 UTF-8 必须按字符数而非字节数截断:
        // "你好世界" = 4 个字符 12 字节,截断到 2 个字符应得 "你好"
        assert_eq!(truncate_chars("你好世界", 2), "你好");
        // 字符数恰好等于 max_chars:返回完整字符串
        assert_eq!(truncate_chars("你好", 2), "你好");
        // 字符数少于 max_chars:返回完整字符串
        assert_eq!(truncate_chars("你", 2), "你");
        // 混合 ASCII 与多字节:按字符数截断
        assert_eq!(truncate_chars("a你b世c", 3), "a你b");
    }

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
        assert_eq!(tools[0].protocol_tool.name, "getPetById");
        assert_eq!(tools[0].route_meta.tool_name, "getPetById");
        assert_eq!(tools[0].route_meta.method, Method::GET);
        assert_eq!(tools[0].route_meta.uri, "/pet/{petId}");
        assert!(
            tools[0]
                .route_meta
                .input_schema
                .required
                .contains(&"petId".to_string())
        );
    }

    #[test]
    fn sanitize_name_test() {
        assert_eq!(sanitize_tool_name("getPetById"), "getPetById");
        assert_eq!(sanitize_tool_name("get.pet.by-id!"), "get_pet_by-id");
        assert_eq!(sanitize_tool_name("get_pet_by_id"), "get_pet_by_id");
    }

    #[test]
    fn parse_with_ref_parameter_succeeds() {
        // 回归:OpenAPI 3 的 $ref 参数条目曾使整份规范反序列化失败,
        // MCP 服务以空工具表静默启动(见 Parameter 宽容解析注释)。
        let spec = r##"
openapi: "3.0.0"
paths:
  /pet/{petId}:
    get:
      operationId: getPetById
      parameters:
        - $ref: "#/components/parameters/PetId"
components:
  parameters:
    PetId:
      name: petId
      in: path
      required: true
      schema:
        type: integer
"##;
        let tools = parse_openapi(spec, &[], &[]).expect("含 $ref 参数的规范应解析成功");
        assert_eq!(tools.len(), 1);
        let meta = &tools[0].route_meta;
        assert_eq!(meta.tool_name, "getPetById");
        assert_eq!(meta.params_mapping.len(), 1);
        assert_eq!(meta.params_mapping[0].name, "petId");
        assert_eq!(meta.params_mapping[0].location, ParamLocation::Path);
        assert!(meta.params_mapping[0].required);
    }

    #[test]
    fn swagger2_in_body_parameter_maps_to_body_location() {
        // 回归:Swagger 2.0 的 in: body 参数曾落入 _ => continue 被静默丢弃,
        // POST 工具向上游转发空请求体(残缺请求)。
        let spec = r##"
swagger: "2.0"
info:
  title: petstore
  version: "1.0"
paths:
  /pet:
    post:
      operationId: addPet
      parameters:
        - name: body
          in: body
          required: true
          schema:
            $ref: "#/definitions/Pet"
definitions:
  Pet:
    type: object
    required:
      - name
    properties:
      name:
        type: string
      status:
        type: string
"##;
        let tools = parse_openapi(spec, &[], &[]).expect("Swagger 2.0 规范应解析成功");
        assert_eq!(tools.len(), 1);
        let meta = &tools[0].route_meta;
        assert_eq!(meta.method, Method::POST);
        let body_params: Vec<_> = meta
            .params_mapping
            .iter()
            .filter(|p| p.location == ParamLocation::Body)
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(body_params, vec!["name", "status"]);
        assert!(
            meta.params_mapping
                .iter()
                .any(|p| p.name == "name" && p.required)
        );
    }

    #[test]
    fn parse_with_unresolvable_ref_parameter_skips_only_that_param() {
        // 引用缺失:跳过该参数并告警,其余工具/参数不受影响
        let spec = r##"
openapi: "3.0.0"
paths:
  /pets:
    get:
      operationId: listPets
      parameters:
        - $ref: "#/components/parameters/Missing"
        - name: limit
          in: query
          schema:
            type: integer
"##;
        let tools = parse_openapi(spec, &[], &[]).expect("不可解析的 $ref 不应使整体解析失败");
        assert_eq!(tools.len(), 1);
        let meta = &tools[0].route_meta;
        assert_eq!(meta.params_mapping.len(), 1);
        assert_eq!(meta.params_mapping[0].name, "limit");
    }

    #[test]
    fn test_deduplicate_tool_names() {
        let spec = r#"
openapi: "3.0.0"
paths:
  /pet1:
    get:
      operationId: get_pet
  /pet2:
    get:
      operationId: get.pet
"#;
        let tools = parse_openapi(spec, &[], &[]).expect("解析应成功");
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].protocol_tool.name, "get_pet");
        assert_eq!(tools[1].protocol_tool.name, "get_pet_2");
    }

    /// 回归:去重后缀不得使工具名超过 64 字符 MCP 上限
    /// (64 字符基名直接追加 _N 会超限,严格校验器拒绝 tools/list 载荷)。
    #[test]
    fn test_deduplicate_suffix_respects_64_char_limit() {
        // 两个净化后同为 64 字符的 operationId(仅大小写差异)
        let base = "a".repeat(64);
        let spec = format!(
            r#"
openapi: "3.0.0"
paths:
  /p1:
    get:
      operationId: "{base}"
  /p2:
    get:
      operationId: "{}"
"#,
            "A".repeat(64)
        );
        let tools = parse_openapi(&spec, &[], &[]).expect("解析应成功");
        assert_eq!(tools.len(), 2);
        for t in &tools {
            let name = t.protocol_tool.name.as_ref();
            assert!(
                name.len() <= 64 && !name.is_empty(),
                "工具名 [{}] 超过 64 字符上限",
                name
            );
        }
        // 两个名字必须不同(去重生效)
        assert_ne!(tools[0].protocol_tool.name, tools[1].protocol_tool.name);
    }

    /// 回归:内部扩展键 x-gateway-raw-body 不得泄漏进客户端可见的 inputSchema。
    #[test]
    fn test_raw_body_extension_not_leaked_into_input_schema() {
        let spec = r#"
openapi: "3.0.0"
paths:
  /tags:
    post:
      operationId: createTags
      requestBody:
        required: true
        content:
          application/json:
            schema:
              type: object
              properties:
                body:
                  type: array
                  items:
                    type: string
                  x-gateway-raw-body: true
      responses:
        '200':
          description: ok
"#;
        let tools = parse_openapi(spec, &[], &[]).expect("解析应成功");
        let schema = &tools[0].route_meta.input_schema;
        assert!(
            schema
                .properties
                .get("body")
                .and_then(|v| v.get("x-gateway-raw-body"))
                .is_none(),
            "inputSchema 不得包含内部扩展键 x-gateway-raw-body"
        );
        // 路由元数据仍保留 raw_body 语义(数据面转发依赖)
        assert!(
            tools[0]
                .route_meta
                .params_mapping
                .iter()
                .any(|p| p.name == "body" && p.raw_body)
        );
    }
}
