//! JSON 容错修复、流式半截 JSON 预览解析与终态工具参数解析。
//!
//! 流式工具参数以增量 JSON 字符串到达，预览路径在光标处补全未闭合的字符串、
//! 对象或数组以给出当前快照；终态路径要求完整解析，绝不把损毁的半截 JSON
//! 静默当作空参数执行工具。

/// 合法 JSON 字符串转义字符。
const VALID_JSON_ESCAPES: &[char] = &['"', '\\', '/', 'b', 'f', 'n', 'r', 't', 'u'];

fn is_control_character(c: char) -> bool {
    (c as u32) <= 0x1f
}

fn escape_control_character(c: char) -> String {
    match c {
        '\u{0008}' => "\\b".to_string(),
        '\u{000c}' => "\\f".to_string(),
        '\n' => "\\n".to_string(),
        '\r' => "\\r".to_string(),
        '\t' => "\\t".to_string(),
        _ => format!("\\u{:04x}", c as u32),
    }
}

/// 修复字符串字面量中的原始控制字符与非法反斜杠转义。
pub fn repair_json(json: &str) -> String {
    let chars: Vec<char> = json.chars().collect();
    let mut repaired = String::with_capacity(json.len());
    let mut in_string = false;
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        if !in_string {
            repaired.push(c);
            if c == '"' {
                in_string = true;
            }
            i += 1;
            continue;
        }

        if c == '"' {
            repaired.push(c);
            in_string = false;
            i += 1;
            continue;
        }

        if c == '\\' {
            let next = chars.get(i + 1).copied();
            match next {
                None => {
                    repaired.push('\\');
                    repaired.push('\\');
                    i += 1;
                    continue;
                }
                Some('u') => {
                    let unicode_digits: String = chars[i + 2..].iter().take(4).collect();
                    if unicode_digits.len() == 4
                        && unicode_digits.chars().all(|d| d.is_ascii_hexdigit())
                    {
                        repaired.push('\\');
                        repaired.push('u');
                        repaired.push_str(&unicode_digits);
                        i += 6;
                        continue;
                    }
                    repaired.push('\\');
                    repaired.push('\\');
                    i += 1;
                    continue;
                }
                Some(n) if VALID_JSON_ESCAPES.contains(&n) => {
                    repaired.push('\\');
                    repaired.push(n);
                    i += 2;
                    continue;
                }
                Some(_) => {
                    repaired.push('\\');
                    repaired.push('\\');
                    i += 1;
                    continue;
                }
            }
        }

        if is_control_character(c) {
            repaired.push_str(&escape_control_character(c));
        } else {
            repaired.push(c);
        }
        i += 1;
    }

    repaired
}

/// 解析 JSON，失败时先修复字符串字面量再试一次。
pub fn parse_json_with_repair(json: &str) -> Result<serde_json::Value, serde_json::Error> {
    serde_json::from_str(json).or_else(|_| {
        let repaired = repair_json(json);
        if repaired == json {
            serde_json::from_str(json)
        } else {
            serde_json::from_str(&repaired)
        }
    })
}

/// 在流式增量到达时给出当前参数快照。无法恢复时返回 `{}`。
pub fn parse_streaming_json_preview(json: Option<&str>) -> serde_json::Value {
    parse_partial_json(json, true)
}

/// 工具参数块结束时的权威解析。空缓冲视为无参数；其余输入必须先能解析为
/// 完整 JSON 值（允许先做字符串转义修复）。
pub(crate) fn parse_final_tool_arguments(
    json: &str,
) -> Result<serde_json::Value, serde_json::Error> {
    if json.is_empty() {
        return Ok(serde_json::Value::Object(serde_json::Map::new()));
    }
    parse_json_with_repair(json)
}

fn parse_partial_json(json: Option<&str>, recover_prefix: bool) -> serde_json::Value {
    if let Some(json) = json.map(str::trim).filter(|json| !json.is_empty()) {
        if let Ok(value) = serde_json::from_str(json) {
            return value;
        }
        let repaired = repair_json(json);
        if repaired != json {
            if let Ok(value) = serde_json::from_str(&repaired) {
                return value;
            }
        }
        if let Ok(value) = serde_json::from_str(&close_truncated_json(json, recover_prefix)) {
            return value;
        }
        if repaired != json {
            if let Ok(value) =
                serde_json::from_str(&close_truncated_json(&repaired, recover_prefix))
            {
                return value;
            }
        }
    }
    serde_json::Value::Object(serde_json::Map::new())
}

/// 补全被截断 JSON 中未闭合的字符串、对象与数组。
fn close_truncated_json(s: &str, recover_prefix: bool) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(chars.len() + 8);
    let mut stack: Vec<char> = Vec::new();
    let mut in_string = false;
    let mut escape = false;
    let mut last_nonspace = None;
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        out.push(c);
        if in_string {
            if escape {
                escape = false;
            } else if c == '\\' {
                escape = true;
            } else if c == '"' {
                in_string = false;
                last_nonspace = Some('"');
            }
            i += 1;
            continue;
        }
        if !c.is_whitespace() {
            last_nonspace = Some(c);
        }
        match c {
            '"' => in_string = true,
            '{' | '[' => stack.push(c),
            '}' | ']' => {
                stack.pop();
            }
            _ => {}
        }
        i += 1;
    }

    if in_string {
        out.push('"');
    }

    if recover_prefix {
        drop_incomplete_tail(&mut out, stack.last() == Some(&'{'));
    } else if last_nonspace == Some(',') {
        if let Some(pos) = out.rfind(',') {
            out.remove(pos);
        }
    }

    while let Some(top) = stack.pop() {
        out.push(match top {
            '{' => '}',
            '[' => ']',
            other => other,
        });
    }
    out
}

fn is_bare_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')
}

/// 返回以 `s` 最后一个字节结尾的字符串的起始引号字节下标。
fn opening_quote(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = bytes.len().checked_sub(1)?;
    while i > 0 {
        i -= 1;
        if bytes[i] != b'"' {
            continue;
        }
        let mut backslashes = 0;
        let mut j = i;
        while j > 0 && bytes[j - 1] == b'\\' {
            backslashes += 1;
            j -= 1;
        }
        if backslashes % 2 == 0 {
            return Some(i);
        }
    }
    None
}

fn is_complete_token(token: &str) -> bool {
    match token {
        "true" | "false" | "null" => true,
        _ => serde_json::from_str::<serde_json::Value>(token).is_ok_and(|value| value.is_number()),
    }
}

/// 去掉 `out` 尾部一个不完整的成员，直到尾部是合法可闭合边界。
fn drop_incomplete_tail(out: &mut String, in_object: bool) {
    loop {
        let end = out.trim_end().len();
        let trimmed = &out[..end];
        let Some(last) = trimmed.chars().next_back() else {
            out.clear();
            return;
        };
        match last {
            ',' => out.truncate(end - 1),
            ':' => {
                let before = trimmed[..end - 1].trim_end();
                match before.chars().next_back() {
                    Some('"') => match opening_quote(before) {
                        Some(start) => out.truncate(start),
                        None => out.truncate(before.len()),
                    },
                    _ => out.truncate(before.len()),
                }
            }
            '"' => {
                let Some(start) = opening_quote(trimmed) else {
                    out.truncate(end - 1);
                    continue;
                };
                let before = trimmed[..start].trim_end();
                if in_object && matches!(before.chars().next_back(), Some('{') | Some(',')) {
                    out.truncate(start);
                } else {
                    return;
                }
            }
            c if is_bare_token_char(c) => {
                let start = trimmed
                    .char_indices()
                    .rev()
                    .find(|(_, c)| !is_bare_token_char(*c))
                    .map_or(0, |(i, c)| i + c.len_utf8());
                if is_complete_token(&trimmed[start..]) {
                    return;
                }
                out.truncate(start);
            }
            _ => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repair_handles_control_characters_and_invalid_escapes() {
        let raw = r#"{"path":"A\H","text":"col1\tcol2"}"#;
        let repaired = repair_json(raw);
        assert!(repaired.contains(r#"path":"A\\H"#));
        let v: serde_json::Value = serde_json::from_str(&repaired).expect("repaired parses");
        assert_eq!(v["path"], json!("A\\H"));
        assert_eq!(v["text"], json!("col1\tcol2"));
    }

    #[test]
    fn preview_closes_truncated_objects_and_drops_incomplete_tail() {
        assert_eq!(
            parse_streaming_json_preview(Some(r#"{"path":"/x","limit":"#)),
            json!({"path": "/x"})
        );
        assert_eq!(
            parse_streaming_json_preview(Some(r#"{"path":"/x","recursive":tru"#)),
            json!({"path": "/x"})
        );
        assert_eq!(
            parse_streaming_json_preview(Some(r#"{"limit":12"#)),
            json!({"limit": 12})
        );
        assert_eq!(
            parse_streaming_json_preview(Some(r#"{"text":"a,b","#)),
            json!({"text": "a,b"})
        );
        assert_eq!(parse_streaming_json_preview(Some("")), json!({}));
        assert_eq!(parse_streaming_json_preview(None), json!({}));
    }

    #[test]
    fn final_arguments_reject_truncated_json() {
        assert_eq!(
            parse_final_tool_arguments("").unwrap(),
            json!({})
        );
        assert_eq!(
            parse_final_tool_arguments(r#"{"path":"/x"}"#).unwrap(),
            json!({"path": "/x"})
        );
        assert!(parse_final_tool_arguments(r#"{"path":"/x""#).is_err());
    }
}
