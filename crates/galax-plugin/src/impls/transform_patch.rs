use std::borrow::Cow;

use super::transform_ops::CompiledTransformOp;

/// 静态构建好的零 DOM 流式 JSON 路径补丁计划。
///
/// # 设计原理（Why）
/// 此前 [`RequestTransformPlugin`](super::request_transform::RequestTransformPlugin) 会将整份
/// JSON（包含大量未修改的子树字段，如 24KB 载荷里的数百个键值对）反序列化为堆上
/// `serde_json::Value`（`BTreeMap<String, Value>`），改写后又全量 `serde_json::to_vec` 序列化，
/// 在高并发下触发严重的 `BTreeMap::insert` 比较与 `mimalloc` 碎片开销。
///
/// 当操作序列可表示为无前缀冲突的字段 `Set` / `Remove` Trie 时，本补丁器通过单遍字节游标
/// 跳过所有未命中的兄弟键值并整块零拷贝切片写出（`extend_from_slice`），仅深入修改目标
/// 分支对象；若遇到 `Rename`、复杂前缀冲突或非标准形态输入，则无缝回退原有 DOM 路径。
pub(super) struct StreamingPatchPlan {
    root: PatchBranch,
    extra_hint: usize,
}

#[derive(Default)]
struct PatchBranch {
    fields: Vec<PatchField>,
    /// 当目标对象不存在或原值为非 Object 时，基于此子树内所有 `Set` 预渲染的新 JSON 对象文本。
    rendered_fresh_object: Option<Box<[u8]>>,
}

struct PatchField {
    key: String,
    /// 预序列化的 `"\"key\":"` 字节片段（编译期一次性构建，运行时零格式化开销）。
    quoted_key_prefix: Box<[u8]>,
    action: PatchAction,
}

enum PatchAction {
    Set(Box<[u8]>),
    Remove,
    Sub(PatchBranch),
}

enum LeafSpec<'a> {
    Set(&'a serde_json::Value),
    Remove,
}

impl StreamingPatchPlan {
    /// 尝试将预编译转换操作列表收敛为 Zero-DOM 字节补丁计划；包含 `Rename` 或复杂冲突时返回 `None`。
    pub(super) fn compile(operations: &[CompiledTransformOp]) -> Option<Self> {
        if operations.is_empty() {
            return None;
        }
        let mut root = PatchBranch::default();
        for op in operations {
            match op {
                CompiledTransformOp::Set { segments, value } => {
                    if segments.is_empty() || !root.insert_path(segments, LeafSpec::Set(value)) {
                        return None;
                    }
                }
                CompiledTransformOp::Remove { segments } => {
                    if segments.is_empty() || !root.insert_path(segments, LeafSpec::Remove) {
                        return None;
                    }
                }
                CompiledTransformOp::Rename { .. }
                | CompiledTransformOp::Sm4Encrypt { .. }
                | CompiledTransformOp::Sm4Decrypt { .. } => return None,
            }
        }
        root.finalize_fresh_objects();
        let extra_hint = root
            .rendered_fresh_object
            .as_ref()
            .map_or(64, |b| b.len() + 32);
        Some(Self { root, extra_hint })
    }

    /// 尝试对合法 JSON 对象执行流式切片补丁；输入形态不适或解析失败时返回 `None` 以便回退 DOM。
    pub(super) fn try_apply(&self, raw: &[u8]) -> Option<Vec<u8>> {
        let start = skip_ws(raw, 0);
        if raw.get(start) != Some(&b'{') {
            return None;
        }
        let mut out = Vec::with_capacity(raw.len().saturating_add(self.extra_hint));
        let end = patch_object(raw, start, &self.root, &mut out)?;
        if skip_ws(raw, end) != raw.len() {
            return None;
        }
        Some(out)
    }
}

impl PatchBranch {
    fn insert_path(&mut self, segments: &[String], leaf: LeafSpec<'_>) -> bool {
        let seg = &segments[0];
        if segments.len() == 1 {
            let new_action = match leaf {
                LeafSpec::Set(val) => {
                    let Ok(bytes) = serde_json::to_vec(val) else {
                        return false;
                    };
                    PatchAction::Set(bytes.into_boxed_slice())
                }
                LeafSpec::Remove => PatchAction::Remove,
            };
            if let Some(existing) = self.fields.iter_mut().find(|f| &f.key == seg) {
                // 若此前已有子路径写入再对父路径直接设值/删除，存在层次语义交叉，直接退回 DOM 保证顺序精确
                if matches!(existing.action, PatchAction::Sub(_)) {
                    return false;
                }
                existing.action = new_action;
                return true;
            }
            if self.fields.len() >= 64 {
                return false;
            }
            self.fields.push(PatchField {
                key: seg.clone(),
                quoted_key_prefix: build_quoted_key_prefix(seg),
                action: new_action,
            });
            return true;
        }

        if let Some(existing) = self.fields.iter_mut().find(|f| &f.key == seg) {
            return match &mut existing.action {
                PatchAction::Sub(sub) => sub.insert_path(&segments[1..], leaf),
                _ => false,
            };
        }
        if self.fields.len() >= 64 {
            return false;
        }
        let mut sub = PatchBranch::default();
        if !sub.insert_path(&segments[1..], leaf) {
            return false;
        }
        self.fields.push(PatchField {
            key: seg.clone(),
            quoted_key_prefix: build_quoted_key_prefix(seg),
            action: PatchAction::Sub(sub),
        });
        true
    }

    fn finalize_fresh_objects(&mut self) {
        let mut buf = Vec::new();
        buf.push(b'{');
        let mut any_set = false;
        for field in &mut self.fields {
            match &mut field.action {
                PatchAction::Set(val_bytes) => {
                    if any_set {
                        buf.push(b',');
                    }
                    buf.extend_from_slice(&field.quoted_key_prefix);
                    buf.extend_from_slice(val_bytes);
                    any_set = true;
                }
                PatchAction::Remove => {}
                PatchAction::Sub(sub) => {
                    sub.finalize_fresh_objects();
                    if let Some(sub_obj) = &sub.rendered_fresh_object {
                        if any_set {
                            buf.push(b',');
                        }
                        buf.extend_from_slice(&field.quoted_key_prefix);
                        buf.extend_from_slice(sub_obj);
                        any_set = true;
                    }
                }
            }
        }
        if any_set {
            buf.push(b'}');
            self.rendered_fresh_object = Some(buf.into_boxed_slice());
        } else {
            self.rendered_fresh_object = None;
        }
    }
}

fn build_quoted_key_prefix(key: &str) -> Box<[u8]> {
    let mut prefix = serde_json::to_vec(key).unwrap_or_else(|_| {
        let mut fallback = Vec::with_capacity(key.len() + 2);
        fallback.push(b'"');
        fallback.extend_from_slice(key.as_bytes());
        fallback.push(b'"');
        fallback
    });
    prefix.push(b':');
    prefix.into_boxed_slice()
}

#[inline]
fn skip_ws(raw: &[u8], mut i: usize) -> usize {
    while i < raw.len() && matches!(raw[i], b' ' | b'\n' | b'\r' | b'\t') {
        i += 1;
    }
    i
}

/// 跳过从 `start`（必须指向起始 `"`）开始的 JSON 字符串，返回闭合引号后偏移；遇未转义控制字符或截断返回 `None`。
fn skip_json_string(raw: &[u8], start: usize) -> Option<(usize, bool)> {
    if raw.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    let mut has_escape = false;
    while i < raw.len() {
        match raw[i] {
            b'"' => return Some((i + 1, has_escape)),
            b'\\' => {
                has_escape = true;
                i += 2;
                if i > raw.len() {
                    return None;
                }
            }
            0..=0x1f => return None,
            _ => i += 1,
        }
    }
    None
}

fn parse_json_key<'a>(raw: &'a [u8], start: usize) -> Option<(usize, Cow<'a, str>)> {
    let (end, has_escape) = skip_json_string(raw, start)?;
    if has_escape {
        let decoded: String = serde_json::from_slice(&raw[start..end]).ok()?;
        Some((end, Cow::Owned(decoded)))
    } else {
        let s = std::str::from_utf8(&raw[start + 1..end - 1]).ok()?;
        Some((end, Cow::Borrowed(s)))
    }
}

/// 零堆分配跳过任意合法 JSON Value（对象/数组按括号深度、字符串按转义、标量按字面分隔符），
/// 遇显式截断或非法前导字符返回 `None` 触发安全回退。
fn skip_json_value(raw: &[u8], start: usize) -> Option<usize> {
    let first = *raw.get(start)?;
    match first {
        b'"' => skip_json_string(raw, start).map(|(end, _)| end),
        b'{' | b'[' => {
            let mut depth = 1usize;
            let mut i = start + 1;
            while i < raw.len() {
                match raw[i] {
                    b'"' => {
                        let (next, _) = skip_json_string(raw, i)?;
                        i = next;
                    }
                    b'{' | b'[' => {
                        depth += 1;
                        i += 1;
                    }
                    b'}' | b']' => {
                        depth -= 1;
                        i += 1;
                        if depth == 0 {
                            return Some(i);
                        }
                    }
                    _ => i += 1,
                }
            }
            None
        }
        b't' => raw
            .get(start..start + 4)
            .filter(|s| *s == b"true")
            .map(|_| start + 4),
        b'f' => raw
            .get(start..start + 5)
            .filter(|s| *s == b"false")
            .map(|_| start + 5),
        b'n' => raw
            .get(start..start + 4)
            .filter(|s| *s == b"null")
            .map(|_| start + 4),
        b'-' | b'0'..=b'9' => {
            let mut i = start + 1;
            while i < raw.len() && matches!(raw[i], b'0'..=b'9' | b'.' | b'+' | b'-' | b'e' | b'E')
            {
                i += 1;
            }
            Some(i)
        }
        _ => None,
    }
}

fn emit_field_value(
    raw: &[u8],
    key_start: usize,
    colon_pos: usize,
    val_start: usize,
    action: &PatchAction,
    wrote_any: &mut bool,
    out: &mut Vec<u8>,
) -> Option<usize> {
    match action {
        PatchAction::Remove => skip_json_value(raw, val_start),
        PatchAction::Set(val_bytes) => {
            let val_end = skip_json_value(raw, val_start)?;
            if *wrote_any {
                out.push(b',');
            }
            out.extend_from_slice(&raw[key_start..=colon_pos]);
            out.extend_from_slice(val_bytes);
            *wrote_any = true;
            Some(val_end)
        }
        PatchAction::Sub(sub) if raw.get(val_start) == Some(&b'{') => {
            if *wrote_any {
                out.push(b',');
            }
            out.extend_from_slice(&raw[key_start..=colon_pos]);
            let val_end = patch_object(raw, val_start, sub, out)?;
            *wrote_any = true;
            Some(val_end)
        }
        PatchAction::Sub(sub) => {
            let val_end = skip_json_value(raw, val_start)?;
            if *wrote_any {
                out.push(b',');
            }
            if let Some(fresh) = &sub.rendered_fresh_object {
                out.extend_from_slice(&raw[key_start..=colon_pos]);
                out.extend_from_slice(fresh);
            } else {
                out.extend_from_slice(&raw[key_start..val_end]);
            }
            *wrote_any = true;
            Some(val_end)
        }
    }
}

fn append_missing_fields(
    branch: &PatchBranch,
    seen_mask: u64,
    wrote_any: &mut bool,
    out: &mut Vec<u8>,
) {
    for (idx, field) in branch.fields.iter().enumerate() {
        if (seen_mask & (1u64 << idx)) != 0 {
            continue;
        }
        let payload = match &field.action {
            PatchAction::Set(val_bytes) => Some(val_bytes.as_ref()),
            PatchAction::Sub(sub) => sub.rendered_fresh_object.as_deref(),
            PatchAction::Remove => None,
        };
        if let Some(val_bytes) = payload {
            if *wrote_any {
                out.push(b',');
            }
            out.extend_from_slice(&field.quoted_key_prefix);
            out.extend_from_slice(val_bytes);
            *wrote_any = true;
        }
    }
}

fn patch_object(
    raw: &[u8],
    start: usize,
    branch: &PatchBranch,
    out: &mut Vec<u8>,
) -> Option<usize> {
    out.push(b'{');
    let mut pos = skip_ws(raw, start + 1);
    let mut wrote_any = false;
    let mut seen_mask = 0u64;

    if raw.get(pos) != Some(&b'}') {
        loop {
            let key_start = pos;
            let (key_end, key_str) = parse_json_key(raw, key_start)?;
            let colon_pos = skip_ws(raw, key_end);
            if raw.get(colon_pos) != Some(&b':') {
                return None;
            }
            let val_start = skip_ws(raw, colon_pos + 1);

            if let Some((idx, field)) = branch
                .fields
                .iter()
                .enumerate()
                .find(|(_, f)| f.key == key_str.as_ref())
            {
                let bit = 1u64 << idx;
                if (seen_mask & bit) != 0 {
                    return None;
                }
                seen_mask |= bit;
                pos = emit_field_value(
                    raw,
                    key_start,
                    colon_pos,
                    val_start,
                    &field.action,
                    &mut wrote_any,
                    out,
                )?;
            } else {
                let val_end = skip_json_value(raw, val_start)?;
                if wrote_any {
                    out.push(b',');
                }
                out.extend_from_slice(&raw[key_start..val_end]);
                wrote_any = true;
                pos = val_end;
            }

            pos = skip_ws(raw, pos);
            match raw.get(pos) {
                Some(&b',') => {
                    pos = skip_ws(raw, pos + 1);
                    if raw.get(pos) == Some(&b'}') {
                        return None;
                    }
                }
                Some(&b'}') => break,
                _ => return None,
            }
        }
    }

    append_missing_fields(branch, seen_mask, &mut wrote_any, out);
    out.push(b'}');
    Some(pos + 1)
}

/// JSON 转换流水线失败阶段。
pub(super) enum JsonTransformFailure {
    /// 输入字节流不是合法 JSON（包含严格校验模式下的嵌套语义错误）。
    Parse,
    /// 字段级转换（如 SM4 加解密）执行失败。
    Transform,
    /// 修改后的 DOM 重新序列化为字节流失败。
    Serialize,
}

/// 统一执行 `Zero-DOM 流式补丁 -> 已有 DOM / 全量反序列化回退` 转换流水线。
///
/// 当 `strict_validate` 为 `true`（如响应体开启 `Block500` 严格脱敏防漏传）时，先利用
/// `serde_json::IgnoredAny` 做零树分配的全量语法验证，确保兄弟分支内的畸形 JSON 不会绕过拦截。
pub(super) fn apply_patch_or_dom(
    plugin_name: &str,
    patch_plan: Option<&StreamingPatchPlan>,
    cached_dom: Option<serde_json::Value>,
    raw: &[u8],
    operations: &[CompiledTransformOp],
    strict_validate: bool,
) -> Result<Vec<u8>, JsonTransformFailure> {
    if strict_validate && serde_json::from_slice::<serde::de::IgnoredAny>(raw).is_err() {
        log::warn!("{}: 严格 JSON 语法校验失败", plugin_name);
        return Err(JsonTransformFailure::Parse);
    }

    if let Some(plan) = patch_plan
        && let Some(patched) = plan.try_apply(raw)
    {
        return Ok(patched);
    }

    let mut root = match cached_dom {
        Some(dom) => dom,
        None => match serde_json::from_slice::<serde_json::Value>(raw) {
            Ok(v) => v,
            Err(e) => {
                log::warn!("{}: 解析 JSON 失败: {:?}", plugin_name, e);
                return Err(JsonTransformFailure::Parse);
            }
        },
    };
    if let Err(err) = super::transform_ops::try_apply_compiled_transforms(&mut root, operations) {
        log::warn!("{}: 字段转换失败: {}", plugin_name, err);
        return Err(JsonTransformFailure::Transform);
    }
    serde_json::to_vec(&root).map_err(|e| {
        log::warn!("{}: 重新序列化 JSON 失败: {:?}", plugin_name, e);
        JsonTransformFailure::Serialize
    })
}
