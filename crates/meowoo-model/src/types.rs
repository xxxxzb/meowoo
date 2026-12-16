//! Core domain enums, validated primitives, and core version compatibility rules.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Minimum meow-rs core version supported by this desktop release (equals the bundled floor).
pub const MIN_SUPPORTED_CORE: CoreVersion = CoreVersion {
    major: 0,
    minor: 30,
    patch: 0,
    pre: None,
    build: None,
};

/// Highest meow-rs core version verified against contract tests.
pub const MAX_VERIFIED_CORE: CoreVersion = CoreVersion {
    major: 0,
    minor: 30,
    patch: 99,
    pre: None,
    build: None,
};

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
    pub fn new(major: u64, minor: u64, patch: u64) -> Self {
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
        !build.is_empty()
            && build.split('.').all(|part| {
                !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
    }

    /// Parses the output of `meow -v`, expecting `Meow Meta <semver>` (with optional leading `v`).
    #[must_use]
    pub fn parse_cli_output(output: &str) -> Option<Self> {
        for line in output.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("Meow Meta ") {
                let token = rest.split_whitespace().next()?;
                return token.parse().ok();
            }
        }
        None
    }

    /// Parses `/version` JSON strings such as `"v0.30.0"`, `"0.31.2-alpha+e82adf4"`, or `"0.31.2+e82adf4"`.
    #[must_use]
    pub fn parse_api_version(raw: &str) -> Option<Self> {
        raw.trim().parse().ok()
    }

    /// Reconciles a `/version` API string against the `meow -v` binary version when the API
    /// response omits prerelease or build metadata for the same `(major, minor, patch)`.
    #[must_use]
    pub fn reconcile_live_version(api_version: &str, binary_version: Option<&Self>) -> String {
        if let (Some(api), Some(bin)) = (Self::parse_api_version(api_version), binary_version)
            && (api.major, api.minor, api.patch) == (bin.major, bin.minor, bin.patch)
        {
            let missing_pre_and_build = api.pre.is_none()
                && api.build.is_none()
                && (bin.pre.is_some() || bin.build.is_some());
            let missing_build_only =
                api.pre == bin.pre && api.build.is_none() && bin.build.is_some();
            if missing_pre_and_build || missing_build_only {
                return bin.to_string();
            }
        }
        api_version.to_string()
    }

    /// Compares SemVer 2.0.0 precedence (`major.minor.patch[-pre]`), ignoring `+build` metadata.
    #[must_use]
    pub fn cmp_precedence(&self, other: &Self) -> Ordering {
        compare_semver(
            (self.major, self.minor, self.patch, self.pre.as_deref()),
            (other.major, other.minor, other.patch, other.pre.as_deref()),
        )
    }

    /// Returns true when this binary version satisfies an expected release tag: identical
    /// `major.minor.patch[-pre]`, and matching `+build` whenever `expected` pins one.
    #[must_use]
    pub fn matches_release_tag(&self, expected: &Self) -> bool {
        self.major == expected.major
            && self.minor == expected.minor
            && self.patch == expected.patch
            && self.pre == expected.pre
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
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(lhs), Some(rhs)) => compare_prerelease(lhs, rhs),
        })
}

fn compare_prerelease(a: &str, b: &str) -> Ordering {
    for (lhs, rhs) in a.split('.').zip(b.split('.')) {
        let ord = match (parse_semver_num(lhs, ""), parse_semver_num(rhs, "")) {
            (Ok(ln), Ok(rn)) => ln.cmp(&rn),
            (Ok(_), Err(_)) => Ordering::Less,
            (Err(_), Ok(_)) => Ordering::Greater,
            (Err(_), Err(_)) => lhs.cmp(rhs),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.split('.').count().cmp(&b.split('.').count())
}

fn parse_semver_num(part: &str, err: &'static str) -> Result<u64, &'static str> {
    if part.is_empty()
        || !part.bytes().all(|b| b.is_ascii_digit())
        || (part.len() > 1 && part.starts_with('0'))
    {
        return Err(err);
    }
    part.parse::<u64>().map_err(|_| err)
}

fn is_valid_prerelease_part(part: &str) -> bool {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return false;
    }
    let is_numeric = part.bytes().all(|b| b.is_ascii_digit());
    !(is_numeric && part.len() > 1 && part.starts_with('0'))
}

fn parse_semver_trimmed(s: &str) -> Result<(u64, u64, u64, Option<String>), &'static str> {
    let s = s.strip_prefix('v').unwrap_or(s);
    let (core, pre) = match s.split_once('-') {
        Some((c, p)) if !p.is_empty() && p.split('.').all(is_valid_prerelease_part) => {
            (c, Some(p.to_string()))
        }
        Some(_) => return Err("invalid prerelease tag"),
        None => (s, None),
    };
    let mut parts = core.split('.');
    let major = parse_semver_num(parts.next().ok_or("missing major")?, "invalid major")?;
    let minor = parse_semver_num(parts.next().ok_or("missing minor")?, "invalid minor")?;
    let patch = parse_semver_num(parts.next().ok_or("missing patch")?, "invalid patch")?;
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
            Some((prefix, build_raw)) => {
                if !Self::is_valid_build_metadata(build_raw) {
                    return Err("invalid build metadata");
                }
                (prefix, Some(build_raw.to_string()))
            }
            None => (trimmed, None),
        };
        let (major, minor, patch, pre) = parse_semver_trimmed(without_build)?;
        Ok(Self {
            major,
            minor,
            patch,
            pre,
            build,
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Page {
    #[default]
    Overview,
    Proxies,
    Connections,
    Stats,
    Rules,
    Dns,
    Logs,
    Settings,
}

impl Page {
    pub const ALL: [Self; 8] = [
        Self::Overview,
        Self::Proxies,
        Self::Connections,
        Self::Stats,
        Self::Rules,
        Self::Dns,
        Self::Logs,
        Self::Settings,
    ];

    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Overview => "概览",
            Self::Proxies => "代理",
            Self::Connections => "连接",
            Self::Stats => "统计",
            Self::Rules => "规则",
            Self::Dns => "DNS",
            Self::Logs => "日志",
            Self::Settings => "设置",
        }
    }

    /// Canonical lowercase CLI / Rune scene slug for this page (single source of truth).
    #[must_use]
    pub const fn scene_name(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Proxies => "proxies",
            Self::Connections => "connections",
            Self::Stats => "stats",
            Self::Rules => "rules",
            Self::Dns => "dns",
            Self::Logs => "logs",
            Self::Settings => "settings",
        }
    }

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

/// Native macOS backdrop material applied across the main window surfaces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowMaterial {
    /// Opaque theme-tinted obsidian/porcelain surfaces.
    #[default]
    Solid,
    /// Native macOS translucent glass (`NSGlassEffectView` on macOS 26+, vibrancy on earlier macOS).
    #[serde(alias = "popover")]
    Glass,
}

impl WindowMaterial {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Solid => "纯色",
            Self::Glass => "通透玻璃",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutboundMode {
    #[default]
    Rule,
    Global,
    Direct,
}

impl OutboundMode {
    #[must_use]
    pub const fn as_api_str(self) -> &'static str {
        match self {
            Self::Rule => "rule",
            Self::Global => "global",
            Self::Direct => "direct",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Rule => "规则",
            Self::Global => "全局",
            Self::Direct => "直连",
        }
    }

    #[must_use]
    pub fn parse_lenient(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "global" => Self::Global,
            "direct" => Self::Direct,
            _ => Self::Rule,
        }
    }
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Debug,
    #[default]
    Info,
    Warning,
    Error,
    Silent,
}

impl LogLevel {
    #[must_use]
    pub const fn as_api_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Silent => "silent",
        }
    }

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
    pub const fn label(self) -> &'static str {
        match self {
            Self::Debug => "调试",
            Self::Info => "信息",
            Self::Warning => "警告",
            Self::Error => "错误",
            Self::Silent => "静默",
        }
    }

    #[must_use]
    pub fn parse_lenient(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "debug" | "dbg" | "trace" => Self::Debug,
            "warn" | "warning" | "wrn" => Self::Warning,
            "err" | "error" => Self::Error,
            "silent" | "off" => Self::Silent,
            _ => Self::Info,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DnsMode {
    #[default]
    FakeIp,
    RedirHost,
}

impl DnsMode {
    #[must_use]
    pub const fn as_yaml_str(self) -> &'static str {
        match self {
            Self::FakeIp => "fake-ip",
            Self::RedirHost => "redir-host",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::FakeIp => "Fake-IP",
            Self::RedirHost => "Redir-Host",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Alpha,
}

impl UpdateChannel {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stable => "稳定版",
            Self::Alpha => "Alpha",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ConnectionFilter {
    #[default]
    All,
    Proxy,
    Direct,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TrafficWindow {
    #[default]
    Wave,
    Seconds60,
    Minutes5,
}

impl TrafficWindow {
    #[must_use]
    pub const fn sample_count(self) -> usize {
        match self {
            Self::Wave | Self::Seconds60 => 60,
            Self::Minutes5 => 300,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RegionCode {
    Hk,
    Jp,
    Sg,
    Us,
    Tw,
    Eu,
    Other,
}

impl RegionCode {
    pub const ORDER: [Self; 6] = [Self::Hk, Self::Jp, Self::Sg, Self::Us, Self::Tw, Self::Eu];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Hk => "香港",
            Self::Jp => "日本",
            Self::Sg => "新加坡",
            Self::Us => "美国",
            Self::Tw => "台湾",
            Self::Eu => "欧洲",
            Self::Other => "其他",
        }
    }

    #[must_use]
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Hk => "HK",
            Self::Jp => "JP",
            Self::Sg => "SG",
            Self::Us => "US",
            Self::Tw => "TW",
            Self::Eu => "EU",
            Self::Other => "--",
        }
    }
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
