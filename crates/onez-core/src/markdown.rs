//! A small Markdown parser for rendering assistant replies.
//!
//! It is intentionally compact: headings, paragraphs, fenced code blocks, lists, tables,
//! blockquotes, horizontal rules, and inline bold / italic / code / links. Anything unknown
//! stays text.

/// A block-level Markdown element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Heading { level: u8, text: String },
    Paragraph(String),
    Code { lang: String, code: String },
    List { ordered: bool, start: u64, items: Vec<String> },
    Table {
        headers: Vec<String>,
        aligns: Vec<TableAlign>,
        rows: Vec<Vec<String>>,
    },
    Quote(String),
    Rule,
}

/// Column alignment of a Markdown table (`:---`, `:---:`, `---:`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableAlign {
    Left,
    Center,
    Right,
}

/// An inline span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inline {
    Text(String),
    Bold(String),
    Italic(String),
    Code(String),
    Link { text: String, url: String },
}

fn fence_prefix(line: &str) -> Option<(&str, Option<&str>)> {
    let trimmed = line.trim_start();
    let ticks = trimmed.chars().take_while(|c| *c == '`').count();
    if ticks >= 3 {
        let rest = trimmed[ticks..].trim();
        Some((&trimmed[..ticks], Some(rest)))
    } else {
        None
    }
}

fn heading(line: &str) -> Option<(u8, String)> {
    let trimmed = line.trim_start();
    let hashes = trimmed.chars().take_while(|c| *c == '#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &trimmed[hashes..];
    if rest.is_empty() || !rest.starts_with(' ') {
        return None;
    }
    let text = rest.trim().trim_end_matches('#').trim().to_string();
    Some((hashes as u8, text))
}

fn is_rule(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.len() < 3 {
        return false;
    }
    let first = trimmed.chars().next().unwrap();
    matches!(first, '-' | '*' | '_')
        && trimmed.chars().all(|c| c == first || c == ' ')
        && trimmed.chars().filter(|c| *c == first).count() >= 3
}

fn quote_text(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix('>')?;
    Some(rest.strip_prefix(' ').unwrap_or(rest).to_string())
}

fn list_item(line: &str) -> Option<(bool, u64, String)> {
    let trimmed = line.trim_start();
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return Some((false, 0, trimmed[2..].trim().to_string()));
    }
    let digits = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 && digits <= 4 {
        let rest = &trimmed[digits..];
        if let Some(after) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            let start = trimmed[..digits].parse::<u64>().unwrap_or(1);
            return Some((true, start, after.trim().to_string()));
        }
    }
    None
}

fn is_block_start(line: &str) -> bool {
    fence_prefix(line).is_some()
        || heading(line).is_some()
        || is_rule(line)
        || quote_text(line).is_some()
        || list_item(line).is_some()
}

/// Splits a table row into trimmed cells; `None` when the line has no pipe at all.
fn table_row(line: &str) -> Option<Vec<String>> {
    let trimmed = line.trim();
    if !trimmed.contains('|') {
        return None;
    }
    let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let cells: Vec<String> = inner.split('|').map(|cell| cell.trim().to_string()).collect();
    if cells.is_empty() {
        None
    } else {
        Some(cells)
    }
}

/// Parses a table delimiter row (`| --- | :---: | ---: |`) into column alignments.
fn table_delimiter(line: &str) -> Option<Vec<TableAlign>> {
    let cells = table_row(line)?;
    let mut aligns = Vec::with_capacity(cells.len());
    for cell in &cells {
        let cell = cell.trim();
        let core = cell.strip_prefix(':').unwrap_or(cell);
        let core = core.strip_suffix(':').unwrap_or(core);
        if core.is_empty() || !core.chars().all(|c| c == '-') {
            return None;
        }
        let left = cell.starts_with(':');
        let right = cell.ends_with(':');
        aligns.push(match (left, right) {
            (true, true) => TableAlign::Center,
            (false, true) => TableAlign::Right,
            _ => TableAlign::Left,
        });
    }
    if aligns.is_empty() {
        None
    } else {
        Some(aligns)
    }
}

/// Whether `lines[index]` starts a Markdown table (header row + matching delimiter row).
fn is_table_start(lines: &[&str], index: usize) -> bool {
    let Some(header) = table_row(lines[index]) else {
        return false;
    };
    let Some(aligns) = lines.get(index + 1).and_then(|line| table_delimiter(line)) else {
        return false;
    };
    !header.is_empty() && header.len() == aligns.len()
}

/// Joins two soft-wrapped lines; CJK text is joined without an inserted space.
fn join_soft(a: &mut String, b: &str) {
    let last = a.chars().last();
    let first = b.chars().next();
    let need_space = matches!((last, first), (Some(l), Some(f)) if l.is_ascii_alphanumeric() && f.is_ascii_alphanumeric());
    if need_space {
        a.push(' ');
    }
    a.push_str(b);
}

/// Parses Markdown into blocks.
pub fn parse_blocks(text: &str) -> Vec<Block> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.lines().collect();
    let mut blocks = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        // Fenced code block.
        if let Some((ticks, lang)) = fence_prefix(line) {
            let fence_len = ticks.len();
            let lang = lang.unwrap_or("").trim().to_string();
            let mut code_lines: Vec<&str> = Vec::new();
            i += 1;
            while i < lines.len() {
                let candidate = lines[i];
                let trimmed = candidate.trim_start();
                let closing = trimmed.chars().take_while(|c| *c == '`').count() >= fence_len
                    && trimmed.trim_start_matches('`').trim().is_empty();
                if closing {
                    i += 1;
                    break;
                }
                code_lines.push(candidate);
                i += 1;
            }
            blocks.push(Block::Code {
                lang,
                code: code_lines.join("\n").trim_end().to_string(),
            });
            continue;
        }
        // Heading.
        if let Some((level, text)) = heading(line) {
            blocks.push(Block::Heading { level, text });
            i += 1;
            continue;
        }
        // Horizontal rule.
        if is_rule(line) {
            blocks.push(Block::Rule);
            i += 1;
            continue;
        }
        // Markdown table.
        if is_table_start(&lines, i) {
            let headers = table_row(line).unwrap_or_default();
            let aligns = table_delimiter(lines[i + 1]).unwrap_or_default();
            let columns = headers.len();
            let mut rows = Vec::new();
            i += 2;
            while i < lines.len() {
                let candidate = lines[i];
                if candidate.trim().is_empty() {
                    break;
                }
                if is_block_start(candidate) {
                    break;
                }
                let Some(cells) = table_row(candidate) else {
                    break;
                };
                let mut row = cells;
                row.resize(columns, String::new());
                rows.push(row);
                i += 1;
            }
            blocks.push(Block::Table {
                headers,
                aligns,
                rows,
            });
            continue;
        }
        // Blockquote.
        if quote_text(line).is_some() {
            let mut paragraph = String::new();
            while i < lines.len() {
                if let Some(inner) = quote_text(lines[i]) {
                    if !inner.trim().is_empty() {
                        join_soft(&mut paragraph, inner.trim());
                    }
                    i += 1;
                } else if lines[i].trim().is_empty() {
                    // A blank line ends the quote unless the next line is also quoted.
                    if i + 1 < lines.len() && quote_text(lines[i + 1]).is_some() {
                        paragraph.push('\n');
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }
            blocks.push(Block::Quote(paragraph));
            continue;
        }
        // Lists.
        if let Some((ordered, start, first)) = list_item(line) {
            let mut items = vec![first];
            i += 1;
            while i < lines.len() {
                let candidate = lines[i];
                if candidate.trim().is_empty() {
                    break;
                }
                if let Some((next_ordered, _, next_item)) = list_item(candidate) {
                    if next_ordered == ordered {
                        items.push(next_item);
                        i += 1;
                        continue;
                    }
                    break;
                }
                // Indented continuation of the previous item.
                if candidate.starts_with("  ") || candidate.starts_with('\t') {
                    let trimmed = candidate.trim();
                    if let Some(last) = items.last_mut() {
                        if last.is_empty() {
                            *last = trimmed.to_string();
                        } else {
                            last.push('\n');
                            last.push_str(trimmed);
                        }
                    }
                    i += 1;
                    continue;
                }
                break;
            }
            blocks.push(Block::List {
                ordered,
                start,
                items,
            });
            continue;
        }
        // Paragraph: gather until blank line or the start of another block.
        let mut paragraph = String::new();
        while i < lines.len() {
            let candidate = lines[i];
            if candidate.trim().is_empty() {
                break;
            }
            if !paragraph.is_empty() && (is_block_start(candidate) || is_table_start(&lines, i)) {
                break;
            }
            let trimmed = candidate.trim();
            if paragraph.is_empty() {
                paragraph.push_str(trimmed);
            } else {
                join_soft(&mut paragraph, trimmed);
            }
            i += 1;
        }
        if !paragraph.is_empty() {
            blocks.push(Block::Paragraph(paragraph));
        }
    }
    blocks
}

/// Parses inline Markdown (`**bold**`, `*italic*`, `` `code` ``, `[text](url)`).
pub fn parse_inline(text: &str) -> Vec<Inline> {
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<Inline> = Vec::new();
    let mut plain = String::new();
    let mut i = 0;

    fn push_plain(out: &mut Vec<Inline>, plain: &mut String) {
        if !plain.is_empty() {
            match out.last_mut() {
                Some(Inline::Text(existing)) => existing.push_str(plain),
                _ => out.push(Inline::Text(std::mem::take(plain))),
            }
            plain.clear();
        }
    }

    while i < chars.len() {
        let c = chars[i];
        match c {
            '`' => {
                if let Some(rel) = chars[i + 1..].iter().position(|ch| *ch == '`') {
                    let end = i + 1 + rel;
                    if end > i + 1 {
                        push_plain(&mut out, &mut plain);
                        let code: String = chars[i + 1..end].iter().collect();
                        out.push(Inline::Code(code));
                        i = end + 1;
                        continue;
                    }
                }
                plain.push(c);
                i += 1;
            }
            '*' | '_' => {
                let double = i + 1 < chars.len() && chars[i + 1] == c;
                if double {
                    let mut j = i + 2;
                    let mut found = None;
                    while j + 1 < chars.len() {
                        if chars[j] == c && chars[j + 1] == c {
                            found = Some(j);
                            break;
                        }
                        j += 1;
                    }
                    if let Some(end) = found.filter(|end| *end > i + 2) {
                        let inner: String = chars[i + 2..end].iter().collect();
                        push_plain(&mut out, &mut plain);
                        out.push(Inline::Bold(inner.trim().to_string()));
                        i = end + 2;
                        continue;
                    }
                } else {
                    let next_is_space = chars.get(i + 1).is_none_or(|ch| ch.is_whitespace());
                    if !next_is_space {
                        let mut j = i + 1;
                        let mut found = None;
                        while j < chars.len() {
                            if chars[j] == c && !chars[j - 1].is_whitespace() {
                                found = Some(j);
                                break;
                            }
                            j += 1;
                        }
                        if let Some(end) = found.filter(|end| *end > i + 1) {
                            let inner: String = chars[i + 1..end].iter().collect();
                            push_plain(&mut out, &mut plain);
                            out.push(Inline::Italic(inner));
                            i = end + 1;
                            continue;
                        }
                    }
                }
                plain.push(c);
                i += 1;
            }
            '[' => {
                // [text](url)
                let mut close = None;
                let mut j = i + 1;
                while j < chars.len() {
                    if chars[j] == ']' {
                        close = Some(j);
                        break;
                    }
                    j += 1;
                }
                if let Some(close) = close {
                    if chars.get(close + 1) == Some(&'(') {
                        if let Some(rel) = chars[close + 2..].iter().position(|ch| *ch == ')') {
                            let url_end = close + 2 + rel;
                            let label: String = chars[i + 1..close].iter().collect();
                            let url: String = chars[close + 2..url_end].iter().collect();
                            if !label.trim().is_empty() && !url.trim().is_empty() {
                                push_plain(&mut out, &mut plain);
                                out.push(Inline::Link {
                                    text: label,
                                    url: url.trim().to_string(),
                                });
                                i = url_end + 1;
                                continue;
                            }
                        }
                    }
                }
                plain.push(c);
                i += 1;
            }
            _ => {
                plain.push(c);
                i += 1;
            }
        }
    }
    push_plain(&mut out, &mut plain);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headings_lists_quotes_and_rules() {
        let md = "# Title\n\nIntro paragraph\nwraps here.\n\n- one\n- two\n  continued\n\n1. first\n2. second\n\n> quoted line\n> second\n\n---\n";
        let blocks = parse_blocks(md);
        assert_eq!(
            blocks[0],
            Block::Heading {
                level: 1,
                text: "Title".into()
            }
        );
        assert_eq!(blocks[1], Block::Paragraph("Intro paragraph wraps here.".into()));
        assert_eq!(
            blocks[2],
            Block::List {
                ordered: false,
                start: 0,
                items: vec!["one".into(), "two\ncontinued".into()]
            }
        );
        assert_eq!(
            blocks[3],
            Block::List {
                ordered: true,
                start: 1,
                items: vec!["first".into(), "second".into()]
            }
        );
        assert_eq!(blocks[4], Block::Quote("quoted line second".into()));
        assert_eq!(blocks[5], Block::Rule);
    }

    #[test]
    fn parses_fenced_code_with_language() {
        let md = "before\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\nafter";
        let blocks = parse_blocks(md);
        assert_eq!(blocks.len(), 3);
        assert_eq!(
            blocks[1],
            Block::Code {
                lang: "rust".into(),
                code: "fn main() {\n    println!(\"hi\");\n}".into()
            }
        );
        assert_eq!(blocks[2], Block::Paragraph("after".into()));
    }

    #[test]
    fn parses_inline_styles() {
        let spans = parse_inline("Use `cargo test` for **bold** and *italic* see [docs](https://x.y)");
        assert_eq!(
            spans,
            vec![
                Inline::Text("Use ".into()),
                Inline::Code("cargo test".into()),
                Inline::Text(" for ".into()),
                Inline::Bold("bold".into()),
                Inline::Text(" and ".into()),
                Inline::Italic("italic".into()),
                Inline::Text(" see ".into()),
                Inline::Link {
                    text: "docs".into(),
                    url: "https://x.y".into()
                },
            ]
        );
    }

    #[test]
    fn parses_tables_with_alignment_and_trims_missing_cells() {
        let md = "| 需求 | 依赖 | 入口 |\n|---|---|:---:|\n| 终端 | 无 | `cargo install rpi-cli` |\n| 内嵌 | `rpi-agent` |\n| 扩展 | 很多 | 四个 | 多出来的忽略 |\n\nafter";
        let blocks = parse_blocks(md);
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            blocks[0],
            Block::Table {
                headers: vec!["需求".into(), "依赖".into(), "入口".into()],
                aligns: vec![TableAlign::Left, TableAlign::Left, TableAlign::Center],
                rows: vec![
                    vec!["终端".into(), "无".into(), "`cargo install rpi-cli`".into()],
                    vec!["内嵌".into(), "`rpi-agent`".into(), "".into()],
                    vec!["扩展".into(), "很多".into(), "四个".into()],
                ],
            }
        );
        assert_eq!(blocks[1], Block::Paragraph("after".into()));
        // Pipe text without a delimiter row stays a plain paragraph.
        let plain = parse_blocks("a | b\nc | d");
        assert_eq!(plain, vec![Block::Paragraph("a | b c | d".into())]);
        // Alignments parse colon forms.
        assert_eq!(
            table_delimiter("| :--- | :---: | ---: |").unwrap(),
            vec![TableAlign::Left, TableAlign::Center, TableAlign::Right]
        );
        assert!(table_delimiter("| a | b |").is_none());
    }

    #[test]
    fn cjk_soft_wrap_joins_without_space() {
        let blocks = parse_blocks("第一行\n第二行");
        assert_eq!(blocks, vec![Block::Paragraph("第一行第二行".into())]);
        // Unmatched markers stay literal.
        assert_eq!(
            parse_inline("a * b and [x"),
            vec![Inline::Text("a * b and [x".into())]
        );
    }
}
