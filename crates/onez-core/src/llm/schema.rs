//! 工具参数的 JSON Schema 校验与宽松类型强制。
//!
//! 服务商返回的模型参数常带“类型漂移”：可选字段显式给 `null`、数字以字符串给出、
//! 布尔写成 `"true"` 等。`validate_tool_arguments` 先清理可选 `null`、再按 schema
//! 强制转换，最后用编译好的校验器做权威判定。校验器按 schema 内容缓存复用。

use crate::llm::error::AiError;
use crate::llm::types::{Tool, ToolCall};
use jsonschema::paths::PathChunk;
use jsonschema::JSONSchema;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

/// 编译缓存容量上限，避免动态 MCP 工具让表无限增长。
const VALIDATOR_CACHE_CAPACITY: usize = 256;

fn schema_types(schema: &Value) -> Vec<String> {
    let Some(obj) = schema.as_object() else {
        return Vec::new();
    };
    match obj.get("type") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|t| t.as_str().map(String::from))
            .collect(),
        _ => Vec::new(),
    }
}

fn matches_json_type(value: &Value, ty: &str) -> bool {
    match ty {
        "number" => value.is_number(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "null" => value.is_null(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => false,
    }
}

static VALIDATOR_CACHE: Mutex<Option<std::collections::HashMap<String, Arc<JSONSchema>>>> =
    Mutex::new(None);

/// 按 schema 内容取出编译好的校验器；编译失败返回 `None`。
fn get_sub_schema_validator(schema: &Value) -> Option<Arc<JSONSchema>> {
    let key = schema.to_string();
    let mut guard = VALIDATOR_CACHE.lock().unwrap();
    let map = guard.get_or_insert_with(std::collections::HashMap::new);
    if let Some(v) = map.get(&key) {
        return Some(v.clone());
    }
    match JSONSchema::compile(schema) {
        Ok(v) => {
            let arc = Arc::new(v);
            if map.len() >= VALIDATOR_CACHE_CAPACITY {
                map.clear();
            }
            map.insert(key, arc.clone());
            Some(arc)
        }
        Err(_) => None,
    }
}

/// 把一个原始值强制转换为目标 JSON Schema 原始类型。
fn coerce_primitive_by_type(value: &Value, ty: &str) -> Value {
    match ty {
        "number" => match value {
            Value::Null => Value::from(0),
            Value::String(s) if !s.trim().is_empty() => {
                if let Ok(parsed) = s.trim().parse::<f64>() {
                    if parsed.is_finite() {
                        if parsed.fract() == 0.0 {
                            return Value::from(parsed as i64);
                        }
                        return serde_json::Number::from_f64(parsed)
                            .map(Value::Number)
                            .unwrap_or_else(|| value.clone());
                    }
                }
                value.clone()
            }
            Value::Bool(b) => Value::from(if *b { 1 } else { 0 }),
            _ => value.clone(),
        },
        "integer" => match value {
            Value::Null => Value::from(0),
            Value::String(s) if !s.trim().is_empty() => {
                if let Ok(parsed) = s.trim().parse::<f64>() {
                    if parsed.fract() == 0.0 && parsed.is_finite() {
                        return Value::from(parsed as i64);
                    }
                }
                value.clone()
            }
            Value::Bool(b) => Value::from(if *b { 1 } else { 0 }),
            _ => value.clone(),
        },
        "boolean" => match value {
            Value::Null => Value::Bool(false),
            Value::String(s) => match s.as_str() {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => value.clone(),
            },
            Value::Number(n) => {
                if n.as_f64() == Some(1.0) {
                    Value::Bool(true)
                } else if n.as_f64() == Some(0.0) {
                    Value::Bool(false)
                } else {
                    value.clone()
                }
            }
            _ => value.clone(),
        },
        "string" => match value {
            Value::Null => Value::String(String::new()),
            Value::Number(n) => Value::String(n.to_string()),
            Value::Bool(b) => Value::String(b.to_string()),
            _ => value.clone(),
        },
        "null" => match value {
            Value::String(s) if s.is_empty() => Value::Null,
            Value::Number(n) if n.as_f64() == Some(0.0) => Value::Null,
            Value::Bool(false) => Value::Null,
            _ => value.clone(),
        },
        _ => value.clone(),
    }
}

fn apply_schema_object_coercion(value: &mut Map<String, Value>, schema: &Value) {
    let Some(sobj) = schema.as_object() else {
        return;
    };
    let properties = sobj.get("properties").and_then(|p| p.as_object());
    let defined_keys: HashSet<&str> = properties
        .map(|p| p.keys().map(|k| k.as_str()).collect())
        .unwrap_or_default();

    if let Some(props) = properties {
        for (key, prop_schema) in props {
            if let Some(child) = value.get_mut(key) {
                *child = coerce_with_json_schema(child.clone(), prop_schema);
            }
        }
    }

    if let Some(addl) = sobj.get("additionalProperties") {
        if let Some(addl_obj) = addl.as_object() {
            let addl_value = Value::Object(addl_obj.clone());
            for (key, child) in value.iter_mut() {
                if defined_keys.contains(key.as_str()) {
                    continue;
                }
                *child = coerce_with_json_schema(child.clone(), &addl_value);
            }
        }
    }
}

fn apply_schema_array_coercion(value: &mut [Value], schema: &Value) {
    let Some(sobj) = schema.as_object() else {
        return;
    };
    match sobj.get("items") {
        Some(Value::Array(items)) => {
            for (i, item_schema) in items.iter().enumerate() {
                if i >= value.len() {
                    continue;
                }
                value[i] = coerce_with_json_schema(value[i].clone(), item_schema);
            }
        }
        Some(items) if items.is_object() => {
            for entry in value.iter_mut() {
                *entry = coerce_with_json_schema(entry.clone(), items);
            }
        }
        _ => {}
    }
}

fn coerce_with_union_schema(value: &Value, schemas: &[Value]) -> Value {
    for schema in schemas {
        if let Some(v) = get_sub_schema_validator(schema) {
            if v.is_valid(value) {
                return value.clone();
            }
        }
    }
    for schema in schemas {
        let candidate = coerce_with_json_schema(value.clone(), schema);
        if let Some(v) = get_sub_schema_validator(schema) {
            if v.is_valid(&candidate) {
                return candidate;
            }
        }
    }
    value.clone()
}

/// 递归按 schema 强制转换一个值。
pub fn coerce_with_json_schema(value: Value, schema: &Value) -> Value {
    let mut next = value;

    if let Some(Value::Array(all_of)) = schema.as_object().and_then(|o| o.get("allOf")) {
        for nested in all_of {
            next = coerce_with_json_schema(next, nested);
        }
    }

    if let Some(Value::Array(any_of)) = schema.as_object().and_then(|o| o.get("anyOf")) {
        next = coerce_with_union_schema(&next, any_of);
    }

    if let Some(Value::Array(one_of)) = schema.as_object().and_then(|o| o.get("oneOf")) {
        next = coerce_with_union_schema(&next, one_of);
    }

    let types = schema_types(schema);
    let matches_union_member = types.len() > 1 && types.iter().any(|t| matches_json_type(&next, t));
    if !types.is_empty() && !matches_union_member {
        for ty in &types {
            let candidate = coerce_primitive_by_type(&next, ty);
            if candidate != next {
                next = candidate;
                break;
            }
        }
    }

    if types.iter().any(|t| t == "object") {
        if let Value::Object(ref mut map) = next {
            apply_schema_object_coercion(map, schema);
        }
    }

    if types.iter().any(|t| t == "array") {
        if let Value::Array(ref mut arr) = next {
            apply_schema_array_coercion(arr, schema);
        }
    }

    next
}

/// 去掉非必需属性上、且子 schema 不接受 `null` 的显式 `null` 值。
fn normalize_optional_nulls(value: &mut Value, schema: &Value) {
    match value {
        Value::Array(arr) => {
            let items = schema.as_object().and_then(|o| o.get("items"));
            match items {
                Some(Value::Array(items)) => {
                    for (i, item_schema) in items.iter().enumerate() {
                        if i < arr.len() {
                            normalize_optional_nulls(&mut arr[i], item_schema);
                        }
                    }
                }
                Some(items) if items.is_object() => {
                    for entry in arr.iter_mut() {
                        normalize_optional_nulls(entry, items);
                    }
                }
                _ => {}
            }
        }
        Value::Object(map) => {
            let Some(sobj) = schema.as_object() else {
                return;
            };
            let Some(properties) = sobj.get("properties").and_then(|p| p.as_object()) else {
                return;
            };
            let required: HashSet<&str> = sobj
                .get("required")
                .and_then(|r| r.as_array())
                .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();

            let mut to_remove: Vec<String> = Vec::new();
            for (key, prop_schema) in properties {
                let Some(child) = map.get_mut(key) else {
                    continue;
                };
                if child.is_null()
                    && !required.contains(key.as_str())
                    && !matches!(prop_schema.get("$ref"), Some(Value::String(_)))
                    && !sub_schema_accepts_null(prop_schema)
                {
                    to_remove.push(key.clone());
                } else {
                    normalize_optional_nulls(child, prop_schema);
                }
            }
            for key in to_remove {
                map.remove(&key);
            }
        }
        _ => {}
    }
}

fn sub_schema_accepts_null(schema: &Value) -> bool {
    if let Some(v) = get_sub_schema_validator(schema) {
        return v.is_valid(&Value::Null);
    }
    true
}

/// 校验并强制转换工具调用参数：清理可选 `null` → 宽松强制转换 → 权威校验。
/// 校验失败返回带字段路径的 `AiError::Schema`，供模型自纠重试。
pub fn validate_tool_arguments(tool: &Tool, tool_call: &ToolCall) -> Result<Value, AiError> {
    let mut args = tool_call.arguments.clone();
    normalize_optional_nulls(&mut args, tool.parameters.as_value());
    let coerced = coerce_with_json_schema(args.clone(), tool.parameters.as_value());

    let validator = match get_sub_schema_validator(tool.parameters.as_value()) {
        Some(v) => v,
        None => match JSONSchema::compile(&Value::Bool(true)) {
            Ok(v) => Arc::new(v),
            Err(e) => {
                return Err(AiError::Schema {
                    message: format!("could not compile tool schema for {:?}: {e}", tool.name),
                });
            }
        },
    };

    let check_value = if coerced != args { &coerced } else { &args };
    if validator.is_valid(check_value) {
        return Ok(check_value.clone());
    }

    let errors: Vec<String> = collect_validation_errors(&validator, check_value);
    let errors_block = if errors.is_empty() {
        "Unknown validation error".to_string()
    } else {
        errors
            .iter()
            .map(|e| format!("  - {e}"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    Err(AiError::Schema {
        message: format!(
            "Validation failed for tool {:?}:\n{errors_block}\n\nReceived arguments:\n{}",
            tool_call.name,
            serde_json::to_string_pretty(&tool_call.arguments)
                .unwrap_or_else(|_| "<unprintable>".into())
        ),
    })
}

fn collect_validation_errors(validator: &JSONSchema, value: &Value) -> Vec<String> {
    let Err(errors) = validator.validate(value) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for error in errors {
        let dotted: String = error
            .instance_path
            .iter()
            .map(|chunk| match chunk {
                PathChunk::Property(p) => p.as_ref().to_string(),
                PathChunk::Index(i) => i.to_string(),
                PathChunk::Keyword(k) => k.to_string(),
            })
            .collect::<Vec<_>>()
            .join(".");
        let label = if dotted.is_empty() {
            "root".to_string()
        } else {
            dotted
        };
        out.push(format!("{label}: {error}"));
    }
    out
}

// ----------------------------------------------------------------------------
// 线协议 schema
// ----------------------------------------------------------------------------

/// Anthropic 在工具 `input_schema` 顶层拒绝的组合关键字。
const TOP_LEVEL_COMBINATORS: [&str; 7] = ["allOf", "anyOf", "oneOf", "not", "if", "then", "else"];

/// schema 顶层是否含有 [`wire_parameters`] 会搬运或删除的组合关键字。
pub fn has_top_level_combinators(schema: &Value) -> bool {
    schema.as_object().is_some_and(|map| {
        TOP_LEVEL_COMBINATORS
            .iter()
            .any(|key| map.contains_key(*key))
    })
}

/// 生成发往服务商的副本：规范化空 schema 为对象 schema，去除顶层 `$schema`
/// 元字段，并把只在顶层组合分支中出现过的参数挪回 `properties`。
/// 完整约束仍由 [`validate_tool_arguments`] 校验，不影响本地校验强度。
pub fn wire_parameters(schema: &Value) -> Value {
    let mut wire = schema.clone();
    if let Some(map) = wire.as_object_mut() {
        map.remove("$schema");
        if map.is_empty() {
            *map = Map::new();
            return json!({"type": "object", "properties": {}});
        }
    } else if wire.is_null() {
        return json!({"type": "object", "properties": {}});
    }

    let Some(map) = wire.as_object_mut() else {
        return wire;
    };
    if !has_top_level_combinators(schema) {
        return wire;
    }

    let mut pending = vec![(schema, false)];
    let mut visited = HashSet::new();
    let mut alternatives = std::collections::BTreeMap::<&str, Vec<&Value>>::new();
    while let Some((node, predicate)) = pending.pop() {
        if !visited.insert((std::ptr::from_ref(node), predicate)) {
            continue;
        }
        if let Some(props) = node.get("properties").and_then(Value::as_object) {
            for (name, prop) in props {
                let seen = alternatives.entry(name).or_default();
                if !predicate && !seen.contains(&prop) {
                    seen.push(prop);
                }
            }
        }
        if let Some(target) = node
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|reference| reference.strip_prefix('#'))
            .and_then(|pointer| schema.pointer(pointer))
        {
            pending.push((target, predicate));
        }
        for key in ["else", "then", "if"] {
            if let Some(branch) = node.get(key) {
                pending.push((branch, predicate || key == "if"));
            }
        }
        for key in ["oneOf", "anyOf", "allOf"] {
            if let Some(branches) = node.get(key).and_then(Value::as_array) {
                pending.extend(branches.iter().rev().map(|branch| (branch, predicate)));
            }
        }
    }
    for key in TOP_LEVEL_COMBINATORS {
        map.remove(key);
    }
    if !alternatives.is_empty() {
        let properties = map
            .entry("properties")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(properties) = properties.as_object_mut() {
            for (name, definitions) in alternatives {
                properties
                    .entry(name)
                    .or_insert_with(|| match definitions.as_slice() {
                        [] => json!({}),
                        [only] => (*only).clone(),
                        _ => json!({"anyOf": definitions}),
                    });
            }
        }
    }
    map.entry("type")
        .or_insert_with(|| Value::String("object".into()));
    wire
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::Schema;

    fn tool(name: &str, schema: Value) -> Tool {
        Tool {
            name: name.to_string(),
            description: String::new(),
            parameters: Schema::new(schema),
        }
    }

    fn call(args: Value) -> ToolCall {
        ToolCall::new("id", "t", args)
    }

    #[test]
    fn coerces_llm_sloppy_arguments() {
        let number = tool(
            "t",
            json!({"type":"object","properties":{"n":{"type":"number"}},"required":["n"]}),
        );
        assert_eq!(validate_tool_arguments(&number, &call(json!({"n":"42"}))).unwrap()["n"], json!(42));
        let integer = tool(
            "t",
            json!({"type":"object","properties":{"n":{"type":"integer"}},"required":["n"]}),
        );
        assert_eq!(validate_tool_arguments(&integer, &call(json!({"n":"7"}))).unwrap()["n"], json!(7));
        let boolean = tool(
            "t",
            json!({"type":"object","properties":{"b":{"type":"boolean"}},"required":["b"]}),
        );
        assert_eq!(validate_tool_arguments(&boolean, &call(json!({"b":"true"}))).unwrap()["b"], json!(true));
        let string = tool(
            "t",
            json!({"type":"object","properties":{"s":{"type":"string"}},"required":["s"]}),
        );
        assert_eq!(validate_tool_arguments(&string, &call(json!({"s":42}))).unwrap()["s"], json!("42"));
    }

    #[test]
    fn optional_null_is_dropped_and_union_coerces() {
        let t = tool(
            "t",
            json!({"type":"object","properties":{"opt":{"type":"string"}},"required":[]}),
        );
        let v = validate_tool_arguments(&t, &call(json!({"opt":null}))).unwrap();
        assert!(v.get("opt").is_none());
        let u = tool(
            "t",
            json!({"type":"object","properties":{"x":{"oneOf":[{"type":"boolean"},{"type":"string"}]}},"required":["x"]}),
        );
        assert_eq!(validate_tool_arguments(&u, &call(json!({"x":1}))).unwrap()["x"], json!(true));
    }

    #[test]
    fn rejects_uncoercible_with_field_path() {
        let t = tool(
            "t",
            json!({"type":"object","properties":{"n":{"type":"number"}},"required":["n"]}),
        );
        let err = validate_tool_arguments(&t, &call(json!({"n":"not-a-number"}))).unwrap_err();
        match err {
            AiError::Schema { message } => assert!(message.contains("n"), "{message}"),
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn wire_parameters_normalizes_empty_and_strips_metadata() {
        assert_eq!(
            wire_parameters(&json!({})),
            json!({"type": "object", "properties": {}})
        );
        assert_eq!(
            wire_parameters(&json!({"$schema": "x", "type": "object"})),
            json!({"type": "object"})
        );
        let schema = json!({"oneOf":[
            {"type":"object","properties":{"name":{"type":"string"}},"required":["name"]},
            {"type":"object","properties":{"id":{"type":"integer"}},"required":["id"]}
        ]});
        assert_eq!(
            wire_parameters(&schema),
            json!({"type":"object","properties":{"name":{"type":"string"},"id":{"type":"integer"}}})
        );
    }
}
