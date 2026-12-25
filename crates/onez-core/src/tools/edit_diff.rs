//! 编辑匹配与 diff 预览：BOM 与行尾保留、精确与模糊匹配、批量冲突检测与上下文提示。
//!
//! 匹配规则：
//! - 整批编辑针对同一份原始文件快照匹配，而非逐条串行套用。
//! - 只要任一编辑精确未命中且模糊串在规范化视图命中，整批切到规范化视图匹配。
//! - 空 `oldText`、未找到、多处命中、区间重叠或无实际变更都原子报错，不修改文件。
//! - 替换结果回填到原始文本，未改动区域的空白与特殊符号保持原样。

use std::borrow::Cow;
use std::fmt;
use std::ops::Range;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use similar::{DiffTag, TextDiff};
use tokio_util::sync::CancellationToken;
use unicode_normalization::char::{canonical_combining_class, compose, decompose_compatible};
use unicode_normalization::UnicodeNormalization;

use super::error::{FileError, FileErrorCode};

/// 预览生成的时间预算。
pub const DIFF_TIME_BUDGET: Duration = Duration::from_millis(250);

/// 两项输入（改前与改后文本）合计的字节上限。
pub const MAX_DIFF_INPUT_BYTES: usize = 2 * 1024 * 1024;

/// 展示 diff 与统一补丁的合计 UTF-8 体积上限。
const MAX_DIFF_OUTPUT_BYTES: usize = 256 * 1024;

/// 构造“跳过 diff”的原因标记。
pub fn diff_skipped(reason: &str) -> Value {
    json!({ "diff_skipped": reason })
}

/// 在写操作成功之后生成可选的 diff 明细。
///
/// 取消、超大或失败时只返回跳过标记，绝不把已成功的写操作变成失败。
pub async fn mutation_diff_details(
    path: String,
    old: String,
    new: String,
    cancel: &CancellationToken,
) -> Value {
    if cancel.is_cancelled() {
        return diff_skipped("cancelled");
    }
    if old.len().saturating_add(new.len()) > MAX_DIFF_INPUT_BYTES {
        return diff_skipped("content_too_large");
    }
    if old == new {
        return json!({
            "diff": "",
            "patch": "",
            "first_changed_line": null,
            "line_changes": { "added": 0, "removed": 0 },
        });
    }

    let worker_cancel = cancel.clone();
    let mut worker =
        tokio::task::spawn_blocking(move || render_mutation_preview(&path, &old, &new, &worker_cancel));
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            worker.abort();
            diff_skipped("cancelled")
        }
        result = &mut worker => match result {
            Ok(details) => details,
            Err(error) => {
                eprintln!("file mutation preview task failed: {error}");
                diff_skipped("diff_task_failed")
            }
        },
    }
}

fn render_mutation_preview(path: &str, old: &str, new: &str, cancel: &CancellationToken) -> Value {
    if cancel.is_cancelled() {
        return diff_skipped("cancelled");
    }
    let started = Instant::now();
    let deadline = started + DIFF_TIME_BUDGET;
    let parts = TextDiff::configure()
        .deadline(deadline)
        .diff_lines(old, new);
    if started.elapsed() > DIFF_TIME_BUDGET {
        return diff_skipped("timeout");
    }

    let mut added = 0;
    let mut removed = 0;
    for op in parts.ops() {
        if op.tag() != DiffTag::Equal {
            added += op.new_range().len();
            removed += op.old_range().len();
        }
    }
    let line_changes = json!({ "added": added, "removed": removed });
    let mut output = PreviewBuffer {
        text: String::new(),
        remaining: MAX_DIFF_OUTPUT_BYTES,
        started,
        cancel,
        failure: None,
    };
    let result = (|| -> Result<_, fmt::Error> {
        write_display_diff(&mut output, &parts, 4)?;
        let display = std::mem::take(&mut output.text);
        write_unified_patch(&mut output, path, old, new, &parts, Some(deadline))?;
        Ok((display, std::mem::take(&mut output.text)))
    })();
    match result {
        Ok((diff, patch)) => json!({
            "diff": diff,
            "patch": patch,
            "first_changed_line": first_changed_line(&parts),
            "line_changes": line_changes,
        }),
        Err(_) => json!({
            "diff_skipped": output.failure.unwrap_or("diff_task_failed"),
            "line_changes": line_changes,
        }),
    }
}

/// 带体积、时间与取消熔断的 diff 输出缓冲。
struct PreviewBuffer<'a> {
    text: String,
    remaining: usize,
    started: Instant,
    cancel: &'a CancellationToken,
    failure: Option<&'static str>,
}

impl fmt::Write for PreviewBuffer<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let failure = if self.cancel.is_cancelled() {
            Some("cancelled")
        } else if self.started.elapsed() > DIFF_TIME_BUDGET {
            Some("timeout")
        } else if text.len() > self.remaining {
            Some("output_too_large")
        } else {
            None
        };
        if let Some(reason) = failure {
            self.failure = Some(reason);
            return Err(fmt::Error);
        }
        self.remaining -= text.len();
        self.text.push_str(text);
        Ok(())
    }
}

/// [`strip_bom`] 的结果：被剥离的 BOM 与剩余文本。
pub struct BomResult<'a> {
    pub bom: &'static str,
    pub text: &'a str,
}

/// 剥离行首的 UTF-8 BOM，并返回被剥离的 BOM 串以便原样写回。
pub fn strip_bom(content: &str) -> BomResult<'_> {
    const BOM: &str = "\u{FEFF}";
    match content.strip_prefix(BOM) {
        Some(rest) => BomResult { bom: BOM, text: rest },
        None => BomResult {
            bom: "",
            text: content,
        },
    }
}

/// 判定主导行尾：首个 `\n` 前若为 `\r` 则为 `"\r\n"`，否则 `"\n"`。
pub fn detect_line_ending(content: &str) -> &'static str {
    let first_crlf = content.find("\r\n");
    let first_lf = content.find('\n');
    match (first_crlf, first_lf) {
        (Some(crlf), Some(lf)) if crlf <= lf => "\r\n",
        _ => "\n",
    }
}

/// 将 `\r\n` 与孤立 `\r` 统一为 `\n`。
pub fn normalize_to_lf(text: &str) -> String {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text.to_owned()
    }
}

/// 将 `\n` 还原为指定行尾。
pub fn restore_line_endings(text: &str, ending: &str) -> String {
    if ending == "\r\n" {
        text.replace('\n', "\r\n")
    } else {
        text.to_string()
    }
}

/// 规范化用于模糊匹配的视图：整串 NFKC、逐行去尾随空白、统一引号/破折号/空白。
pub fn normalize_for_fuzzy_match(text: &str) -> String {
    let nfkc: String = text.nfkc().collect();
    let mut out = String::with_capacity(nfkc.len());
    for (index, line) in nfkc.split('\n').enumerate() {
        if index != 0 {
            out.push('\n');
        }
        for c in line.trim_end().chars() {
            out.push(fuzzy_char(c));
        }
    }
    out
}

fn fuzzy_char(c: char) -> char {
    match c {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
        | '\u{2212}' => '-',
        '\u{00A0}' | '\u{2002}' | '\u{2003}' | '\u{2004}' | '\u{2005}' | '\u{2006}'
        | '\u{2007}' | '\u{2008}' | '\u{2009}' | '\u{200A}' | '\u{202F}' | '\u{205F}'
        | '\u{3000}' => ' ',
        other => other,
    }
}

/// 单次替换：原始片段与替换文本。
#[derive(Clone)]
pub struct ReplaceEdit {
    pub old_text: String,
    pub new_text: String,
}

struct MatchedEdit<'a> {
    edit_index: usize,
    match_index: usize,
    match_length: usize,
    new_text: &'a str,
}

struct NormalizedEdit {
    old_text: String,
    fuzzy_old_text: String,
    new_text: String,
    exact_match: Option<usize>,
}

/// 将一批编辑套用到 `content`，返回替换后的完整文本。
///
/// 任一编辑失败都会把全部失败原因合并后原子拒绝，原文件不受影响。
pub fn apply_edits_with_cancel(
    content: &str,
    edits: &[ReplaceEdit],
    path: &str,
    cancel: Option<&CancellationToken>,
) -> Result<(String, bool), FileError> {
    check_cancel(cancel, path)?;
    let total = edits.len();
    let normalized_content = normalize_to_lf(content);
    check_cancel(cancel, path)?;
    let fuzzy_content = normalize_for_fuzzy_match(&normalized_content);
    let mut matched_edits = Vec::with_capacity(total);
    let mut failures = EditFailures::default();
    let mut line_spans = None;
    let mut normalized_edits = Vec::with_capacity(total);
    for edit in edits {
        check_cancel(cancel, path)?;
        let old_text = normalize_to_lf(&edit.old_text);
        normalized_edits.push(NormalizedEdit {
            fuzzy_old_text: normalize_for_fuzzy_match(&old_text),
            exact_match: normalized_content.find(&old_text),
            old_text,
            new_text: normalize_to_lf(&edit.new_text),
        });
    }
    // 整批匹配视图的选择先于任何匹配结果映射到源字节：只要有一条模糊命中，
    // 所有编辑都基于规范化视图匹配。
    let mut used_fuzzy_match = false;
    for edit in &normalized_edits {
        check_cancel(cancel, path)?;
        if edit.exact_match.is_none()
            && !edit.fuzzy_old_text.trim().is_empty()
            && fuzzy_content.contains(&edit.fuzzy_old_text)
        {
            used_fuzzy_match = true;
            break;
        }
    }
    let replacement_base = if used_fuzzy_match {
        fuzzy_content.as_str()
    } else {
        normalized_content.as_str()
    };
    // 重复次数统计也统一走同一种视图。
    let duplicate_base = if used_fuzzy_match {
        Cow::Owned(normalize_for_fuzzy_match(replacement_base))
    } else {
        Cow::Borrowed(fuzzy_content.as_str())
    };
    for (index, edit) in normalized_edits.iter().enumerate() {
        check_cancel(cancel, path)?;
        if edit.old_text.is_empty() {
            failures.push(index, FileErrorCode::Invalid, || {
                empty_old_text_error(path, index, total)
            });
            continue;
        }
        let exact = if used_fuzzy_match {
            replacement_base.find(&edit.old_text)
        } else {
            edit.exact_match
        };
        let matched = exact.map(|at| (at, edit.old_text.len())).or_else(|| {
            if used_fuzzy_match && !edit.fuzzy_old_text.trim().is_empty() {
                replacement_base
                    .find(&edit.fuzzy_old_text)
                    .map(|at| (at, edit.fuzzy_old_text.len()))
            } else {
                None
            }
        });
        let Some((match_index, match_length)) = matched else {
            failures.push(index, FileErrorCode::NotFound, || {
                format!(
                    "{}{}",
                    not_found_error(path, index, total),
                    closest_match_context(&normalized_content, &edit.old_text, cancel),
                )
            });
            continue;
        };
        if !edit.fuzzy_old_text.is_empty() {
            let occurrences = duplicate_base.matches(&edit.fuzzy_old_text).count();
            if occurrences > 1 {
                failures.push(index, FileErrorCode::Invalid, || {
                    format!(
                        "{}{}",
                        duplicate_error(path, index, total, occurrences),
                        duplicate_match_context(
                            &normalized_content,
                            &fuzzy_content,
                            &edit.fuzzy_old_text
                        ),
                    )
                });
                continue;
            }
        }
        let hit = match_index..match_index + match_length;
        let span = if used_fuzzy_match {
            let (original_lines, fuzzy_lines) = line_spans.get_or_insert_with(|| {
                (
                    get_line_spans(&normalized_content),
                    get_line_spans(&fuzzy_content),
                )
            });
            let Some(span) = original_span(
                &normalized_content,
                &fuzzy_content,
                original_lines,
                fuzzy_lines,
                hit,
            ) else {
                failures.push(index, FileErrorCode::Invalid, || format!(
                    "edits[{index}].oldText does not map to a contiguous original span without splitting a normalized character in {path}. Read the original text and retry."
                ));
                continue;
            };
            span
        } else {
            hit
        };
        matched_edits.push(MatchedEdit {
            edit_index: index,
            match_index: span.start,
            match_length: span.len(),
            new_text: &edit.new_text,
        });
    }
    check_cancel(cancel, path)?;
    matched_edits.sort_unstable_by_key(|edit| (edit.match_index, edit.edit_index));
    let mut previous: Option<&MatchedEdit<'_>> = None;
    for current in &matched_edits {
        if let Some(prev) = previous {
            if prev.match_index + prev.match_length > current.match_index {
                failures
                    .indices
                    .push((prev.edit_index, FileErrorCode::Invalid));
                failures.push(current.edit_index, FileErrorCode::Invalid, || format!(
                    "edits[{}] and edits[{}] overlap in {path}. Merge them into one edit or target disjoint regions.",
                    prev.edit_index, current.edit_index
                ));
            }
            if prev.match_index + prev.match_length
                >= current.match_index + current.match_length
            {
                continue;
            }
        }
        previous = Some(current);
    }
    if failures.count > 0 {
        // 全部编辑在校验阶段对照改前快照完成；有失败项就绝不写回。
        return Err(failures.into_error(path));
    }
    check_cancel(cancel, path)?;
    // 在 LF 视图匹配，但回填到原始文件：CRLF 是唯一在 LF 视图中字节宽度会变化的行尾。
    let ending = detect_line_ending(content);
    let mut crlfs = content
        .match_indices("\r\n")
        .enumerate()
        .map(|(index, (pos, _))| pos - index)
        .peekable();
    let mut extra = 0;
    let mut raw_offset = |offset: usize| {
        while crlfs.peek().is_some_and(|&pos| pos < offset) {
            crlfs.next();
            extra += 1;
        }
        offset + extra
    };
    // 每个片段都起止于 LF 视图的边界，不会切断 CRLF；替换内容可能留下孤立 CR
    // 紧邻独立 LF，此时补一个 LF 让两个逻辑换行都保留。
    let mut new_content = String::with_capacity(content.len());
    let mut append = |chunk: &str| {
        if new_content.ends_with('\r') && chunk.starts_with('\n') {
            new_content.push('\n');
        }
        new_content.push_str(chunk);
    };
    let mut cursor = 0;
    for edit in matched_edits {
        check_cancel(cancel, path)?;
        let start = raw_offset(edit.match_index);
        let end = raw_offset(edit.match_index + edit.match_length);
        append(&content[cursor..start]);
        append(&restore_line_endings(edit.new_text, ending));
        cursor = end;
    }
    append(&content[cursor..]);
    check_cancel(cancel, path)?;
    if normalized_content == normalize_to_lf(&new_content) {
        return Err(
            FileError::new(FileErrorCode::Invalid, no_change_error(path, total)).with_path(path),
        );
    }
    Ok((new_content, used_fuzzy_match))
}

fn check_cancel(cancel: Option<&CancellationToken>, path: &str) -> Result<(), FileError> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(FileError::aborted().with_path(path));
    }
    Ok(())
}

/// 每一行的 `(起始, 结束)` 字节区间。
fn get_line_spans(content: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start = 0;
    for line in content.split_inclusive('\n') {
        let end = start + line.len();
        spans.push((start, end));
        start = end;
    }
    spans
}

/// 把规范化视图中的命中映射回原始 LF 文本的字节区间。
///
/// NFKC 会跨标量组合并重排组合音标，字形边界不一定是规范化边界，因此逐行逐字符
/// 对齐；跨行命中要求两端都落在整行边界上，避免把不相关字节并入替换区间。
fn original_span(
    content: &str,
    fuzzy: &str,
    original_lines: &[(usize, usize)],
    fuzzy_lines: &[(usize, usize)],
    span: Range<usize>,
) -> Option<Range<usize>> {
    let first = fuzzy_lines.partition_point(|&(_, end)| end <= span.start);
    let last = fuzzy_lines.partition_point(|&(_, end)| end < span.end);
    let map_line = |line: usize, start: usize, end: usize| {
        let &(fs, fe) = fuzzy_lines.get(line)?;
        let &(os, oe) = original_lines.get(line)?;
        let mapped = original_line_span(&content[os..oe], &fuzzy[fs..fe], start - fs..end - fs)?;
        Some(os + mapped.start..os + mapped.end)
    };
    if first == last {
        return map_line(first, span.start, span.end);
    }
    let start = map_line(first, span.start, fuzzy_lines[first].1)?;
    let end = map_line(last, fuzzy_lines[last].0, span.end)?;
    if start.end != original_lines[first].1 || end.start != original_lines[last].0 {
        return None;
    }
    Some(start.start..end.end)
}

#[derive(Clone)]
struct SourceChar {
    ch: char,
    span: Range<usize>,
}

/// 让每个规范化后的标量携带其源字节区间：按与规范化库相同的阶段推进
/// （兼容分解、稳定规范排序、规范组合），组合出的标量拥有全部组成源字节。
fn nfkc_with_sources(text: &str) -> Vec<SourceChar> {
    let mut decomposed = Vec::new();
    for (start, ch) in text.char_indices() {
        decompose_compatible(ch, |c| {
            decomposed.push(SourceChar {
                ch: c,
                span: start..start + ch.len_utf8(),
            })
        });
    }
    let mut run = 0;
    for index in 0..decomposed.len() {
        if canonical_combining_class(decomposed[index].ch) == 0 {
            decomposed[run..index].sort_by_key(|c| canonical_combining_class(c.ch));
            run = index + 1;
        }
    }
    decomposed[run..].sort_by_key(|c| canonical_combining_class(c.ch));

    let mut composed: Vec<SourceChar> = Vec::with_capacity(decomposed.len());
    let mut starter: Option<usize> = None;
    let mut last_class = 0;
    for token in decomposed {
        let class = canonical_combining_class(token.ch);
        if let Some(index) = starter {
            if last_class == 0 || last_class < class {
                let current = &mut composed[index];
                if let Some(ch) = compose(current.ch, token.ch) {
                    current.ch = ch;
                    current.span.start = current.span.start.min(token.span.start);
                    current.span.end = current.span.end.max(token.span.end);
                    continue;
                }
            }
        }
        if class == 0 {
            starter = Some(composed.len());
        }
        last_class = class;
        composed.push(token);
    }
    composed
}

fn original_line_span(
    original: &str,
    normalized: &str,
    hit: Range<usize>,
) -> Option<Range<usize>> {
    if original == normalized {
        return Some(hit);
    }
    let body = original.strip_suffix('\n').unwrap_or(original);
    let mut mapped = nfkc_with_sources(body);
    // 与逐行去尾随空白的顺序保持一致：先去空白，再做标点归一。
    while mapped.last().is_some_and(|c| c.ch.is_whitespace()) {
        mapped.pop();
    }
    for c in &mut mapped {
        c.ch = fuzzy_char(c.ch);
    }
    if original.ends_with('\n') {
        mapped.push(SourceChar {
            ch: '\n',
            span: body.len()..original.len(),
        });
    }
    // 与整行规范化结果不一致时放弃映射。
    if !mapped.iter().map(|c| c.ch).eq(normalized.chars()) {
        return None;
    }
    let first = normalized[..hit.start].chars().count();
    let end = first + normalized[hit].chars().count();
    let selected = mapped.get(first..end)?;
    let start = selected.iter().map(|c| c.span.start).min()?;
    let end_byte = selected.iter().map(|c| c.span.end).max()?;
    // 兼容展开会让多个输出标量共享源标量，组合会让一个输出标量跨非相邻源字节：
    // 若未选中的输出标量也占用该区间，就拒绝这次映射。
    if mapped[..first]
        .iter()
        .chain(&mapped[end..])
        .any(|c| c.span.start < end_byte && c.span.end > start)
    {
        return None;
    }
    Some(start..end_byte)
}

fn first_changed_line(parts: &TextDiff<'_, '_, '_, str>) -> Option<usize> {
    parts
        .ops()
        .iter()
        .find(|op| op.tag() != DiffTag::Equal)
        .map(|op| op.new_range().start + 1)
}

fn write_display_diff(
    out: &mut impl fmt::Write,
    parts: &TextDiff<'_, '_, '_, str>,
    context_lines: usize,
) -> fmt::Result {
    let old = parts.old_slices();
    let new = parts.new_slices();
    // 行号栏宽度按以换行结尾时实际显示的行数计算。
    let gutter_lines = |lines: &[&str]| {
        lines.len() + usize::from(lines.last().is_some_and(|line| line.ends_with('\n')))
    };
    let width = gutter_lines(old).max(gutter_lines(new)).to_string().len();
    let mut separator = "";
    let ops = parts.ops();
    for (index, op) in ops.iter().enumerate() {
        let old_range = op.old_range();
        let new_range = op.new_range();
        if op.tag() == DiffTag::Equal {
            let after_change = index > 0 && ops[index - 1].tag() != DiffTag::Equal;
            let before_change = ops
                .get(index + 1)
                .is_some_and(|next| next.tag() != DiffTag::Equal);
            if !after_change && !before_change {
                continue;
            }
            let lines = &old[old_range.clone()];
            let head = if after_change {
                context_lines.min(lines.len())
            } else {
                0
            };
            let tail = if before_change {
                context_lines.min(lines.len() - head)
            } else {
                0
            };
            write_diff_rows(
                out,
                &mut separator,
                ' ',
                old_range.start,
                &lines[..head],
                width,
            )?;
            let skip_until = lines.len() - tail;
            if head < skip_until {
                write!(out, "{separator} {:>width$} ...", "")?;
                separator = "\n";
            }
            write_diff_rows(
                out,
                &mut separator,
                ' ',
                old_range.start + skip_until,
                &lines[skip_until..],
                width,
            )?;
        } else {
            write_diff_rows(
                out,
                &mut separator,
                '-',
                old_range.start,
                &old[old_range],
                width,
            )?;
            write_diff_rows(
                out,
                &mut separator,
                '+',
                new_range.start,
                &new[new_range],
                width,
            )?;
        }
    }
    Ok(())
}

fn write_diff_rows(
    out: &mut impl fmt::Write,
    separator: &mut &str,
    sign: char,
    offset: usize,
    lines: &[&str],
    width: usize,
) -> fmt::Result {
    for (index, line) in lines.iter().enumerate() {
        let number = offset + index + 1;
        // 分词结果带行尾分隔符（含 CRLF 与孤立 CR），正文为空也代表真实的一行。
        let body = line.trim_end_matches(['\r', '\n']);
        write!(out, "{separator}{sign}{number:>width$} {body}")?;
        *separator = "\n";
    }
    Ok(())
}

fn write_unified_patch<'a>(
    out: &mut impl fmt::Write,
    path: &str,
    old: &str,
    new: &str,
    logical: &TextDiff<'a, 'a, '_, str>,
    deadline: Option<Instant>,
) -> fmt::Result {
    if !logical
        .old_slices()
        .iter()
        .chain(logical.new_slices())
        .any(|line| line.ends_with('\r'))
    {
        return write_patch_hunks(out, path, logical);
    }
    // 孤立 CR 在展示 diff 中是独立行，在统一补丁里仍是 LF 行内容的一部分，
    // 因此按物理 LF 行重新比对并保留这些字节。
    let old_lines: Vec<_> = old.split_inclusive('\n').collect();
    let new_lines: Vec<_> = new.split_inclusive('\n').collect();
    let mut config = TextDiff::configure();
    if let Some(deadline) = deadline {
        config.deadline(deadline);
    }
    let physical = config.diff_slices(&old_lines, &new_lines);
    write_patch_hunks(out, path, &physical)
}

fn write_patch_hunks<'a>(
    out: &mut impl fmt::Write,
    path: &str,
    parts: &TextDiff<'a, 'a, '_, str>,
) -> fmt::Result {
    let mut patch = parts.unified_diff();
    patch.context_radius(4);
    let mut hunks = patch.iter_hunks().peekable();
    if hunks.peek().is_some() {
        writeln!(out, "--- {path}\n+++ {path}")?;
    }
    for hunk in hunks {
        writeln!(out, "{}", hunk.header())?;
        for change in hunk.iter_changes() {
            let line = change.value();
            write!(out, "{}{line}", change.tag())?;
            if !line.ends_with('\n') {
                writeln!(out, "\n\\ No newline at end of file")?;
            }
        }
    }
    Ok(())
}

fn empty_old_text_error(path: &str, index: usize, total: usize) -> String {
    if total == 1 {
        format!("oldText must not be empty in {path}.")
    } else {
        format!("edits[{index}].oldText must not be empty in {path}.")
    }
}

fn not_found_error(path: &str, index: usize, total: usize) -> String {
    if total == 1 {
        format!(
            "Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines."
        )
    } else {
        format!(
            "Could not find edits[{index}] in {path}. The old text must match exactly including all whitespace and newlines."
        )
    }
}

fn duplicate_error(path: &str, index: usize, total: usize, occurrences: usize) -> String {
    if total == 1 {
        format!(
            "Found {occurrences} occurrences of the text in {path}. The text must be unique — include more surrounding context to disambiguate."
        )
    } else {
        format!(
            "Found {occurrences} occurrences of edits[{index}] in {path}. The text must be unique — include more surrounding context to disambiguate."
        )
    }
}

fn no_change_error(path: &str, total: usize) -> String {
    if total == 1 {
        format!(
            "No changes made to {path}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
        )
    } else {
        format!("No changes made to {path}. The replacements produced identical content.")
    }
}

// 诊断信息总量上限，包含路径与失败索引汇总。
const MAX_DIAGNOSTIC_BYTES: usize = 16 * 1024;
const MAX_FAILURE_HINTS: usize = 4;
const MAX_FAILURE_RANGES: usize = 64;

#[derive(Default)]
struct EditFailures {
    first_code: Option<FileErrorCode>,
    count: usize,
    indices: Vec<(usize, FileErrorCode)>,
    details: Vec<String>,
    details_bytes: usize,
    details_omitted: bool,
}

impl EditFailures {
    fn push(&mut self, index: usize, code: FileErrorCode, message: impl FnOnce() -> String) {
        self.first_code.get_or_insert(code);
        self.count += 1;
        self.indices.push((index, code));
        if self.count <= MAX_FAILURE_HINTS && self.details_bytes < MAX_DIAGNOSTIC_BYTES {
            let message = message();
            let bytes = message.len() + usize::from(!self.details.is_empty());
            if self.details_bytes + bytes <= MAX_DIAGNOSTIC_BYTES {
                self.details_bytes += bytes;
                self.details.push(message);
                return;
            }
        }
        self.details_omitted = true;
    }

    fn into_error(mut self, path: &str) -> FileError {
        let path = if path.len() > 4096 {
            format!("{} [path truncated]", prefix_bytes(path, 4079))
        } else {
            path.to_owned()
        };
        // 预留错误类型与展示包装的字节。
        let budget = MAX_DIAGNOSTIC_BYTES - path.len() - 64;
        const OMITTED: &str = " Additional details omitted; inspect the file before retrying.";
        let mut summary = String::new();
        if self.indices.len() > 1
            || self.details_omitted
            || self.details_bytes + OMITTED.len() > budget
        {
            self.indices
                .sort_unstable_by_key(|&(index, code)| (code.as_str(), index));
            self.indices.dedup();
            let total = self.indices.len();
            let mut shown = 0;
            summary.push_str("\nFailed edit indices: ");
            let mut ranges = self.indices.into_iter().peekable();
            let mut previous_code = None;
            for _ in 0..MAX_FAILURE_RANGES {
                let Some((start, code)) = ranges.next() else {
                    break;
                };
                if previous_code != Some(code) {
                    summary.push_str(code.as_str());
                    summary.push_str(": ");
                    previous_code = Some(code);
                }
                let mut end = start;
                while ranges
                    .peek()
                    .is_some_and(|&(index, kind)| index == end + 1 && kind == code)
                {
                    end = ranges.next().unwrap().0;
                }
                shown += end - start + 1;
                summary.push_str(&format!("edits[{start}]"));
                if start != end {
                    summary.push_str(&format!("..=edits[{end}]"));
                }
                if let Some(&(_, next_code)) = ranges.peek() {
                    summary.push_str(if next_code == code { ", " } else { "; " });
                }
            }
            if shown < total {
                summary.push_str(&format!("... and {} more", total - shown));
            }
            summary.push_str(". No edits applied.");
        }
        // 按整块丢弃诊断内容，绝不把看似可复制的原文片段截成半截。
        while self.details_bytes + summary.len() + OMITTED.len() > budget {
            let Some(detail) = self.details.pop() else {
                break;
            };
            self.details_bytes -= detail.len() + usize::from(!self.details.is_empty());
            self.details_omitted = true;
        }
        let mut message = self.details.join("\n");
        message.push_str(&summary);
        if self.details_omitted {
            message.push_str(OMITTED);
        }
        debug_assert!(message.len() <= budget);
        FileError::new(self.first_code.unwrap_or(FileErrorCode::Invalid), message).with_path(path)
    }
}

const MAX_HINT_LINES: usize = 8;
const MAX_HINT_LINE_BYTES: usize = 256;
const MAX_SEARCH_BYTES: usize = 2 * 1024 * 1024;
const MAX_SEARCH_LINES: usize = 20_000;
const MAX_CANDIDATES: usize = 2;
const MAX_SCORED_STARTS: usize = 64;

fn prefix_bytes(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// 仅用于排序的廉价行相似度：比较公共前后缀，绝不用于替换。
fn line_similarity(a: &str, b: &str) -> usize {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a == b {
        return if a.is_empty() { 30 } else { 100 };
    }
    let prefix = a.iter().zip(b).take_while(|(a, b)| a == b).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    (prefix + suffix) * 100 / a.len().max(b.len())
}

/// 至多对齐八行的窗口打分，为插入/删除一行留出惩罚余量。
fn window_scores(old: &[&str], file: &[&str]) -> [isize; MAX_HINT_LINES + 2] {
    let mut row = [0isize; MAX_HINT_LINES + 2];
    for (index, value) in row.iter_mut().enumerate().take(file.len() + 1) {
        *value = -(index as isize) * 15;
    }
    for (index, a) in old.iter().enumerate() {
        let mut next = [0isize; MAX_HINT_LINES + 2];
        next[0] = -((index + 1) as isize) * 15;
        for (j, b) in file.iter().enumerate() {
            next[j + 1] = (row[j] + line_similarity(a, b) as isize - 25)
                .max(row[j + 1] - 15)
                .max(next[j] - 15);
        }
        row = next;
    }
    row
}

/// 有界的廉价预筛：完全相同的锚点行得分最高，否则比较两端至多 16 字节。
fn anchor_score(a: &str, b: &str) -> usize {
    if a == b {
        return 100;
    }
    let a = a.as_bytes();
    let b = b.as_bytes();
    let prefix = a.iter().zip(b).take(16).take_while(|(a, b)| a == b).count();
    let suffix = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take(16)
        .take_while(|(a, b)| a == b)
        .count();
    prefix + suffix
}

fn candidate_starts(old: &[&str], file: &[&str], cancel: Option<&CancellationToken>) -> Vec<usize> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;
    if file.len() <= MAX_SCORED_STARTS {
        return (0..file.len()).collect();
    }
    // 小顶堆只保留最好的起止位置；同分时偏向更靠前的行，工作量上限固定不依赖计时。
    let mut best = BinaryHeap::with_capacity(MAX_SCORED_STARTS + 1);
    let interior = if old.len() > 2 {
        &old[1..old.len() - 1]
    } else {
        &[]
    };
    let agreements: Vec<u8> = if interior.is_empty() {
        Vec::new()
    } else {
        file.iter()
            .map(|line| {
                interior
                    .iter()
                    .enumerate()
                    .fold(0, |mask, (index, old_line)| {
                        mask | if line == old_line { 1 << index } else { 0 }
                    })
            })
            .collect()
    };
    for (start, line) in file.iter().enumerate() {
        if start % 256 == 0 && cancel.is_some_and(CancellationToken::is_cancelled) {
            return Vec::new();
        }
        let first = anchor_score(old[0], line);
        let last = if old.len() > 1 {
            let expected = start + old.len() - 1;
            (expected.saturating_sub(1)..=expected + 1)
                .filter_map(|index| file.get(index))
                .map(|line| anchor_score(old[old.len() - 1], line))
                .max()
                .unwrap_or(0)
        } else {
            0
        };
        let interior_score = if agreements.is_empty() {
            0
        } else {
            agreements[start..(start + old.len() + 1).min(file.len())]
                .iter()
                .fold(0u8, |mask, line| mask | line)
                .count_ones() as usize
                * 100
        };
        let key = Reverse((first + last + interior_score, Reverse(start)));
        if best.len() < MAX_SCORED_STARTS {
            best.push(key);
        } else if best.peek().is_some_and(|worst| key < *worst) {
            best.pop();
            best.push(key);
        }
    }
    let mut starts: Vec<_> = best
        .into_iter()
        .map(|Reverse((_, Reverse(start)))| start)
        .collect();
    starts.sort_unstable();
    starts
}

/// 未命中时给出最接近的原文片段与行号，避免模型盲猜重试。
fn closest_match_context(
    content: &str,
    old_text: &str,
    cancel: Option<&CancellationToken>,
) -> String {
    use fmt::Write as _;
    let old: Vec<_> = old_text.lines().take(MAX_HINT_LINES).collect();
    let search = prefix_bytes(content, MAX_SEARCH_BYTES);
    let file: Vec<_> = search.lines().take(MAX_SEARCH_LINES).collect();
    if old.is_empty() || file.is_empty() {
        return "\nNo nearby nonempty region to show. Read the file before retrying.".into();
    }
    let old_rank: Vec<_> = old
        .iter()
        .map(|line| prefix_bytes(line.trim(), MAX_HINT_LINE_BYTES))
        .collect();
    let file_rank: Vec<_> = file
        .iter()
        .map(|line| prefix_bytes(line.trim(), MAX_HINT_LINE_BYTES))
        .collect();
    let starts = candidate_starts(&old_rank, &file_rank, cancel);
    let mut candidates: Vec<(isize, usize, usize)> = Vec::new();
    for start in starts {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return String::new();
        }
        let max_len = (old.len() + 1).min(file.len() - start);
        let scores = window_scores(&old_rank, &file_rank[start..start + max_len]);
        let min_len = old.len().saturating_sub(1).max(1);
        for (len, score) in scores.iter().enumerate().take(max_len + 1).skip(min_len) {
            let end = start + len;
            let score = *score;
            let item = (score, start, end);
            if candidates
                .iter()
                .any(|&(other_score, a, b)| start < b && a < end && other_score >= score)
            {
                continue;
            }
            candidates.retain(|&(_, a, b)| start >= b || a >= end);
            candidates.push(item);
            candidates
                .sort_by_key(|&(score, start, _)| (std::cmp::Reverse(score), start));
            candidates.truncate(MAX_CANDIDATES);
        }
    }
    let mut out = String::new();
    if candidates.is_empty() {
        out.push_str("\nNo close region found; read the current file before retrying.");
    }
    // 弱匹配仍有参考价值，但不能让它看起来可以直接采用，因此只展示最靠前的一条。
    if candidates.first().is_some_and(|&(score, _, _)| score < 0) {
        candidates.truncate(1);
        out.push_str(
            "\nNo close match found; the nearest region is a weak hint. Read before retrying.",
        );
    } else {
        candidates.retain(|&(score, _, _)| score >= 0);
    }
    for (_, start, end) in candidates {
        let region = &file[start..end];
        let _ = write!(
            out,
            "\n  --> lines {}-{}: possible nearby match (verify the intended target)",
            start + 1,
            end
        );
        if old.len() == region.len() && old.iter().zip(region).all(|(a, b)| a.trim() == b.trim()) {
            out.push_str("\n  Difference: whitespace/indentation differs.");
        } else if old.len() > region.len() {
            out.push_str("\n  Difference: possible missing line in file.");
        } else if old.len() < region.len() {
            out.push_str("\n  Difference: possible extra line in file.");
        } else {
            out.push_str("\n  Difference: line text differs.");
        }
        let old_short: Vec<_> = old
            .iter()
            .map(|line| prefix_bytes(line, MAX_HINT_LINE_BYTES))
            .collect();
        let file_short: Vec<_> = region
            .iter()
            .map(|line| prefix_bytes(line, MAX_HINT_LINE_BYTES))
            .collect();
        let diff = TextDiff::from_slices(&old_short, &file_short);
        let mut changes = diff
            .iter_all_changes()
            .filter(|change| change.tag() != similar::ChangeTag::Equal);
        for change in changes.by_ref().take(8) {
            let (label, number) = if let Some(index) = change.old_index() {
                ("- oldText", index + 1)
            } else {
                ("+ file", start + change.new_index().unwrap() + 1)
            };
            let _ = write!(out, "\n    {label} {number}: {}", change.value());
        }
        if changes.next().is_some() {
            out.push_str("\n    [more differing lines omitted]");
        }
        let truncated = region.iter().any(|line| line.len() > MAX_HINT_LINE_BYTES)
            || old_text.lines().nth(MAX_HINT_LINES).is_some()
            || old.iter().any(|line| line.len() > MAX_HINT_LINE_BYTES)
            || (search.len() < content.len() && end == file.len());
        if truncated {
            out.push_str("\n  Original excerpt (truncated; read before using as oldText):");
        } else {
            out.push_str("\n  Original text (copy without the | prefix):");
        }
        for line in region {
            let _ = write!(out, "\n  | {}", prefix_bytes(line, MAX_HINT_LINE_BYTES));
            if line.len() > MAX_HINT_LINE_BYTES {
                out.push_str(" [line truncated]");
            }
        }
    }
    if search.len() < content.len() || file.len() == MAX_SEARCH_LINES {
        out.push_str("\n  Search limited to the beginning of the file; read for other regions.");
    }
    if file.len() > MAX_SCORED_STARTS {
        out.push_str("\n  Candidate scoring limited; read to inspect other regions.");
    }
    out
}

/// 多处命中时列出全部命中行号与上下文原文。
fn duplicate_match_context(content: &str, normalized: &str, needle: &str) -> String {
    const MAX_MATCHES: usize = 5;
    const MAX_LINE_CHARS: usize = 200;
    let mut line_starts = vec![0];
    line_starts.extend(normalized.match_indices('\n').map(|(index, _)| index + 1));
    let original_lines: Vec<&str> = content.split('\n').collect();
    let mut out = String::from(
        "\nMatching locations (line labels are diagnostic; do not include them in oldText):\n",
    );
    for (number, (offset, _)) in normalized.match_indices(needle).enumerate() {
        if number == MAX_MATCHES {
            out.push_str("[More matches omitted; use read to inspect the intended region.]\n");
            break;
        }
        let line = line_starts.partition_point(|start| *start <= offset) - 1;
        out.push_str(&format!("Match {} at line {}:\n", number + 1, line + 1));
        let start = line.saturating_sub(1);
        let end = (line + 2).min(original_lines.len());
        for (index, text) in original_lines.iter().enumerate().take(end).skip(start) {
            let snippet: String = text.chars().take(MAX_LINE_CHARS).collect();
            let suffix = if text.chars().nth(MAX_LINE_CHARS).is_some() {
                " [line truncated]"
            } else {
                ""
            };
            out.push_str(&format!("{}: {snippet}{suffix}\n", index + 1));
        }
    }
    out.push_str("Read the intended region and include enough surrounding text to make oldText unique before retrying.");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_to_lf_collapses_crlf_and_cr() {
        assert_eq!(normalize_to_lf("a\r\nb\rc\n"), "a\nb\nc\n");
    }

    #[test]
    fn detect_line_ending_prefers_crlf_when_first() {
        assert_eq!(detect_line_ending("a\r\nb\nc"), "\r\n");
        assert_eq!(detect_line_ending("a\nb\r\nc"), "\n");
        assert_eq!(detect_line_ending("noslash"), "\n");
    }

    #[test]
    fn strip_bom_removes_prefix() {
        let result = strip_bom("\u{FEFF}hello");
        assert_eq!(result.bom, "\u{FEFF}");
        assert_eq!(result.text, "hello");
        let plain = strip_bom("hello");
        assert_eq!(plain.bom, "");
        assert_eq!(plain.text, "hello");
    }

    #[test]
    fn applies_exact_replacement_and_preserves_crlf_and_bom() {
        let edits = [ReplaceEdit {
            old_text: "line2".into(),
            new_text: "LINE2".into(),
        }];
        let content = "\u{FEFF}line1\r\nline2\r\nline3\r\n";
        let bom = strip_bom(content);
        let ending = detect_line_ending(bom.text);
        let (mut replaced, fuzzy) =
            apply_edits_with_cancel(&normalize_to_lf(bom.text), &edits, "/x", None).unwrap();
        assert!(!fuzzy);
        replaced = format!("{}{}", bom.bom, restore_line_endings(&replaced, ending));
        assert_eq!(replaced, "\u{FEFF}line1\r\nLINE2\r\nline3\r\n");
    }

    #[test]
    fn fuzzy_match_handles_smart_quotes_and_preserves_other_bytes() {
        let content = "x=“a”; y=“b”   \n";
        let edits = [ReplaceEdit {
            old_text: "x=\"a\"".into(),
            new_text: "x=\"c\"".into(),
        }];
        let (new_content, fuzzy) = apply_edits_with_cancel(content, &edits, "/x", None).unwrap();
        assert!(fuzzy);
        assert_eq!(new_content, "x=\"c\"; y=“b”   \n");
    }

    #[test]
    fn fuzzy_match_normalizes_dashes_and_spaces() {
        let content = "a\u{2014}b\u{00A0}c\n";
        let edits = [ReplaceEdit {
            old_text: "a-b c".into(),
            new_text: "Z".into(),
        }];
        let (new_content, fuzzy) = apply_edits_with_cancel(content, &edits, "/x", None).unwrap();
        assert!(fuzzy);
        assert_eq!(new_content, "Z\n");
    }

    #[test]
    fn fuzzy_match_normalizes_nfkc_and_trailing_whitespace() {
        let content = "ﬁle   \n";
        let edits = [ReplaceEdit {
            old_text: "file".into(),
            new_text: "doc".into(),
        }];
        let (new_content, fuzzy) = apply_edits_with_cancel(content, &edits, "/x", None).unwrap();
        assert!(fuzzy);
        // 只替换命中区间，未选中的尾随空白原样保留。
        assert_eq!(new_content, "doc   \n");
        let content = "a\u{301} ａ\n";
        let edits = [
            ReplaceEdit {
                old_text: "a".into(),
                new_text: "R0".into(),
            },
            ReplaceEdit {
                old_text: "á".into(),
                new_text: "R1".into(),
            },
        ];
        let (new_content, fuzzy) = apply_edits_with_cancel(content, &edits, "/x", None).unwrap();
        assert!(fuzzy);
        assert_eq!(new_content, "R1 R0\n");
    }

    #[test]
    fn normalized_span_mapping_refuses_split_characters() {
        let edits = [ReplaceEdit {
            old_text: "f".into(),
            new_text: "bad".into(),
        }];
        assert!(apply_edits_with_cancel("ﬁ", &edits, "/x", None).is_err());
    }

    #[test]
    fn batch_matches_against_original_snapshot_not_incrementally() {
        // 第二条编辑的 oldText 是第一条替换后才出现的文本，应判为未找到。
        let content = "alpha\n";
        let edits = [
            ReplaceEdit {
                old_text: "alpha".into(),
                new_text: "beta".into(),
            },
            ReplaceEdit {
                old_text: "beta".into(),
                new_text: "gamma".into(),
            },
        ];
        let err = apply_edits_with_cancel(content, &edits, "/x", None).unwrap_err();
        assert_eq!(err.code, FileErrorCode::NotFound);
    }

    #[test]
    fn rejects_empty_missing_duplicate_overlap_and_no_change_atomically() {
        let cases: Vec<(Vec<ReplaceEdit>, FileErrorCode, &str)> = vec![
            (
                vec![ReplaceEdit {
                    old_text: String::new(),
                    new_text: "x".into(),
                }],
                FileErrorCode::Invalid,
                "must not be empty",
            ),
            (
                vec![ReplaceEdit {
                    old_text: "nope".into(),
                    new_text: "x".into(),
                }],
                FileErrorCode::NotFound,
                "Could not find",
            ),
            (
                vec![ReplaceEdit {
                    old_text: "dup".into(),
                    new_text: "x".into(),
                }],
                FileErrorCode::Invalid,
                "occurrences",
            ),
            (
                vec![
                    ReplaceEdit {
                        old_text: "overlap region".into(),
                        new_text: "A".into(),
                    },
                    ReplaceEdit {
                        old_text: "region here".into(),
                        new_text: "B".into(),
                    },
                ],
                FileErrorCode::Invalid,
                "overlap",
            ),
            (
                vec![ReplaceEdit {
                    old_text: "same".into(),
                    new_text: "same".into(),
                }],
                FileErrorCode::Invalid,
                "No changes",
            ),
        ];
        for (edits, code, needle) in cases {
            let content = match code {
                FileErrorCode::NotFound => "line1\nline2\n",
                FileErrorCode::Invalid if needle == "overlap" => "overlap region here\n",
                FileErrorCode::Invalid if needle == "No changes" => "same\n",
                FileErrorCode::Invalid if needle == "does not map" => "ﬁ\n",
                _ => "dup\nmid\ndup\n",
            };
            let err = apply_edits_with_cancel(content, &edits, "/x", None).unwrap_err();
            assert_eq!(err.code, code, "{err}");
            assert!(err.to_string().contains(needle), "{err}");
        }
    }

    #[test]
    fn duplicate_diagnostics_report_all_matching_lines() {
        let edits = [ReplaceEdit {
            old_text: "dup".into(),
            new_text: "x".into(),
        }];
        let err = apply_edits_with_cancel("dup\nmid\ndup\n", &edits, "/x", None).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("Match 1 at line 1"), "{message}");
        assert!(message.contains("Match 2 at line 3"), "{message}");
        assert!(message.contains("2: mid"), "{message}");
    }

    #[test]
    fn reports_missing_duplicate_and_overlap_in_one_batch() {
        let edits = ["missing", "dup", "one\ntwo", "two\nthree"].map(|old| ReplaceEdit {
            old_text: old.into(),
            new_text: "changed".into(),
        });
        let error = apply_edits_with_cancel("dup\ndup\none\ntwo\nthree\n", &edits, "/x", None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("Could not find edits[0]"), "{error}");
        assert!(error.contains("2 occurrences of edits[1]"), "{error}");
        assert!(error.contains("edits[2] and edits[3] overlap"), "{error}");
        assert!(error.contains("No edits applied"), "{error}");
    }

    #[test]
    fn closest_context_shows_indentation_and_missing_line() {
        let hint = closest_match_context("first\n\tstart()  \nlast\n", "    start()", None);
        assert!(hint.contains("lines 2-2"), "{hint}");
        assert!(hint.contains("whitespace/indentation"), "{hint}");
        assert!(hint.contains("| \tstart()  "), "{hint}");
        let hint =
            closest_match_context("first\nalpha\nomega\nlast\n", "alpha\nmissing\nomega", None);
        assert!(hint.contains("lines 2-3"), "{hint}");
        assert!(hint.contains("missing line"), "{hint}");
        assert!(hint.contains("- oldText 2: missing"), "{hint}");
        assert!(hint.contains("| alpha\n  | omega"), "{hint}");
    }

    #[test]
    fn diagnostics_cap_output_and_keep_failure_indices() {
        let content = format!("key={}\n", "界".repeat(1000)).repeat(24);
        let hint = closest_match_context(&content, "key=other", None);
        assert!(hint.len() < 12_000);
        assert!(hint.matches("possible nearby match").count() <= MAX_CANDIDATES);
        assert!(hint.contains("[line truncated]"), "{hint}");
        assert!(!hint.contains("Original text (copy"), "{hint}");
        let edits = (0..50)
            .map(|index| ReplaceEdit {
                old_text: format!("key=other{index}"),
                new_text: "changed".into(),
            })
            .collect::<Vec<_>>();
        let error = apply_edits_with_cancel(&content, &edits, "/x", None).unwrap_err();
        assert!(error.to_string().len() <= MAX_DIAGNOSTIC_BYTES);
        assert!(error.message.contains("edits[0]..=edits[49]"), "{error}");
        assert!(
            error.message.contains("Additional details omitted"),
            "{error}"
        );
        assert_eq!(error.code, FileErrorCode::NotFound);
    }

    #[test]
    fn candidate_scoring_has_a_fixed_work_limit() {
        let old = ["first", "middle", "last"];
        let mut file = vec!["unrelated"; MAX_SEARCH_LINES];
        file[10000..10003].copy_from_slice(&old);
        let starts = candidate_starts(&old, &file, None);
        assert_eq!(starts.len(), MAX_SCORED_STARTS);
        assert!(starts.contains(&10000));
        let token = CancellationToken::new();
        token.cancel();
        assert!(candidate_starts(&old, &file, Some(&token)).is_empty());
    }

    #[test]
    fn cancellation_aborts_before_writing() {
        let token = CancellationToken::new();
        token.cancel();
        let edits = [ReplaceEdit {
            old_text: "line2".into(),
            new_text: "LINE2".into(),
        }];
        let err = apply_edits_with_cancel("line1\nline2\n", &edits, "/x", Some(&token)).unwrap_err();
        assert_eq!(err.code, FileErrorCode::Aborted);
    }

    #[tokio::test]
    async fn oversized_input_skips_diff_without_failing() {
        let old = "a".repeat(MAX_DIFF_INPUT_BYTES);
        let new = "b".repeat(MAX_DIFF_INPUT_BYTES);
        let details = mutation_diff_details("/x".into(), old, new, &CancellationToken::new()).await;
        assert_eq!(details["diff_skipped"], "content_too_large");
    }

    #[tokio::test]
    async fn diff_details_report_changes_and_first_changed_line() {
        let details = mutation_diff_details(
            "/x".into(),
            "keep\nold one\nold two\nkeep\n".into(),
            "keep\nnew\nkeep\n".into(),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(details["diff"], " 1 keep\n-2 old one\n-3 old two\n+2 new\n 4 keep");
        assert_eq!(details["first_changed_line"], 2);
        assert_eq!(details["line_changes"]["added"], 1);
        assert_eq!(details["line_changes"]["removed"], 2);
        let patch = details["patch"].as_str().unwrap();
        assert!(patch.contains("--- /x"), "{patch}");
        assert!(patch.contains("+++ /x"), "{patch}");
        assert!(patch.contains("-old one"), "{patch}");
        assert!(patch.contains("+new"), "{patch}");
    }
}
