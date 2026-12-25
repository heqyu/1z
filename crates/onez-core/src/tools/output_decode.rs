//! 子进程输出流的增量解码器。
//!
//! 输出按任意大小分包到达，多字节字符可能被拆到两次读取中，逐块独立解码会产生
//! `U+FFFD`。本模块跨读保留不完整字符，并在 Windows 上于非 UTF-8 输出时回退到
//! 系统控制台代码页（如简体中文系统的 GBK）。
//!
//! 规则：
//! - 已确定为 UTF-8 的场景（非 Windows 默认、或某行整段为合法 UTF-8）直接流式输出，
//!   只保留尾部不完整字符。
//! - 存在编码歧义时，每段从首个非 ASCII 字节起全部暂存，直到 `\n`、`\r`、流结束，
//!   或暂存超过 `PENDING_LIMIT` 且 UTF-8 有效性已可判定（最多再补 3 字节凑齐被截断字符）。
//! - 判定时整段合法即按 UTF-8 解码，否则按回退编码解码；一条命令的输出里 UTF-8 行与
//!   GBK 行可以共存。

use encoding_rs::{Decoder, Encoding};

/// 暂存上限：防止没有换行的超长输出无限占用内存。
const PENDING_LIMIT: usize = 64 * 1024;

/// 单个输出流的增量解码器，stdout / stderr 各持有一个实例。
pub struct StreamDecoder {
    /// `None` 表示尚未查询 Windows 控制台代码页。
    fallback: Option<&'static Encoding>,
    /// 从所在段首个非 ASCII 字节起尚未判定的字节。
    pending: Vec<u8>,
    /// 已选定的解码器（含在暂存上限处选定 UTF-8 的情形），跨读保留不完整字符。
    legacy: Option<Decoder>,
}

impl Default for StreamDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamDecoder {
    /// 回退编码为平台控制台编码的解码器。
    pub fn new() -> Self {
        Self {
            fallback: if cfg!(windows) {
                None
            } else {
                Some(encoding_rs::UTF_8)
            },
            pending: Vec::new(),
            legacy: None,
        }
    }

    /// 回退编码显式指定为 `fallback`，便于测试。
    #[cfg(test)]
    pub fn with_fallback(fallback: &'static Encoding) -> Self {
        Self {
            fallback: Some(fallback),
            pending: Vec::new(),
            legacy: None,
        }
    }

    /// 输入一段字节，返回可立即输出的文本。
    pub fn push(&mut self, mut bytes: &[u8]) -> String {
        let mut out = String::new();
        while !bytes.is_empty() {
            let (mut line, ends_line) = match bytes.iter().position(|&b| b == b'\n' || b == b'\r') {
                Some(end) => (&bytes[..=end], true),
                None => (bytes, false),
            };
            if self.legacy.is_none() && self.fallback == Some(encoding_rs::UTF_8) {
                self.legacy = Some(encoding_rs::UTF_8.new_decoder_without_bom_handling());
            }
            if let Some(decoder) = self.legacy.as_mut() {
                decode_legacy(decoder, line, ends_line, &mut out);
                bytes = &bytes[line.len()..];
                if ends_line {
                    self.legacy = None;
                }
                continue;
            }
            if self.pending.is_empty() {
                let ascii = line
                    .iter()
                    .position(|b| !b.is_ascii())
                    .unwrap_or(line.len());
                out.push_str(std::str::from_utf8(&line[..ascii]).unwrap_or_default());
                bytes = &bytes[ascii..];
                line = &line[ascii..];
                if line.is_empty() {
                    continue;
                }
            }
            // 超过暂存上限后逐字节推进，直到 UTF-8 有效性可判定，使判定点不依赖读边界。
            let room = (PENDING_LIMIT + 1)
                .saturating_sub(self.pending.len())
                .max(1);
            let count = line.len().min(room);
            self.pending.extend_from_slice(&line[..count]);
            bytes = &bytes[count..];
            let last = ends_line && count == line.len();
            if last || (self.pending.len() > PENDING_LIMIT && utf8_decided(&self.pending)) {
                self.commit_pending(last, &mut out);
            }
        }
        out
    }

    fn commit_pending(&mut self, last: bool, out: &mut String) {
        if self.pending.is_empty() {
            return;
        }
        let encoding = if std::str::from_utf8(&self.pending).is_ok() {
            encoding_rs::UTF_8
        } else {
            *self.fallback.get_or_insert_with(console_encoding)
        };
        let mut decoder = encoding.new_decoder_without_bom_handling();
        decode_legacy(&mut decoder, &self.pending, last, out);
        self.pending.clear();
        if !last {
            self.legacy = Some(decoder);
        }
    }

    /// 输出残留字节；流结束时调用一次。
    pub fn finish(&mut self) -> String {
        let mut out = String::new();
        if let Some(mut decoder) = self.legacy.take() {
            decode_legacy(&mut decoder, &[], true, &mut out);
        } else {
            self.commit_pending(true, &mut out);
        }
        out
    }
}

/// 判定 `bytes` 是合法 UTF-8 还是已出现非法序列；只差末尾被截断的字符时返回 `false`。
fn utf8_decided(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).map_or_else(|err| err.error_len().is_some(), |_| true)
}

/// 一次性解码整段字节，供 `where` 探测等短命令使用。
pub fn decode_output(bytes: &[u8]) -> String {
    let mut decoder = StreamDecoder::new();
    let mut out = decoder.push(bytes);
    out.push_str(&decoder.finish());
    out
}

fn decode_legacy(decoder: &mut Decoder, bytes: &[u8], last: bool, out: &mut String) {
    let room = decoder
        .max_utf8_buffer_length(bytes.len())
        .unwrap_or(bytes.len() * 3 + 16);
    out.reserve(room);
    let _ = decoder.decode_to_string(bytes, out, last);
}

/// 控制台程序写入输出所用的编码。
#[cfg(windows)]
pub fn console_encoding() -> &'static Encoding {
    static ENCODING: std::sync::OnceLock<&'static Encoding> = std::sync::OnceLock::new();
    ENCODING.get_or_init(|| {
        console_code_page()
            .and_then(codepage::to_encoding)
            .unwrap_or(encoding_rs::UTF_8)
    })
}

/// 控制台程序写入输出所用的编码。
#[cfg(not(windows))]
pub fn console_encoding() -> &'static Encoding {
    encoding_rs::UTF_8
}

/// 查询系统控制台输出代码页；控制台代码页为 0 时退回系统 ANSI 代码页。
#[cfg(windows)]
fn console_code_page() -> Option<u16> {
    let output = {
        // SAFETY: 两个查询都是无参数、只返回代码页整数的 Win32 API。
        let output = unsafe { windows_sys::Win32::System::Console::GetConsoleOutputCP() };
        let ansi = unsafe { windows_sys::Win32::Globalization::GetACP() };
        (output, ansi)
    };
    match output.0 {
        0 => u16::try_from(output.1).ok(),
        code => u16::try_from(code).ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_in_reads(decoder: &mut StreamDecoder, bytes: &[u8], read: usize) -> String {
        let mut out = String::new();
        for chunk in bytes.chunks(read) {
            out.push_str(&decoder.push(chunk));
        }
        out.push_str(&decoder.finish());
        out
    }

    fn decode_at_splits(bytes: &[u8], splits: &[usize]) -> String {
        let mut decoder = StreamDecoder::with_fallback(encoding_rs::GBK);
        let mut out = String::new();
        let mut start = 0;
        for end in splits.iter().copied().chain(std::iter::once(bytes.len())) {
            out.push_str(&decoder.push(&bytes[start..end]));
            start = end;
        }
        out.push_str(&decoder.finish());
        out
    }

    #[test]
    fn utf8_character_split_across_reads_survives() {
        let mut decoder = StreamDecoder::with_fallback(encoding_rs::GBK);
        assert_eq!(
            decode_in_reads(&mut decoder, "中文 ok\n".as_bytes(), 1),
            "中文 ok\n"
        );
        let emoji = "😀 done\n".as_bytes();
        for read in 1..=emoji.len() {
            let mut decoder = StreamDecoder::with_fallback(encoding_rs::GBK);
            assert_eq!(decode_in_reads(&mut decoder, emoji, read), "😀 done\n");
        }
    }

    #[test]
    fn gbk_character_split_across_reads_survives() {
        let mut decoder = StreamDecoder::with_fallback(encoding_rs::GBK);
        let bytes = [b'a', 0xD6, 0xD0, 0xCE, 0xC4];
        assert_eq!(decode_in_reads(&mut decoder, &bytes, 1), "a中文");
    }

    #[test]
    fn each_line_picks_its_own_encoding() {
        let mut bytes = "前\n".as_bytes().to_vec();
        bytes.extend_from_slice(&[0xD6, 0xD0, 0xCE, 0xC4, b'\n']);
        bytes.extend_from_slice("后\n".as_bytes());
        let mut decoder = StreamDecoder::with_fallback(encoding_rs::GBK);
        assert_eq!(decode_in_reads(&mut decoder, &bytes, 3), "前\n中文\n后\n");
    }

    #[test]
    fn decoding_is_independent_of_read_boundaries() {
        let ambiguous = b"\xC2\xA9\xD6\xD0\n";
        let mut mixed = "前 UTF-8\n".as_bytes().to_vec();
        mixed.extend_from_slice(b"\xC2\xA9\xD6\xD0\nprogress \xD6\xD0\r");
        mixed.extend_from_slice("后\r".as_bytes());
        mixed.extend_from_slice(b"\xE4\xB8\xAD\xE4\xB8");
        for bytes in [ambiguous.as_slice(), mixed.as_slice()] {
            let expected = decode_at_splits(bytes, &[]);
            for first in 0..=bytes.len() {
                assert_eq!(decode_at_splits(bytes, &[first]), expected, "split {first}");
                for second in first..=bytes.len() {
                    assert_eq!(
                        decode_at_splits(bytes, &[first, second]),
                        expected,
                        "splits {first}, {second}"
                    );
                }
            }
        }
        assert_eq!(decode_at_splits(ambiguous, &[]), "漏中\n");
    }

    #[test]
    fn partial_line_is_emitted_before_its_newline() {
        let mut decoder = StreamDecoder::new();
        assert_eq!(decoder.push(b"progress 50%"), "progress 50%");
        assert_eq!(decoder.push(b"\n"), "\n");
    }

    #[test]
    fn pending_limit_commits_the_encoding_until_the_next_boundary() {
        for prefix in [b"\xC2\xA9".as_slice(), b"\xC2\xA9\xD6\xD0".as_slice()] {
            let mut bytes = prefix.to_vec();
            bytes.resize(PENDING_LIMIT + 1, b'a');
            bytes.extend_from_slice(b"\xD6\xD0\n\xD6\xD0\n");
            let expected = decode_at_splits(&bytes, &[]);
            for split in [
                1,
                2,
                PENDING_LIMIT - 1,
                PENDING_LIMIT,
                PENDING_LIMIT + 1,
                PENDING_LIMIT + 2,
            ] {
                assert_eq!(
                    decode_at_splits(&bytes, &[split]),
                    expected,
                    "split {split}"
                );
            }
            let mut decoder = StreamDecoder::with_fallback(encoding_rs::GBK);
            assert_eq!(decoder.push(&bytes[..PENDING_LIMIT]), "");
            assert!(!decoder
                .push(&bytes[PENDING_LIMIT..PENDING_LIMIT + 1])
                .is_empty());
        }
    }

    #[test]
    fn pending_limit_keeps_characters_cut_by_the_limit() {
        for ch in ["é", "中", "😀"] {
            for cut in 1..ch.len() {
                let mut text = format!("é{}", "a".repeat(PENDING_LIMIT - 1 - cut));
                text.push_str(&ch.repeat(3));
                text.push('\n');
                let bytes = text.as_bytes();
                for splits in [vec![], vec![PENDING_LIMIT], vec![PENDING_LIMIT + 1]] {
                    assert_eq!(decode_at_splits(bytes, &splits), text, "{ch} cut {cut}");
                }
                let mut decoder = StreamDecoder::with_fallback(encoding_rs::GBK);
                assert_eq!(decode_in_reads(&mut decoder, bytes, 8192), text);
            }
        }
    }

    #[test]
    fn pending_limit_emits_as_soon_as_the_cut_character_is_complete() {
        for ch in ["é", "中", "😀"] {
            for cut in 1..ch.len() {
                let text = format!("é{}{ch}", "a".repeat(PENDING_LIMIT - 1 - cut));
                let bytes = text.as_bytes();
                let mut decoder = StreamDecoder::with_fallback(encoding_rs::GBK);
                assert_eq!(decoder.push(&bytes[..PENDING_LIMIT + 1]), "");
                for end in PENDING_LIMIT + 2..bytes.len() {
                    assert_eq!(decoder.push(&bytes[end - 1..end]), "");
                }
                assert_eq!(decoder.push(&bytes[bytes.len() - 1..]), text);
                assert_eq!(decoder.push(b"tail"), "tail");
                assert_eq!(decoder.finish(), "");
            }
        }
    }
}
