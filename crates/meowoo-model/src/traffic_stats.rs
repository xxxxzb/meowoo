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
        2 => 28 + is_leap_year(year) as u8,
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
        if day == 0 || day > max_day {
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
        Self::from_unix_days(0)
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
        let mut parts = s.trim().split('-');
        let mut next = |missing| parts.next().ok_or(missing);
        let year = next("missing year")?.parse().map_err(|_| "invalid year")?;
        let month = next("missing month")?
            .parse()
            .map_err(|_| "invalid month")?;
        let day = next("missing day")?.parse().map_err(|_| "invalid day")?;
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
    (
        local_date_from_hour(local_hour),
        local_hour.rem_euclid(24) as u8,
    )
}

/// Converts a local hour bucket key into its local [`CivilDate`].
#[must_use]
pub const fn local_date_from_hour(local_hour: i64) -> CivilDate {
    CivilDate::from_unix_days(local_hour.div_euclid(24))
}

pub(crate) const MAX_UTC_DAY: u64 = CivilDate {
    year: 9999,
    month: 12,
    day: 31,
}
.to_unix_days() as u64;

#[must_use]
pub(crate) fn utc_date_from_unix_u64(unix_secs: u64) -> CivilDate {
    CivilDate::from_unix_days((unix_secs / SECS_PER_DAY as u64).min(MAX_UTC_DAY) as i64)
}

pub(crate) const fn digits(value: u8) -> [u8; 2] {
    [b'0' + value / 10, b'0' + value % 10]
}

pub(crate) fn cycle_key(date: CivilDate) -> String {
    if !(0..=9999).contains(&date.year) {
        return date.to_string();
    }
    let [a, b] = digits((date.year / 100) as u8);
    let [c, d] = digits((date.year % 100) as u8);
    let [m, n] = digits(date.month);
    let [p, q] = digits(date.day);
    String::from_utf8(vec![a, b, c, d, b'-', m, n, b'-', p, q]).unwrap_or_default()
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

pub(crate) fn classify_leaf(leaf: &str) -> TrafficCategory {
    use TrafficCategory::*;
    let is = |key: &str| leaf.eq_ignore_ascii_case(key);
    if is("DIRECT") || is("PASS") || is("PASS-RULE") || is("COMPATIBLE") {
        Direct
    } else if is("REJECT") || is("REJECT-DROP") || is("BLOCK") {
        Reject
    } else if leaf.is_empty() || is("DNS") || is("GLOBAL") {
        Unattributed
    } else {
        Proxy
    }
}

/// Classifies a connection's `chains` list following `meow-rs` leaf-first ordering (`chains[0]` is
/// the final outbound leaf and `chains.last()` is the top-level matched policy group).
///
/// Returns `(category, proxy_leaf_name)` where `proxy_leaf_name` is `Some(leaf)` only for
/// [`TrafficCategory::Proxy`].
#[must_use]
pub fn classify_chains(chains: &[String]) -> (TrafficCategory, Option<&str>) {
    let (category, leaf) = chain_leaf(chains);
    (
        category,
        (category == TrafficCategory::Proxy).then_some(leaf),
    )
}

pub(crate) fn chain_leaf(chains: &[String]) -> (TrafficCategory, &str) {
    let leaf = chains
        .iter()
        .map(|hop| hop.trim())
        .find(|hop| !hop.is_empty())
        .unwrap_or_default();
    (classify_leaf(leaf), leaf)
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
        let scaled = (value * f64::from(MULTIPLIER_SCALE)).round();
        (value >= 0.0 && scaled <= f64::from(u32::MAX)).then_some(Self(scaled as u32))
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
        let scale = MULTIPLIER_SCALE as u64;
        let rate = self.0 as u64;
        let fraction = bytes % scale * rate + (carry % MULTIPLIER_SCALE) as u64;
        let bytes = (bytes / scale)
            .saturating_mul(rate)
            .saturating_add(fraction / scale);
        (bytes, (fraction % scale) as u32)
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
        match frac {
            0 => write!(f, "{whole}x"),
            _ if frac.is_multiple_of(100) => write!(f, "{whole}.{}x", frac / 100),
            _ if frac.is_multiple_of(10) => write!(f, "{whole}.{:02}x", frac / 10),
            _ => write!(f, "{whole}.{frac:03}x"),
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
pub fn parse_node_multiplier(name: &str) -> Option<NodeMultiplier> {
    let (mut chinese, mut times, mut ascii) = (None, None, None);
    for (i, mark) in name.match_indices(['倍', '×', 'x', 'X']) {
        let left = &name[..i];
        let right = &name[i + mark.len()..];
        match mark {
            "倍" => {
                let suffix = if let Some(rest) = right.strip_prefix('率') {
                    if let Some(rate) = rate_after_label(left, rest) {
                        return Some(rate);
                    }
                    left
                } else if right.starts_with('速') {
                    continue;
                } else {
                    left.trim_end_matches([' ', '\t'])
                };
                chinese = chinese.or_else(|| suffix_number(suffix));
            }
            "×" if times.is_none() => {
                times = adjacent_rate(left, right, true);
            }
            "x" | "X" if ascii.is_none() => {
                ascii = adjacent_rate(left, right, false);
            }
            _ => {}
        }
    }
    chinese.or(times).or(ascii)
}

fn adjacent_rate(left: &str, right: &str, spaced: bool) -> Option<NodeMultiplier> {
    let (l, r) = if spaced {
        (
            left.trim_end_matches([' ', '\t']),
            right.trim_start_matches([' ', '\t']),
        )
    } else {
        (left, right)
    };
    if (left.ends_with(digit) || (spaced && !r.starts_with(digit))) && !right.starts_with(word) {
        suffix_number(l)
    } else if (right.starts_with(digit) || (spaced && !l.ends_with(digit))) && !left.ends_with(word)
    {
        prefix_number(r).map(|(rate, _)| rate)
    } else {
        None
    }
}

fn rate_after_label(left: &str, rest: &str) -> Option<NodeMultiplier> {
    let mut explicit = false;
    let value = rest.trim_start_matches(|c| {
        let separator = matches!(c, ':' | '：' | '=');
        explicit |= separator;
        separator || matches!(c, ' ' | '\t')
    });
    if !explicit && left.ends_with(['低', '高', '无', '免', '零', '双', '多', '超', '特'])
    {
        return None;
    }
    let (rate, tail) = prefix_number(value)?;
    (explicit || !tail.trim_start().starts_with('号')).then_some(rate)
}

fn digit(c: char) -> bool {
    c.is_ascii_digit()
}

fn word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '.'
}

fn decimal(c: char) -> bool {
    digit(c) || c == '.'
}

fn suffix_number(s: &str) -> Option<NodeMultiplier> {
    let before = s.trim_end_matches(decimal);
    if before.ends_with(word) {
        return None;
    }
    parse_multiplier_number(&s[before.len()..])
}

fn prefix_number(s: &str) -> Option<(NodeMultiplier, &str)> {
    let tail = s.trim_start_matches(decimal);
    if tail.starts_with(word) {
        return None;
    }
    Some((parse_multiplier_number(&s[..s.len() - tail.len()])?, tail))
}

// The scanners only pass ASCII digits and dots. Round half-up in integer milli-units.
fn parse_multiplier_number(raw: &str) -> Option<NodeMultiplier> {
    let bytes = raw.as_bytes();
    let mut value = u32::from(bytes.first()?.checked_sub(b'0')?);
    let mut rest = &bytes[1..];
    if let [d @ b'0'..=b'9', tail @ ..] = rest {
        if value == 0 {
            return None;
        }
        value = value * 10 + u32::from(d - b'0');
        rest = tail;
    }
    let mut milli = value * MULTIPLIER_SCALE;
    if !rest.is_empty() {
        let fraction = rest.strip_prefix(b".")?;
        if fraction.is_empty() || fraction.contains(&b'.') {
            return None;
        }
        let digit = |idx| fraction.get(idx).map_or(0, |d: &u8| u32::from(*d - b'0'));
        milli += digit(0) * 100 + digit(1) * 10 + digit(2) + u32::from(digit(3) >= 5);
    }
    (milli <= MAX_PARSED_MULTIPLIER_MILLI).then(|| NodeMultiplier::from_milli(milli))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    #[test]
    fn multiplier_conversions_keep_nonfinite_and_rounding_boundaries() {
        for invalid in [
            f64::NAN,
            f64::NEG_INFINITY,
            f64::INFINITY,
            -0.0001,
            f64::MAX,
        ] {
            assert_eq!(NodeMultiplier::try_from_f64(invalid), None);
        }
        assert_eq!(
            NodeMultiplier::try_from_f64(-0.0),
            Some(NodeMultiplier::ZERO)
        );
        let max = NodeMultiplier::from_milli(u32::MAX);
        assert_eq!(NodeMultiplier::try_from_f64(max.as_f64()), Some(max));
        assert_eq!(max.to_string(), "4294967.295x");
        for (input, expected) in [
            ("1 x 2", None),
            ("× 2", Some(2000)),
            ("1 × 2", None),
            ("倍率：1.2345", Some(1235)),
            ("低倍率 \t1号", None),
            ("低倍率 \t： =1号", Some(1000)),
            ("2x 3× 4倍", Some(4000)),
        ] {
            assert_eq!(
                parse_node_multiplier(input).map(NodeMultiplier::milli),
                expected,
                "{input}"
            );
        }
    }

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
    fn billed_bytes_and_remainders_match_wide_arithmetic_even_at_saturation() {
        let scale = u128::from(MULTIPLIER_SCALE);
        for raw in [0, 1, 999, 1000, 1001, 1500, 20_000, u32::MAX] {
            for bytes in [
                0,
                1,
                499,
                500,
                999,
                1000,
                1001,
                u64::from(u32::MAX),
                u64::MAX / 20,
                u64::MAX / 2,
                u64::MAX - 1,
                u64::MAX,
            ] {
                for carry in [0, 1, 499, 500, 999, 1000, 1001, u32::MAX] {
                    let exact = u128::from(bytes) * u128::from(raw) + u128::from(carry) % scale;
                    let expected = (
                        (exact / scale).min(u128::from(u64::MAX)) as u64,
                        (exact % scale) as u32,
                    );
                    assert_eq!(
                        NodeMultiplier::from_milli(raw).apply_bytes_with_carry(bytes, carry),
                        expected,
                        "{raw} {bytes} {carry}"
                    );
                }
            }
        }
    }

    #[test]
    fn multiplier_priority_boundaries_and_fixed_point_rounding() {
        for (name, expected) in [
            ("0.1235x", Some(124)),
            ("20.00049999倍", Some(20_000)),
            ("1× 2", Some(1_000)),
            ("1 ×2", Some(2_000)),
            ("1 × 2", None),
            ("x1 2× 3倍 倍率：4", Some(4_000)),
            ("低倍率2", None),
            ("高倍率=2", Some(2_000)),
            ("倍率：0.1.2", None),
            ("2倍速", None),
            ("x4294967295", None),
            ("💤 X0.0005🚆", Some(1)),
            ("倍率:0.9号", Some(900)),
            ("0.5 倍率 2号", None),
            ("x1.", None),
            ("x.5", None),
        ] {
            assert_eq!(
                parse_node_multiplier(name),
                expected.map(NodeMultiplier::from_milli),
                "{name}"
            );
        }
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
