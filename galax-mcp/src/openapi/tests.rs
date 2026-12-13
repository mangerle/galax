use super::parser::*;
use crate::tools::ParamLocation;
use http::Method;

#[test]
fn truncate_chars_ascii() {
    assert_eq!(truncate_chars("abcdef", 3), "abc");
    assert_eq!(truncate_chars("ab", 3), "ab");
    assert_eq!(truncate_chars("", 3), "");
}

#[test]
fn truncate_chars_multibyte() {
    assert_eq!(truncate_chars("你好世界", 2), "你好");
    assert_eq!(truncate_chars("你好", 2), "你好");
    assert_eq!(truncate_chars("你", 2), "你");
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
            .protocol_tool
            .input_schema
            .get("required")
            .and_then(|v| v.as_array())
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("petId")))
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

#[test]
fn test_deduplicate_suffix_respects_64_char_limit() {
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
    assert_ne!(tools[0].protocol_tool.name, tools[1].protocol_tool.name);
}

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
    let schema = &tools[0].protocol_tool.input_schema;
    assert!(
        schema
            .get("properties")
            .and_then(|v| v.get("body"))
            .and_then(|v| v.get("x-gateway-raw-body"))
            .is_none(),
        "inputSchema 不得包含内部扩展键 x-gateway-raw-body"
    );
    assert!(
        tools[0]
            .route_meta
            .params_mapping
            .iter()
            .any(|p| p.name == "body" && p.raw_body)
    );
}

#[test]
fn parse_openapi_populates_output_schema_and_annotations() {
    let spec = r##"
openapi: "3.0.0"
paths:
  /pets/{id}:
    get:
      operationId: getPet
      summary: 获取宠物详情
      responses:
        '200':
          description: ok
          content:
            application/json:
              schema:
                $ref: "#/components/schemas/Pet"
    delete:
      operationId: deletePet
      summary: 删除宠物
      responses:
        '204':
          description: deleted
components:
  schemas:
    Pet:
      type: object
      properties:
        id:
          type: integer
"##;
    let tools = parse_openapi(spec, &[], &[]).expect("解析应成功");
    assert_eq!(tools.len(), 2);

    let get_tool = &tools[0].protocol_tool;
    assert_eq!(get_tool.title.as_deref(), Some("获取宠物详情"));
    let out = get_tool
        .output_schema
        .as_ref()
        .expect("GET 200 JSON 响应应填充 output_schema");
    assert_eq!(out.get("type").and_then(|v| v.as_str()), Some("object"));
    assert!(out.get("properties").and_then(|v| v.get("id")).is_some());
    let get_ann = get_tool
        .annotations
        .as_ref()
        .expect("应生成 ToolAnnotations");
    assert_eq!(get_ann.read_only_hint, Some(true));
    assert_eq!(get_ann.destructive_hint, Some(false));
    assert_eq!(get_ann.idempotent_hint, Some(true));

    let del_tool = &tools[1].protocol_tool;
    let del_ann = del_tool
        .annotations
        .as_ref()
        .expect("应生成 ToolAnnotations");
    assert_eq!(del_ann.read_only_hint, Some(false));
    assert_eq!(del_ann.destructive_hint, Some(true));
    assert_eq!(del_ann.idempotent_hint, Some(true));
}
