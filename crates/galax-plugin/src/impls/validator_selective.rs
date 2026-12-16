use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

/// 基于 JSON Schema 静态分析生成的零分配选择性解析计划。
///
/// # 设计原理（Why）
/// 此前 `RequestValidatorPlugin` 对所有请求体无差别执行 `serde_json::from_slice::<Value>`，
/// 当仅需验证顶层必填字段或少数属性（如 `{"type":"object","required":["user","items"]}`）时，
/// 仍会把庞大子树（如数百个无需校验的业务字段）完整实例化为堆上 `BTreeMap<String, Value>`，
/// 在高并发场景触发大量 `BTreeMap::insert` 比较与 `mimalloc` 分配/释放碎片。
///
/// 本计划在配置期静态审核 Schema，仅在严格满足安全白名单（无 `additionalProperties: false`、
/// `patternProperties`、组合逻辑关键词等全对象约束）时激活：运行时利用 `serde_json::Deserializer`
/// 与 `serde::de::IgnoredAny` 在 **100% 严格校验全量 JSON 语法与尾部合法性** 的前提下，
/// 对无值约束子树零堆分配直接跳过，仅提取少量目标字段构造轻量 `Value` 交由官方
/// `jsonschema::Validator` 执行语义判定与报错脱敏。
pub(super) struct SelectiveSchemaPlan {
    /// 需要完整反序列化其子树值的属性名集合（来自 `properties` 中包含实际约束的项）。
    deep_keys: HashSet<String>,
    /// 仅需校验键存在性（或空约束 `{}`）的属性名集合，其值通过 `IgnoredAny` 零分配跳过。
    presence_keys: HashSet<String>,
}

impl SelectiveSchemaPlan {
    /// 静态审核 JSON Schema，可安全裁剪时返回编译计划，否则返回 `None` 回退全量 DOM 解析。
    pub(super) fn compile(schema: &Value) -> Option<Self> {
        let obj = schema.as_object()?;
        if obj.get("type").and_then(Value::as_str) != Some("object") {
            return None;
        }

        for key in obj.keys() {
            match key.as_str() {
                "type" | "required" | "properties" | "$schema" | "$id" | "title"
                | "description" | "$comment" | "examples" | "default" => {}
                "additionalProperties" => {
                    if obj.get("additionalProperties").and_then(Value::as_bool) != Some(true) {
                        return None;
                    }
                }
                _ => return None,
            }
        }

        let mut presence_keys = HashSet::new();
        if let Some(req) = obj.get("required") {
            let arr = req.as_array()?;
            for item in arr {
                presence_keys.insert(item.as_str()?.to_string());
            }
        }

        let mut deep_keys = HashSet::new();
        if let Some(props) = obj.get("properties") {
            let props_obj = props.as_object()?;
            for (k, sub_schema) in props_obj {
                let is_unconstrained = sub_schema.as_bool() == Some(true)
                    || sub_schema.as_object().is_some_and(Map::is_empty);
                if is_unconstrained {
                    presence_keys.insert(k.clone());
                } else {
                    deep_keys.insert(k.clone());
                    presence_keys.remove(k.as_str());
                }
            }
        }

        if deep_keys.len().saturating_add(presence_keys.len()) > 256 {
            return None;
        }

        Some(Self {
            deep_keys,
            presence_keys,
        })
    }

    /// 执行严格语法校验并按计划提取受控局部 `Value`；返回 `(裁剪后Value, 是否为完整未跳过的DOM)`。
    pub(super) fn parse_selective(&self, bytes: &[u8]) -> serde_json::Result<(Value, bool)> {
        let mut de = serde_json::Deserializer::from_slice(bytes);
        let parsed = SelectiveRootSeed { plan: self }.deserialize(&mut de)?;
        de.end()?;
        Ok(parsed)
    }
}

struct SelectiveRootSeed<'a> {
    plan: &'a SelectiveSchemaPlan,
}

impl<'de> DeserializeSeed<'de> for SelectiveRootSeed<'_> {
    type Value = (Value, bool);

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for SelectiveRootSeed<'_> {
    type Value = (Value, bool);

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a valid JSON value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
        Ok((Value::Bool(v), true))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
        Ok((Value::Number(v.into()), true))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
        Ok((Value::Number(v.into()), true))
    }

    fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
        let val = serde_json::Number::from_f64(v)
            .map(Value::Number)
            .unwrap_or(Value::Null);
        Ok((val, true))
    }

    fn visit_str<E>(self, _v: &str) -> Result<Self::Value, E> {
        // 已声明 `type == "object"` 时任何字符串必拒绝；使用占位字符串避免大字符串堆分配
        Ok((Value::String(String::new()), false))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok((Value::Null, true))
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok((Value::Array(Vec::new()), false))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut out = Map::new();
        let mut is_complete = true;

        while let Some(key) = map.next_key::<Cow<'de, str>>()? {
            if self.plan.deep_keys.contains(key.as_ref()) {
                let val: Value = map.next_value()?;
                out.insert(key.into_owned(), val);
            } else if self.plan.presence_keys.contains(key.as_ref()) {
                let _: IgnoredAny = map.next_value()?;
                is_complete = false;
                if !out.contains_key(key.as_ref()) {
                    out.insert(key.into_owned(), Value::Null);
                }
            } else {
                let _: IgnoredAny = map.next_value()?;
                is_complete = false;
            }
        }

        Ok((Value::Object(out), is_complete))
    }
}
