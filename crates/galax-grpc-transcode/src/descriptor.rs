//! Protobuf `FileDescriptorSet` 加载器与 `google.api.http` 扩展注解解析器。
//!
//! # 设计原理（Why）
//! - 纯 Rust 解析标准 `google.protobuf.FileDescriptorSet`（`.pb`）与
//!   `google.api.http` 扩展（字段号 `72295728`），运行期完全不依赖 `protoc`；
//! - 同时支持 `additional_bindings` 多路径绑定、自动识别 `is_server_streaming()`，
//!   以及通过 `custom_bindings` 为旧 proto 补充 REST 路由映射。

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use galax_model::{GrpcHttpBindingOverride, GrpcTranscodeServiceConfig, ProtoDescriptorSource};
use prost::Message as _;
use prost_reflect::{DescriptorPool, MethodDescriptor};

use serde::{Deserialize, Serialize};

use crate::error::{TranscodeError, TranscodeResult};

/// Google API 标准 `google.api.http` MethodOptions 扩展字段编号。
const GOOGLE_API_HTTP_EXT_NUMBER: u32 = 72_295_728;
/// Protobuf 描述符文件与 Base64 解码后的硬性体积上限（16 MiB，防大文件或特殊设备 OOM）。
pub const MAX_DESCRIPTOR_BYTES: usize = 16 * 1024 * 1024;
/// `additional_bindings` 最大递归展开深度（防恶意嵌套描述符触发栈溢出）。
const MAX_HTTP_RULE_DEPTH: usize = 8;

/// `google.api.HttpRule` Wire 契约（按官方 `google/api/http.proto` 字段编号精确定义）。
#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct GoogleApiHttpRule {
    #[prost(string, tag = "1")]
    pub selector: String,
    #[prost(string, tag = "2")]
    pub get: String,
    #[prost(string, tag = "3")]
    pub put: String,
    #[prost(string, tag = "4")]
    pub post: String,
    #[prost(string, tag = "5")]
    pub delete: String,
    #[prost(string, tag = "6")]
    pub patch: String,
    #[prost(string, tag = "7")]
    pub body: String,
    #[prost(string, tag = "12")]
    pub response_body: String,
    #[prost(message, repeated, tag = "11")]
    pub additional_bindings: Vec<GoogleApiHttpRule>,
}

/// 描述符预览中单条 HTTP 路由绑定明细。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InspectedHttpBinding {
    pub http_method: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_body: Option<String>,
    /// 绑定来源：`"annotation"`（来自 `google.api.http` 注解）或 `"custom"`（来自配置覆盖）。
    pub source: String,
}

/// 描述符预览中单个 RPC 方法的元信息与已绑定 HTTP 路由列表。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InspectedRpcMethod {
    pub service_name: String,
    pub method_name: String,
    pub full_method: String,
    pub input_type: String,
    pub output_type: String,
    pub is_server_streaming: bool,
    pub is_client_streaming: bool,
    pub bindings: Vec<InspectedHttpBinding>,
}

/// 描述符解析预览结果（供控制面展示服务列表、RPC 方法流式类型与 HTTP 绑定状态）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DescriptorInspection {
    pub services: Vec<String>,
    pub methods: Vec<InspectedRpcMethod>,
}

/// 解析 Protobuf 描述符并返回全部 RPC 方法与当前 HTTP 映射状态（含未绑定方法）。
///
/// # Errors
/// 描述符读取失败、Base64 解码失败或非法 `FileDescriptorSet` 时返回 [`TranscodeError::DescriptorLoad`]。
pub fn inspect_descriptor(
    source: &ProtoDescriptorSource,
    allow_services: &[String],
    custom_bindings: &[GrpcHttpBindingOverride],
) -> TranscodeResult<DescriptorInspection> {
    let raw_bytes = load_descriptor_bytes("inspect", source)?;
    let pool = DescriptorPool::decode(raw_bytes.as_slice()).map_err(|err| {
        TranscodeError::DescriptorLoad {
            source_desc: "inspect".to_string(),
            reason: format!("解码 FileDescriptorSet 失败: {err}"),
        }
    })?;
    let http_rule_map = extract_http_rules_from_raw_fds(&raw_bytes);

    let allow_set: HashSet<&str> = allow_services.iter().map(String::as_str).collect();
    let mut services = Vec::new();
    let mut methods = Vec::new();

    for service in pool.services() {
        let svc_name = service.full_name().to_string();
        if !allow_set.is_empty() && !allow_set.contains(svc_name.as_str()) {
            continue;
        }
        services.push(svc_name.clone());
        for method in service.methods() {
            let full_method = format!("{svc_name}/{}", method.name());
            let mut bindings = Vec::new();
            if let Some(rule) = http_rule_map.get(&full_method) {
                collect_inspected_rule_bindings(rule, &mut bindings, 0);
            }
            for ov in custom_bindings
                .iter()
                .filter(|item| item.full_method == full_method)
            {
                bindings.push(InspectedHttpBinding {
                    http_method: ov.http_method.trim().to_ascii_uppercase(),
                    path: ov.path.trim().to_string(),
                    body: ov.body.clone().filter(|s| !s.trim().is_empty()),
                    response_body: ov.response_body.clone().filter(|s| !s.trim().is_empty()),
                    source: "custom".to_string(),
                });
            }
            methods.push(InspectedRpcMethod {
                service_name: svc_name.clone(),
                method_name: method.name().to_string(),
                full_method,
                input_type: method.input().full_name().to_string(),
                output_type: method.output().full_name().to_string(),
                is_server_streaming: method.is_server_streaming(),
                is_client_streaming: method.is_client_streaming(),
                bindings,
            });
        }
    }

    Ok(DescriptorInspection { services, methods })
}

fn collect_inspected_rule_bindings(
    rule: &GoogleApiHttpRule,
    out: &mut Vec<InspectedHttpBinding>,
    depth: usize,
) {
    if depth > MAX_HTTP_RULE_DEPTH {
        return;
    }
    if let Some((http_method, path_template)) = extract_method_and_path(rule) {
        out.push(InspectedHttpBinding {
            http_method: http_method.to_string(),
            path: path_template.to_string(),
            body: (!rule.body.trim().is_empty()).then(|| rule.body.trim().to_string()),
            response_body: (!rule.response_body.trim().is_empty())
                .then(|| rule.response_body.trim().to_string()),
            source: "annotation".to_string(),
        });
    }
    for extra in &rule.additional_bindings {
        collect_inspected_rule_bindings(extra, out, depth + 1);
    }
}

/// 单个解析后的 HTTP → gRPC 路由绑定描述符。
#[derive(Debug, Clone)]
pub struct ResolvedHttpBinding {
    pub service_id: String,
    pub upstream: String,
    pub http_method: String,
    pub path_template: String,
    pub body_mapping: Option<String>,
    pub response_body: Option<String>,
    pub grpc_path: String,
    pub full_method: String,
    pub is_server_streaming: bool,
    pub is_client_streaming: bool,
    pub max_request_body_bytes: usize,
    pub max_response_frame_bytes: usize,
    pub method_desc: MethodDescriptor,
}

/// 从配置加载 `DescriptorPool` 并提取全部有效 HTTP 绑定。
pub(crate) fn load_service_bindings(
    cfg: &GrpcTranscodeServiceConfig,
) -> TranscodeResult<Vec<ResolvedHttpBinding>> {
    let raw_bytes = load_descriptor_bytes(&cfg.id, &cfg.descriptor)?;
    let pool = DescriptorPool::decode(raw_bytes.as_slice()).map_err(|err| {
        TranscodeError::DescriptorLoad {
            source_desc: cfg.id.clone(),
            reason: format!("解码 FileDescriptorSet 失败: {err}"),
        }
    })?;

    // 直接基于原始字节遍历提取未知扩展字段 72295728（google.api.http），避免二次解码 FileDescriptorSet。
    let http_rule_map = extract_http_rules_from_raw_fds(&raw_bytes);

    let allow_services: HashSet<&str> = cfg.services.iter().map(String::as_str).collect();
    let mut bindings = Vec::new();

    for service in pool.services() {
        let svc_name = service.full_name();
        if !allow_services.is_empty() && !allow_services.contains(svc_name) {
            continue;
        }
        for method in service.methods() {
            let full_method = format!("{svc_name}/{}", method.name());
            if let Some(rule) = http_rule_map.get(&full_method) {
                collect_rule_bindings(cfg, &method, &full_method, rule, &mut bindings, 0)?;
            }
        }
    }

    // 合并手工声明的 custom_bindings 覆盖/补充规则
    for ov in &cfg.custom_bindings {
        let binding = build_override_binding(cfg, &pool, ov)?;
        bindings.push(binding);
    }

    Ok(bindings)
}

fn load_descriptor_bytes(
    service_id: &str,
    source: &ProtoDescriptorSource,
) -> TranscodeResult<Vec<u8>> {
    match source {
        ProtoDescriptorSource::File { path } => {
            let source_desc = format!("{service_id} ({path})");
            let file = File::open(path).map_err(|err| TranscodeError::DescriptorLoad {
                source_desc: source_desc.clone(),
                reason: err.to_string(),
            })?;
            let mut buf = Vec::new();
            file.take((MAX_DESCRIPTOR_BYTES as u64).saturating_add(1))
                .read_to_end(&mut buf)
                .map_err(|err| TranscodeError::DescriptorLoad {
                    source_desc: source_desc.clone(),
                    reason: err.to_string(),
                })?;
            if buf.len() > MAX_DESCRIPTOR_BYTES {
                return Err(TranscodeError::DescriptorLoad {
                    source_desc,
                    reason: format!("描述符文件大小超过安全上限 ({MAX_DESCRIPTOR_BYTES} 字节)"),
                });
            }
            Ok(buf)
        }
        ProtoDescriptorSource::InlineBase64 { content } => {
            let trimmed = content.trim();
            // Base64 编码后长度约为原文 4/3，解码前先拦截超大输入防 OOM。
            let max_encoded = (MAX_DESCRIPTOR_BYTES / 3)
                .saturating_mul(4)
                .saturating_add(8);
            if trimmed.len() > max_encoded {
                return Err(TranscodeError::DescriptorLoad {
                    source_desc: format!("{service_id} (inline_base64)"),
                    reason: format!("内联描述符大小超过安全上限 ({MAX_DESCRIPTOR_BYTES} 字节)"),
                });
            }
            let decoded =
                STANDARD
                    .decode(trimmed)
                    .map_err(|err| TranscodeError::DescriptorLoad {
                        source_desc: format!("{service_id} (inline_base64)"),
                        reason: format!("Base64 解码失败: {err}"),
                    })?;
            if decoded.len() > MAX_DESCRIPTOR_BYTES {
                return Err(TranscodeError::DescriptorLoad {
                    source_desc: format!("{service_id} (inline_base64)"),
                    reason: format!(
                        "解码后描述符大小超过安全上限 ({} > {MAX_DESCRIPTOR_BYTES} 字节)",
                        decoded.len()
                    ),
                });
            }
            Ok(decoded)
        }
    }
}

fn build_override_binding(
    cfg: &GrpcTranscodeServiceConfig,
    pool: &DescriptorPool,
    ov: &GrpcHttpBindingOverride,
) -> TranscodeResult<ResolvedHttpBinding> {
    let Some((svc_name, method_name)) = ov.full_method.split_once('/') else {
        return Err(TranscodeError::InvalidBinding {
            service_id: cfg.id.clone(),
            reason: format!(
                "full_method [{}] 格式非法，期望 package.Service/Method",
                ov.full_method
            ),
        });
    };
    let svc = pool
        .get_service_by_name(svc_name)
        .ok_or_else(|| TranscodeError::InvalidBinding {
            service_id: cfg.id.clone(),
            reason: format!("描述符中未找到 gRPC 服务 [{svc_name}]"),
        })?;
    let method = svc
        .methods()
        .find(|m| m.name() == method_name)
        .ok_or_else(|| TranscodeError::InvalidBinding {
            service_id: cfg.id.clone(),
            reason: format!("服务 [{svc_name}] 中未找到 RPC 方法 [{method_name}]"),
        })?;

    Ok(ResolvedHttpBinding {
        service_id: cfg.id.clone(),
        upstream: cfg.upstream.clone(),
        http_method: ov.http_method.trim().to_ascii_uppercase(),
        path_template: ov.path.trim().to_string(),
        body_mapping: ov.body.clone().filter(|s| !s.trim().is_empty()),
        response_body: ov.response_body.clone().filter(|s| !s.trim().is_empty()),
        grpc_path: format!("/{svc_name}/{method_name}"),
        full_method: ov.full_method.clone(),
        is_server_streaming: method.is_server_streaming(),
        is_client_streaming: method.is_client_streaming(),
        max_request_body_bytes: cfg.max_request_body_bytes,
        max_response_frame_bytes: cfg.max_response_frame_bytes,
        method_desc: method,
    })
}

fn collect_rule_bindings(
    cfg: &GrpcTranscodeServiceConfig,
    method: &MethodDescriptor,
    full_method: &str,
    rule: &GoogleApiHttpRule,
    out: &mut Vec<ResolvedHttpBinding>,
    depth: usize,
) -> TranscodeResult<()> {
    if depth > MAX_HTTP_RULE_DEPTH {
        return Err(TranscodeError::InvalidBinding {
            service_id: cfg.id.clone(),
            reason: format!(
                "方法 [{full_method}] 的 additional_bindings 嵌套深度超过上限 ({MAX_HTTP_RULE_DEPTH})"
            ),
        });
    }
    if let Some((http_method, path_template)) = extract_method_and_path(rule) {
        out.push(ResolvedHttpBinding {
            service_id: cfg.id.clone(),
            upstream: cfg.upstream.clone(),
            http_method: http_method.to_string(),
            path_template: path_template.to_string(),
            body_mapping: (!rule.body.trim().is_empty()).then(|| rule.body.trim().to_string()),
            response_body: (!rule.response_body.trim().is_empty())
                .then(|| rule.response_body.trim().to_string()),
            grpc_path: format!("/{full_method}"),
            full_method: full_method.to_string(),
            is_server_streaming: method.is_server_streaming(),
            is_client_streaming: method.is_client_streaming(),
            max_request_body_bytes: cfg.max_request_body_bytes,
            max_response_frame_bytes: cfg.max_response_frame_bytes,
            method_desc: method.clone(),
        });
    }
    for extra in &rule.additional_bindings {
        collect_rule_bindings(cfg, method, full_method, extra, out, depth + 1)?;
    }
    Ok(())
}

fn extract_method_and_path(rule: &GoogleApiHttpRule) -> Option<(&'static str, &str)> {
    if !rule.get.is_empty() {
        Some(("GET", &rule.get))
    } else if !rule.post.is_empty() {
        Some(("POST", &rule.post))
    } else if !rule.put.is_empty() {
        Some(("PUT", &rule.put))
    } else if !rule.delete.is_empty() {
        Some(("DELETE", &rule.delete))
    } else if !rule.patch.is_empty() {
        Some(("PATCH", &rule.patch))
    } else {
        None
    }
}

/// 从原始 `FileDescriptorSet` 二进制流中提取每个 MethodOptions 的 `google.api.http` (72295728) 扩展。
///
/// `prost_types::MethodOptions` 在解码时会丢弃未知扩展字段，因此此处直接基于 Protobuf Wire Format
/// 做零分配迭代遍历，精准提取 `FileDescriptorSet.file[1] -> service[6] -> method[2] -> options[4] -> ext[72295728]`。
fn extract_http_rules_from_raw_fds(raw_fds_bytes: &[u8]) -> HashMap<String, GoogleApiHttpRule> {
    let mut map = HashMap::new();
    for (tag, field) in LengthDelimitedIter::new(raw_fds_bytes) {
        if tag != 1 {
            continue;
        }
        // FileDescriptorProto: package = 2 (string), service = 6 (message)
        let mut package = "";
        let mut services = Vec::new();
        for (ftag, fbytes) in LengthDelimitedIter::new(field) {
            if ftag == 2 {
                if let Ok(s) = std::str::from_utf8(fbytes) {
                    package = s;
                }
            } else if ftag == 6 {
                services.push(fbytes);
            }
        }
        for svc_bytes in services {
            let mut svc_name = "";
            let mut methods = Vec::new();
            for (stag, sbytes) in LengthDelimitedIter::new(svc_bytes) {
                if stag == 1 {
                    if let Ok(s) = std::str::from_utf8(sbytes) {
                        svc_name = s;
                    }
                } else if stag == 2 {
                    methods.push(sbytes);
                }
            }
            let full_svc = if package.is_empty() {
                svc_name.to_string()
            } else {
                format!("{package}.{svc_name}")
            };
            for m_bytes in methods {
                let mut method_name = "";
                let mut opts_slice: Option<&[u8]> = None;
                for (mtag, mb) in LengthDelimitedIter::new(m_bytes) {
                    if mtag == 1 {
                        if let Ok(s) = std::str::from_utf8(mb) {
                            method_name = s;
                        }
                    } else if mtag == 4 {
                        opts_slice = Some(mb);
                    }
                }
                if let Some(opts) = opts_slice {
                    for (otag, ob) in LengthDelimitedIter::new(opts) {
                        if otag == GOOGLE_API_HTTP_EXT_NUMBER
                            && let Ok(rule) = GoogleApiHttpRule::decode(ob)
                        {
                            map.insert(format!("{full_svc}/{method_name}"), rule);
                        }
                    }
                }
            }
        }
    }
    map
}

/// 零分配遍历 Protobuf 消息字节中的 Length-Delimited (wire type = 2) 字段，安全跳过其他类型字段。
struct LengthDelimitedIter<'a> {
    buf: &'a [u8],
}

impl<'a> LengthDelimitedIter<'a> {
    #[inline]
    fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }
}

impl<'a> Iterator for LengthDelimitedIter<'a> {
    type Item = (u32, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        while !self.buf.is_empty() {
            let (key, rest) = read_varint(self.buf)?;
            self.buf = rest;
            let field_num = (key >> 3) as u32;
            let wire_type = (key & 0x7) as u8;
            match wire_type {
                0 => {
                    let (_, r) = read_varint(self.buf)?;
                    self.buf = r;
                }
                1 => {
                    if self.buf.len() < 8 {
                        self.buf = &[];
                        return None;
                    }
                    self.buf = &self.buf[8..];
                }
                2 => {
                    let (len, r) = read_varint(self.buf)?;
                    let len = usize::try_from(len).ok()?;
                    if r.len() < len {
                        self.buf = &[];
                        return None;
                    }
                    self.buf = &r[len..];
                    return Some((field_num, &r[..len]));
                }
                5 => {
                    if self.buf.len() < 4 {
                        self.buf = &[];
                        return None;
                    }
                    self.buf = &self.buf[4..];
                }
                _ => {
                    self.buf = &[];
                    return None;
                }
            }
        }
        None
    }
}

fn read_varint(buf: &[u8]) -> Option<(u64, &[u8])> {
    let mut val = 0u64;
    let mut shift = 0u32;
    for (idx, &byte) in buf.iter().enumerate() {
        // 第 10 字节（shift == 63）仅允许携带最低 1 bit，否则溢出 u64。
        if shift > 63 || (shift == 63 && byte > 1) {
            return None;
        }
        val |= u64::from(byte & 0x7f) << shift;
        if (byte & 0x80) == 0 {
            return Some((val, &buf[idx + 1..]));
        }
        shift += 7;
    }
    None
}
