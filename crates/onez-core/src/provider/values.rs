//! Environment and clock access supplied by the host, plus `$VAR` template expansion.

use std::collections::BTreeMap;
use std::sync::Mutex;

/// Environment and clock access supplied by the host.
pub trait ValueSource: Send + Sync {
    fn env(&self, name: &str) -> Option<String>;

    fn now_unix_seconds(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(i64::MAX)
    }
}

impl ValueSource for BTreeMap<String, String> {
    fn env(&self, name: &str) -> Option<String> {
        self.get(name).cloned()
    }
}

/// Freezes environment lookups and time for the duration of one resolution so repeated
/// queries inside the same resolution observe one consistent snapshot.
pub(crate) struct ResolutionValues<'a> {
    source: &'a dyn ValueSource,
    environment: Mutex<BTreeMap<String, Option<String>>>,
    now: i64,
}

impl<'a> ResolutionValues<'a> {
    pub(crate) fn new(source: &'a dyn ValueSource) -> Self {
        Self {
            source,
            environment: Mutex::new(BTreeMap::new()),
            now: source.now_unix_seconds(),
        }
    }
}

impl ValueSource for ResolutionValues<'_> {
    fn env(&self, name: &str) -> Option<String> {
        self.environment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(name.to_string())
            .or_insert_with(|| self.source.env(name))
            .clone()
    }

    fn now_unix_seconds(&self) -> i64 {
        self.now
    }
}

/// A parsed template segment: literal text or a referenced variable name.
enum TemplatePart {
    Literal(String),
    Variable(String),
}

/// Expands `$NAME` / `${NAME}` references against `overlay` (first) and the host environment.
///
/// `$$` yields `$` and `$!` yields `!`. A `${...}` body that is not a valid variable name is
/// kept verbatim, as is a `$` without a closing brace or name. When any referenced variable is
/// missing the whole template resolves to `None`, so an unexpanded reference is never sent as a
/// credential.
pub fn resolve_template(
    raw: &str,
    overlay: Option<&BTreeMap<String, String>>,
    values: &dyn ValueSource,
) -> Option<String> {
    let parts = parse_template(raw);
    let mut out = String::with_capacity(raw.len());
    for part in parts {
        match part {
            TemplatePart::Literal(text) => out.push_str(&text),
            TemplatePart::Variable(name) => {
                let value = overlay
                    .and_then(|overlay| overlay.get(&name).cloned())
                    .or_else(|| values.env(&name))?;
                out.push_str(&value);
            }
        }
    }
    Some(out)
}

/// Expands every header value; entries that reference a missing variable are dropped.
pub fn resolve_headers(
    headers: &BTreeMap<String, String>,
    overlay: Option<&BTreeMap<String, String>>,
    values: &dyn ValueSource,
) -> BTreeMap<String, String> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            resolve_template(value, overlay, values).map(|resolved| (name.clone(), resolved))
        })
        .collect()
}

fn parse_template(raw: &str) -> Vec<TemplatePart> {
    let mut parts: Vec<TemplatePart> = Vec::new();
    let bytes = raw.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        let Some(offset) = raw[index..].find('$') else {
            push_literal(&mut parts, &raw[index..]);
            break;
        };
        let dollar = index + offset;
        push_literal(&mut parts, &raw[index..dollar]);
        let after = dollar + 1;
        match bytes.get(after).copied() {
            Some(b'$') | Some(b'!') => {
                push_literal(&mut parts, &raw[after..after + 1]);
                index = after + 1;
            }
            Some(b'{') => {
                if let Some(end_rel) = raw[after + 1..].find('}') {
                    let end = after + 1 + end_rel;
                    let name = &raw[after + 1..end];
                    if is_env_name(name) {
                        parts.push(TemplatePart::Variable(name.to_string()));
                    } else {
                        push_literal(&mut parts, &raw[dollar..=end]);
                    }
                    index = end + 1;
                } else {
                    push_literal(&mut parts, "$");
                    index = after;
                }
            }
            _ => {
                if let Some(name) = env_name_prefix(&raw[after..]) {
                    parts.push(TemplatePart::Variable(name.to_string()));
                    index = after + name.len();
                } else {
                    push_literal(&mut parts, "$");
                    index = after;
                }
            }
        }
    }
    parts
}

fn push_literal(parts: &mut Vec<TemplatePart>, value: &str) {
    if value.is_empty() {
        return;
    }
    if let Some(TemplatePart::Literal(existing)) = parts.last_mut() {
        existing.push_str(value);
    } else {
        parts.push(TemplatePart::Literal(value.to_string()));
    }
}

fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(ch) if ch.is_ascii_alphabetic() || ch == '_' => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn env_name_prefix(input: &str) -> Option<&str> {
    let mut chars = input.char_indices();
    match chars.next() {
        Some((_, ch)) if ch.is_ascii_alphabetic() || ch == '_' => {}
        _ => return None,
    }
    let end = chars
        .find(|(_, ch)| !(ch.is_ascii_alphanumeric() || *ch == '_'))
        .map(|(index, _)| index)
        .unwrap_or(input.len());
    Some(&input[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn expands_braced_and_bare_variables_with_escapes() {
        let source = env(&[("API_KEY", "sk-live"), ("NAME", "host")]);
        assert_eq!(
            resolve_template("$API_KEY", None, &source).as_deref(),
            Some("sk-live")
        );
        assert_eq!(
            resolve_template("Bearer ${API_KEY}/$NAME", None, &source).as_deref(),
            Some("Bearer sk-live/host")
        );
        assert_eq!(
            resolve_template("$$API_KEY $!API_KEY", None, &source).as_deref(),
            Some("$API_KEY !API_KEY")
        );
        assert_eq!(
            resolve_template("prefix-$API_KEY_SUFFIX", None, &source).as_deref(),
            None,
            "the greedy bare name consumes the suffix"
        );
    }

    #[test]
    fn keeps_invalid_braced_names_and_unclosed_dollar_literal() {
        let source = env(&[("OK", "value")]);
        assert_eq!(
            resolve_template("${123} ${} $", None, &source).as_deref(),
            Some("${123} ${} $")
        );
        assert_eq!(
            resolve_template("${UNCLOSED", None, &source).as_deref(),
            Some("${UNCLOSED")
        );
        assert_eq!(
            resolve_template("${ OK }", None, &source).as_deref(),
            Some("${ OK }")
        );
    }

    #[test]
    fn missing_reference_fails_whole_template_and_overlay_wins() {
        let source = env(&[("PRESENT", "from-env"), ("OVERLAY", "ignored")]);
        assert_eq!(resolve_template("$PRESENT-$MISSING", None, &source), None);
        let overlay = env(&[("OVERLAY", "from-overlay")]);
        assert_eq!(
            resolve_template("${PRESENT}-${OVERLAY}", Some(&overlay), &source).as_deref(),
            Some("from-env-from-overlay")
        );
        let overlay = env(&[("PRESENT", "from-overlay")]);
        assert_eq!(
            resolve_template("$PRESENT", Some(&overlay), &source).as_deref(),
            Some("from-overlay")
        );
    }

    #[test]
    fn headers_drop_entries_with_missing_variables() {
        let source = env(&[("TOKEN", "abc")]);
        let headers = BTreeMap::from([
            ("authorization".to_string(), "Bearer $TOKEN".to_string()),
            ("x-broken".to_string(), "$MISSING".to_string()),
        ]);
        let resolved = resolve_headers(&headers, None, &source);
        assert_eq!(
            resolved,
            BTreeMap::from([("authorization".to_string(), "Bearer abc".to_string())])
        );
    }

    #[test]
    fn resolution_values_freezes_environment_and_time() {
        struct CountingSource {
            calls: Mutex<usize>,
        }
        impl ValueSource for CountingSource {
            fn env(&self, name: &str) -> Option<String> {
                *self.calls.lock().unwrap() += 1;
                (name == "NAME").then(|| "value".to_string())
            }
            fn now_unix_seconds(&self) -> i64 {
                42
            }
        }
        let source = CountingSource {
            calls: Mutex::new(0),
        };
        let frozen = ResolutionValues::new(&source);
        assert_eq!(frozen.env("NAME").as_deref(), Some("value"));
        assert_eq!(frozen.env("NAME").as_deref(), Some("value"));
        assert_eq!(*source.calls.lock().unwrap(), 1);
        assert_eq!(frozen.now_unix_seconds(), 42);
    }
}
