//! Small time, id and string helpers shared by the core.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Datelike, Local, TimeZone};

/// Current unix time in milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Generates a short, sortable, process-unique id such as `s-lq3k9a1b-7f3a`.
pub fn new_id(prefix: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let millis = now_ms() as u64;
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let salt = std::process::id() as u64;
    let mixed = millis
        .wrapping_mul(6364136223846793005)
        .wrapping_add(seq.wrapping_mul(1442695040888963407))
        ^ (salt << 17);
    format!("{prefix}-{:x}-{:04x}", millis, mixed & 0xffff)
}

/// Truncates `text` to at most `max` characters, appending `…` when cut.
pub fn truncate_chars(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let taken: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{}…", taken.trim_end())
    } else {
        taken
    }
}

/// First line of a prompt, collapsed to a single line, for use as a session title.
pub fn title_from_prompt(text: &str) -> String {
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("新任务");
    let collapsed = first.split_whitespace().collect::<Vec<_>>().join(" ");
    let title = truncate_chars(&collapsed, 32);
    if title.is_empty() {
        "新任务".to_string()
    } else {
        title
    }
}

fn local(ms: i64) -> DateTime<Local> {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .unwrap_or_else(Local::now)
}

/// Sidebar timestamp: `HH:MM` today, `昨天` yesterday, `MM-DD` this year, `YYYY-MM-DD` older.
pub fn format_list_time(ms: i64) -> String {
    let when = local(ms);
    let today = Local::now().date_naive();
    let day = when.date_naive();
    if day == today {
        when.format("%H:%M").to_string()
    } else if (today - day).num_days() == 1 {
        "昨天".to_string()
    } else if day.year() == today.year() {
        when.format("%m-%d").to_string()
    } else {
        when.format("%Y-%m-%d").to_string()
    }
}

/// Group label for the time-sorted conversation list.
pub fn time_bucket_label(ms: i64) -> &'static str {
    let day = local(ms).date_naive();
    let today = Local::now().date_naive();
    let days = (today - day).num_days();
    if days <= 0 {
        "今天"
    } else if days == 1 {
        "昨天"
    } else if days < 7 {
        "近 7 天"
    } else {
        "更早"
    }
}

/// Full timestamp for detail panes.
pub fn format_date_time(ms: i64) -> String {
    local(ms).format("%Y-%m-%d %H:%M").to_string()
}

/// Clock time `HH:MM`.
pub fn format_clock(ms: i64) -> String {
    local(ms).format("%H:%M").to_string()
}

/// Local date `YYYY-MM-DD` of a unix millisecond timestamp.
pub fn timestamp_date(ms: i64) -> String {
    local(ms).format("%Y-%m-%d").to_string()
}

/// Local date `YYYY-MM-DD`.
pub fn today_date() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

/// Local hour (0-23), used for the greeting.
pub fn current_hour() -> u32 {
    use chrono::Timelike;
    Local::now().hour()
}

/// Greeting for the current local hour.
pub fn greeting() -> &'static str {
    match current_hour() {
        5..=10 => "早上好",
        11..=13 => "中午好",
        14..=17 => "下午好",
        18..=22 => "晚上好",
        _ => "夜深了",
    }
}

/// Formats a duration as `43s`, `19m21s` or `2h5m`. Values below one second show as `1s`.
pub fn format_duration(seconds: u64) -> String {
    let seconds = seconds.max(1);
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        let minutes = seconds / 60;
        let rest = seconds % 60;
        if rest == 0 {
            format!("{minutes}m")
        } else {
            format!("{minutes}m{rest}s")
        }
    } else {
        let hours = seconds / 3600;
        let minutes = (seconds % 3600) / 60;
        if minutes == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h{minutes}m")
        }
    }
}

/// Relative time for replies: `刚刚`, `20 分钟前`, `3 小时前`, `昨天` or a date.
pub fn format_relative_time(ms: i64) -> String {
    let delta = now_ms().saturating_sub(ms);
    if delta < 60_000 {
        return "刚刚".to_string();
    }
    let minutes = delta / 60_000;
    if minutes < 60 {
        format!("{minutes} 分钟前")
    } else if minutes < 24 * 60 {
        format!("{} 小时前", minutes / 60)
    } else if minutes < 48 * 60 {
        "昨天".to_string()
    } else {
        format_list_time(ms)
    }
}

/// Formats an integer with thousands separators: `390841` becomes `390,841`.
pub fn format_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Compact token count for meters: `512`, `24.5K`, `960K`, `1M`, `1.2M`.
pub fn format_token_count(value: u64) -> String {
    const K: u64 = 1024;
    const M: u64 = 1024 * 1024;
    let compact = |scaled: f64, suffix: &str| {
        let rounded = (scaled * 10.0).round() / 10.0;
        if (rounded.fract()).abs() < f64::EPSILON {
            format!("{}{suffix}", rounded as u64)
        } else {
            format!("{rounded:.1}{suffix}")
        }
    };
    if value >= M {
        compact(value as f64 / M as f64, "M")
    } else if value >= K {
        let scaled = value as f64 / K as f64;
        // Values just below 1M round up to 1024K; show them as M instead.
        if (scaled * 10.0).round() / 10.0 >= 1024.0 {
            compact(value as f64 / M as f64, "M")
        } else {
            compact(scaled, "K")
        }
    } else {
        value.to_string()
    }
}

/// Rough token estimate for mixed CJK / ASCII text (about 4 ASCII chars or 1 CJK char per token).
pub fn estimate_tokens(text: &str) -> u64 {
    let mut tokens = 0u64;
    let mut ascii = 0u64;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            tokens += ascii.div_ceil(4) + 1;
            ascii = 0;
        }
    }
    tokens + ascii.div_ceil(4)
}

/// Percentage of a context window in use: `0.0%`, `2.4%`, `37%`, `100%`.
pub fn format_context_percent(used: u64, window: u64) -> String {
    if window == 0 {
        return "0%".to_string();
    }
    let pct = used as f64 * 100.0 / window as f64;
    if pct >= 99.95 {
        "100%".to_string()
    } else if pct < 10.0 {
        format!("{pct:.1}%")
    } else {
        format!("{pct:.0}%")
    }
}

/// Login name of the current OS user (falls back to "there").
pub fn os_user_name() -> String {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .ok()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "there".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_takes_first_line_and_caps_length() {
        assert_eq!(title_from_prompt("\n  hello   world \nsecond"), "hello world");
        let long = "a".repeat(50);
        let title = title_from_prompt(&long);
        assert_eq!(title.chars().count(), 33);
        assert!(title.ends_with('…'));
        assert_eq!(title_from_prompt("   "), "新任务");
    }

    #[test]
    fn ids_are_unique() {
        let a = new_id("s");
        let b = new_id("s");
        assert_ne!(a, b);
        assert!(a.starts_with("s-"));
    }

    #[test]
    fn formats_durations_for_process_headers() {
        assert_eq!(format_duration(0), "1s");
        assert_eq!(format_duration(43), "43s");
        assert_eq!(format_duration(60), "1m");
        assert_eq!(format_duration(1161), "19m21s");
        assert_eq!(format_duration(3600), "1h");
        assert_eq!(format_duration(7500), "2h5m");
    }

    #[test]
    fn formats_tokens_with_thousands_separators() {
        assert_eq!(format_thousands(0), "0");
        assert_eq!(format_thousands(390_841), "390,841");
        assert_eq!(format_thousands(1_000_000), "1,000,000");
        assert_eq!(format_thousands(999), "999");
    }

    #[test]
    fn formats_compact_token_counts_for_meters() {
        assert_eq!(format_token_count(0), "0");
        assert_eq!(format_token_count(512), "512");
        assert_eq!(format_token_count(1024), "1K");
        assert_eq!(format_token_count(25_088), "24.5K");
        assert_eq!(format_token_count(983_040), "960K");
        assert_eq!(format_token_count(1_048_576), "1M");
        assert_eq!(format_token_count(1_048_575), "1M");
        assert_eq!(format_token_count(1_048_000), "1023.4K");
        assert_eq!(format_token_count(999_424), "976K");
        assert_eq!(format_token_count(1_258_291), "1.2M");
    }

    #[test]
    fn estimates_tokens_for_mixed_text() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert_eq!(estimate_tokens("你好世界"), 4);
        assert_eq!(estimate_tokens("Model: 测试"), 2 + 2);
    }

    #[test]
    fn formats_context_percentages() {
        assert_eq!(format_context_percent(0, 0), "0%");
        assert_eq!(format_context_percent(0, 1_048_576), "0.0%");
        assert_eq!(format_context_percent(25_165, 1_048_576), "2.4%");
        assert_eq!(format_context_percent(390_841, 1_048_576), "37%");
        assert_eq!(format_context_percent(1_100_000, 1_048_576), "100%");
    }

    #[test]
    fn relative_time_reads_naturally() {
        let now = now_ms();
        assert_eq!(format_relative_time(now - 10_000), "刚刚");
        assert_eq!(format_relative_time(now - 20 * 60_000), "20 分钟前");
        assert_eq!(format_relative_time(now - 3 * 3_600_000), "3 小时前");
        assert_eq!(format_relative_time(now - 30 * 3_600_000), "昨天");
    }
}
