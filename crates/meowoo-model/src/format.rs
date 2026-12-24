//! Pure display formatters, region classification, Fake-IP checks, and secret redaction.

use crate::types::RegionCode;

/// Formats a bytes-per-second rate into `(numeric_str, unit)` matching the precision-instrument design.
#[must_use]
pub fn format_rate(bps: u64) -> (String, &'static str) {
    const MIB: f64 = 1_048_576.0;
    const KIB: f64 = 1_024.0;
    if bps >= 1_048_576 {
        let mb = bps as f64 / MIB;
        if mb >= 10.0 {
            (format!("{mb:.1}"), "MB/s")
        } else {
            (format!("{mb:.2}"), "MB/s")
        }
    } else if bps >= 1_024 {
        let kb = (bps as f64 / KIB).round() as u64;
        (kb.to_string(), "KB/s")
    } else {
        (bps.to_string(), "B/s")
    }
}

#[must_use]
pub fn format_rate_inline(bps: u64) -> String {
    let (v, u) = format_rate(bps);
    format!("{v} {u}")
}

/// Compact two-line menu bar rate format starting from `K` with at most 3 significant digits
/// (e.g. `"0K"`, `"826K"`, `"12.4M"`, `"100M"`, `"1.0G"`).
#[must_use]
pub fn format_rate_compact(bps: u64) -> String {
    const KIB: f64 = 1_024.0;
    const MIB: f64 = 1_048_576.0;
    const GIB: f64 = 1_073_741_824.0;

    if bps < 1_024 {
        return "0K".into();
    }

    let kb = (bps as f64 / KIB).round() as u64;
    if kb < 1_000 {
        return format!("{kb}K");
    }

    let mb_tenths = ((bps as f64 / MIB) * 10.0).round() as u64;
    if mb_tenths < 1_000 {
        return format!("{}.{}M", mb_tenths / 10, mb_tenths % 10);
    }

    let mb = (bps as f64 / MIB).round() as u64;
    if mb < 1_000 {
        return format!("{mb}M");
    }

    let gb_tenths = ((bps as f64 / GIB) * 10.0).round() as u64;
    if gb_tenths < 1_000 {
        format!("{}.{}G", gb_tenths / 10, gb_tenths % 10)
    } else {
        let gb = (bps as f64 / GIB).round() as u64;
        format!("{gb}G")
    }
}

/// Formats cumulative byte totals into `(numeric_str, unit)`.
#[must_use]
pub fn format_bytes_parts(bytes: u64) -> (String, &'static str) {
    const GIB: f64 = 1_073_741_824.0;
    const MIB: f64 = 1_048_576.0;
    const KIB: f64 = 1_024.0;
    if bytes >= 1_073_741_824 {
        (format!("{:.2}", bytes as f64 / GIB), "GB")
    } else if bytes >= 1_048_576 {
        let mb = bytes as f64 / MIB;
        if mb >= 100.0 {
            (format!("{mb:.0}"), "MB")
        } else {
            (format!("{mb:.1}"), "MB")
        }
    } else if bytes >= 1_024 {
        (format!("{:.0}", bytes as f64 / KIB), "KB")
    } else {
        (bytes.to_string(), "B")
    }
}

#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    let (v, u) = format_bytes_parts(bytes);
    format!("{v} {u}")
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
    let raw = n.to_string();
    let mut out = String::with_capacity(raw.len() + raw.len() / 3);
    for (idx, ch) in raw.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

/// Classifies a proxy node name into a region bucket using provider-agnostic keyword matching.
#[must_use]
pub fn classify_region(name: &str) -> RegionCode {
    if name.contains("香港")
        || name.contains("🇭🇰")
        || contains_word_ignore_case(name, "HK")
        || contains_ascii_ignore_case(name, "HONG KONG")
    {
        RegionCode::Hk
    } else if name.contains("日本")
        || name.contains("东京")
        || name.contains("大阪")
        || name.contains("🇯🇵")
        || contains_word_ignore_case(name, "JP")
        || contains_ascii_ignore_case(name, "TOKYO")
        || contains_ascii_ignore_case(name, "JAPAN")
    {
        RegionCode::Jp
    } else if name.contains("新加坡")
        || name.contains("狮城")
        || name.contains("🇸🇬")
        || contains_word_ignore_case(name, "SG")
        || contains_ascii_ignore_case(name, "SINGAPORE")
    {
        RegionCode::Sg
    } else if name.contains("美国")
        || name.contains("洛杉矶")
        || name.contains("圣何塞")
        || name.contains("纽约")
        || name.contains("西雅图")
        || name.contains("🇺🇸")
        || contains_word_ignore_case(name, "US")
        || contains_ascii_ignore_case(name, "AMERICA")
    {
        RegionCode::Us
    } else if name.contains("台湾")
        || name.contains("台北")
        || name.contains("🇹🇼")
        || contains_word_ignore_case(name, "TW")
        || contains_ascii_ignore_case(name, "TAIWAN")
    {
        RegionCode::Tw
    } else if name.contains("英国")
        || name.contains("伦敦")
        || name.contains("德国")
        || name.contains("法兰克福")
        || name.contains("荷兰")
        || name.contains("法国")
        || name.contains("欧洲")
        || name.contains("🇬🇧")
        || name.contains("🇩🇪")
        || contains_word_ignore_case(name, "GB")
        || contains_word_ignore_case(name, "UK")
        || contains_word_ignore_case(name, "DE")
        || contains_word_ignore_case(name, "NL")
        || contains_word_ignore_case(name, "FR")
        || contains_word_ignore_case(name, "EU")
    {
        RegionCode::Eu
    } else {
        RegionCode::Other
    }
}

/// Two-letter badge shown on node tiles and exit cards (e.g. `JP`, `HK`, `GB`, `DE`).
#[must_use]
pub fn country_badge(name: &str) -> &'static str {
    if name.contains("伦敦")
        || name.contains("英国")
        || name.contains("🇬🇧")
        || contains_word_ignore_case(name, "GB")
        || contains_word_ignore_case(name, "UK")
    {
        return "GB";
    }
    if name.contains("法兰克福")
        || name.contains("德国")
        || name.contains("🇩🇪")
        || contains_word_ignore_case(name, "DE")
    {
        return "DE";
    }
    if name.contains("荷兰") || name.contains("🇳🇱") || contains_word_ignore_case(name, "NL")
    {
        return "NL";
    }
    if name.contains("法国") || name.contains("🇫🇷") || contains_word_ignore_case(name, "FR")
    {
        return "FR";
    }
    classify_region(name).badge()
}

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let needle_bytes = needle.as_bytes();
    if needle_bytes.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(needle_bytes.len())
        .any(|window| window.eq_ignore_ascii_case(needle_bytes))
}

fn contains_word_ignore_case(haystack: &str, needle: &str) -> bool {
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| part.eq_ignore_ascii_case(needle))
}

/// Returns true if an IPv4 string falls in RFC 2544 benchmark range `198.18.0.0/15` (standard Fake-IP pool).
#[must_use]
pub fn is_fake_ip(ip: &str) -> bool {
    let mut octets = ip.trim().split('.');
    let Some(a) = octets.next().and_then(|s| s.parse::<u8>().ok()) else {
        return false;
    };
    let Some(b) = octets.next().and_then(|s| s.parse::<u8>().ok()) else {
        return false;
    };
    let Some(_) = octets.next().and_then(|s| s.parse::<u8>().ok()) else {
        return false;
    };
    let Some(_) = octets.next().and_then(|s| s.parse::<u8>().ok()) else {
        return false;
    };
    octets.next().is_none() && a == 198 && (b == 18 || b == 19)
}

/// Redacts a subscription URL down to `scheme://host` so tokens/paths never leak into UI, logs, or errors.
#[must_use]
pub fn redact_subscription_url(url: &str) -> String {
    let trimmed = url.trim();
    if let Some((scheme, rest)) = trimmed.split_once("://")
        && (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
    {
        let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or("");
        let host = authority.rsplit('@').next().unwrap_or(authority);
        if !host.is_empty() {
            return format!("{}://{host}", scheme.to_ascii_lowercase());
        }
    }
    "订阅链接".into()
}

/// Keeps only the host of HTTP(S) URLs and hides node share payloads in diagnostics.
#[must_use]
pub fn redact_urls_in_text(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;

    while pos < bytes.len() {
        let Some((rel_start, scheme)) = find_url_scheme(&input[pos..]) else {
            out.push_str(&input[pos..]);
            break;
        };
        let url_start = pos + rel_start;
        out.push_str(&input[pos..url_start]);

        let url_end = scan_url_end(input, url_start);
        let raw_url = &input[url_start..url_end];
        if raw_url.len() == scheme.len() {
            out.push_str(raw_url);
        } else if crate::PROXY_URI_SCHEMES.contains(&scheme) {
            out.push_str(scheme);
            out.push('…');
        } else {
            out.push_str(&redact_subscription_url(raw_url));
        }
        pos = url_end;
    }

    out
}

fn find_url_scheme(text: &str) -> Option<(usize, &'static str)> {
    for (colon, _) in text.match_indices("://") {
        let end = colon + 3;
        let scheme = ["http://", "https://"]
            .into_iter()
            .chain(crate::PROXY_URI_SCHEMES.iter().copied())
            .filter(|scheme| {
                text[..end]
                    .get(end.saturating_sub(scheme.len())..)
                    .is_some_and(|suffix| suffix.eq_ignore_ascii_case(scheme))
            })
            .max_by_key(|scheme| scheme.len());
        if let Some(scheme) = scheme {
            return Some((end - scheme.len(), scheme));
        }
    }
    None
}

fn scan_url_end(input: &str, start: usize) -> usize {
    let mut end = start;
    let mut open_brackets = 0usize;
    let mut open_parens = 0usize;
    for (offset, ch) in input[start..].char_indices() {
        if ch.is_whitespace()
            || matches!(
                ch,
                '}' | '>'
                    | '"'
                    | '\''
                    | '`'
                    | '，'
                    | '。'
                    | '；'
                    | '、'
                    | '：'
                    | '！'
                    | '？'
                    | '（'
                    | '）'
                    | '【'
                    | '】'
                    | '《'
                    | '》'
                    | '「'
                    | '」'
                    | '“'
                    | '”'
                    | '‘'
                    | '’'
            )
        {
            break;
        }
        match ch {
            '[' => open_brackets += 1,
            ']' => {
                if open_brackets == 0 {
                    break;
                }
                open_brackets -= 1;
            }
            '(' => open_parens += 1,
            ')' => {
                if open_parens == 0 {
                    break;
                }
                open_parens -= 1;
            }
            _ => {}
        }
        end = start + offset + ch.len_utf8();
    }
    // Trim trailing sentence punctuation that is not part of a URL.
    while end > start {
        let Some(last) = input[start..end].chars().next_back() else {
            break;
        };
        if matches!(last, '.' | ',' | ';' | ':' | '!') {
            end -= last.len_utf8();
        } else {
            break;
        }
    }
    end
}

/// Formats an RFC 3339 timestamp as a compact Chinese relative time label (e.g. `"刚刚"`, `"5 分钟前"`).
/// Passes through already-formatted display strings, and returns `"—"` for empty or epoch-zero values.
#[must_use]
pub fn format_relative_time(raw: &str, now_unix_secs: i64) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || is_zero_timestamp(trimmed) {
        return "—".into();
    }
    let Some(ts) = parse_rfc3339_unix_secs(trimmed) else {
        return trimmed.to_string();
    };
    if ts <= 0 {
        return "—".into();
    }
    relative_within_month(ts, now_unix_secs)
        .unwrap_or_else(|| trimmed.get(..10).unwrap_or(trimmed).to_string())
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
    Some(if delta < 60 {
        "刚刚".into()
    } else if delta < 3_600 {
        format!("{} 分钟前", delta / 60)
    } else if delta < 86_400 {
        format!("{} 小时前", delta / 3_600)
    } else if delta < 2 * 86_400 {
        "昨天".into()
    } else if delta < 30 * 86_400 {
        format!("{} 天前", delta / 86_400)
    } else {
        return None;
    })
}

/// Formats a rule-provider `updated_at` timestamp (e.g. `"2 小时前更新"`).
#[must_use]
pub fn format_updated_at(raw: &str, now_unix_secs: i64) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || is_zero_timestamp(trimmed) {
        return "已加载".into();
    }
    if parse_rfc3339_unix_secs(trimmed).is_none() {
        return trimmed.to_string();
    }
    let rel = format_relative_time(trimmed, now_unix_secs);
    if rel == "—" {
        "已加载".into()
    } else if rel.contains('-') {
        format!("{rel} 更新")
    } else {
        format!("{rel}更新")
    }
}

fn is_zero_timestamp(s: &str) -> bool {
    s.starts_with("0001-") || s.starts_with("1970-")
}

/// Parses RFC 3339 / ISO-8601 timestamps like `2026-12-02T09:51:27Z` or `2026-12-02T17:51:27.123+08:00`.
#[must_use]
pub fn parse_rfc3339_unix_secs(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let minute: i64 = s.get(14..16)?.parse().ok()?;
    let second: i64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    let mut rest = s.get(19..)?;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if frac_len == 0 {
            return None;
        }
        rest = after_dot.get(frac_len..)?;
    }

    let offset_secs: i64 = match rest {
        "Z" | "z" => 0,
        _ => {
            let sign: i64 = match rest.as_bytes().first().copied()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            if rest.len() != 6 || rest.as_bytes()[3] != b':' {
                return None;
            }
            let oh: i64 = rest.get(1..3)?.parse().ok()?;
            let om: i64 = rest.get(4..6)?.parse().ok()?;
            if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
                return None;
            }
            sign * (oh * 3_600 + om * 60)
        }
    };

    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second.min(59) - offset_secs)
}

/// Formats a positive Unix timestamp (seconds since 1970-01-01 UTC) as `"YYYY-MM-DD"`.
///
/// Returns `None` for `0` (used by Clash providers to mean "never expires") or out-of-range values
/// past year `9999`.
#[must_use]
pub fn format_unix_date_utc(unix_secs: u64) -> Option<String> {
    // 9999-12-31T23:59:59Z
    const MAX_VALID_UNIX_SECS: u64 = 253_402_300_799;
    if unix_secs == 0 || unix_secs > MAX_VALID_UNIX_SECS {
        return None;
    }
    let days = (unix_secs / 86_400) as i64;
    let (year, month, day) = civil_from_days(days);
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

/// Formats a UTC day epoch (`unix_secs / 86_400`, including `0` -> `"1970-01-01"`) as `"YYYY-MM-DD"`.
#[must_use]
pub fn format_day_epoch_utc(day_epoch: u64) -> String {
    let clamped = day_epoch.min(2_932_896) as i64; // 9999-12-31
    let (year, month, day) = civil_from_days(clamped);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Howard Hinnant's civil-from-days algorithm: converts days since 1970-01-01 into `(year, month, day)`.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

/// Howard Hinnant's civil-from-days inverse: days since 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // 2026-12-02T09:51:27Z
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
            let days = days_from_civil(y, m, d);
            assert_eq!(civil_from_days(days), (y, m, d));
        }
    }
}
