//! 把 JSON Schema 变换为严格模式子集，供支持 `strict: true` 的服务商使用。
//!
//! 严格模式要求每个对象节点都有 `additionalProperties: false`，并把所有属性
//! 列入 `required`（原可选字段扩展为允许 `null`）。遇到严格模式不支持的构造
//! 返回 `None`，调用方据此降级为非严格模式，绝不发送会触发 HTTP 400 的半成品。

use crate::llm::schema::has_top_level_combinators;
use crate::llm::types::Tool;
use serde_json::{json, Value};
use std::collections::BTreeSet;

const UNSUPPORTED_STRICT_SCHEMA_KEYS: &[&str] = &[
    "$ref",
    "$defs",
    "definitions",
    "allOf",
    "oneOf",
    "patternProperties",
    "dependentSchemas",
    "dependencies",
    "unevaluatedProperties",
    "propertyNames",
    "contains",
    "prefixItems",
    "not",
    "if",
    "then",
    "else",
];

fn is_object(value: &Value) -> bool {
    matches!(value, Value::Object(_))
}

fn schema_allows_null(schema: &Value) -> bool {
    if !is_object(schema) {
        return false;
    }
    let obj = schema.as_object().unwrap();
    if let Some(t) = obj.get("type") {
        match t {
            Value::String(s) if s == "null" => return true,
            Value::Array(arr) if arr.iter().any(|v| v.as_str() == Some("null")) => return true,
            _ => {}
        }
    }
    if obj.get("const").and_then(|v| v.as_null()).is_some() {
        return true;
    }
    if let Some(arr) = obj.get("enum").and_then(|v| v.as_array()) {
        if arr.iter().any(|v| v.is_null()) {
            return true;
        }
    }
    if let Some(any) = obj.get("anyOf").and_then(|v| v.as_array()) {
        return any.iter().any(schema_allows_null);
    }
    false
}

fn is_structured(schema: &Value) -> bool {
    if !is_object(schema) {
        return false;
    }
    let obj = schema.as_object().unwrap();
    let types: Vec<String> = match obj.get("type") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        _ => vec![],
    };
    types.iter().any(|t| t == "object" || t == "array")
        || obj.contains_key("properties")
        || obj.contains_key("items")
}

/// 递归变换为严格子集。遇到严格模式拒绝的构造返回 `Err(())`。
pub(crate) fn make_strict_json_schema(schema: &Value) -> Result<Value, ()> {
    if has_top_level_combinators(schema) {
        return Err(());
    }
    let mut cloned = schema.clone();
    make_strict_node(&mut cloned)?;
    if !matches!(cloned.get("type"), Some(Value::String(s)) if s == "object") {
        return Err(());
    }
    Ok(cloned)
}

fn make_strict_node(schema: &mut Value) -> Result<(), ()> {
    let obj = match schema.as_object_mut() {
        Some(o) => o,
        None => return Err(()),
    };
    for key in UNSUPPORTED_STRICT_SCHEMA_KEYS {
        if obj.contains_key(*key) {
            return Err(());
        }
    }

    if let Some(any_of) = obj.get_mut("anyOf") {
        let arr = any_of.as_array_mut().ok_or(())?;
        if arr.is_empty() {
            return Err(());
        }
        for variant in arr.iter_mut() {
            if is_structured(variant) {
                return Err(());
            }
            make_strict_node(variant)?;
        }
    }

    if let Some(items) = obj.get_mut("items") {
        if items.is_array() {
            return Err(());
        }
        make_strict_node(items)?;
    }

    let is_object_schema = matches!(obj.get("type"), Some(Value::String(s)) if s == "object");
    if obj.contains_key("properties") && !is_object_schema {
        return Err(());
    }
    if !is_object_schema {
        return Ok(());
    }
    if let Some(ap) = obj.get("additionalProperties") {
        if !matches!(ap, Value::Bool(false)) {
            return Err(());
        }
    }
    let required_set: BTreeSet<String> = match obj.get("required") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        _ => BTreeSet::new(),
    };
    let Some(properties_val) = obj.get_mut("properties") else {
        obj.insert("required".into(), Value::Array(Vec::new()));
        obj.insert("additionalProperties".into(), Value::Bool(false));
        return Ok(());
    };
    if !properties_val.is_object() {
        return Err(());
    }
    let prop_obj = properties_val.as_object_mut().unwrap();
    let property_names: Vec<String> = prop_obj.keys().cloned().collect();
    for name in &property_names {
        if !required_set.contains(name) {
            let prop = prop_obj.get_mut(name).unwrap();
            if !schema_allows_null(prop) {
                let original = prop.clone();
                *prop = json!({ "anyOf": [original, { "type": "null" }] });
            }
        }
        let prop = prop_obj.get_mut(name).unwrap();
        make_strict_node(prop)?;
    }
    obj.insert(
        "required".into(),
        Value::Array(property_names.into_iter().map(Value::String).collect()),
    );
    obj.insert("additionalProperties".into(), Value::Bool(false));
    Ok(())
}

/// 工具的严格模式参数 schema，无法变换时为 `None`。调用方在 `None` 时必须
/// 关闭 `strict`，否则会因未变换的 `additionalProperties` 收到 HTTP 400。
pub(crate) fn strict_tool_parameters(tool: &Tool) -> Option<Value> {
    make_strict_json_schema(tool.parameters.as_value()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::Schema;

    #[test]
    fn strict_adds_additional_properties_and_required_and_allows_null() {
        let tool = Tool {
            name: "t".into(),
            description: String::new(),
            parameters: Schema::new(json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "limit": {"type": "integer"}
                },
                "required": ["path"]
            })),
        };
        let strict = strict_tool_parameters(&tool).unwrap();
        assert_eq!(strict["additionalProperties"], json!(false));
        assert!(strict["required"].as_array().unwrap().contains(&json!("limit")));
        assert_eq!(
            strict["properties"]["limit"],
            json!({"anyOf": [{"type": "integer"}, {"type": "null"}]})
        );
    }

    #[test]
    fn strict_declines_unsupported_constructs() {
        let ref_tool = Tool {
            name: "t".into(),
            description: String::new(),
            parameters: Schema::new(json!({"type":"object","properties":{"x":{"$ref":"#/$defs/x"}}})),
        };
        assert!(strict_tool_parameters(&ref_tool).is_none());
        let top_any_of = json!({"type":"object","properties":{"x":{"type":"string"}},
            "anyOf":[{"required":["x"]},{}]});
        assert!(make_strict_json_schema(&top_any_of).is_err());
    }
}
