//! Pure display formatters, region classification, Fake-IP checks, and secret redaction.

use std::fmt::Write as _;

use crate::traffic_stats::{CivilDate, MAX_UTC_DAY, utc_date_from_unix_u64};
use crate::types::RegionCode;

/// Formats a bytes-per-second rate into `(numeric_str, unit)` matching the precision-instrument design.
#[must_use]
pub fn format_rate(bps: u64) -> (String, &'static str) {
    match bps {
        ..1024 => (bps.to_string(), "B/s"),
        1024..1_048_576 => (((bps + 512) / 1024).to_string(), "KB/s"),
        _ => {
            let mb = bps as f64 / 1_048_576.0;
            let precision = if mb >= 10.0 { 1 } else { 2 };
            (format!("{mb:.precision$}"), "MB/s")
        }
    }
}

#[must_use]
pub fn format_rate_inline(bps: u64) -> String {
    let (mut value, unit) = format_rate(bps);
    value.push(' ');
    value.push_str(unit);
    value
}

/// Compact two-line menu bar rate format starting from `K` with at most 3 significant digits
/// (e.g. `"0K"`, `"826K"`, `"12.4M"`, `"100M"`, `"1.0G"`).
#[must_use]
pub fn format_rate_compact(bps: u64) -> String {
    if bps < 1024 {
        return "0K".into();
    }
    if bps < 1000 * 1024 - 512 {
        return format!("{}K", (bps + 512) / 1024);
    }
    let mb = bps as f64 / 1_048_576.0;
    let (value, unit) = if mb < 999.5 {
        (mb, 'M')
    } else {
        (mb / 1024.0, 'G')
    };
    let tenths = (value * 10.0).round() as u64;
    if tenths < 1000 {
        format_tenths(tenths, unit)
    } else {
        format!("{}{unit}", value.round() as u64)
    }
}

pub(crate) fn format_tenths(tenths: u64, unit: char) -> String {
    let mut label = String::with_capacity(5);
    let _ = write!(label, "{}.", tenths / 10);
    label.push(char::from(b'0' + (tenths % 10) as u8));
    label.push(unit);
    label
}

fn byte_scale(bytes: u64) -> (f64, usize, &'static str) {
    match bytes {
        ..1_048_576 => (bytes as f64 / 1024.0, 0, "KB"),
        1_048_576..1_073_741_824 => (
            bytes as f64 / 1_048_576.0,
            usize::from(bytes < 100 * 1_048_576),
            "MB",
        ),
        _ => (bytes as f64 / 1_073_741_824.0, 2, "GB"),
    }
}

/// Formats cumulative byte totals into (numeric string, unit).
#[must_use]
pub fn format_bytes_parts(bytes: u64) -> (String, &'static str) {
    if bytes < 1024 {
        return (bytes.to_string(), "B");
    }
    let (value, precision, unit) = byte_scale(bytes);
    (format!("{value:.precision$}"), unit)
}

pub(crate) fn write_bytes(out: &mut String, bytes: u64) {
    if bytes < 1024 {
        let _ = write!(out, "{bytes} B");
        return;
    }
    let (value, precision, unit) = byte_scale(bytes);
    let _ = write!(out, "{value:.precision$} {unit}");
}

#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    let mut label = String::with_capacity(16);
    write_bytes(&mut label, bytes);
    label
}

#[must_use]
pub fn format_uptime(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

#[must_use]
pub fn format_duration_short(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Formats an integer with ASCII thousands separators (`1284` -> `"1,284"`).
#[must_use]
pub fn format_count(n: u64) -> String {
    let mut raw = n.to_string();
    let mut pos = raw.len();
    while pos > 3 {
        pos -= 3;
        raw.insert(pos, ',');
    }
    raw
}

/// Classifies a proxy node name into a region bucket using provider-agnostic keyword matching.
#[must_use]
pub fn classify_region(name: &str) -> RegionCode {
    node_region(name, false).0
}

#[must_use]
pub fn country_badge(name: &str) -> &'static str {
    let (region, badge) = node_region(name, true);
    badge.unwrap_or_else(|| region.badge())
}

fn node_region(name: &str, detailed: bool) -> (RegionCode, Option<&'static str>) {
    use RegionCode::*;
    let mut region = Other;
    let mut country = None;
    let bytes = name.as_bytes();
    let alnum = |i| bytes.get(i).is_some_and(u8::is_ascii_alphanumeric);
    for (i, ch) in name.char_indices() {
        if ch.is_ascii() && !ch.is_ascii_alphabetic() {
            continue;
        }
        let tail = &name[i..];
        let starts = |key: &[u8]| {
            tail.as_bytes()
                .get(..key.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(key))
        };
        let key = match ch.to_ascii_uppercase() {
            '香' if tail.starts_with("香港") => *b"HK",
            '日' if tail.starts_with("日本") => *b"JP",
            '东' if tail.starts_with("东京") => *b"JP",
            '大' if tail.starts_with("大阪") => *b"JP",
            '新' if tail.starts_with("新加坡") => *b"SG",
            '狮' if tail.starts_with("狮城") => *b"SG",
            '美' if tail.starts_with("美国") => *b"US",
            '洛' if tail.starts_with("洛杉矶") => *b"US",
            '圣' if tail.starts_with("圣何塞") => *b"US",
            '纽' if tail.starts_with("纽约") => *b"US",
            '西' if tail.starts_with("西雅图") => *b"US",
            '台' if tail.starts_with("台湾") || tail.starts_with("台北") => *b"TW",
            '英' if tail.starts_with("英国") => *b"GB",
            '伦' if tail.starts_with("伦敦") => *b"GB",
            '德' if tail.starts_with("德国") => *b"DE",
            '法' if tail.starts_with("法兰克福") => *b"DE",
            '荷' if tail.starts_with("荷兰") => *b"NL",
            '法' if tail.starts_with("法国") => *b"FR",
            '欧' if tail.starts_with("欧洲") => *b"EU",
            '🇦'..='🇿' => {
                let Some(next @ '🇦'..='🇿') = tail.chars().nth(1) else {
                    continue;
                };
                let flag = [ch, next].map(|c| b'A' + (c as u32 - '🇦' as u32) as u8);
                match &flag {
                    b"HK" | b"JP" | b"SG" | b"US" | b"TW" | b"GB" | b"DE" => flag,
                    b"NL" | b"FR" if detailed => flag,
                    _ => continue,
                }
            }
            'H' if starts(b"HONG KONG") => *b"HK",
            'J' if starts(b"JAPAN") => *b"JP",
            'T' if starts(b"TOKYO") => *b"JP",
            'S' if starts(b"SINGAPORE") => *b"SG",
            'A' if starts(b"AMERICA") => *b"US",
            'T' if starts(b"TAIWAN") => *b"TW",
            ch if ch.is_ascii() && (i == 0 || !alnum(i - 1)) && !alnum(i + 2) => {
                let Some(code) = tail.as_bytes().first_chunk::<2>() else {
                    continue;
                };
                code.map(|b| b.to_ascii_uppercase())
            }
            _ => continue,
        };
        match &key {
            b"HK" if !detailed => return (Hk, None),
            b"HK" => region = Hk,
            b"JP" => region = region.min(Jp),
            b"SG" => region = region.min(Sg),
            b"US" => region = region.min(Us),
            b"TW" => region = region.min(Tw),
            b"GB" | b"UK" if detailed => return (Eu, Some("GB")),
            b"DE" if detailed => country = Some("DE"),
            b"NL" if detailed && country != Some("DE") => country = Some("NL"),
            b"FR" if detailed && country.is_none() => country = Some("FR"),
            b"GB" | b"UK" | b"DE" | b"NL" | b"FR" | b"EU" => region = region.min(Eu),
            _ => {}
        }
    }
    (region, country)
}

/// Returns true if an IPv4 string falls in RFC 2544 benchmark range `198.18.0.0/15` (standard Fake-IP pool).
#[must_use]
pub fn is_fake_ip(ip: &str) -> bool {
    let mut parts = ip.trim().split('.').map(|part| part.parse::<u8>());
    matches!(parts.next(), Some(Ok(198)))
        && matches!(parts.next(), Some(Ok(18 | 19)))
        && matches!(parts.next(), Some(Ok(_)))
        && matches!(parts.next(), Some(Ok(_)))
        && parts.next().is_none()
}

/// Redacts a subscription URL down to `scheme://host` so tokens/paths never leak into UI, logs, or errors.
#[must_use]
pub fn redact_subscription_url(url: &str) -> String {
    let url = url.trim();
    if let Some(scheme @ ("http://" | "https://")) = crate::settings::source_scheme(url)
        && let Some(host) = subscription_host(&url[scheme.len()..])
    {
        return [scheme, host].concat();
    }
    "订阅链接".into()
}

fn subscription_host(rest: &str) -> Option<&str> {
    let authority = rest.split(['/', '?', '#', '\\']).next()?;
    authority.rsplit('@').next().filter(|host| !host.is_empty())
}

/// Keeps only the host of HTTP(S) URLs and hides node share payloads in diagnostics.
#[must_use]
pub fn redact_urls_in_text(mut input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    while let Some((start, scheme)) = find_url_scheme(input) {
        out.push_str(&input[..start]);
        let (url, tail) = input[start..].split_at(scan_url_end(&input[start..]));
        input = tail;
        if url.len() == scheme.len() {
            out.push_str(url);
        } else if matches!(scheme, "http://" | "https://") {
            if let Some(host) = subscription_host(&url[scheme.len()..]) {
                out.push_str(scheme);
                out.push_str(host);
            } else {
                out.push_str("订阅链接");
            }
        } else {
            out.push_str(scheme);
            out.push('…');
        }
    }
    out.push_str(input);
    out
}

fn find_url_scheme(text: &str) -> Option<(usize, &'static str)> {
    text.match_indices("://").find_map(|(colon, _)| {
        let end = colon + 3;
        let prefix = &text.as_bytes()[..end];
        crate::settings::source_schemes()
            .filter(|scheme| {
                prefix[end.saturating_sub(scheme.len())..].eq_ignore_ascii_case(scheme.as_bytes())
            })
            .max_by_key(|scheme| scheme.len())
            .map(|scheme| (end - scheme.len(), scheme))
    })
}

fn scan_url_end(tail: &str) -> usize {
    let (mut brackets, mut parens) = (0usize, 0usize);
    let mut end = tail.len();
    for (i, ch) in tail.char_indices() {
        match ch {
            '[' => brackets += 1,
            '(' => parens += 1,
            ']' if brackets > 0 => brackets -= 1,
            ')' if parens > 0 => parens -= 1,
            _ if ch.is_whitespace()
                || matches!(ch, ']' | ')' | '}' | '>' | '"' | '\'' | '`')
                || (!ch.is_ascii() && "，。；、：！？（）【】《》「」“”‘’".contains(ch)) =>
            {
                end = i;
                break;
            }
            _ => {}
        }
    }
    tail[..end]
        .trim_end_matches(['.', ',', ';', ':', '!'])
        .len()
}

/// Formats an RFC 3339 timestamp as a compact Chinese relative time label (e.g. `"刚刚"`, `"5 分钟前"`).
/// Passes through already-formatted display strings, and returns `"—"` for empty or epoch-zero values.
#[must_use]
pub fn format_relative_time(raw: &str, now_unix_secs: i64) -> String {
    timestamp_label(raw, now_unix_secs, "—", "")
}

fn timestamp_label(raw: &str, now: i64, unknown: &str, action: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() || raw.starts_with("0001-") || raw.starts_with("1970-") {
        return unknown.into();
    }
    let Some(ts) = parse_rfc3339_unix_secs(raw) else {
        return raw.into();
    };
    if ts <= 0 {
        return unknown.into();
    }
    let label = relative_within_month(ts, now).unwrap_or_else(|| raw[..10].to_owned());
    if action.is_empty() {
        label
    } else {
        with_action(label, action)
    }
}

pub(crate) fn with_action(mut label: String, action: &str) -> String {
    if label.contains('-') {
        label.push(' ');
    }
    label.push_str(action);
    label
}

/// [`format_relative_time`] for a Unix timestamp; older than 30 days shows the UTC date.
#[must_use]
pub fn format_relative_unix(ts: u64, now_unix_secs: u64) -> String {
    format_relative_unix_opt(ts, now_unix_secs).unwrap_or_else(|| "—".into())
}

#[must_use]
pub(crate) fn format_relative_unix_opt(ts: u64, now_unix_secs: u64) -> Option<String> {
    if ts == 0 {
        return None;
    }
    let ts_i = i64::try_from(ts).unwrap_or(i64::MAX);
    let now_i = i64::try_from(now_unix_secs).unwrap_or(i64::MAX);
    relative_within_month(ts_i, now_i).or_else(|| format_unix_date_utc(ts))
}

fn relative_within_month(ts: i64, now_unix_secs: i64) -> Option<String> {
    let delta = now_unix_secs.saturating_sub(ts);
    Some(match delta {
        ..60 => "刚刚".into(),
        60..3600 => format!("{} 分钟前", delta / 60),
        3600..86_400 => format!("{} 小时前", delta / 3600),
        86_400..172_800 => "昨天".into(),
        _ if delta < 30 * 86_400 => format!("{} 天前", delta / 86_400),
        _ => return None,
    })
}

/// Formats a rule-provider `updated_at` timestamp (e.g. `"2 小时前更新"`).
#[must_use]
pub fn format_updated_at(raw: &str, now_unix_secs: i64) -> String {
    timestamp_label(raw, now_unix_secs, "已加载", "更新")
}

/// Parses RFC 3339 / ISO-8601 timestamps like `2026-12-02T09:51:27Z` or `2026-12-02T17:51:27.123+08:00`.
#[must_use]
pub fn parse_rfc3339_unix_secs(s: &str) -> Option<i64> {
    let (timestamp, rest) = s.split_at_checked(19)?;
    let year = timestamp.get(..4)?.parse().ok()?;
    let bytes = timestamp.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[16] != b':'
    {
        return None;
    }
    let month = component(&bytes[5..7], 12)? as u8;
    let day = component(&bytes[8..10], 31)? as u8;
    if month == 0 || day == 0 {
        return None;
    }
    let time = hour_minute_secs(&bytes[11..16])?;
    let second = component(&bytes[17..19], 60)?;

    let zone = match rest.as_bytes() {
        [b'.', b'0'..=b'9', digits @ ..] => {
            let end = digits.iter().position(|b| !b.is_ascii_digit())?;
            &digits[end..]
        }
        other => other,
    };
    let offset = match zone {
        b"Z" | b"z" => 0,
        [b'+', time @ ..] => hour_minute_secs(time)?,
        [b'-', time @ ..] => -hour_minute_secs(time)?,
        _ => return None,
    };
    let days = CivilDate { year, month, day }.to_unix_days();
    Some(days * 86_400 + time + second.min(59) - offset)
}

// Preserve signed two-character forms accepted by integer parsing, including "-0".
fn component(bytes: &[u8], max: u8) -> Option<i64> {
    let value = match bytes {
        [a @ b'0'..=b'9', b @ b'0'..=b'9'] => (a - b'0') * 10 + (b - b'0'),
        [b'+', b @ b'0'..=b'9'] => b - b'0',
        [b'-', b'0'] => 0,
        _ => return None,
    };
    (value <= max).then_some(i64::from(value))
}

fn hour_minute_secs(bytes: &[u8]) -> Option<i64> {
    let (hours, minutes) = bytes.split_at_checked(2)?;
    Some(component(hours, 23)? * 3600 + component(minutes.strip_prefix(b":")?, 59)? * 60)
}

/// Formats a positive Unix timestamp (seconds since 1970-01-01 UTC) as `"YYYY-MM-DD"`.
///
/// Returns `None` for `0` (used by Clash providers to mean "never expires") or out-of-range values
/// past year `9999`.
#[must_use]
pub fn format_unix_date_utc(unix_secs: u64) -> Option<String> {
    (unix_secs > 0 && unix_secs / 86_400 <= MAX_UTC_DAY)
        .then(|| utc_date_from_unix_u64(unix_secs).to_string())
}

/// Formats a UTC day epoch (`unix_secs / 86_400`, including `0` -> `"1970-01-01"`) as `"YYYY-MM-DD"`.
#[must_use]
pub fn format_day_epoch_utc(day_epoch: u64) -> String {
    CivilDate::from_unix_days(day_epoch.min(MAX_UTC_DAY) as i64).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_labels_preserve_zero_invalid_and_calendar_fallbacks() {
        for raw in ["", "1970-x", "0001-x", "1969-12-31T23:59:59Z"] {
            assert_eq!(format_updated_at(raw, i64::MAX), "已加载");
            assert_eq!(format_relative_time(raw, i64::MAX), "—");
        }
        for raw in [
            "2024-10-01T19:40:00+24:00",
            "2026-01-02T09:1好:00Z",
            "已-更新",
        ] {
            assert_eq!(format_updated_at(raw, 1), raw);
        }
        assert_eq!(
            parse_rfc3339_unix_secs("1970-+1-+1T+1:-0:+1++1:-0"),
            Some(1)
        );
        assert_eq!(parse_rfc3339_unix_secs("1970-01-01T-1:00:00Z"), None);
        let raw = "2024-02-29T00:00:60.123+08:00";
        assert_eq!(
            parse_rfc3339_unix_secs(raw),
            parse_rfc3339_unix_secs("2024-02-28T16:00:59Z")
        );
        assert_eq!(format_updated_at(raw, i64::MAX), "2024-02-29 更新");
        assert_eq!(format_relative_time(raw, i64::MAX), "2024-02-29");
    }

    #[test]
    fn compact_units_and_redaction_preserve_boundaries() {
        assert_eq!(format_rate(1536), ("2".into(), "KB/s"));
        for (threshold, before, after) in [
            (1000 * 1024 - 512, "999K", "1.0M"),
            (1000 * 1_048_576 - 524_288, "999M", "1.0G"),
        ] {
            assert_eq!(format_rate_compact(threshold - 1), before);
            assert_eq!(format_rate_compact(threshold), after);
        }
        assert_eq!(format_rate_compact(u64::MAX), "17179869184G");
        assert_eq!(format_rate_inline(u64::MAX), "17592186044416.0 MB/s");
        assert_eq!(
            redact_urls_in_text("（HtTpS://u@[::1]/(x)） VLESS://abc!"),
            "（https://[::1]） vless://…!"
        );
        assert_eq!(
            redact_urls_in_text("HTTP:// URL https:///path"),
            "HTTP:// URL 订阅链接"
        );
    }

    #[test]
    fn formats_rates_bytes_and_counts() {
        assert_eq!(format_rate(13_002_342), ("12.4".into(), "MB/s"));
        assert_eq!(format_rate(966_656), ("944".into(), "KB/s"));
        assert_eq!(format_bytes(3_446_711_255), "3.21 GB");
        assert_eq!(format_count(1284), "1,284");
        assert_eq!(format_count(52341), "52,341");
        assert_eq!(format_uptime(3 * 3600 + 12 * 60 + 49), "03:12:49");
    }

    #[test]
    fn formats_compact_rates_from_k_without_unit_overflow() {
        const KIB: u64 = 1_024;
        const MIB: u64 = 1_048_576;

        assert_eq!(format_rate_compact(0), "0K");
        assert_eq!(format_rate_compact(512), "0K");
        assert_eq!(format_rate_compact(1_023), "0K");
        assert_eq!(format_rate_compact(1_024), "1K");
        assert_eq!(format_rate_compact(845_824), "826K");
        assert_eq!(format_rate_compact(999 * KIB), "999K");
        assert_eq!(format_rate_compact(999 * KIB + 512), "1.0M");
        assert_eq!(format_rate_compact(MIB), "1.0M");
        assert_eq!(format_rate_compact(13_002_342), "12.4M");
        assert_eq!(format_rate_compact((99.94 * MIB as f64) as u64), "99.9M");
        assert_eq!(format_rate_compact((99.96 * MIB as f64) as u64), "100M");
        assert_eq!(format_rate_compact((999.4 * MIB as f64) as u64), "999M");
        assert_eq!(format_rate_compact((999.6 * MIB as f64) as u64), "1.0G");
    }

    #[test]
    fn node_locations_keep_boundaries_priority_and_flag_fallbacks() {
        use RegionCode::*;
        for (n, r, b) in [
            ("香港 美国 GB 东京", Hk, "GB"),
            ("SINGAPORE-japan", Jp, "JP"),
            ("TW.US,sg", Sg, "SG"),
            ("lonDeN_FraNCE", Other, "--"),
            ("🇳🇱", Other, "NL"),
            ("🇫🇷 新加坡", Sg, "FR"),
            ("台北 🇩🇪 UK", Tw, "GB"),
            ("🇪🇺", Other, "--"),
            ("Us99X jp1 euhk", Other, "--"),
            ("αhK١", Hk, "HK"),
            ("日本 狮城", Jp, "JP"),
            ("USwest-TaiwanX", Tw, "TW"),
            ("🇬🇧🇩🇪🇫🇷", Eu, "GB"),
            ("HONG KONG / 香港", Hk, "HK"),
            ("🇩", Other, "--"),
            ("洛杉矶 德国", Us, "DE"),
            ("法兰克福 荷兰", Eu, "DE"),
            ("SG下", Sg, "SG"),
        ] {
            assert_eq!((classify_region(n), country_badge(n)), (r, b), "{n}");
        }
        assert_eq!(format_count(u64::MAX), "18,446,744,073,709,551,615");
        assert_eq!(format_count(0), "0");
    }

    #[test]
    fn classifies_regions_and_fake_ip() {
        assert_eq!(classify_region("东京 03"), RegionCode::Jp);
        assert_eq!(country_badge("伦敦 01"), "GB");
        assert_eq!(country_badge("法兰克福 01"), "DE");
        assert!(is_fake_ip("198.18.0.42"));
        assert!(!is_fake_ip("120.92.78.97"));
        assert_eq!(
            redact_subscription_url(
                "https://user:secret@sub.example.com/api/v1/subscribe?token=abc"
            ),
            "https://sub.example.com"
        );
        assert_eq!(
            redact_urls_in_text(
                "error sending request for url (https://user:pass@sub.example.com/api/v1/sub?token=secret123&a=1): connection refused"
            ),
            "error sending request for url (https://sub.example.com): connection refused"
        );
        assert_eq!(
            redact_urls_in_text(
                "redirect from http://[::1]:19999/path?key=abc to HTTPS://cdn.example.com/sub/xyz."
            ),
            "redirect from http://[::1]:19999 to https://cdn.example.com."
        );
        // Multi-byte UTF-8 Chinese text, balanced parens in query, backslash authority, and Chinese prose after URL.
        assert_eq!(
            redact_urls_in_text("特权助手未运行或套接字不存在: /var/run/meowoo-helper.sock"),
            "特权助手未运行或套接字不存在: /var/run/meowoo-helper.sock"
        );
        assert_eq!(
            redact_urls_in_text(
                "请检查 https://sub.example.com/api?note=(test)&token=secret123，请重试"
            ),
            "请检查 https://sub.example.com，请重试"
        );
        assert_eq!(
            redact_urls_in_text("“https://sub.example.com\\secret?token=1”请重试"),
            "“https://sub.example.com”请重试"
        );
        assert_eq!(
            redact_urls_in_text("订阅链接需要以 http:// 或 https:// 开头"),
            "订阅链接需要以 http:// 或 https:// 开头"
        );
    }

    #[test]
    fn redaction_covers_unicode_subscription_paths_and_every_node_scheme() {
        assert_eq!(
            redact_urls_in_text("错误 https://用户:凭据@sub.example/订阅?key=private，请重试"),
            "错误 https://sub.example，请重试"
        );
        for scheme in crate::PROXY_URI_SCHEMES {
            let uri = format!(
                "{}private@example.test:443?token=test#节点",
                scheme.to_ascii_uppercase()
            );
            assert_eq!(
                redact_urls_in_text(&format!("无法解析 {uri} 详情")),
                format!("无法解析 {scheme}… 详情")
            );
            assert_eq!(redact_subscription_url(&uri), "订阅链接");
            assert_eq!(redact_urls_in_text(scheme), *scheme);
        }
    }

    #[test]
    fn formats_rfc3339_relative_timestamps() {
        let base = parse_rfc3339_unix_secs("2026-12-02T09:51:27Z").expect("valid rfc3339");
        assert_eq!(format_relative_time("", base), "—");
        assert_eq!(format_relative_time("1970-01-01T00:00:00Z", base), "—");
        assert_eq!(format_relative_time("0001-01-01T00:00:00Z", base), "—");
        assert_eq!(
            format_relative_time("2026-12-02T09:51:27Z", base + 30),
            "刚刚"
        );
        assert_eq!(
            format_relative_time("2026-12-02T17:51:27.456+08:00", base + 300),
            "5 分钟前"
        );
        assert_eq!(
            format_relative_time("2026-12-02T09:51:27Z", base + 7_200),
            "2 小时前"
        );
        assert_eq!(
            format_relative_time("2026-12-02T09:51:27Z", base + 90_000),
            "昨天"
        );
        assert_eq!(
            format_relative_time("2026-12-02T09:51:27Z", base + 3 * 86_400),
            "3 天前"
        );
        assert_eq!(
            format_relative_time("2026-12-02T09:51:27Z", base + 40 * 86_400),
            "2026-12-02"
        );
        assert_eq!(format_relative_time("刚刚", base), "刚刚");
        assert_eq!(
            format_updated_at("2026-12-02T09:51:27Z", base + 7_200),
            "2 小时前更新"
        );
        assert_eq!(format_updated_at("2 小时前更新", base), "2 小时前更新");
    }

    #[test]
    fn formats_unix_dates_and_round_trips_civil_calendar() {
        assert_eq!(format_unix_date_utc(0), None);
        assert_eq!(format_unix_date_utc(u64::MAX), None);
        assert_eq!(format_unix_date_utc(1), Some("1970-01-01".into()));
        assert_eq!(
            format_unix_date_utc(1_800_000_000),
            Some("2027-01-15".into())
        );
        assert_eq!(
            format_unix_date_utc(1_805_328_000),
            Some("2027-03-18".into())
        );
        assert_eq!(format_day_epoch_utc(0), "1970-01-01");

        for (y, m, d) in [
            (1970, 1, 1),
            (2000, 2, 29),
            (2024, 2, 29),
            (2026, 12, 4),
            (2027, 1, 15),
            (2027, 3, 18),
            (2100, 3, 1),
        ] {
            let date = CivilDate {
                year: y,
                month: m,
                day: d,
            };
            assert_eq!(CivilDate::from_unix_days(date.to_unix_days()), date);
            assert_eq!(
                format_day_epoch_utc(date.to_unix_days() as u64),
                format!("{y:04}-{m:02}-{d:02}")
            );
        }
    }

    #[test]
    fn detailed_badges_and_region_precedence_survive_punctuation_and_mixed_names() {
        for (name, region, badge) in [
            ("-19.5|a12 [hk]_FR.🇳🇱_de", RegionCode::Hk, "DE"),
            ("🇳🇱.🇫🇷_2HK-Jp1", RegionCode::Other, "NL"),
            ("42:GB/香港-01", RegionCode::Hk, "GB"),
            ("香港 1.5× gb", RegionCode::Hk, "GB"),
            ("[FR]-NL/台湾-13", RegionCode::Tw, "NL"),
            ("_tokyo9.FRa_7_DE", RegionCode::Jp, "DE"),
            ("0-US9.🇳🇱-SG", RegionCode::Sg, "NL"),
        ] {
            assert_eq!(classify_region(name), region, "{name}");
            assert_eq!(country_badge(name), badge, "{name}");
        }
        for scheme in crate::PROXY_URI_SCHEMES {
            let text = format!("😺{}private", scheme.to_ascii_uppercase());
            assert_eq!(redact_urls_in_text(&text), format!("😺{scheme}…"));
        }
    }

    #[test]
    fn timestamp_fractions_need_both_digits_and_an_exact_zone() {
        for (suffix, expected) in [
            (".1Z", Some(0)),
            (".12z", Some(0)),
            (".000000001+00:01", Some(-60)),
            (".1-01:02", Some(3720)),
            (".Z", None),
            (".1", None),
            ("+1:00", None),
            ("+00:000", None),
            (".1秒Z", None),
            ("", None),
        ] {
            let timestamp = format!("1970-01-01T00:00:00{suffix}");
            assert_eq!(parse_rfc3339_unix_secs(&timestamp), expected, "{suffix}");
        }
    }
}
