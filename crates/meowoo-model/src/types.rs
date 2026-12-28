//! Core domain enums, validated primitives, and core version compatibility rules.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Minimum meow-rs core version supported by this desktop release (equals the bundled floor).
pub const MIN_SUPPORTED_CORE: CoreVersion = CoreVersion::new(0, 30, 0);

/// Highest meow-rs core version verified against contract tests.
pub const MAX_VERIFIED_CORE: CoreVersion = CoreVersion::new(0, 30, 99);

/// Parsed SemVer 2.0.0 version of a meow-rs core binary, including optional `+build` metadata.
///
/// `PartialEq`, `Eq`, and `Hash` compare exact build identity (including `build`), whereas
/// [`CoreVersion::cmp_precedence`] implements SemVer 2.0.0 precedence and ignores `build`.
/// `Ord`/`PartialOrd` are intentionally omitted so exact build identity and precedence ordering
/// cannot be conflated or violate Rust's `Eq`/`Ord` contract.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CoreVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
}

impl CoreVersion {
    #[must_use]
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
            pre: None,
            build: None,
        }
    }

    /// Returns true if `build` is valid SemVer 2.0.0 build metadata (non-empty dot-separated
    /// identifiers matching `[0-9A-Za-z-]+`).
    #[must_use]
    pub fn is_valid_build_metadata(build: &str) -> bool {
        build.split('.').all(is_semver_identifier)
    }

    /// Parses the output of `meow -v`, expecting `Meow Meta <semver>` (with optional leading `v`).
    #[must_use]
    pub fn parse_cli_output(output: &str) -> Option<Self> {
        output
            .lines()
            .find_map(|line| line.trim().strip_prefix("Meow Meta "))?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    }

    /// Parses `/version` JSON strings such as `"v0.30.0"`, `"0.31.2-alpha+e82adf4"`, or `"0.31.2+e82adf4"`.
    #[must_use]
    pub fn parse_api_version(raw: &str) -> Option<Self> {
        raw.parse().ok()
    }

    /// Reconciles a `/version` API string against the `meow -v` binary version when the API
    /// response omits prerelease or build metadata for the same `(major, minor, patch)`.
    #[must_use]
    pub fn reconcile_live_version(api_version: &str, binary_version: Option<&Self>) -> String {
        if let Some(bin) = binary_version
            && let Some(api) = Self::parse_api_version(api_version)
            && (api.major, api.minor, api.patch) == (bin.major, bin.minor, bin.patch)
            && api.build.is_none()
            && (api.pre.is_none() || api.pre == bin.pre)
            && (api.pre != bin.pre || bin.build.is_some())
        {
            return bin.to_string();
        }
        api_version.to_string()
    }

    /// Compares SemVer 2.0.0 precedence (`major.minor.patch[-pre]`), ignoring `+build` metadata.
    #[must_use]
    pub fn cmp_precedence(&self, other: &Self) -> Ordering {
        compare_semver(self.version_parts(), other.version_parts())
    }

    fn version_parts(&self) -> (u64, u64, u64, Option<&str>) {
        (self.major, self.minor, self.patch, self.pre.as_deref())
    }

    /// Returns true when this binary version satisfies an expected release tag: identical
    /// `major.minor.patch[-pre]`, and matching `+build` whenever `expected` pins one.
    #[must_use]
    pub fn matches_release_tag(&self, expected: &Self) -> bool {
        self.version_parts() == expected.version_parts()
            && (expected.build.is_none() || self.build == expected.build)
    }

    /// Evaluates compatibility against the app's supported floor and verified ceiling.
    #[must_use]
    pub fn compatibility(&self) -> CompatibilityStatus {
        if self.cmp_precedence(&MIN_SUPPORTED_CORE).is_lt() {
            CompatibilityStatus::BelowMinimum
        } else if self.cmp_precedence(&MAX_VERIFIED_CORE).is_gt() {
            CompatibilityStatus::UnverifiedHigher
        } else {
            CompatibilityStatus::Supported
        }
    }
}

pub(crate) fn compare_semver(
    a: (u64, u64, u64, Option<&str>),
    b: (u64, u64, u64, Option<&str>),
) -> Ordering {
    (a.0, a.1, a.2)
        .cmp(&(b.0, b.1, b.2))
        .then_with(|| match (a.3, b.3) {
            (Some(lhs), Some(rhs)) => compare_prerelease(lhs, rhs),
            (lhs, rhs) => rhs.is_some().cmp(&lhs.is_some()),
        })
}

fn compare_prerelease(a: &str, b: &str) -> Ordering {
    // SemVer puts numeric identifiers (Ok) before text (Err), then compares by value.
    fn identifier(part: &str) -> Result<u64, &str> {
        parse_semver_num(part).ok_or(part)
    }
    a.split('.')
        .map(identifier)
        .cmp(b.split('.').map(identifier))
}

fn parse_semver_num(part: &str) -> Option<u64> {
    match part.as_bytes() {
        [b'+', ..] | [b'0', _, ..] => None,
        _ => part.parse().ok(),
    }
}

fn is_semver_identifier(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn is_valid_prerelease_part(part: &str) -> bool {
    is_semver_identifier(part)
        && !(part.len() > 1 && part.starts_with('0') && part.bytes().all(|b| b.is_ascii_digit()))
}

fn parse_semver_trimmed(s: &str) -> Result<(u64, u64, u64, Option<String>), &'static str> {
    let s = s.strip_prefix('v').unwrap_or(s);
    let (core, pre) = match s.split_once('-') {
        Some((c, p)) if p.split('.').all(is_valid_prerelease_part) => (c, Some(p.to_string())),
        Some(_) => return Err("invalid prerelease tag"),
        None => (s, None),
    };
    let mut parts = core.split('.');
    let major = parse_semver_num(parts.next().ok_or("missing major")?).ok_or("invalid major")?;
    let minor = parse_semver_num(parts.next().ok_or("missing minor")?).ok_or("invalid minor")?;
    let patch = parse_semver_num(parts.next().ok_or("missing patch")?).ok_or("invalid patch")?;
    if parts.next().is_some() {
        return Err("unexpected extra version component");
    }
    Ok((major, minor, patch, pre))
}

pub(crate) fn parse_semver(s: &str) -> Result<(u64, u64, u64, Option<String>), &'static str> {
    parse_semver_trimmed(s.trim())
}

pub(crate) fn fmt_semver(
    f: &mut fmt::Formatter<'_>,
    major: u64,
    minor: u64,
    patch: u64,
    pre: Option<&str>,
) -> fmt::Result {
    write!(f, "{major}.{minor}.{patch}")?;
    if let Some(pre) = pre {
        write!(f, "-{pre}")?;
    }
    Ok(())
}

impl fmt::Display for CoreVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_semver(f, self.major, self.minor, self.patch, self.pre.as_deref())?;
        if let Some(build) = self.build.as_deref() {
            write!(f, "+{build}")?;
        }
        Ok(())
    }
}

impl FromStr for CoreVersion {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        let (without_build, build) = match trimmed.split_once('+') {
            Some((prefix, build)) if Self::is_valid_build_metadata(build) => {
                (prefix, Some(build.to_owned()))
            }
            Some(_) => return Err("invalid build metadata"),
            None => (trimmed, None),
        };
        let (major, minor, patch, pre) = parse_semver_trimmed(without_build)?;
        Ok(Self {
            pre,
            build,
            ..Self::new(major, minor, patch)
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompatibilityStatus {
    Supported,
    BelowMinimum,
    UnverifiedHigher,
}

/// Validated unprivileged TCP/UDP port in `1024..=65535`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u16", into = "u16")]
pub struct Port(u16);

impl Port {
    pub const MIN_USER_PORT: u16 = 1024;
    pub const DEFAULT_MIXED: Self = Self(7890);
    pub const DEV_MIXED: Self = Self(17890);

    pub fn try_new(port: u16) -> Result<Self, &'static str> {
        if port >= Self::MIN_USER_PORT {
            Ok(Self(port))
        } else {
            Err("port must be in 1024..=65535")
        }
    }

    #[must_use]
    pub const fn get(self) -> u16 {
        self.0
    }
}

impl TryFrom<u16> for Port {
    type Error = &'static str;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<Port> for u16 {
    fn from(port: Port) -> Self {
        port.0
    }
}

impl fmt::Display for Port {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

// Each option declares its display and protocol names together.
macro_rules! named_options {
    ($(#[$attr:meta])* pub enum $name:ident ($first:ident -> $result:ty) {
        $($(#[$tag:meta])* $variant:ident => $value:literal,)+
    }) => {
        $(#[$attr])*
        pub enum $name {
            $($(#[$tag])* $variant,)+
        }

        impl $name {
            pub const ALL: [Self; [$(Self::$variant),+].len()] = [$(Self::$variant),+];

            #[must_use]
            pub const fn $first(self) -> $result {
                match self { $(Self::$variant => $value,)+ }
            }
        }
    };
    ($(#[$attr:meta])* pub enum $name:ident ($first:ident, $second:ident) {
        $($(#[$tag:meta])* $variant:ident => ($a:literal, $b:literal),)+
    }) => {
        $crate::types::named_options! {
            $(#[$attr])* pub enum $name ($first -> &'static str) {
                $($(#[$tag])* $variant => $a,)+
            }
        }

        impl $name {
            #[must_use]
            pub const fn $second(self) -> &'static str {
                match self { $(Self::$variant => $b,)+ }
            }
        }
    };
}

pub(crate) use named_options;

named_options! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum Page (scene_name, title) {
        #[default] Overview => ("overview", "概览"),
        Proxies => ("proxies", "代理"),
        Connections => ("connections", "连接"),
        Stats => ("stats", "统计"),
        Rules => ("rules", "规则"),
        Dns => ("dns", "DNS"),
        Logs => ("logs", "日志"),
        Settings => ("settings", "设置"),
    }
}

impl Page {
    /// Resolves a CLI or Rune scene slug without trimming or accepting aliases.
    #[must_use]
    pub fn from_scene_name(raw: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|page| raw.eq_ignore_ascii_case(page.scene_name()))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePreference {
    System,
    #[default]
    Dark,
    Light,
}

named_options! {
    /// Native macOS backdrop material applied across the main window surfaces.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum WindowMaterial (label -> &'static str) {
        /// Opaque theme-tinted obsidian/porcelain surfaces.
        #[default] Solid => "纯色",
        /// Native macOS translucent glass on newer versions, vibrancy on earlier macOS.
        #[serde(alias = "popover")] Glass => "通透玻璃",
    }
}

named_options! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum OutboundMode (as_api_str, label) {
        #[default] Rule => ("rule", "规则"),
        Global => ("global", "全局"),
        Direct => ("direct", "直连"),
    }
}

impl OutboundMode {
    #[must_use]
    pub fn parse_lenient(s: &str) -> Self {
        Self::parse_known(s).unwrap_or_default()
    }

    pub(crate) fn parse_known(s: &str) -> Option<Self> {
        let s = s.trim();
        Self::ALL
            .into_iter()
            .find(|mode| s.eq_ignore_ascii_case(mode.as_api_str()))
    }
}

named_options! {
    #[derive(
        Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
    )]
    #[serde(rename_all = "lowercase")]
    pub enum LogLevel (as_api_str, label) {
        Debug => ("debug", "调试"),
        #[default] Info => ("info", "信息"),
        Warning => ("warning", "警告"),
        Error => ("error", "错误"),
        Silent => ("silent", "静默"),
    }
}

impl LogLevel {
    #[must_use]
    pub const fn short_tag(self) -> &'static str {
        match self {
            Self::Debug => "DBG",
            Self::Info => "INF",
            Self::Warning => "WRN",
            Self::Error => "ERR",
            Self::Silent => "OFF",
        }
    }

    #[must_use]
    pub fn parse_lenient(s: &str) -> Self {
        let s = s.trim();
        match s {
            _ if s.eq_ignore_ascii_case("trace") => Self::Debug,
            _ if s.eq_ignore_ascii_case("warn") => Self::Warning,
            _ => Self::ALL
                .into_iter()
                .find(|level| {
                    s.eq_ignore_ascii_case(level.as_api_str())
                        || s.eq_ignore_ascii_case(level.short_tag())
                })
                .unwrap_or_default(),
        }
    }
}

named_options! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "kebab-case")]
    pub enum DnsMode (as_yaml_str, label) {
        #[default] FakeIp => ("fake-ip", "Fake-IP"),
        RedirHost => ("redir-host", "Redir-Host"),
    }
}

named_options! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum UpdateChannel (label -> &'static str) {
        #[default] Stable => "稳定版",
        Alpha => "Alpha",
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ConnectionFilter {
    #[default]
    All,
    Proxy,
    Direct,
}

named_options! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum TrafficWindow (sample_count -> usize) {
        #[default] Wave => 60,
        Seconds60 => 60,
        Minutes5 => 300,
    }
}

named_options! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
    pub enum RegionCode (badge, label) {
        Hk => ("HK", "香港"),
        Jp => ("JP", "日本"),
        Sg => ("SG", "新加坡"),
        Us => ("US", "美国"),
        Tw => ("TW", "台湾"),
        Eu => ("EU", "欧洲"),
        Other => ("--", "其他"),
    }
}

impl RegionCode {
    pub const ORDER: [Self; 6] = [Self::Hk, Self::Jp, Self::Sg, Self::Us, Self::Tw, Self::Eu];
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RegionFilter {
    #[default]
    All,
    Region(RegionCode),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProxySort {
    #[default]
    ConfigOrder,
    DelayAsc,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_level_aliases_and_semver_error_order_stay_stable() {
        for level in [
            LogLevel::Debug,
            LogLevel::Info,
            LogLevel::Warning,
            LogLevel::Error,
            LogLevel::Silent,
        ] {
            assert_eq!(LogLevel::parse_lenient(level.short_tag()), level);
            assert_eq!(LogLevel::parse_lenient(level.as_api_str()), level);
        }
        assert_eq!(LogLevel::parse_lenient(" TrAcE "), LogLevel::Debug);
        assert_eq!(LogLevel::parse_lenient(" wArN "), LogLevel::Warning);
        assert_eq!(LogLevel::parse_lenient("🦀"), LogLevel::Info);
        for (s, error) in [
            ("1.2.3-01+", "invalid build metadata"),
            ("1.2.3-01", "invalid prerelease tag"),
            ("1.2", "missing patch"),
            ("1.02.3", "invalid minor"),
            ("1.2.18446744073709551616", "invalid patch"),
        ] {
            assert_eq!(s.parse::<CoreVersion>(), Err(error));
        }
    }

    #[test]
    fn option_names_keep_scene_order_and_distinct_wire_and_display_labels() {
        let scenes = [
            ("overview", "概览"),
            ("proxies", "代理"),
            ("connections", "连接"),
            ("stats", "统计"),
            ("rules", "规则"),
            ("dns", "DNS"),
            ("logs", "日志"),
            ("settings", "设置"),
        ];
        assert_eq!(Page::ALL.map(|p| (p.scene_name(), p.title())), scenes);
        for page in Page::ALL {
            assert_eq!(
                Page::from_scene_name(&page.scene_name().to_ascii_uppercase()),
                Some(page)
            );
        }
        assert_eq!(Page::from_scene_name(" dns "), None);
        assert_eq!(Page::default(), Page::Overview);
        assert_eq!(LogLevel::default(), LogLevel::Info);
        for (level, wire, label, tag) in [
            (LogLevel::Debug, "debug", "调试", "DBG"),
            (LogLevel::Info, "info", "信息", "INF"),
            (LogLevel::Warning, "warning", "警告", "WRN"),
            (LogLevel::Error, "error", "错误", "ERR"),
            (LogLevel::Silent, "silent", "静默", "OFF"),
        ] {
            assert_eq!(
                (level.as_api_str(), level.label(), level.short_tag()),
                (wire, label, tag)
            );
            assert_eq!(LogLevel::parse_lenient(tag), level);
        }
        assert_eq!(
            RegionCode::ORDER.map(RegionCode::badge),
            ["HK", "JP", "SG", "US", "TW", "EU"]
        );
        assert_eq!(RegionCode::Other.badge(), "--");
        assert_eq!(DnsMode::default().as_yaml_str(), "fake-ip");
        assert_eq!(DnsMode::RedirHost.label(), "Redir-Host");
        assert_eq!(OutboundMode::default().as_api_str(), "rule");
        assert_eq!(OutboundMode::parse_lenient(" DIRECT ").label(), "直连");
    }

    #[test]
    fn prerelease_sort_keeps_numeric_before_text_and_shorter_prefix_first() {
        let versions = [
            "1", "2", "10", "alpha", "alpha.1", "alpha.2", "alpha.b", "beta",
        ];
        for pair in versions.windows(2) {
            assert!(compare_prerelease(pair[0], pair[1]).is_lt());
            assert!(compare_prerelease(pair[1], pair[0]).is_gt());
        }
        assert_eq!("1.2.+dev".parse::<CoreVersion>(), Err("invalid patch"));
        assert_eq!("1.2".parse::<CoreVersion>(), Err("missing patch"));
        assert_eq!(
            "1.2.3-".parse::<CoreVersion>(),
            Err("invalid prerelease tag")
        );
    }

    #[test]
    fn parses_cli_and_api_versions() {
        let v = CoreVersion::parse_cli_output("Meow Meta 0.30.0\n").unwrap();
        assert_eq!(v, CoreVersion::new(0, 30, 0));
        assert_eq!(v.compatibility(), CompatibilityStatus::Supported);

        let api = CoreVersion::parse_api_version("v0.31.0-alpha.1").unwrap();
        assert_eq!(api.major, 0);
        assert_eq!(api.minor, 31);
        assert_eq!(api.pre.as_deref(), Some("alpha.1"));
        assert_eq!(api.compatibility(), CompatibilityStatus::UnverifiedHigher);

        let old = CoreVersion::new(0, 29, 9);
        assert_eq!(old.compatibility(), CompatibilityStatus::BelowMinimum);
        assert!(
            CoreVersion::new(0, 30, 0)
                .cmp_precedence(&"0.30.0-alpha.1".parse().unwrap())
                .is_gt()
        );
    }

    #[test]
    fn core_version_compares_numeric_prerelease_identifiers_numerically() {
        let a2: CoreVersion = "0.30.0-alpha.2".parse().unwrap();
        let a10: CoreVersion = "0.30.0-alpha.10".parse().unwrap();
        let rc1: CoreVersion = "0.30.0-rc.1".parse().unwrap();
        let stable: CoreVersion = "0.30.0".parse().unwrap();
        assert!(a10.cmp_precedence(&a2).is_gt());
        assert!(rc1.cmp_precedence(&a10).is_gt());
        assert!(stable.cmp_precedence(&rc1).is_gt());
        assert!("01.30.0".parse::<CoreVersion>().is_err());
        assert!("0.30.0-alpha..1".parse::<CoreVersion>().is_err());
    }

    #[test]
    fn core_version_parses_retains_and_ignores_build_metadata_in_precedence() {
        let alpha_cli =
            CoreVersion::parse_cli_output("Meow Meta 0.31.2-alpha+e82adf4 darwin arm64\n").unwrap();
        assert_eq!(alpha_cli.major, 0);
        assert_eq!(alpha_cli.minor, 31);
        assert_eq!(alpha_cli.patch, 2);
        assert_eq!(alpha_cli.pre.as_deref(), Some("alpha"));
        assert_eq!(alpha_cli.build.as_deref(), Some("e82adf4"));
        assert_eq!(alpha_cli.to_string(), "0.31.2-alpha+e82adf4");
        assert_eq!(
            alpha_cli.compatibility(),
            CompatibilityStatus::UnverifiedHigher
        );

        let stable_cli = CoreVersion::parse_cli_output("Meow Meta 0.31.2+e82adf4\n").unwrap();
        assert_eq!(stable_cli.pre, None);
        assert_eq!(stable_cli.build.as_deref(), Some("e82adf4"));
        assert_eq!(stable_cli.to_string(), "0.31.2+e82adf4");

        let hyphen_build = CoreVersion::parse_api_version("v0.30.5+git-2026.001").unwrap();
        assert_eq!(hyphen_build.pre, None);
        assert_eq!(hyphen_build.build.as_deref(), Some("git-2026.001"));
        assert_eq!(hyphen_build.compatibility(), CompatibilityStatus::Supported);

        let build_a: CoreVersion = "0.31.2-alpha+e82adf4".parse().unwrap();
        let build_b: CoreVersion = "0.31.2-alpha+f93bcf5".parse().unwrap();
        let plain: CoreVersion = "0.31.2-alpha".parse().unwrap();
        assert_eq!(build_a.cmp_precedence(&build_b), Ordering::Equal);
        assert_eq!(build_a.cmp_precedence(&plain), Ordering::Equal);
        assert_ne!(build_a, build_b);
        assert_ne!(build_a, plain);
        let mut set = std::collections::HashSet::new();
        assert!(set.insert(build_a));
        assert!(set.insert(build_b));
        assert!(set.insert(plain));

        assert_eq!(
            "0.30.0+e82adf4"
                .parse::<CoreVersion>()
                .unwrap()
                .compatibility(),
            CompatibilityStatus::Supported
        );
        assert_eq!(
            "0.30.99+e82adf4"
                .parse::<CoreVersion>()
                .unwrap()
                .compatibility(),
            CompatibilityStatus::Supported
        );
        assert_eq!(
            "0.30.0-alpha+e82adf4"
                .parse::<CoreVersion>()
                .unwrap()
                .compatibility(),
            CompatibilityStatus::BelowMinimum
        );

        let tag_plain: CoreVersion = "0.31.2".parse().unwrap();
        let bin_with_build: CoreVersion = "0.31.2+e82adf4".parse().unwrap();
        let tag_pinned: CoreVersion = "0.31.2+e82adf4".parse().unwrap();
        let bin_other_build: CoreVersion = "0.31.2+deadbee".parse().unwrap();
        assert!(bin_with_build.matches_release_tag(&tag_plain));
        assert!(bin_with_build.matches_release_tag(&tag_pinned));
        assert!(!bin_other_build.matches_release_tag(&tag_pinned));
        assert!(!tag_plain.matches_release_tag(&tag_pinned));
        assert!(!alpha_cli.matches_release_tag(&tag_plain));

        for invalid in [
            "0.31.2+",
            "0.31.2-alpha+",
            "0.31.2+.e82adf4",
            "0.31.2+e82adf4.",
            "0.31.2+a..b",
            "0.31.2+a+b",
            "0.31.2+bad_char",
            "0.31.2+bad/char",
            "0.31.2+bad char",
            "0.31.2-+e82adf4",
            "+e82adf4",
            "0.31.2 +e82adf4",
            "0.31.2-alpha +e82adf4",
            "0.31.2\t+e82adf4",
            "0.31.2\n+e82adf4",
            "v0.31.2 +e82adf4",
            "0.31.2-01",
            "0.31.2-00",
            "0.31.2-01+e82adf4",
            "0.31.2-alpha.01+e82adf4",
        ] {
            assert!(
                invalid.parse::<CoreVersion>().is_err(),
                "invalid SemVer input {invalid:?} must be rejected"
            );
        }

        for valid in [
            "0.31.2-0+e82adf4",
            "0.31.2-01a+e82adf4",
            "0.31.2-alpha.0+e82adf4",
            "0.31.2-0-1+e82adf4",
            " 0.31.2-alpha+e82adf4 ",
        ] {
            assert!(
                valid.parse::<CoreVersion>().is_ok(),
                "valid SemVer input {valid:?} must parse"
            );
        }
    }

    #[test]
    fn port_rejects_privileged_ports() {
        assert!(Port::try_new(80).is_err());
        assert!(Port::try_new(1023).is_err());
        assert_eq!(Port::try_new(1024).unwrap().get(), 1024);
        assert_eq!(Port::try_new(7890).unwrap().get(), 7890);
    }

    #[test]
    fn page_scene_names_are_unique_and_round_trip() {
        let mut seen = std::collections::BTreeSet::new();
        for page in Page::ALL {
            let slug = page.scene_name();
            assert!(!slug.is_empty());
            assert_eq!(slug, slug.to_ascii_lowercase());
            assert!(seen.insert(slug), "duplicate page scene slug: {slug}");
            assert_eq!(Page::from_scene_name(slug), Some(page));
            assert_eq!(
                Page::from_scene_name(&slug.to_ascii_uppercase()),
                Some(page)
            );
        }
        assert_eq!(Page::from_scene_name("nonexistent"), None);
    }

    #[test]
    fn reconcile_live_version_restores_missing_prerelease_and_build_metadata() {
        let stable: CoreVersion = "0.31.3".parse().unwrap();
        let alpha_build: CoreVersion = "0.31.3-alpha+d0ab7e4".parse().unwrap();
        let stable_build: CoreVersion = "0.31.3+d0ab7e4".parse().unwrap();
        let other_patch: CoreVersion = "0.31.4-alpha+d0ab7e4".parse().unwrap();

        assert_eq!(
            CoreVersion::reconcile_live_version("v0.31.3", Some(&stable)),
            "v0.31.3"
        );
        assert_eq!(
            CoreVersion::reconcile_live_version("v0.31.3", Some(&alpha_build)),
            "0.31.3-alpha+d0ab7e4"
        );
        assert_eq!(
            CoreVersion::reconcile_live_version("v0.31.3", Some(&stable_build)),
            "0.31.3+d0ab7e4"
        );
        assert_eq!(
            CoreVersion::reconcile_live_version("v0.31.3-alpha", Some(&alpha_build)),
            "0.31.3-alpha+d0ab7e4"
        );
        assert_eq!(
            CoreVersion::reconcile_live_version("v0.31.3-rc.1", Some(&alpha_build)),
            "v0.31.3-rc.1"
        );
        assert_eq!(
            CoreVersion::reconcile_live_version("0.31.3-alpha+9999999", Some(&alpha_build)),
            "0.31.3-alpha+9999999"
        );
        assert_eq!(
            CoreVersion::reconcile_live_version("v0.31.3", Some(&other_patch)),
            "v0.31.3"
        );
        assert_eq!(
            CoreVersion::reconcile_live_version("v0.31.3", None),
            "v0.31.3"
        );
        assert_eq!(
            CoreVersion::reconcile_live_version("Prerelease-Alpha", Some(&alpha_build)),
            "Prerelease-Alpha"
        );
    }
}
