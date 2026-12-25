//! `Debug` 输出中的密钥脱敏：`api_key` 只显示存在与否，敏感请求头值替换为占位符。

use std::collections::BTreeMap;
use std::fmt;

/// 对请求头映射的 Debug 视图，敏感头的值替换为 `<redacted>`。
pub(crate) struct RedactedHeaders<'a>(pub(crate) &'a BTreeMap<String, String>);

impl fmt::Debug for RedactedHeaders<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.0.iter().map(|(name, value)| {
                let value = if is_sensitive_header(name) {
                    "<redacted>"
                } else {
                    value.as_str()
                };
                (name, value)
            }))
            .finish()
    }
}

/// 请求头名是否携带凭证（大小写不敏感）。
///
/// 用子串匹配覆盖 `authorization`、`proxy-authorization`、`x-api-key`、
/// `x-goog-api-key`、`cookie`、`set-cookie`、`x-session-token` 等写法。
pub(crate) fn is_sensitive_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["authorization", "api-key", "cookie", "token", "secret"]
        .iter()
        .any(|needle| name.contains(needle))
}
