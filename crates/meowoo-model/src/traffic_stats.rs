//! Pure civil calendar helpers, leaf-first chain classification, and node billing multiplier parser.
//!
//! This module performs zero I/O and depends on no external time crates: callers supply explicit
//! `unix_secs` and `tz_offset_secs` (seconds east of UTC), keeping all calculations deterministic.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

const SECS_PER_HOUR: i64 = 3_600;
const SECS_PER_DAY: i64 = 86_400;

/// Scaling factor for [`NodeMultiplier`] (`1000` represents `1.0x`).
pub const MULTIPLIER_SCALE: u32 = 1_000;

/// Upper bound accepted by [`parse_node_multiplier`] (`20.0x`), filtering out architecture/cipher tokens
/// such as `x32`, `x64`, `x86`, `x509`, and `x25519`.
pub const MAX_PARSED_MULTIPLIER_MILLI: u32 = 20 * MULTIPLIER_SCALE;

/// Returns `true` if `year` is a leap year in the proleptic Gregorian calendar.
#[must_use]
pub const fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

/// Returns the number of calendar days in `(year, month)` for `month in 1..=12`, or `0` otherwise.
#[must_use]
pub const fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Proleptic Gregorian civil date (`YYYY-MM-DD`) implemented without external date/time crates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CivilDate {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

impl CivilDate {
    /// Validates and constructs a [`CivilDate`].
    #[must_use]
    pub const fn try_new(year: i32, month: u8, day: u8) -> Option<Self> {
        let max_day = days_in_month(year, month);
        if max_day == 0 || day == 0 || day > max_day {
            return None;
        }
        Some(Self { year, month, day })
    }

    /// Converts days since `1970-01-01` into a [`CivilDate`] using Howard Hinnant's algorithm.
    #[must_use]
    pub const fn from_unix_days(days: i64) -> Self {
        let z = days.saturating_add(719_468);
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097) as u64;
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe as i64 + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
        Self {
            year,
            month: m as u8,
            day: d as u8,
        }
    }

    /// Converts this date into signed days since `1970-01-01`.
    #[must_use]
    pub const fn to_unix_days(self) -> i64 {
        let y = self.year as i64 - if self.month <= 2 { 1 } else { 0 };
        let era = y.div_euclid(400);
        let yoe = y.rem_euclid(400) as u64;
        let m = self.month as u64;
        let d = self.day as u64;
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d.saturating_sub(1);
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe as i64 - 719_468
    }

    /// Computes the local [`CivilDate`] for a Unix timestamp and fixed UTC offset in seconds.
    #[must_use]
    pub const fn from_unix_secs(unix_secs: i64, tz_offset_secs: i32) -> Self {
        let local_secs = unix_secs.saturating_add(tz_offset_secs as i64);
        Self::from_unix_days(local_secs.div_euclid(SECS_PER_DAY))
    }

    /// Returns the date shifted by `delta_days` calendar days.
    #[must_use]
    pub const fn add_days(self, delta_days: i64) -> Self {
        Self::from_unix_days(self.to_unix_days().saturating_add(delta_days))
    }

    /// Returns the local hour key (`00:00` of this date) since local `1970-01-01T00:00`.
    #[must_use]
    pub const fn start_local_hour(self) -> i64 {
        self.to_unix_days().saturating_mul(24)
    }

    /// Returns the local seconds timestamp (`00:00:00` of this date) since local `1970-01-01T00:00:00`.
    #[must_use]
    pub const fn start_local_secs(self) -> i64 {
        self.to_unix_days().saturating_mul(SECS_PER_DAY)
    }
}

impl Default for CivilDate {
    fn default() -> Self {
        Self {
            year: 1970,
            month: 1,
            day: 1,
        }
    }
}

impl fmt::Display for CivilDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

impl FromStr for CivilDate {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        let mut parts = trimmed.split('-');
        let year = parts
            .next()
            .ok_or("missing year")?
            .parse::<i32>()
            .map_err(|_| "invalid year")?;
        let month = parts
            .next()
            .ok_or("missing month")?
            .parse::<u8>()
            .map_err(|_| "invalid month")?;
        let day = parts
            .next()
            .ok_or("missing day")?
            .parse::<u8>()
            .map_err(|_| "invalid day")?;
        if parts.next().is_some() {
            return Err("unexpected extra date component");
        }
        Self::try_new(year, month, day).ok_or("calendar date out of range")
    }
}

/// Converts a Unix timestamp and UTC offset (seconds east of UTC) into a local hour bucket key.
#[must_use]
pub const fn local_hour_from_unix(unix_secs: i64, tz_offset_secs: i32) -> i64 {
    unix_secs
        .saturating_add(tz_offset_secs as i64)
        .div_euclid(SECS_PER_HOUR)
}

/// Converts a local hour bucket key back into `(CivilDate, hour_of_day)` where `hour_of_day` is `0..24`.
#[must_use]
pub const fn local_date_and_hour(local_hour: i64) -> (CivilDate, u8) {
    let day = local_hour.div_euclid(24);
    let hour = local_hour.rem_euclid(24) as u8;
    (CivilDate::from_unix_days(day), hour)
}

/// Converts a local hour bucket key into its local [`CivilDate`].
#[must_use]
pub const fn local_date_from_hour(local_hour: i64) -> CivilDate {
    CivilDate::from_unix_days(local_hour.div_euclid(24))
}

const MAX_UTC_DATE: CivilDate = CivilDate {
    year: 9999,
    month: 12,
    day: 31,
};

#[must_use]
pub(crate) fn utc_date_from_unix_u64(unix_secs: u64) -> CivilDate {
    let max_secs = MAX_UTC_DATE.start_local_secs() + SECS_PER_DAY - 1;
    let clamped = i64::try_from(unix_secs).unwrap_or(i64::MAX).min(max_secs);
    CivilDate::from_unix_secs(clamped, 0)
}

/// Four mutually exclusive split-traffic attribution categories.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrafficCategory {
    Proxy,
    Direct,
    Reject,
    Unattributed,
}

#[must_use]
pub(crate) fn classify_chain_leaf(raw: &str) -> TrafficCategory {
    let leaf = raw.trim();
    if leaf.is_empty() {
        return TrafficCategory::Unattributed;
    }
    if leaf.eq_ignore_ascii_case("DIRECT")
        || leaf.eq_ignore_ascii_case("PASS")
        || leaf.eq_ignore_ascii_case("PASS-RULE")
        || leaf.eq_ignore_ascii_case("COMPATIBLE")
    {
        return TrafficCategory::Direct;
    }
    if leaf.eq_ignore_ascii_case("REJECT")
        || leaf.eq_ignore_ascii_case("REJECT-DROP")
        || leaf.eq_ignore_ascii_case("BLOCK")
    {
        return TrafficCategory::Reject;
    }
    if leaf.eq_ignore_ascii_case("DNS") || leaf.eq_ignore_ascii_case("GLOBAL") {
        return TrafficCategory::Unattributed;
    }
    TrafficCategory::Proxy
}

/// Classifies a connection's `chains` list following `meow-rs` leaf-first ordering (`chains[0]` is
/// the final outbound leaf and `chains.last()` is the top-level matched policy group).
///
/// Returns `(category, proxy_leaf_name)` where `proxy_leaf_name` is `Some(leaf)` only for
/// [`TrafficCategory::Proxy`].
#[must_use]
pub fn classify_chains(chains: &[String]) -> (TrafficCategory, Option<&str>) {
    let Some(leaf) = chains
        .iter()
        .map(|hop| hop.trim())
        .find(|hop| !hop.is_empty())
    else {
        return (TrafficCategory::Unattributed, None);
    };

    match classify_chain_leaf(leaf) {
        TrafficCategory::Proxy => (TrafficCategory::Proxy, Some(leaf)),
        other => (other, None),
    }
}

/// Fixed-point billing multiplier stored in milli-units (`1000` = `1.0x`, `1500` = `1.5x`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NodeMultiplier(u32);

impl NodeMultiplier {
    /// Free node multiplier (`0.0x`).
    pub const ZERO: Self = Self(0);
    /// Standard unscaled multiplier (`1.0x`).
    pub const ONE: Self = Self(MULTIPLIER_SCALE);

    /// Constructs a multiplier directly from milli-units (`1500` = `1.5x`).
    #[must_use]
    pub const fn from_milli(milli: u32) -> Self {
        Self(milli)
    }

    /// Converts a finite, non-negative floating-point multiplier into milli-units.
    #[must_use]
    pub fn try_from_f64(value: f64) -> Option<Self> {
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        let scaled = (value * f64::from(MULTIPLIER_SCALE)).round();
        if scaled > f64::from(u32::MAX) {
            return None;
        }
        Some(Self(scaled as u32))
    }

    /// Returns the raw milli-unit representation (`1000` = `1.0x`).
    #[must_use]
    pub const fn milli(self) -> u32 {
        self.0
    }

    /// Returns the multiplier as an `f64`.
    #[must_use]
    pub fn as_f64(self) -> f64 {
        f64::from(self.0) / f64::from(MULTIPLIER_SCALE)
    }

    /// Applies this multiplier to a byte count using round-half-up integer arithmetic.
    #[must_use]
    pub const fn apply_bytes(self, bytes: u64) -> u64 {
        self.apply_bytes_with_carry(bytes, Self::initial_carry()).0
    }

    pub(crate) const fn initial_carry() -> u32 {
        MULTIPLIER_SCALE / 2
    }

    pub(crate) const fn apply_bytes_with_carry(self, bytes: u64, carry: u32) -> (u64, u32) {
        let scale = MULTIPLIER_SCALE as u128;
        let scaled = bytes as u128 * self.0 as u128 + (carry % MULTIPLIER_SCALE) as u128;
        let whole = scaled / scale;
        let billed = if whole > u64::MAX as u128 {
            u64::MAX
        } else {
            whole as u64
        };
        (billed, (scaled % scale) as u32)
    }
}

impl Default for NodeMultiplier {
    fn default() -> Self {
        Self::ONE
    }
}

impl fmt::Display for NodeMultiplier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let whole = self.0 / MULTIPLIER_SCALE;
        let frac = self.0 % MULTIPLIER_SCALE;
        if frac == 0 {
            write!(f, "{whole}x")
        } else if frac.is_multiple_of(100) {
            write!(f, "{whole}.{}x", frac / 100)
        } else if frac.is_multiple_of(10) {
            write!(f, "{whole}.{:02}x", frac / 10)
        } else {
            write!(f, "{whole}.{frac:03}x")
        }
    }
}

/// Parses a traffic billing multiplier embedded in a proxy node name.
///
/// Recognizes standard notations such as `2x`, `1.5X`, `0.5×`, `x2`, `×1.5`, `0x`, `2倍`,
/// `0.5倍率`, and `倍率:1.5`, including inside brackets (`[1.5x]`, `(0.5×)`, `【2倍】`) or
/// adjacent to CJK text (`香港2x高速`).
///
/// Rejects false positives commonly found in proxy node names:
/// - Zero-padded node indices (`香港 X01`, `香港 02x`, `HK 01`)
/// - Protocol, cipher, and client names (`VLESS-XTLS`, `X25519`, `Hysteria2`, `Hy2x`, `CN2X`,
///   `XHTTP`, `ClashX`, `x64`, `x32`, `x86`)
/// - Airport/region codes and words ending in `X` (`LAX1`, `PHX2`, `TX01`, `box2`)
/// - Hex literals and ratios (`0x10`, `0xFF`, `4x4`, `16x9`, `1920x1080`)
#[must_use]
pub fn parse_node_multiplier(node_name: &str) -> Option<NodeMultiplier> {
    if let Some(m) = parse_chinese_multiplier(node_name) {
        return Some(m);
    }
    if let Some(m) = parse_times_sign_multiplier(node_name) {
        return Some(m);
    }
    parse_ascii_x_multiplier(node_name)
}

fn is_ascii_word_or_dot(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '.'
}

fn prev_char(s: &str, byte_idx: usize) -> Option<char> {
    s.get(..byte_idx)?.chars().next_back()
}

fn next_char(s: &str, byte_idx: usize) -> Option<char> {
    s.get(byte_idx..)?.chars().next()
}

/// Parses an unsigned decimal multiplier literal (`0`, `0.5`, `1.25`, `2`, `10`, `20.0`) into milli-units.
///
/// Rejects multi-digit leading-zero integers (`01`, `02`, `003`) to avoid misclassifying
/// zero-padded node serial numbers (`X01`, `02x`), and enforces `<= MAX_PARSED_MULTIPLIER_MILLI`.
fn parse_multiplier_number(raw: &str) -> Option<NodeMultiplier> {
    if raw.is_empty() {
        return None;
    }
    let (int_part, frac_part) = match raw.split_once('.') {
        Some((i, f)) => {
            if i.is_empty() || f.is_empty() || f.contains('.') {
                return None;
            }
            (i, Some(f))
        }
        None => (raw, None),
    };

    if !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if int_part.len() > 1 && int_part.starts_with('0') {
        return None;
    }

    let whole = int_part.parse::<u32>().ok()?;
    let mut milli = whole.checked_mul(MULTIPLIER_SCALE)?;

    if let Some(frac) = frac_part {
        if !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let mut frac_milli = 0u32;
        let mut weight = 100u32;
        for (idx, b) in frac.bytes().enumerate() {
            let digit = u32::from(b - b'0');
            if idx < 3 {
                frac_milli += digit * weight;
                weight /= 10;
            } else if idx == 3 && digit >= 5 {
                frac_milli += 1;
            }
        }
        milli = milli.checked_add(frac_milli)?;
    }

    if milli > MAX_PARSED_MULTIPLIER_MILLI {
        return None;
    }
    Some(NodeMultiplier::from_milli(milli))
}

fn scan_number_forward(s: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = s.as_bytes();
    let mut end = start;
    let mut seen_dot = false;
    while end < bytes.len() {
        let b = bytes[end];
        if b.is_ascii_digit() {
            end += 1;
        } else if b == b'.' && !seen_dot {
            seen_dot = true;
            end += 1;
        } else {
            break;
        }
    }
    if end == start {
        return None;
    }
    if bytes[end - 1] == b'.' {
        end -= 1;
    }
    if end == start {
        return None;
    }
    Some((&s[start..end], end))
}

fn scan_number_backward(s: &str, end: usize) -> Option<(&str, usize)> {
    let bytes = s.as_bytes();
    let mut start = end;
    let mut seen_dot = false;
    while start > 0 {
        let b = bytes[start - 1];
        if b.is_ascii_digit() {
            start -= 1;
        } else if b == b'.' && !seen_dot {
            seen_dot = true;
            start -= 1;
        } else {
            break;
        }
    }
    if start == end || bytes[start] == b'.' {
        return None;
    }
    Some((&s[start..end], start))
}

/// Parses Chinese notations: `<num>倍`, `<num>倍率`, `倍率[:：= ]<num>`.
fn parse_chinese_multiplier(name: &str) -> Option<NodeMultiplier> {
    for (idx, _) in name.match_indices("倍率") {
        let has_modifier_prefix = prev_char(name, idx).is_some_and(|c| {
            matches!(
                c,
                '低' | '高' | '无' | '免' | '零' | '双' | '多' | '超' | '特'
            )
        });

        let mut cursor = idx + "倍率".len();
        let mut saw_explicit_kv_sep = false;
        while let Some(ch) = next_char(name, cursor) {
            if matches!(ch, ':' | '：' | '=') {
                saw_explicit_kv_sep = true;
                cursor += ch.len_utf8();
            } else if ch == ' ' || ch == '\t' {
                cursor += ch.len_utf8();
            } else {
                break;
            }
        }
        if has_modifier_prefix && !saw_explicit_kv_sep {
            continue;
        }
        if let Some((num_str, end)) = scan_number_forward(name, cursor) {
            if !saw_explicit_kv_sep && name[end..].trim_start().starts_with('号') {
                continue;
            }
            let after_ok = next_char(name, end).is_none_or(|c| !is_ascii_word_or_dot(c));
            if after_ok && let Some(mult) = parse_multiplier_number(num_str) {
                return Some(mult);
            }
        }
    }

    for (idx, _) in name.match_indices('倍') {
        let rest = &name[idx..];
        if rest.starts_with("倍速") {
            continue;
        }
        let is_beilv_suffix = rest.starts_with("倍率");
        let mut num_end = idx;
        if !is_beilv_suffix {
            while let Some(ch) = prev_char(name, num_end) {
                if ch == ' ' || ch == '\t' {
                    num_end -= ch.len_utf8();
                } else {
                    break;
                }
            }
        }
        if let Some((num_str, start)) = scan_number_backward(name, num_end) {
            let before_ok = prev_char(name, start).is_none_or(|c| !is_ascii_word_or_dot(c));
            if before_ok && let Some(mult) = parse_multiplier_number(num_str) {
                return Some(mult);
            }
        }
    }

    None
}

/// Parses Unicode multiplication sign forms: `<num>×` and `×<num>`.
fn parse_times_sign_multiplier(name: &str) -> Option<NodeMultiplier> {
    for (idx, _) in name.match_indices('×') {
        let after_sign = idx + '×'.len_utf8();

        let direct_digit_before = prev_char(name, idx).is_some_and(|c| c.is_ascii_digit());
        let direct_digit_after = next_char(name, after_sign).is_some_and(|c| c.is_ascii_digit());

        if direct_digit_before && direct_digit_after {
            continue;
        }

        let mut left_end = idx;
        while let Some(ch) = prev_char(name, left_end) {
            if ch == ' ' || ch == '\t' {
                left_end -= ch.len_utf8();
            } else {
                break;
            }
        }
        let mut right_start = after_sign;
        while let Some(ch) = next_char(name, right_start) {
            if ch == ' ' || ch == '\t' {
                right_start += ch.len_utf8();
            } else {
                break;
            }
        }

        let spaced_digit_before = prev_char(name, left_end).is_some_and(|c| c.is_ascii_digit());
        let spaced_digit_after = next_char(name, right_start).is_some_and(|c| c.is_ascii_digit());

        if !direct_digit_before && !direct_digit_after && spaced_digit_before && spaced_digit_after
        {
            continue;
        }

        let allow_suffix = direct_digit_before
            || (!direct_digit_after && !spaced_digit_after && spaced_digit_before);
        if allow_suffix && let Some((num_str, start)) = scan_number_backward(name, left_end) {
            let before_ok = prev_char(name, start).is_none_or(|c| !is_ascii_word_or_dot(c));
            let after_ok = next_char(name, after_sign).is_none_or(|c| !is_ascii_word_or_dot(c));
            if before_ok
                && after_ok
                && let Some(mult) = parse_multiplier_number(num_str)
            {
                return Some(mult);
            }
        }

        let allow_prefix = direct_digit_after
            || (!direct_digit_before && !spaced_digit_before && spaced_digit_after);
        if allow_prefix && let Some((num_str, end)) = scan_number_forward(name, right_start) {
            let before_ok = prev_char(name, idx).is_none_or(|c| !is_ascii_word_or_dot(c));
            let after_ok = next_char(name, end).is_none_or(|c| !is_ascii_word_or_dot(c));
            if before_ok
                && after_ok
                && let Some(mult) = parse_multiplier_number(num_str)
            {
                return Some(mult);
            }
        }
    }
    None
}

/// Parses ASCII `x` / `X` multiplier forms (`2x`, `1.5X`, `x2`, `X0.5`, `0x`) with strict boundary guards.
fn parse_ascii_x_multiplier(name: &str) -> Option<NodeMultiplier> {
    let bytes = name.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b'x' && b != b'X' {
            continue;
        }
        let after_x = idx + 1;

        if idx > 0 && bytes[idx - 1].is_ascii_digit() {
            let after_ok = next_char(name, after_x).is_none_or(|c| !is_ascii_word_or_dot(c));
            if after_ok && let Some((num_str, start)) = scan_number_backward(name, idx) {
                let before_ok = prev_char(name, start).is_none_or(|c| !is_ascii_word_or_dot(c));
                if before_ok && let Some(mult) = parse_multiplier_number(num_str) {
                    return Some(mult);
                }
            }
            continue;
        }

        let before_ok = prev_char(name, idx).is_none_or(|c| !is_ascii_word_or_dot(c));
        if before_ok
            && after_x < bytes.len()
            && bytes[after_x].is_ascii_digit()
            && let Some((num_str, end)) = scan_number_forward(name, after_x)
        {
            let after_ok = next_char(name, end).is_none_or(|c| !is_ascii_word_or_dot(c));
            if after_ok && let Some(mult) = parse_multiplier_number(num_str) {
                return Some(mult);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    #[test]
    fn civil_date_round_trips_across_leap_and_century_boundaries() {
        let samples = [
            (1900, 2, 28),
            (1900, 3, 1),
            (1969, 12, 31),
            (1970, 1, 1),
            (2000, 2, 29),
            (2024, 2, 29),
            (2026, 2, 28),
            (2026, 12, 31),
            (2027, 1, 1),
            (2100, 2, 28),
            (2100, 3, 1),
            (2400, 2, 29),
        ];
        for (y, m, d) in samples {
            let date = CivilDate::try_new(y, m, d).expect("valid date");
            let days = date.to_unix_days();
            assert_eq!(CivilDate::from_unix_days(days), date, "round-trip {date}");
            assert_eq!(date.to_string().parse::<CivilDate>().unwrap(), date);
        }

        assert!(CivilDate::try_new(1900, 2, 29).is_none());
        assert!(CivilDate::try_new(2026, 2, 29).is_none());
        assert!(CivilDate::try_new(2100, 2, 29).is_none());
        assert!(CivilDate::try_new(2026, 4, 31).is_none());
        assert!(CivilDate::try_new(2026, 13, 1).is_none());
        assert!(CivilDate::try_new(2026, 0, 1).is_none());
        assert!("2026-02-29".parse::<CivilDate>().is_err());

        let mut cursor = CivilDate::try_new(1999, 1, 1).unwrap();
        let start_day = cursor.to_unix_days();
        for offset in 1..=2500 {
            cursor = cursor.add_days(1);
            assert_eq!(cursor.to_unix_days(), start_day + offset);
        }
    }

    #[test]
    fn utc_date_from_unix_u64_clamps_extreme_timestamps_without_wrapping_negative() {
        let extreme = utc_date_from_unix_u64(u64::MAX);
        assert_eq!(extreme, CivilDate::try_new(9999, 12, 31).unwrap());
        let above_i64 = utc_date_from_unix_u64((i64::MAX as u64).saturating_add(42));
        assert_eq!(above_i64, CivilDate::try_new(9999, 12, 31).unwrap());
    }

    #[test]
    fn chains_classification_honors_meow_rs_leaf_first_order() {
        assert_eq!(
            classify_chains(&["香港 01".into(), "节点选择".into()]),
            (TrafficCategory::Proxy, Some("香港 01"))
        );
        assert_eq!(
            classify_chains(&["DIRECT".into(), "节点选择".into()]),
            (TrafficCategory::Direct, None)
        );
        assert_eq!(
            classify_chains(&["pass".into(), "RuleGroup".into()]),
            (TrafficCategory::Direct, None)
        );
        assert_eq!(
            classify_chains(&["PASS-RULE".into()]),
            (TrafficCategory::Direct, None)
        );
        assert_eq!(
            classify_chains(&["COMPATIBLE".into(), "Auto".into()]),
            (TrafficCategory::Direct, None)
        );
        assert_eq!(
            classify_chains(&["REJECT".into(), "广告拦截".into()]),
            (TrafficCategory::Reject, None)
        );
        assert_eq!(
            classify_chains(&["REJECT-DROP".into(), "广告拦截".into()]),
            (TrafficCategory::Reject, None)
        );
        assert_eq!(
            classify_chains(&["block".into(), "Ads".into()]),
            (TrafficCategory::Reject, None)
        );
        assert_eq!(
            classify_chains(&["日本 02 1.5x".into(), "DIRECT-Backup".into()]),
            (TrafficCategory::Proxy, Some("日本 02 1.5x"))
        );
        assert_eq!(classify_chains(&[]), (TrafficCategory::Unattributed, None));
        assert_eq!(
            classify_chains(&["   ".into(), "".into()]),
            (TrafficCategory::Unattributed, None)
        );
        assert_eq!(
            classify_chains(&["DNS".into()]),
            (TrafficCategory::Unattributed, None)
        );
        assert_eq!(
            classify_chains(&["GLOBAL".into()]),
            (TrafficCategory::Unattributed, None)
        );
        assert_eq!(
            classify_chains(&["新加坡 01".into(), "GLOBAL".into()]),
            (TrafficCategory::Proxy, Some("新加坡 01"))
        );
    }

    #[test]
    fn node_multiplier_keeps_attached_rate_before_node_number() {
        let cfg = crate::StatsUsageConfig::default();
        let (rate, source) = crate::resolve_node_multiplier("香港 0.5倍率 2号", &cfg);
        assert_eq!(source, crate::MultiplierSource::AutoParsed);
        assert_eq!(rate.apply_bytes(1_024), 512);
        assert_eq!(parse_node_multiplier("香港 倍率 2号"), None);

        for name in [
            "香港 节点#2倍率0.5倍",
            "香港 2倍率 0.5倍",
            "香港 0.5倍率2号",
            "香港 2 倍率 0.5",
            "香港 2倍率:0.5",
            "香港 02倍率 0.5",
            "香港 HK2倍率 0.5",
        ] {
            assert_eq!(
                parse_node_multiplier(name),
                Some(NodeMultiplier::from_milli(500)),
                "{name}"
            );
        }
    }

    #[test]
    fn node_multiplier_parses_valid_tags_and_avoids_protocol_or_index_false_positives() {
        let expected_hits = [
            ("🇭🇰 香港 01 2x", 2_000),
            ("🇯🇵 日本 东京 02 | 1.5X", 1_500),
            ("🇺🇸 美国 [0.5x] Reality", 500),
            ("🇸🇬 新加坡 (×2)", 2_000),
            ("香港 IPLC x2", 2_000),
            ("香港 IPLC X1.5", 1_500),
            ("香港 IEPL 0.25×", 250),
            ("香港 免费 0x", 0),
            ("香港 免费 0.0x", 0),
            ("香港 免费 0倍", 0),
            ("香港 IEPL 2倍", 2_000),
            ("香港 IEPL 1.5 倍", 1_500),
            ("日本 0.2倍率", 200),
            ("【3倍】台湾 专线", 3_000),
            ("美国 倍率:1.5", 1_500),
            ("美国 倍率：0.5", 500),
            ("美国 倍率=2.5", 2_500),
            ("香港2x高速", 2_000),
            ("2x香港专线", 2_000),
            ("香港 01 0.1x", 100),
            ("香港 01 20x", 20_000),
            ("香港-01-1.25x", 1_250),
            ("香港_01_x0.5", 500),
        ];
        for (name, milli) in expected_hits {
            assert_eq!(
                parse_node_multiplier(name),
                Some(NodeMultiplier::from_milli(milli)),
                "expected {milli} milli for node '{name}'"
            );
        }

        let false_positives = [
            "🇭🇰 香港 01",
            "🇭🇰 香港-02",
            "香港 X01",
            "香港 X02",
            "美国 x01",
            "日本 02x",
            "日本 003x",
            "LAX1 洛杉矶",
            "LAX2 洛杉矶",
            "PHX2 凤凰城",
            "TX01 腾讯",
            "VLESS-XTLS-Vision",
            "Reality-X25519",
            "Reality x25519",
            "Hysteria2 01",
            "Hy2x 测试",
            "CN2X 精品",
            "SS-2022 01",
            "TUICv5 03",
            "XHTTP 01",
            "Xray1.8 节点",
            "ClashX 专线",
            "V2RayX 02",
            "Linux x64 节点",
            "Win x32 节点",
            "Server x86 节点",
            "Cert x509",
            "节点 0x10",
            "节点 0xFF",
            "节点 0x01",
            "4x4 专线",
            "16x9 影视",
            "1920x1080 4K",
            "4×4 专线",
            "香港 1.2.3x",
            "香港 .5x",
            "box2 节点",
            "max3 节点",
            "2xNode",
            "香港 25x 超标",
        ];
        for name in false_positives {
            assert_eq!(
                parse_node_multiplier(name),
                None,
                "false positive on node '{name}'"
            );
        }
    }
}
