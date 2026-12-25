//! 输出截断与体积格式化：`read` 用头截断，`bash`/`powershell`/`fastsh` 用尾截断。
//!
//! 行切分只按 `\n`（不把 `\r\n` 视为两个换行），字节数按 UTF-8 计算。

/// 行数上限：超过后截断。
pub const DEFAULT_MAX_LINES: usize = 2000;
/// 字节数上限：超过后截断。
pub const DEFAULT_MAX_BYTES: usize = 50 * 1024;

/// 触发截断的约束维度。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TruncationLimit {
    Lines,
    Bytes,
}

/// 截断参数；`None` 字段回落到默认上限。
#[derive(Debug, Clone, Copy, Default)]
pub struct TruncationOptions {
    pub max_lines: Option<usize>,
    pub max_bytes: Option<usize>,
}

impl TruncationOptions {
    fn resolve(self) -> (usize, usize) {
        (
            self.max_lines.unwrap_or(DEFAULT_MAX_LINES),
            self.max_bytes.unwrap_or(DEFAULT_MAX_BYTES),
        )
    }
}

/// 截断结果与元数据，随工具结果写进 `details`。
#[derive(Debug, Clone, serde::Serialize)]
pub struct TruncationResult {
    pub content: String,
    pub truncated: bool,
    pub truncated_by: Option<TruncationLimit>,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub output_lines: usize,
    pub output_bytes: usize,
    /// 尾截断边界情形：末行自身超过字节上限，只保留其 UTF-8 合法后缀。
    pub last_line_partial: bool,
    /// 头截断边界情形：首行自身超过字节上限，结果为空串。
    pub first_line_exceeds_limit: bool,
    pub max_lines: usize,
    pub max_bytes: usize,
}

impl TruncationResult {
    fn not_truncated(
        content: String,
        total_lines: usize,
        max_lines: usize,
        max_bytes: usize,
    ) -> Self {
        let total_bytes = content.len();
        Self {
            output_bytes: total_bytes,
            output_lines: total_lines,
            content,
            truncated: false,
            truncated_by: None,
            total_lines,
            total_bytes,
            last_line_partial: false,
            first_line_exceeds_limit: false,
            max_lines,
            max_bytes,
        }
    }
}

/// 按 `\n` 切分并计数：以 `\n` 结尾时丢弃末尾空元素，空串返回 0 行。
pub fn split_lines_for_counting(content: &str) -> Vec<&str> {
    if content.is_empty() {
        return Vec::new();
    }
    let mut parts: Vec<&str> = content.split('\n').collect();
    if content.ends_with('\n') && parts.last().is_some_and(|s| s.is_empty()) {
        parts.pop();
    }
    parts
}

/// 体积文案：`"512B"`、`"(1.5)KB"` 或 `"(1.2)MB"`。
pub fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("({:.1})KB", bytes as f64 / 1024.0)
    } else {
        format!("({:.1})MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// 保留最前面的完整行，不返回半截行；首行单独超限时返回空串并标注。
pub fn truncate_head(content: &str, options: TruncationOptions) -> TruncationResult {
    let (max_lines, max_bytes) = options.resolve();
    let total_bytes = content.len();
    let lines = split_lines_for_counting(content);
    let total_lines = lines.len();

    if total_lines <= max_lines && total_bytes <= max_bytes {
        return TruncationResult::not_truncated(
            content.to_string(),
            total_lines,
            max_lines,
            max_bytes,
        );
    }

    let first_line_bytes = lines.first().map(|line| line.len()).unwrap_or(0);
    if first_line_bytes > max_bytes {
        return TruncationResult {
            content: String::new(),
            truncated: true,
            truncated_by: Some(TruncationLimit::Bytes),
            total_lines,
            total_bytes,
            output_lines: 0,
            output_bytes: 0,
            last_line_partial: false,
            first_line_exceeds_limit: true,
            max_lines,
            max_bytes,
        };
    }

    let mut output: Vec<&str> = Vec::new();
    let mut used_bytes = 0usize;
    let mut truncated_by: Option<TruncationLimit> = None;
    let upper = lines.len().min(max_lines);
    for (index, line) in lines.iter().enumerate().take(upper) {
        // 非首行需要额外 1 字节的 `\n` 分隔符。
        let line_bytes = line.len() + usize::from(index > 0);
        if used_bytes + line_bytes > max_bytes {
            truncated_by = Some(TruncationLimit::Bytes);
            break;
        }
        output.push(line);
        used_bytes += line_bytes;
    }
    if output.len() >= max_lines && used_bytes <= max_bytes {
        truncated_by = Some(TruncationLimit::Lines);
    }

    let content = output.join("\n");
    let output_bytes = content.len();
    TruncationResult {
        content,
        truncated: true,
        truncated_by,
        total_lines,
        total_bytes,
        output_lines: output.len(),
        output_bytes,
        last_line_partial: false,
        first_line_exceeds_limit: false,
        max_lines,
        max_bytes,
    }
}

/// 保留最后面的完整行；末行自身超限时保留其 UTF-8 合法后缀。
pub fn truncate_tail(content: &str, options: TruncationOptions) -> TruncationResult {
    let (max_lines, max_bytes) = options.resolve();
    let total_bytes = content.len();
    let total_lines =
        content.matches('\n').count() + usize::from(!content.is_empty() && !content.ends_with('\n'));
    if total_lines <= max_lines && total_bytes <= max_bytes {
        return TruncationResult::not_truncated(
            content.to_string(),
            total_lines,
            max_lines,
            max_bytes,
        );
    }

    // 末尾换行计入总字节，但截断预览的行之间只用分隔符连接、不额外带换行。
    let lines = content.strip_suffix('\n').unwrap_or(content);
    let mut output_lines = 0;
    let mut output_bytes = 0;
    let mut last_line_partial = false;
    for line in lines.rsplit('\n').take(max_lines.min(total_lines)) {
        let line_bytes = line.len() + usize::from(output_lines != 0);
        if output_bytes + line_bytes > max_bytes {
            if output_lines == 0 {
                output_bytes = trim_to_last_utf8_bytes(line, max_bytes).len();
                output_lines = 1;
                last_line_partial = true;
            }
            break;
        }
        output_bytes += line_bytes;
        output_lines += 1;
    }

    let truncated_by = if total_lines > max_lines && output_lines == max_lines && !last_line_partial
    {
        TruncationLimit::Lines
    } else {
        TruncationLimit::Bytes
    };
    TruncationResult {
        content: lines[lines.len() - output_bytes..].to_owned(),
        truncated: true,
        truncated_by: Some(truncated_by),
        total_lines,
        total_bytes,
        output_lines,
        output_bytes,
        last_line_partial,
        first_line_exceeds_limit: false,
        max_lines,
        max_bytes,
    }
}

/// 取尾部不超过 `max_bytes` 的字节，并对齐到 UTF-8 字符边界。
pub fn trim_to_last_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if max_bytes == 0 {
        return "";
    }
    if text.len() <= max_bytes {
        return text;
    }
    let bytes = text.as_bytes();
    let mut start = text.len() - max_bytes;
    while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
        start += 1;
    }
    if start >= bytes.len() {
        return "";
    }
    while !text.is_char_boundary(start) {
        if start == 0 {
            return "";
        }
        start -= 1;
    }
    &text[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_lines_drops_trailing_empty() {
        assert_eq!(split_lines_for_counting(""), Vec::<&str>::new());
        assert_eq!(split_lines_for_counting("a"), vec!["a"]);
        assert_eq!(split_lines_for_counting("a\nb"), vec!["a", "b"]);
        assert_eq!(split_lines_for_counting("a\nb\n"), vec!["a", "b"]);
        assert_eq!(split_lines_for_counting("a\n\n"), vec!["a", ""]);
    }

    #[test]
    fn format_size_tiers() {
        assert_eq!(format_size(0), "0B");
        assert_eq!(format_size(512), "512B");
        assert_eq!(format_size(1024), "(1.0)KB");
        assert_eq!(format_size(1536), "(1.5)KB");
        assert_eq!(format_size(1024 * 1024), "(1.0)MB");
    }

    #[test]
    fn truncate_head_under_limits_is_noop() {
        let result = truncate_head("a\nb\n", TruncationOptions::default());
        assert!(!result.truncated);
        assert_eq!(result.content, "a\nb\n");
        assert_eq!(result.output_lines, 2);
    }

    #[test]
    fn truncate_head_line_limit() {
        let text = (0..3000)
            .map(|index| format!("line{index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let result = truncate_head(&text, TruncationOptions::default());
        assert!(result.truncated);
        assert_eq!(result.truncated_by, Some(TruncationLimit::Lines));
        assert_eq!(result.output_lines, DEFAULT_MAX_LINES);
        assert!(result.content.starts_with("line0\nline1"));
    }

    #[test]
    fn truncate_head_first_line_exceeds_bytes() {
        let big = "a".repeat(DEFAULT_MAX_BYTES + 10);
        let result = truncate_head(&big, TruncationOptions::default());
        assert!(result.truncated);
        assert!(result.first_line_exceeds_limit);
        assert_eq!(result.truncated_by, Some(TruncationLimit::Bytes));
        assert!(result.content.is_empty());
    }

    #[test]
    fn truncate_tail_under_limits_is_noop() {
        let result = truncate_tail("a\nb\n", TruncationOptions::default());
        assert!(!result.truncated);
        assert_eq!(result.content, "a\nb\n");
    }

    #[test]
    fn truncate_tail_keeps_last_n_lines() {
        let text = (0..3000)
            .map(|index| format!("line{index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let result = truncate_tail(&text, TruncationOptions::default());
        assert!(result.truncated);
        assert_eq!(result.truncated_by, Some(TruncationLimit::Lines));
        assert!(result.content.contains("line2999"));
    }

    #[test]
    fn truncate_tail_partial_last_line() {
        let big = "a".repeat(DEFAULT_MAX_BYTES + 100);
        let result = truncate_tail(&big, TruncationOptions::default());
        assert!(result.truncated);
        assert!(result.last_line_partial);
        assert!(result.content.len() <= DEFAULT_MAX_BYTES);
    }

    #[test]
    fn truncate_tail_keeps_exact_byte_limited_lines_and_blank_separators() {
        let result = truncate_tail(
            "discard me\n\n猫\n",
            TruncationOptions {
                max_lines: Some(10),
                max_bytes: Some(4),
            },
        );
        assert_eq!(result.truncated_by, Some(TruncationLimit::Bytes));
        assert_eq!(result.total_lines, 3);
        assert_eq!(result.output_lines, 2);
        assert_eq!(result.output_bytes, 4);
        assert_eq!(result.content, "\n猫");
    }

    #[test]
    fn truncate_tail_marks_partial_unicode_line_as_byte_limited() {
        let result = truncate_tail(
            "first\n猫é\n",
            TruncationOptions {
                max_lines: Some(1),
                max_bytes: Some(3),
            },
        );
        assert_eq!(result.truncated_by, Some(TruncationLimit::Bytes));
        assert!(result.last_line_partial);
        assert_eq!(result.output_lines, 1);
        assert_eq!(result.content, "é");
    }

    #[test]
    fn trim_to_last_utf8_bytes_snaps_to_char_boundary() {
        let text = "aéb";
        assert_eq!(text.len(), 4);
        assert_eq!(trim_to_last_utf8_bytes(text, 3), "éb");
        assert_eq!(trim_to_last_utf8_bytes(text, 0), "");
        assert_eq!(trim_to_last_utf8_bytes(text, 10), text);
        // 多字节字符跨过边界时被整体丢弃而不是切成半个字符。
        assert_eq!(trim_to_last_utf8_bytes("中", 1), "");
        assert_eq!(trim_to_last_utf8_bytes("中", 2), "");
        assert_eq!(trim_to_last_utf8_bytes("中", 3), "中");
    }
}
