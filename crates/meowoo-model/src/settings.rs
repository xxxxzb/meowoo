//! User settings, subscription metadata (credentials stay in Keychain), and system takeover states.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::rule_overlay::{BOOTSTRAP_RULE_SCOPE, RuleOverlay};
use crate::stats::StatsUsageConfig;
use crate::types::{
    DnsMode, LogLevel, OutboundMode, Port, ThemePreference, UpdateChannel, WindowMaterial,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubscriptionKind {
    #[default]
    Remote,
    LocalFile,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubscriptionSourceInputKind {
    RemoteUrl,
    ProxyLinks,
    Yaml,
    LocalPath,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionPreview {
    pub kind: SubscriptionSourceInputKind,
    pub source_label: String,
    pub suggested_name: String,
    pub node_count: usize,
}

pub const PROXY_URI_SCHEMES: &[&str] = &[
    "ss://",
    "trojan://",
    "vless://",
    "vmess://",
    "hysteria2://",
    "hy2://",
    "anytls://",
];

fn trim_input(raw: &str) -> &str {
    raw.trim().trim_start_matches('\u{feff}').trim()
}

pub(crate) fn source_schemes() -> impl Iterator<Item = &'static str> {
    ["http://", "https://"]
        .into_iter()
        .chain(PROXY_URI_SCHEMES.iter().copied())
}

pub(crate) fn source_scheme(raw: &str) -> Option<&'static str> {
    source_schemes().find(|scheme| {
        raw.get(..scheme.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(scheme))
    })
}

#[must_use]
pub fn classify_subscription_source(raw: &str) -> SubscriptionSourceInputKind {
    use SubscriptionSourceInputKind as Kind;
    let raw = trim_input(raw);
    let first = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .unwrap_or("");
    match source_scheme(first) {
        Some("http://" | "https://") => Kind::RemoteUrl,
        Some(_) => Kind::ProxyLinks,
        None if raw.contains('\n') => Kind::Yaml,
        None if raw.trim_matches(['\'', '"']).starts_with(['/', '~', '.']) => Kind::LocalPath,
        None if raw.starts_with('{') || first.contains(": ") || first.ends_with(':') => Kind::Yaml,
        None => Kind::LocalPath,
    }
}

#[must_use]
pub fn subscription_name_contains_source(name: &str) -> bool {
    !name.trim().is_empty() && validate_subscription_name(name).is_err()
}

enum CredentialField {
    Login,
    Authorization,
    Value,
}

fn credential_field(key: &str) -> Option<CredentialField> {
    let key = key.trim();
    let classify = |field: &str| {
        let mut normalized = [0; "private-key-passphrase".len()];
        let key = normalized.get_mut(..field.len())?;
        for (dst, byte) in key.iter_mut().zip(field.bytes()) {
            *dst = match byte {
                b'_' => b'-',
                _ => byte.to_ascii_lowercase(),
            };
        }
        match &*key {
            b"password" | b"auth" | b"auth-str" => Some(CredentialField::Login),
            b"authorization" | b"proxy-authorization" => Some(CredentialField::Authorization),
            b"username"
            | b"obfs-password"
            | b"uuid"
            | b"token"
            | b"access-token"
            | b"secret"
            | b"api-key"
            | b"passphrase"
            | b"private-key-passphrase"
            | b"x-api-key"
            | b"private-key"
            | b"client-key"
            | b"key"
            | b"short-id"
            | b"pre-shared-key"
            | b"preshared-key"
            | b"psk" => Some(CredentialField::Value),
            _ => None,
        }
    };
    classify(key).or_else(|| {
        key.rsplit_once('_')
            .and_then(|(_, suffix)| classify(suffix))
    })
}

#[must_use]
pub fn alias_repeats_credential_field(name: &str, key: &str, value: &str) -> bool {
    let Some(field) = credential_field(key) else {
        return false;
    };
    let repeats = |part: &str| {
        let part = part.trim();
        !part.is_empty() && name.contains(part)
    };
    repeats(value)
        || match field {
            CredentialField::Login => value
                .split_once(':')
                .is_some_and(|(user, pass)| repeats(user) || repeats(pass)),
            CredentialField::Authorization => value
                .trim()
                .split_once(char::is_whitespace)
                .is_some_and(|(_, token)| repeats(token)),
            CredentialField::Value => false,
        }
}

#[must_use]
pub fn credential_start(text: &str) -> Option<usize> {
    let field = text.match_indices([':', '=']).find_map(|(i, _)| {
        let prefix = text[..i]
            .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`'));
        let key = prefix
            .rsplit(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_'))
            .next()
            .unwrap_or_default();
        credential_field(key).map(|_| prefix.len() - key.len())
    });
    field.into_iter().chain(inline_login_start(text)).min()
}

fn inline_login_start(text: &str) -> Option<usize> {
    let (prefix, _) = text.rsplit_once('@')?;
    let mut end = 0;
    prefix
        .split_inclusive(char::is_whitespace)
        .find_map(|part| {
            let start = end;
            end += part.len();
            let word = part.trim_end();
            let (user, value) = word.split_once(':')?;
            (word == part
                || value.contains('@')
                || (!value.is_empty()
                    && !is_diagnostic_address_or_time(word, user, value, &prefix[end..])))
            .then_some(start)
        })
}

fn is_diagnostic_address_or_time(word: &str, user: &str, value: &str, following: &str) -> bool {
    let word = word.trim_end_matches([',', ';']);
    if word.parse::<std::net::SocketAddr>().is_ok() {
        return true;
    }
    if value.contains(':')
        && word.bytes().all(|b| {
            b.is_ascii_digit() || matches!(b, b':' | b'.' | b'[' | b']' | b'T' | b'Z' | b'+' | b'-')
        })
    {
        return true;
    }
    if user.contains('@') || value.trim_end_matches([',', ';']).parse::<u16>().is_err() {
        return false;
    }
    let rest = following.trim();
    let spaced = following.ends_with(char::is_whitespace);
    if rest.is_empty() || (rest.eq_ignore_ascii_case("via") && spaced) {
        return true;
    }
    let host = user.contains('.')
        || user.eq_ignore_ascii_case("host")
        || user.eq_ignore_ascii_case("localhost");
    host && (following.contains(':')
        || spaced
        || following.split_whitespace().any(|word| {
            matches!(word, "联系人" | "邮箱")
                || word.eq_ignore_ascii_case("contact")
                || word.eq_ignore_ascii_case("email")
        }))
}

pub fn validate_subscription_name(name: &str) -> Result<(), &'static str> {
    validate_name(name, false)
}

fn is_plain_label(label: &str) -> bool {
    label.starts_with(char::is_alphanumeric)
        && label
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.' | '·' | '(' | ')'))
}

fn validate_name(name: &str, keep_legacy_label: bool) -> Result<(), &'static str> {
    let name = trim_input(name);
    if name.is_empty() {
        return Err("请输入订阅名称");
    }
    if name.contains("://") {
        return Err("订阅名称不能包含链接，请将链接填入来源。");
    }
    if credential_start(name).is_some() {
        return Err("订阅名称不能包含凭据，请修改名称。");
    }
    const PROFILE_ERROR: &str = "订阅名称看起来像配置内容，请修改名称。";
    if name.contains(['\n', '\r']) || (name.starts_with(['{', '[']) && name.contains(':')) {
        return Err(PROFILE_ERROR);
    }
    if let Some((key, value)) = name.split_once(':')
        && matches!(
            key.trim_matches([' ', '\t', '"', '\'']),
            "proxies" | "proxy-providers" | "proxy-groups" | "rules"
        )
        && !(keep_legacy_label && is_plain_label(value.trim()))
    {
        return Err(PROFILE_ERROR);
    }
    Ok(())
}

pub fn validate_subscription_input(raw: &str) -> Result<SubscriptionSourceInputKind, &'static str> {
    use SubscriptionSourceInputKind as Kind;
    let raw = trim_input(raw);
    if raw.is_empty() {
        return Err("请粘贴订阅链接、节点分享链接、YAML 内容或输入文件路径");
    }
    if raw.len() > 2 * 1024 * 1024 {
        return Err("内容较大，请保存为文件后使用「选择文件」。");
    }
    let kind = classify_subscription_source(raw);
    if kind == Kind::RemoteUrl {
        let rest = raw.split_once("://").map_or("", |(_, rest)| rest);
        if rest.is_empty() || rest.starts_with(['/', '?', '#']) || raw.contains(char::is_whitespace)
        {
            return Err("请检查订阅链接，每次只能导入一个 HTTP(S) 地址");
        }
    } else if kind == Kind::LocalPath {
        let path = raw.trim_matches(['\'', '"']);
        if path.contains("://") {
            return Err("不支持此链接，请使用 HTTP(S) 订阅或节点分享链接");
        }
        if !path.starts_with(['/', '~', '.'])
            && !path.rsplit_once('.').is_some_and(|(_, ext)| {
                ["yaml", "yml", "txt", "conf"]
                    .iter()
                    .any(|v| ext.eq_ignore_ascii_case(v))
            })
        {
            return Err("订阅链接需要以 http:// 或 https:// 开头");
        }
    }
    Ok(kind)
}

/// Non-secret metadata for a subscription or local profile.
///
/// The actual subscription URL is treated as a credential and stored in the OS keychain
/// under `subscription:<id>`. For local files imported from disk, the full filesystem path
/// is stored in private (`0600`) app storage rather than `settings.json` (`0644`); only the
/// redacted host or filename and a boolean flag (`has_local_source`) are persisted here.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubscriptionMeta {
    pub id: String,
    pub name: String,
    pub kind: SubscriptionKind,
    pub source_label: String,
    pub has_local_source: bool,
    pub node_count: usize,
    pub used_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub expire_date: Option<String>,
    /// Last action, written as `"刚刚更新"` etc.; [`Self::updated_display`] turns the `刚刚`
    /// prefix into a live relative time from `updated_at_unix`.
    pub updated_label: Option<String>,
    /// Unix timestamp (seconds) of the action recorded in `updated_label`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at_unix: Option<u64>,
    /// Unix timestamp (seconds) of the last successful `subscription-userinfo` header sync.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub userinfo_synced_at_unix: Option<u64>,
    /// Diagnostic summary recorded when the most recent remote usage sync failed and
    /// automatically fell back to local estimation using the last known baseline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_sync_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_number: Option<usize>,
}

impl SubscriptionMeta {
    #[must_use]
    pub fn synced_usage(&self) -> Option<(u64, u64)> {
        self.used_bytes
            .zip(self.userinfo_synced_at_unix.filter(|&at| at > 0))
    }

    pub fn validate_edit_name(&self, name: &str, source_changed: bool) -> Result<(), &'static str> {
        validate_name(name, source_changed && name == self.name)
    }

    /// Returns true if this subscription supports manual refresh (`RefreshSubscription`):
    /// either a remote URL subscription or a local-file profile linked to a source file on disk.
    #[must_use]
    pub fn can_refresh(&self) -> bool {
        self.kind == SubscriptionKind::Remote || self.has_local_source
    }

    /// Records `label` (e.g. `"刚刚更新"`) as happening at `now_unix`.
    pub fn mark_updated(&mut self, label: &str, now_unix: u64) {
        self.updated_label = Some(label.to_string());
        self.updated_at_unix = Some(now_unix);
    }

    /// The update label as of `now_unix`: `"刚刚更新"` ages into `"5 分钟前更新"`. Labels
    /// saved before `updated_at_unix` existed fall back to the last usage sync, or are hidden
    /// rather than claim a stale "刚刚".
    #[must_use]
    pub fn updated_display(&self, now_unix: u64) -> Option<String> {
        let label = self.updated_label.as_deref()?;
        let Some(action) = label.strip_prefix("刚刚") else {
            return Some(label.to_string());
        };
        let at = self
            .updated_at_unix
            .filter(|&ts| ts > 0)
            .or(self.userinfo_synced_at_unix)?;
        let rel = crate::format::format_relative_unix_opt(at, now_unix)?;
        Some(crate::format::with_action(rel, action))
    }
}

fn default_auto_check_app_update() -> bool {
    true
}

/// Controls whether Meowoo preserves subscription-provided DNS & hosts configuration or
/// overrides DNS with Meowoo's built-in settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DnsConfigStrategy {
    #[default]
    Subscription,
    Override,
}

impl DnsConfigStrategy {
    #[must_use]
    pub const fn is_override(self) -> bool {
        matches!(self, Self::Override)
    }
}

/// Default domestic-first DNS-over-HTTPS upstream used by `DnsConfigStrategy::Override`.
pub const DEFAULT_DNS_UPSTREAM: &str = "https://223.5.5.5/dns-query";

/// Legacy v0.4.2 default DoH upstream migrated on load when `dns_strategy` is absent.
const LEGACY_DEFAULT_DNS_UPSTREAM: &str = "https://1.1.1.1/dns-query";

/// Default macOS system-proxy bypass domains/CIDRs matching Meowoo's historical baseline.
pub const DEFAULT_SYSTEM_PROXY_BYPASS: &[&str] = &[
    "127.0.0.1",
    "localhost",
    "*.local",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "100.64.0.0/10",
    "198.18.0.0/15",
    "::1",
];

/// Maximum number of user-configured entries allowed in `AppSettings::system_proxy_bypass`.
pub const MAX_SYSTEM_PROXY_BYPASS_ENTRIES: usize = 512;

/// Maximum UTF-8 byte length for a single system-proxy bypass entry.
pub const MAX_SYSTEM_PROXY_BYPASS_ENTRY_LEN: usize = 253;

#[must_use]
pub fn default_system_proxy_bypass() -> Vec<String> {
    DEFAULT_SYSTEM_PROXY_BYPASS
        .iter()
        .map(|item| (*item).to_string())
        .collect()
}

/// Validation failure returned when parsing or checking system-proxy bypass entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SystemProxyBypassError {
    EmptyEntry,
    ContainsWhitespace { entry: String },
    ContainsControlChar { entry: String },
    LeadingHyphen { entry: String },
    ReservedKeyword { entry: String },
    EntryTooLong { entry: String, max: usize },
    TooManyEntries { count: usize, max: usize },
}

impl SystemProxyBypassError {
    /// Concise Chinese message suitable for inline UI validation and error toasts.
    #[must_use]
    pub fn user_summary_zh(&self) -> String {
        match self {
            Self::EmptyEntry => "绕过条目不能为空".into(),
            Self::ContainsWhitespace { entry } => {
                format!("条目「{entry}」包含空白字符，请改用换行、逗号或分号分隔")
            }
            Self::ContainsControlChar { .. } => "绕过条目不能包含控制字符或空字符".into(),
            Self::LeadingHyphen { entry } => {
                format!("条目「{entry}」不能以「-」开头")
            }
            Self::ReservedKeyword { entry } => {
                format!("条目「{entry}」为 macOS 系统保留关键字，留空即可清空绕过列表")
            }
            Self::EntryTooLong { max, .. } => {
                format!("单条绕过地址长度不能超过 {max} 个字符")
            }
            Self::TooManyEntries { count, max } => {
                format!("绕过条目过多（{count} 条），最多支持 {max} 条")
            }
        }
    }
}

impl fmt::Display for SystemProxyBypassError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyEntry => f.write_str("bypass entry must not be empty"),
            Self::ContainsWhitespace { entry } => {
                write!(f, "bypass entry '{entry}' must not contain whitespace")
            }
            Self::ContainsControlChar { .. } => {
                f.write_str("bypass entry must not contain control or NUL characters")
            }
            Self::LeadingHyphen { entry } => {
                write!(f, "bypass entry '{entry}' must not start with '-'")
            }
            Self::ReservedKeyword { entry } => {
                write!(
                    f,
                    "bypass entry '{entry}' is reserved by macOS networksetup (leave empty to clear)"
                )
            }
            Self::EntryTooLong { entry, max } => {
                write!(f, "bypass entry '{entry}' exceeds max length {max}")
            }
            Self::TooManyEntries { count, max } => {
                write!(f, "too many bypass entries ({count} > {max})")
            }
        }
    }
}

impl std::error::Error for SystemProxyBypassError {}

/// Validates a single system-proxy bypass entry (rejects empty tokens, whitespace, control/NUL
/// characters, leading `-` flags to prevent CLI injection, and overlong tokens).
pub fn validate_system_proxy_bypass_entry(raw: &str) -> Result<String, SystemProxyBypassError> {
    check_bypass(raw, Some(MAX_SYSTEM_PROXY_BYPASS_ENTRY_LEN)).map(str::to_owned)
}

fn check_bypass(raw: &str, limit: Option<usize>) -> Result<&str, SystemProxyBypassError> {
    use SystemProxyBypassError as Error;
    if raw.is_empty() {
        Err(Error::EmptyEntry)
    } else if raw.contains(char::is_control) {
        Err(Error::ContainsControlChar { entry: raw.into() })
    } else if raw.contains(char::is_whitespace) {
        Err(Error::ContainsWhitespace { entry: raw.into() })
    } else if raw.starts_with('-') {
        Err(Error::LeadingHyphen { entry: raw.into() })
    } else if raw.eq_ignore_ascii_case("empty") {
        Err(Error::ReservedKeyword { entry: raw.into() })
    } else if let Some(max) = limit
        && raw.len() > max
    {
        Err(Error::EntryTooLong {
            entry: raw.into(),
            max,
        })
    } else {
        Ok(raw)
    }
}

pub(crate) fn lowercase_ascii(text: &str) -> Cow<'_, str> {
    if text.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(text.to_ascii_lowercase())
    } else {
        Cow::Borrowed(text)
    }
}

pub(crate) fn bypass_entries<'a>(
    entries: impl Iterator<Item = &'a str>,
    limit: Option<usize>,
) -> impl Iterator<Item = Result<&'a str, SystemProxyBypassError>> {
    let mut seen =
        HashSet::with_capacity(entries.size_hint().0.min(MAX_SYSTEM_PROXY_BYPASS_ENTRIES));
    entries
        .map(move |s| check_bypass(s, limit))
        .filter(move |result| {
            let Ok(entry) = *result else { return true };
            seen.insert(lowercase_ascii(entry))
        })
}

/// Validates and deduplicates (ASCII case-insensitively, preserving first-seen order) a list of
/// system-proxy bypass entries.
pub fn validate_system_proxy_bypass_entries(
    entries: &[String],
) -> Result<Vec<String>, SystemProxyBypassError> {
    collect_bypass(entries.iter().map(String::as_str))
}

fn collect_bypass<'a>(
    entries: impl Iterator<Item = &'a str>,
) -> Result<Vec<String>, SystemProxyBypassError> {
    let max = MAX_SYSTEM_PROXY_BYPASS_ENTRIES;
    let mut out = Vec::with_capacity(entries.size_hint().0.min(max));
    for entry in bypass_entries(entries, Some(MAX_SYSTEM_PROXY_BYPASS_ENTRY_LEN)) {
        let valid = entry?;
        if out.len() == max {
            return Err(SystemProxyBypassError::TooManyEntries {
                count: max + 1,
                max,
            });
        }
        out.push(valid.to_owned());
    }
    Ok(out)
}

/// Parses free-form text from the Settings bypass editor into validated, deduplicated entries.
///
/// Accepts newlines (`\n`/`\r`), commas (`,`/`，`), and semicolons (`;`/`；`) as separators.
/// Empty or separator-only input yields `Ok(vec![])` so the user can intentionally clear bypass.
pub fn parse_system_proxy_bypass_input(raw: &str) -> Result<Vec<String>, SystemProxyBypassError> {
    let entries = raw
        .split(['\n', '\r', ',', ';', '，', '；'])
        .map(|s| s.trim_matches(' '))
        .filter(|s| !s.is_empty());
    collect_bypass(entries)
}

#[must_use]
pub fn format_system_proxy_bypass_for_editor(entries: &[String]) -> String {
    entries.join("\n")
}

/// Formats a concise one-line Chinese summary of the user's configured bypass entries for the
/// Settings Network card.
#[must_use]
pub fn summarize_system_proxy_bypass(entries: &[String]) -> String {
    match entries.len() {
        0 => "当前为空（不绕过自定义地址）".into(),
        1..=4 => entries.join(", "),
        n => format!("{} 等 {n} 项", entries[..3].join(", ")),
    }
}

fn sanitize_loaded_system_proxy_bypass(entries: Vec<String>) -> Vec<String> {
    let trimmed = entries.iter().map(|s| s.trim_matches(' '));
    bypass_entries(trimmed, Some(MAX_SYSTEM_PROXY_BYPASS_ENTRY_LEN))
        .filter_map(Result::ok)
        .take(MAX_SYSTEM_PROXY_BYPASS_ENTRIES)
        .map(str::to_owned)
        .collect()
}

// Some map deserializers surface a bare string rather than an option.
fn optional_setting<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Setting<T> {
        Value(T),
        Optional(Option<T>),
    }
    Ok(match Setting::deserialize(d)? {
        Setting::Value(v) => Some(v),
        Setting::Optional(v) => v,
    })
}

struct ScopedEntries<I>(I);

impl<K: Serialize, V: Serialize, I: Clone + Iterator<Item = (K, V)>> Serialize
    for ScopedEntries<I>
{
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.clone())
    }
}

// The six legacy maps share one domain representation in memory.
macro_rules! stored_settings {
    (global { $($name:ident: $ty:ty = $default:expr,)* }
     preferences { $($(#[$attr:meta])* $pref:ident: $pref_ty:ty = $initial:expr,)* }
     scoped { $($map:ident => $field:ident: $value:ty,)* }) => {
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(from = "RawAppSettings")]
        pub struct AppSettings {
            $(pub $name: $ty,)*
            /// User entries only. Hosts are merged at runtime.
            pub system_proxy_bypass: Vec<String>,
            pub dns_strategy: DnsConfigStrategy,
            $($(#[$attr])* pub $pref: $pref_ty,)*
            /// Missing on legacy installs, treated as Rule.
            #[serde(skip_serializing_if = "Option::is_none")]
            pub last_session_outbound_mode: Option<OutboundMode>,
            pub active_subscription_id: Option<String>,
            pub subscriptions: Vec<SubscriptionMeta>,
            #[serde(flatten, serialize_with = "serialize_subscription_states")]
            pub subscription_states: BTreeMap<String, SubscriptionState>,
        }

        #[derive(Clone, Debug, Default, PartialEq, Eq)]
        pub struct SubscriptionState {
            $(pub $field: Option<$value>,)*
        }

        impl SubscriptionState {
            fn is_empty(&self) -> bool {
                true $(&& self.$field.is_none())*
            }
        }

        #[derive(Deserialize)]
        #[serde(default)]
        struct RawAppSettings {
            $($name: $ty,)*
            $($pref: $pref_ty,)*
            active_subscription_id: Option<String>,
            subscriptions: Vec<SubscriptionMeta>,
            system_proxy_bypass: Option<Vec<String>>,
            #[serde(deserialize_with = "optional_setting")]
            dns_strategy: Option<DnsConfigStrategy>,
            #[serde(deserialize_with = "optional_setting")]
            last_session_outbound_mode: Option<String>,
            $($map: BTreeMap<String, $value>,)*
        }

        impl Default for AppSettings {
            fn default() -> Self {
                Self {
                    $($name: $default,)*
                    $($pref: $initial,)*
                    active_subscription_id: None,
                    subscriptions: Vec::new(),
                    system_proxy_bypass: default_system_proxy_bypass(),
                    dns_strategy: DnsConfigStrategy::default(),
                    last_session_outbound_mode: None,
                    subscription_states: BTreeMap::new(),
                }
            }
        }

        impl Default for RawAppSettings {
            fn default() -> Self {
                Self {
                    $($name: $default,)*
                    $($pref: $initial,)*
                    active_subscription_id: None,
                    subscriptions: Vec::new(),
                    system_proxy_bypass: None,
                    dns_strategy: None,
                    last_session_outbound_mode: None,
                    $($map: BTreeMap::new(),)*
                }
            }
        }

        impl From<RawAppSettings> for AppSettings {
            fn from(mut raw: RawAppSettings) -> Self {
                if raw.dns_strategy.is_none() && raw.dns_upstream == LEGACY_DEFAULT_DNS_UPSTREAM {
                    raw.dns_upstream = DEFAULT_DNS_UPSTREAM.into();
                }
                let mut subscription_states = BTreeMap::<String, SubscriptionState>::new();
                $(
                    for (scope, value) in raw.$map {
                        subscription_states.entry(scope).or_default().$field = Some(value);
                    }
                )*
                Self {
                    $($name: raw.$name,)*
                    $($pref: raw.$pref,)*
                    active_subscription_id: raw.active_subscription_id,
                    subscriptions: raw.subscriptions,
                    system_proxy_bypass: raw.system_proxy_bypass.map_or_else(
                        default_system_proxy_bypass, sanitize_loaded_system_proxy_bypass
                    ),
                    dns_strategy: raw.dns_strategy.unwrap_or_default(),
                    last_session_outbound_mode: raw.last_session_outbound_mode
                        .as_deref().and_then(OutboundMode::parse_known),
                    subscription_states,
                }
            }
        }

        fn serialize_subscription_states<S: serde::Serializer>(
            states: &BTreeMap<String, SubscriptionState>,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeMap;
            let mut maps = serializer.serialize_map(None)?;
            $({
                let mut entries = states.iter()
                    .filter_map(|(scope, state)| Some((scope, state.$field.as_ref()?)))
                    .peekable();
                if entries.peek().is_some() {
                    maps.serialize_entry(stringify!($map), &ScopedEntries(entries))?;
                }
            })*
            maps.end()
        }
    };
}

stored_settings! {
    global {
        privacy_mode: bool = false,
        manual_exit_check: bool = false,
        theme: ThemePreference = ThemePreference::Dark,
        window_material: WindowMaterial = WindowMaterial::Solid,
        mixed_port: Port = Port::DEFAULT_MIXED,
        allow_lan: bool = false,
    }
    preferences {
        ipv6: bool = false,
        dns_mode: DnsMode = DnsMode::FakeIp,
        dns_upstream: String = DEFAULT_DNS_UPSTREAM.into(),
        log_level: LogLevel = LogLevel::Info,
        show_menu_bar_rates: bool = true,
        launch_at_login: bool = false,
        auto_check_app_update: bool = default_auto_check_app_update(),
        update_channel: UpdateChannel = UpdateChannel::Stable,
        #[serde(skip_serializing_if = "Option::is_none")]
        last_session_tun_enabled: Option<bool> = None,
        #[serde(skip_serializing_if = "Option::is_none")]
        last_session_sysproxy_enabled: Option<bool> = None,
    }
    scoped {
        rule_overlays => rule_overlay: RuleOverlay,
        usage_estimates => usage_estimate: StatsUsageConfig,
        proxy_group_orders => proxy_group_order: Vec<String>,
        node_favorites => node_favorites: Vec<String>,
        node_recents => node_recents: Vec<String>,
        dialer_overrides => dialer_overrides: BTreeMap<String, String>,
    }
}

#[must_use]
pub fn available_subscription_id(id: String, existing: &[SubscriptionMeta]) -> String {
    if !existing.iter().any(|s| s.id == id) {
        return id;
    }
    let suffixes = existing
        .iter()
        .filter_map(|sub| sub.id.strip_prefix(&id)?.strip_prefix('-'));
    let suffix = available_suffix(1, suffixes);
    format!("{id}-{suffix}")
}

/// First unused positive decimal suffix, ignoring signs and leading zeroes.
fn available_suffix<'a>(
    mut first: usize,
    suffixes: impl Iterator<Item = &'a str> + Clone,
) -> usize {
    // A full window advances in place for sorted input. Rescan only if we passed
    // a larger suffix before it could fit in the window.
    loop {
        let mut occupied = 0u128;
        let mut skipped = usize::MAX;
        for raw in suffixes.clone() {
            if raw.starts_with(['0', '+']) {
                continue;
            }
            let Ok(i) = raw.parse::<usize>() else {
                continue;
            };
            if i >= first + 128 {
                skipped = skipped.min(i);
            } else if i >= first {
                occupied |= 1 << (i - first);
                if occupied == u128::MAX {
                    first += 128;
                    occupied = 0;
                }
            }
        }
        first += occupied.trailing_ones() as usize;
        if first < skipped {
            return first;
        }
    }
}

impl AppSettings {
    #[must_use]
    pub fn subscription(&self, id: &str) -> Option<&SubscriptionMeta> {
        self.subscriptions.iter().find(|s| s.id == id)
    }

    pub fn subscription_mut(&mut self, id: &str) -> Option<&mut SubscriptionMeta> {
        self.subscriptions.iter_mut().find(|s| s.id == id)
    }

    #[must_use]
    pub fn active_subscription(&self) -> Option<&SubscriptionMeta> {
        self.subscription(self.active_subscription_id.as_deref()?)
    }

    #[must_use]
    pub fn subscription_label(&self, sub: &SubscriptionMeta) -> String {
        let number = sub
            .display_number
            .or_else(|| self.display_number(&sub.name, Some(&sub.id)));
        number.map_or_else(|| sub.name.clone(), |n| format!("{} · {n}", sub.name))
    }

    // Without an id, return the first number to pin before removing or renaming a duplicate.
    fn display_number(&self, name: &str, id: Option<&str>) -> Option<usize> {
        let (mut count, mut last, mut unnumbered) = (0usize, 0usize, 0usize);
        let mut position = id.is_none().then_some(0);
        for sub in self.subscriptions.iter().filter(|s| s.name == name) {
            count += 1;
            if let Some(n) = sub.display_number {
                last = last.max(n);
            } else {
                if id == Some(sub.id.as_str()) {
                    position.get_or_insert(unnumbered);
                }
                unnumbered += 1;
            }
        }
        (count > 1).then_some(last.saturating_add(1).saturating_add(position?))
    }

    fn pin_subscription_numbers(&mut self, index: usize) {
        let Some(mut next) = self.display_number(&self.subscriptions[index].name, None) else {
            return;
        };
        let subs = &mut self.subscriptions;
        for i in 0..subs.len() {
            if subs[i].name == subs[index].name && subs[i].display_number.is_none() {
                subs[i].display_number = Some(next);
                next = next.saturating_add(1);
            }
        }
    }

    pub fn rename_subscription(&mut self, id: &str, name: String) -> Option<&mut SubscriptionMeta> {
        let index = self.subscriptions.iter().position(|s| s.id == id)?;
        if self.subscriptions[index].name != name {
            self.pin_subscription_numbers(index);
            self.subscriptions[index].name = name;
            self.subscriptions[index].display_number = None;
        }
        self.subscriptions.get_mut(index)
    }

    pub fn delete_subscription(&mut self, id: &str) {
        if self.active_subscription_id.as_deref() == Some(id) {
            self.active_subscription_id =
                self.subscription_after_deletion(id).map(|s| s.id.clone());
        }
        if let Some(index) = self.subscriptions.iter().position(|s| s.id == id) {
            self.pin_subscription_numbers(index);
            self.subscriptions.remove(index);
        }
        self.subscription_states.remove(id);
    }

    #[must_use]
    pub fn unique_subscription_name(&self, base: &str) -> String {
        if !self.subscriptions.iter().any(|sub| sub.name == base) {
            return base.to_owned();
        }
        let suffixes = self.subscriptions.iter().filter_map(|sub| {
            sub.name
                .strip_prefix(base)?
                .strip_prefix(" (")?
                .strip_suffix(')')
        });
        let number = available_suffix(2, suffixes);
        format!("{base} ({number})")
    }

    #[must_use]
    pub fn subscription_after_deletion(&self, id: &str) -> Option<&SubscriptionMeta> {
        let active = self.active_subscription_id.as_deref()?;
        if active == id {
            self.subscriptions.iter().find(|s| s.id != id)
        } else {
            self.subscription(active)
        }
    }

    /// Returns the persisted outbound mode, defaulting to [`OutboundMode::Rule`] for legacy
    /// `settings.json` files that predate `last_session_outbound_mode`.
    #[must_use]
    pub const fn effective_outbound_mode(&self) -> OutboundMode {
        match self.last_session_outbound_mode {
            Some(mode) => mode,
            None => OutboundMode::Rule,
        }
    }

    #[must_use]
    pub fn rule_scope_key(subscription_id: Option<&str>) -> &str {
        subscription_id
            .filter(|id| !id.trim().is_empty())
            .unwrap_or(BOOTSTRAP_RULE_SCOPE)
    }

    #[must_use]
    pub fn active_rule_scope_key(&self) -> &str {
        Self::rule_scope_key(self.active_subscription_id.as_deref())
    }

    fn active_list(
        &self,
        select: impl FnOnce(&SubscriptionState) -> &Option<Vec<String>>,
    ) -> &[String] {
        self.subscription_states
            .get(self.active_rule_scope_key())
            .and_then(|s| select(s).as_deref())
            .unwrap_or_default()
    }

    fn state_mut(&mut self, scope: String) -> &mut SubscriptionState {
        self.subscription_states.entry(scope).or_default()
    }

    // Only edits to active lists may introduce a scope. Explicit keys always refer to existing state.
    fn edit_state(&mut self, scope: Option<&str>, edit: impl FnOnce(&mut SubscriptionState)) {
        let key =
            scope.unwrap_or_else(|| Self::rule_scope_key(self.active_subscription_id.as_deref()));
        if let Some(state) = self.subscription_states.get_mut(key) {
            edit(state);
            if state.is_empty() {
                self.subscription_states.remove(key);
            }
        } else if scope.is_none() {
            let mut state = SubscriptionState::default();
            edit(&mut state);
            if !state.is_empty() {
                self.subscription_states.insert(key.to_owned(), state);
            }
        }
    }

    #[must_use]
    pub fn rule_overlay_for(&self, subscription_id: Option<&str>) -> Option<&RuleOverlay> {
        self.subscription_states
            .get(Self::rule_scope_key(subscription_id))?
            .rule_overlay
            .as_ref()
            .filter(|overlay| !overlay.is_empty())
    }

    #[must_use]
    pub fn active_rule_overlay(&self) -> Option<&RuleOverlay> {
        self.rule_overlay_for(self.active_subscription_id.as_deref())
    }

    #[must_use]
    pub fn proxy_group_order(&self) -> &[String] {
        self.active_list(|s| &s.proxy_group_order)
    }

    pub fn set_proxy_group_order(&mut self, order: Vec<String>) {
        self.edit_state(None, |state| {
            state.proxy_group_order = (!order.is_empty()).then_some(order);
        });
    }

    #[must_use]
    pub fn favorite_nodes(&self) -> &[String] {
        self.active_list(|s| &s.node_favorites)
    }

    pub fn toggle_favorite_node(&mut self, name: &str) {
        self.edit_state(None, |state| {
            let nodes = state.node_favorites.get_or_insert_default();
            if let Some(index) = nodes.iter().position(|node| node == name) {
                nodes.remove(index);
                state.node_favorites.take_if(|nodes| nodes.is_empty());
            } else {
                nodes.push(name.to_owned());
            }
        });
    }

    #[must_use]
    pub fn recent_nodes(&self) -> &[String] {
        self.active_list(|s| &s.node_recents)
    }

    pub fn record_recent_node(&mut self, name: &str) {
        self.edit_state(None, |state| {
            let nodes = state.node_recents.get_or_insert_default();
            nodes.retain(|node| node != name);
            nodes.insert(0, name.to_owned());
            nodes.truncate(10);
        });
    }

    pub fn active_rule_overlay_mut(&mut self) -> &mut RuleOverlay {
        let scope = self.active_rule_scope_key().to_owned();
        self.state_mut(scope).rule_overlay.get_or_insert_default()
    }

    pub fn prune_empty_rule_overlay(&mut self, subscription_id: Option<&str>) {
        self.edit_state(Some(Self::rule_scope_key(subscription_id)), |state| {
            state.rule_overlay.take_if(|overlay| overlay.is_empty());
        });
    }

    #[must_use]
    pub fn usage_estimate(&self, scope: &str) -> Option<&StatsUsageConfig> {
        self.subscription_states.get(scope)?.usage_estimate.as_ref()
    }

    pub fn usage_estimates(&self) -> impl Iterator<Item = (&str, &StatsUsageConfig)> {
        self.subscription_states
            .iter()
            .filter_map(|(scope, state)| Some((scope.as_str(), state.usage_estimate.as_ref()?)))
    }

    #[must_use]
    pub fn usage_estimate_for(&self, subscription_id: Option<&str>) -> StatsUsageConfig {
        self.usage_estimate(Self::rule_scope_key(subscription_id))
            .cloned()
            .unwrap_or_default()
    }

    pub fn existing_usage_estimate_mut(&mut self, scope: &str) -> Option<&mut StatsUsageConfig> {
        self.subscription_states
            .get_mut(scope)?
            .usage_estimate
            .as_mut()
    }

    pub fn usage_estimate_mut(&mut self, subscription_id: Option<&str>) -> &mut StatsUsageConfig {
        let scope = Self::rule_scope_key(subscription_id).to_owned();
        self.state_mut(scope).usage_estimate.get_or_insert_default()
    }

    pub fn remove_usage_estimate(&mut self, scope: &str) {
        self.edit_state(Some(scope), |state| state.usage_estimate = None);
    }

    pub fn prune_default_usage_estimate(&mut self, subscription_id: Option<&str>) {
        self.edit_state(Some(Self::rule_scope_key(subscription_id)), |state| {
            state.usage_estimate.take_if(|cfg| cfg.is_default_empty());
        });
    }

    #[must_use]
    pub fn dialer_overrides(&self, scope: &str) -> Option<&BTreeMap<String, String>> {
        self.subscription_states
            .get(scope)?
            .dialer_overrides
            .as_ref()
    }

    pub fn set_dialer_override(&mut self, scope: String, exit: String, front: String) {
        self.state_mut(scope)
            .dialer_overrides
            .get_or_insert_default()
            .insert(exit, front);
    }

    pub fn remove_dialer_override(&mut self, scope: &str, exit: &str) {
        self.edit_state(Some(scope), |state| {
            state.dialer_overrides.take_if(|map| {
                map.remove(exit);
                map.is_empty()
            });
        });
    }

    pub fn prune_orphaned_subscription_state(&mut self) {
        let active = self.active_subscription_id.as_deref();
        self.subscription_states.retain(|scope, _| {
            scope == BOOTSTRAP_RULE_SCOPE
                || active == Some(scope.as_str())
                || self.subscriptions.iter().any(|s| s.id == *scope)
        });
    }
}

/// Canonical endpoint identifier reported when macOS Auto Proxy Configuration (PAC) is enabled.
pub const PAC_AUTO_CONFIG_ENDPOINT: &str = "PAC Auto-Config";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SystemProxyState {
    #[default]
    Off,
    Ours {
        port: u16,
    },
    OtherApp {
        endpoint: String,
    },
}

impl SystemProxyState {
    #[must_use]
    pub fn is_ours(&self) -> bool {
        matches!(self, Self::Ours { .. })
    }

    #[must_use]
    pub fn other_app_endpoint(&self) -> Option<&str> {
        match self {
            Self::OtherApp { endpoint } => Some(endpoint.as_str()),
            Self::Off | Self::Ours { .. } => None,
        }
    }

    /// Formats an external system proxy endpoint for Chinese UI copy without exposing raw English labels.
    #[must_use]
    pub fn display_endpoint(endpoint: &str) -> String {
        if endpoint == PAC_AUTO_CONFIG_ENDPOINT {
            "自动代理配置 (PAC)".into()
        } else {
            endpoint.to_string()
        }
    }

    #[must_use]
    pub fn other_app_display(&self) -> Option<String> {
        self.other_app_endpoint().map(Self::display_endpoint)
    }
}

/// Reason a conflicting macOS system proxy requires explicit user confirmation before takeover.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SystemProxyConflictKind {
    /// A local loopback endpoint is actively accepting TCP connections.
    ActiveLocalProxy,
    /// macOS points to a non-loopback / remote proxy endpoint.
    RemoteProxy,
    /// macOS Auto Proxy Configuration (PAC) is enabled.
    PacAutoConfig,
}

/// Pending confirmation prompt shown when enabling Meowoo's system proxy encounters an active/remote/PAC conflict.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemProxyTakeoverPrompt {
    pub endpoint: String,
    pub our_port: u16,
    pub kind: SystemProxyConflictKind,
}

impl SystemProxyTakeoverPrompt {
    #[must_use]
    pub fn display_endpoint(&self) -> String {
        SystemProxyState::display_endpoint(&self.endpoint)
    }

    #[must_use]
    pub fn title(&self) -> &'static str {
        "系统代理正由其他应用控制"
    }

    /// Returns a clear Chinese explanation distinguishing macOS's current system proxy target
    /// from Meowoo's own listening mixed port.
    #[must_use]
    pub fn summary(&self) -> String {
        use SystemProxyConflictKind::*;
        let target = self.display_endpoint();
        let port = self.our_port;
        let (prefix, detail, action) = match self.kind {
            ActiveLocalProxy => ("系统代理当前指向 ", "（该端口有活跃程序监听）", ""),
            RemoteProxy => ("系统代理当前指向远程地址 ", "", ""),
            PacAutoConfig => ("当前启用了", "", "关闭 PAC 并"),
        };
        format!(
            "macOS {prefix}{target}{detail}，Meowoo 当前监听端口为 {port}。确认后将{action}把系统代理切换至 Meowoo。"
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TunStatus {
    #[default]
    Off,
    InstallingHelper,
    Running,
    BlockedByOther {
        reason: String,
    },
    HelperVersionMismatch {
        installed: u32,
        expected: u32,
    },
}

impl TunStatus {
    #[must_use]
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Running)
    }

    #[must_use]
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::InstallingHelper)
    }
}

/// Lifecycle state of the privileged macOS `meowoo-helper` LaunchDaemon.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelperServiceState {
    #[default]
    NotInstalled,
    Installing,
    Installed,
    Uninstalling,
    VersionMismatch {
        installed: u32,
        expected: u32,
    },
}

impl HelperServiceState {
    #[must_use]
    pub fn is_installed(&self) -> bool {
        matches!(self, Self::Installed)
    }

    #[must_use]
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Installing | Self::Uninstalling)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscription_lookups_are_exact_and_never_fall_back_to_another_scope() {
        let mut settings = AppSettings {
            active_subscription_id: Some("unavailable".into()),
            subscriptions: ["a", " a ", "b"]
                .map(|id| SubscriptionMeta {
                    id: id.into(),
                    name: id.into(),
                    ..Default::default()
                })
                .into(),
            ..Default::default()
        };
        assert!(settings.active_subscription().is_none());
        assert!(settings.subscription(BOOTSTRAP_RULE_SCOPE).is_none());
        assert!(settings.subscription_mut("A").is_none());
        settings.active_subscription_id = Some(" a ".into());
        settings.subscription_mut(" a ").unwrap().name = "only this one".into();
        assert_eq!(
            settings.active_subscription().unwrap().name,
            "only this one"
        );
        assert_eq!(settings.subscription("a").unwrap().name, "a");
        settings.delete_subscription(" a ");
        assert_eq!(settings.active_subscription().unwrap().id, "a");
        assert!(settings.subscription(" a ").is_none());
    }

    #[test]
    fn normalized_credentials_include_long_suffixes_and_preserve_field_kind() {
        for key in [
            "Private_Key_Passphrase",
            "PRIVATE-KEY-PASSPHRASE",
            "unusually_long_obfuscated_prefix_TOKEN",
            "PRe_ShARed_KeY",
        ] {
            let text = format!("订阅 {key}: value");
            assert_eq!(credential_start(&text), Some("订阅 ".len()));
            assert!(alias_repeats_credential_field("value", key, "value"));
        }
        assert!(alias_repeats_credential_field(
            "abc",
            "Proxy_Authorization",
            "Bearer abc"
        ));
        assert!(alias_repeats_credential_field("abc", "Auth_Str", "u:abc"));
        assert!(!alias_repeats_credential_field(
            "abc",
            "obfs_password",
            "u:abc"
        ));
        assert!(!alias_repeats_credential_field(
            "abc",
            "not-a-password",
            "abc"
        ));
    }

    #[test]
    fn duplicate_numbers_respect_pins_even_after_the_last_number_saturates() {
        let mut settings = AppSettings::default();
        for (id, number) in [("a", None), ("b", Some(usize::MAX - 1)), ("c", None)] {
            settings.subscriptions.push(SubscriptionMeta {
                id: id.into(),
                name: "Test".into(),
                display_number: number,
                ..Default::default()
            });
        }
        let label = format!("Test · {}", usize::MAX);
        assert_eq!(
            settings.subscription_label(&settings.subscriptions[0]),
            label
        );
        assert_eq!(
            settings.subscription_label(&settings.subscriptions[2]),
            label
        );
        settings.delete_subscription("b");
        assert!(
            settings
                .subscriptions
                .iter()
                .all(|s| s.display_number == Some(usize::MAX))
        );
    }

    #[test]
    fn subscription_import_recognizes_links_profiles_and_paths_before_dispatch() {
        use SubscriptionSourceInputKind as Kind;
        for (raw, kind) in [
            ("HTTPs://user:pw@site.invalid/once", Kind::RemoteUrl),
            (
                " # notice\ntrOjan://pw@site.invalid:443#Tokyo\n",
                Kind::ProxyLinks,
            ),
            ("\u{feff}proxies: []", Kind::Yaml),
            ("---\nproxy-providers:\n  host: {}", Kind::Yaml),
            ("{rules: ['MATCH,DIRECT']}", Kind::Yaml),
            ("~/Downloads/Office Profile.yaml", Kind::LocalPath),
            ("./Office: Home Profile.yaml", Kind::LocalPath),
            ("'./新配置.yml'", Kind::LocalPath),
        ] {
            assert_eq!(validate_subscription_input(raw), Ok(kind));
        }
        for scheme in PROXY_URI_SCHEMES {
            assert_eq!(
                validate_subscription_input(&format!("{scheme}demo")),
                Ok(Kind::ProxyLinks)
            );
        }
        for bad in [
            "",
            "https://",
            "site.invalid/path",
            "ftp://site.invalid",
            "https://one\nhttps://two",
        ] {
            assert!(validate_subscription_input(bad).is_err());
        }
    }

    #[test]
    fn inline_logins_preserve_diagnostic_prefixes() {
        for diagnostic in [
            "12:27:47.123 host:443",
            "[12:27:47] 127.0.0.1:7890",
            "2026-12-27T12:27:47+08:00 [::1]:443",
        ] {
            let prefix = format!("连接失败 {diagnostic} ");
            assert_eq!(
                credential_start(&format!("{prefix}user:123 value@node.test")),
                Some(prefix.len())
            );
            assert_eq!(
                credential_start(&format!("{prefix}联系人: ops@example.test")),
                None
            );
        }
    }

    #[test]
    fn subscription_import_blocks_profile_contents_in_names() {
        for name in [
            "proxies: [{password: example}]",
            "{proxies: []}",
            "rules: 办公",
            "Password: example",
            "obfs-password: example",
            "X_API_KEY=example",
            "profile_password=example",
            "auth-str　: demo",
            "X_API_KEY　=demo",
            "PROXY_AUTHORIZATION: Bearer example",
            "token=example",
            "user:example@node.invalid",
            "ops@example.test:demo-value@node.invalid",
            "user:demo value@node.invalid",
            "user:123 value@node.invalid",
            "`uuid` = demo-value",
            "https://user@example.invalid",
            "Office\nHome",
            "trojan://pw@node.invalid",
        ] {
            assert!(subscription_name_contains_source(name));
        }
        for name in [
            "",
            "Office: Home",
            "Tokyo 01",
            "proxy.example:443",
            "香港: 备用 @ 2",
            "Office: Tokyo @ Home",
        ] {
            assert!(!subscription_name_contains_source(name));
        }
    }

    #[test]
    fn subscription_import_preserves_only_unchanged_plain_legacy_labels_on_source_edits() {
        let mut sub = SubscriptionMeta::default();
        for name in ["rules: 办公", "proxy-groups: Office 2", "proxies: 东京-01"] {
            sub.name = name.into();
            assert!(sub.validate_edit_name(name, true).is_ok());
            let message = sub.validate_edit_name(name, false).unwrap_err();
            assert!(message.contains("配置") && !message.contains("链接"));
            assert!(sub.validate_edit_name("rules: 新名称", true).is_err());
            assert!(sub.validate_edit_name("Office: Home", false).is_ok());
        }
        for name in [
            "password: example",
            "OBFS-password=example",
            "auth: example",
            "rules: token=example",
            "rules: https://example.invalid",
            "rules: [MATCH,DIRECT]",
            "rules: MATCH,DIRECT",
            "rules: 办公\npassword: example",
            "proxies: [{name: JP}]",
            "{rules: []}",
            "",
        ] {
            sub.name = name.into();
            assert!(sub.validate_edit_name(name, true).is_err(), "{name:?}");
        }
    }

    #[test]
    fn deleting_a_duplicate_keeps_the_promised_replacement_label_across_rename() {
        let mut cfg = AppSettings::default();
        for id in ["a", "b", "c"] {
            cfg.subscriptions.push(SubscriptionMeta {
                id: id.into(),
                name: "工作".into(),
                ..Default::default()
            });
        }
        cfg.active_subscription_id = Some("a".into());
        let promised = cfg.subscription_label(cfg.subscription_after_deletion("a").unwrap());
        cfg.delete_subscription("a");
        assert_eq!(cfg.active_subscription_id.as_deref(), Some("b"));
        assert_eq!(cfg.subscription_label(&cfg.subscriptions[0]), promised);
        cfg.rename_subscription("c", "家".into());
        assert_eq!(cfg.subscription_label(&cfg.subscriptions[0]), promised);
        assert_eq!(cfg.subscription_label(&cfg.subscriptions[1]), "家");
        cfg.rename_subscription("c", "工作".into());
        assert_eq!(cfg.subscription_label(&cfg.subscriptions[1]), "工作 · 3");
    }

    #[test]
    fn name_suffix_fills_the_first_gap_without_normalizing_unrelated_labels() {
        let mut settings = AppSettings::default();
        let sub = |label: String| SubscriptionMeta {
            name: label,
            ..Default::default()
        };
        let base = "测试 (2)";
        for extra in [
            "",
            " (+2)",
            " (02)",
            " (-2)",
            " (2) ",
            " (184467440737095516160)",
            " ( 2)",
            " (2)extra",
        ] {
            settings.subscriptions.push(sub(format!("{base}{extra}")));
        }
        assert_eq!(settings.unique_subscription_name(base), "测试 (2) (2)");
        for n in (2..=522).rev().filter(|n| *n != 260) {
            settings.subscriptions.push(sub(format!("{base} ({n})")));
        }
        assert_eq!(settings.unique_subscription_name(base), "测试 (2) (260)");
        settings.subscriptions.push(sub("测试 (2) (260)".into()));
        assert_eq!(settings.unique_subscription_name(base), "测试 (2) (523)");
        assert_eq!(settings.unique_subscription_name("测试"), "测试");
    }

    #[test]
    fn subscription_import_disambiguates_names_without_rewriting_existing_settings() {
        let cfg = AppSettings {
            subscriptions: ["A", "A", "A (2)"]
                .into_iter()
                .enumerate()
                .map(|(i, name)| SubscriptionMeta {
                    id: i.to_string(),
                    name: name.into(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        assert_eq!(cfg.subscription_label(&cfg.subscriptions[0]), "A · 1");
        assert_eq!(cfg.subscription_label(&cfg.subscriptions[1]), "A · 2");
        assert_eq!(cfg.unique_subscription_name("A"), "A (3)");
        assert_eq!(cfg.subscriptions[0].name, "A");
        let mut state = crate::AppState::default();
        state.settings = cfg;
        assert!(state.active_subscription().is_none());
        assert_eq!(
            state.stats_target_subscription(),
            state.settings.subscriptions.first()
        );
        assert!(state.settings.subscription_after_deletion("0").is_none());
        state.settings.active_subscription_id = Some("1".into());
        assert_eq!(
            state.settings.subscription_after_deletion("1"),
            state.settings.subscriptions.first()
        );
        assert_eq!(
            state.settings.subscription_after_deletion("0"),
            state.active_subscription()
        );
    }

    #[test]
    fn proxy_group_order_is_scoped_to_the_active_subscription() {
        let mut settings = AppSettings {
            active_subscription_id: Some("a".into()),
            ..AppSettings::default()
        };
        settings.set_proxy_group_order(vec!["流媒体".into(), "节点选择".into()]);
        assert_eq!(settings.proxy_group_order(), ["流媒体", "节点选择"]);
        settings.active_subscription_id = Some("b".into());
        assert!(settings.proxy_group_order().is_empty());
        settings.active_subscription_id = Some("a".into());
        settings.set_proxy_group_order(Vec::new());
        assert!(settings.subscription_states.is_empty());
    }

    #[test]
    fn subscription_updated_label_ages_from_its_timestamp() {
        let at = 1_796_304_000u64; // 2026-12-03T12:00:00Z
        let mut sub = SubscriptionMeta::default();
        sub.mark_updated("刚刚更新", at);
        assert_eq!(sub.updated_display(at + 10).as_deref(), Some("刚刚更新"));
        assert_eq!(
            sub.updated_display(at + 5 * 60).as_deref(),
            Some("5 分钟前更新")
        );
        assert_eq!(
            sub.updated_display(at + 3 * 3_600).as_deref(),
            Some("3 小时前更新")
        );
        assert_eq!(
            sub.updated_display(at + 40 * 86_400).as_deref(),
            Some("2026-12-03 更新")
        );

        // Legacy settings.json: stale "刚刚" without a timestamp falls back to the usage sync time,
        // or hides instead of claiming it just happened.
        let mut legacy = SubscriptionMeta {
            updated_label: Some("刚刚更新".into()),
            ..SubscriptionMeta::default()
        };
        assert_eq!(legacy.updated_display(at), None);
        legacy.userinfo_synced_at_unix = Some(at);
        assert_eq!(
            legacy.updated_display(at + 2 * 86_400).as_deref(),
            Some("2 天前更新")
        );

        let local = SubscriptionMeta {
            updated_label: Some("本地导入".into()),
            ..SubscriptionMeta::default()
        };
        assert_eq!(local.updated_display(at).as_deref(), Some("本地导入"));

        let epoch_zero = SubscriptionMeta {
            updated_label: Some("刚刚更新".into()),
            updated_at_unix: Some(0),
            ..SubscriptionMeta::default()
        };
        assert_eq!(epoch_zero.updated_display(at), None);

        let zero_with_valid_sync = SubscriptionMeta {
            updated_label: Some("刚刚更新".into()),
            updated_at_unix: Some(0),
            userinfo_synced_at_unix: Some(at),
            ..SubscriptionMeta::default()
        };
        assert_eq!(
            zero_with_valid_sync.updated_display(at + 120).as_deref(),
            Some("2 分钟前更新")
        );
    }

    #[test]
    fn sysproxy_display_and_takeover_copy_distinguish_ports_and_localize_pac() {
        let pac_state = SystemProxyState::OtherApp {
            endpoint: PAC_AUTO_CONFIG_ENDPOINT.into(),
        };
        assert_eq!(
            pac_state.other_app_display().as_deref(),
            Some("自动代理配置 (PAC)")
        );

        let local_state = SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into(),
        };
        assert_eq!(
            local_state.other_app_display().as_deref(),
            Some("127.0.0.1:7890")
        );

        let active_prompt = SystemProxyTakeoverPrompt {
            endpoint: "127.0.0.1:7890".into(),
            our_port: 17890,
            kind: SystemProxyConflictKind::ActiveLocalProxy,
        };
        let active_msg = active_prompt.summary();
        assert!(active_msg.contains("127.0.0.1:7890"));
        assert!(active_msg.contains("17890"));
        assert!(active_msg.contains("macOS 系统代理"));
        assert!(active_msg.contains("Meowoo 当前监听端口"));
        assert!(!active_msg.contains("system proxy is already controlled"));

        let remote_prompt = SystemProxyTakeoverPrompt {
            endpoint: "10.0.0.5:8080".into(),
            our_port: 17890,
            kind: SystemProxyConflictKind::RemoteProxy,
        };
        let remote_msg = remote_prompt.summary();
        assert!(remote_msg.contains("10.0.0.5:8080"));
        assert!(remote_msg.contains("17890"));

        let pac_prompt = SystemProxyTakeoverPrompt {
            endpoint: PAC_AUTO_CONFIG_ENDPOINT.into(),
            our_port: 17890,
            kind: SystemProxyConflictKind::PacAutoConfig,
        };
        let pac_msg = pac_prompt.summary();
        assert!(pac_msg.contains("自动代理配置 (PAC)"));
        assert!(pac_msg.contains("17890"));
        assert!(!pac_msg.contains("Auto-Config"));
    }

    #[test]
    fn fresh_settings_match_legacy_defaults_without_running_a_migration() {
        let fresh = AppSettings::default();
        assert_eq!(fresh, AppSettings::from(RawAppSettings::default()));
        assert_eq!(fresh.system_proxy_bypass, default_system_proxy_bypass());
        assert!(fresh.subscription_states.is_empty());
    }

    #[test]
    fn settings_auto_check_app_update_defaults_to_true() {
        assert!(AppSettings::default().auto_check_app_update);
        assert!(default_auto_check_app_update());
    }

    #[test]
    fn legacy_settings_without_session_expectations_default_to_none() {
        use serde::de::Deserialize;
        use serde::de::value::{Error as DeError, MapDeserializer};

        // Legacy settings.json predating the session-fidelity fields: both absent -> None.
        let legacy_entries: Vec<(&str, &str)> = vec![("theme", "dark")];
        let parsed = AppSettings::deserialize(MapDeserializer::<_, DeError>::new(
            legacy_entries.into_iter(),
        ))
        .expect("legacy map must deserialize");
        assert_eq!(parsed.last_session_tun_enabled, None);
        assert_eq!(parsed.last_session_sysproxy_enabled, None);
        assert_eq!(parsed.last_session_outbound_mode, None);
        assert_eq!(parsed.effective_outbound_mode(), OutboundMode::Rule);

        let null_mode = vec![("last_session_outbound_mode", ())];
        let parsed_null =
            AppSettings::deserialize(MapDeserializer::<_, DeError>::new(null_mode.into_iter()))
                .expect("null last_session_outbound_mode must deserialize");
        assert_eq!(parsed_null.last_session_outbound_mode, None);
        assert_eq!(parsed_null.effective_outbound_mode(), OutboundMode::Rule);

        for (raw, expected) in [
            ("rule", Some(OutboundMode::Rule)),
            ("global", Some(OutboundMode::Global)),
            ("direct", Some(OutboundMode::Direct)),
            ("future-mode", None),
        ] {
            let entries = vec![("theme", "light"), ("last_session_outbound_mode", raw)];
            let parsed_mode =
                AppSettings::deserialize(MapDeserializer::<_, DeError>::new(entries.into_iter()))
                    .unwrap_or_else(|e| panic!("outbound mode {raw:?} must deserialize: {e}"));
            assert_eq!(parsed_mode.theme, ThemePreference::Light);
            assert_eq!(parsed_mode.last_session_outbound_mode, expected);
            assert_eq!(
                parsed_mode.effective_outbound_mode(),
                expected.unwrap_or(OutboundMode::Rule)
            );
        }
    }

    #[test]
    fn legacy_settings_map_ignores_removed_color_theme_field() {
        use serde::de::Deserialize;
        use serde::de::value::{Error as DeError, MapDeserializer};

        let legacy_entries: Vec<(&str, &str)> =
            vec![("theme", "light"), ("color_theme", "aurora-mist")];
        let de = MapDeserializer::<_, DeError>::new(legacy_entries.into_iter());
        let parsed = AppSettings::deserialize(de).expect("legacy map must deserialize");
        assert_eq!(parsed.theme, ThemePreference::Light);
        assert_eq!(parsed.window_material, WindowMaterial::Solid);
        assert_eq!(parsed.dns_strategy, DnsConfigStrategy::Subscription);
        assert!(!parsed.ipv6);
        assert_eq!(parsed.dns_upstream, "https://223.5.5.5/dns-query");
        assert!(parsed.subscription_states.is_empty());
    }

    #[test]
    fn dns_strategy_and_ipv6_defaults_and_serde_roundtrip() {
        use serde::de::value::{Error as DeError, StrDeserializer};
        use serde::de::{Deserialize, IntoDeserializer};

        let defaults = AppSettings::default();
        assert_eq!(defaults.dns_strategy, DnsConfigStrategy::Subscription);
        assert!(!defaults.dns_strategy.is_override());
        assert!(!defaults.ipv6);
        assert_eq!(defaults.dns_upstream, "https://223.5.5.5/dns-query");

        let sub_de: StrDeserializer<'_, DeError> = "subscription".into_deserializer();
        assert_eq!(
            DnsConfigStrategy::deserialize(sub_de).expect("subscription deserializes"),
            DnsConfigStrategy::Subscription
        );
        let ov_de: StrDeserializer<'_, DeError> = "override".into_deserializer();
        let ov = DnsConfigStrategy::deserialize(ov_de).expect("override deserializes");
        assert_eq!(ov, DnsConfigStrategy::Override);
        assert!(ov.is_override());
    }

    #[test]
    fn window_material_defaults_to_solid_and_deserializes_all_variants() {
        use serde::de::value::{Error as DeError, StrDeserializer};
        use serde::de::{Deserialize, IntoDeserializer};

        assert_eq!(
            AppSettings::default().window_material,
            WindowMaterial::Solid
        );
        for (raw, expected) in [
            ("solid", WindowMaterial::Solid),
            ("popover", WindowMaterial::Glass),
            ("glass", WindowMaterial::Glass),
        ] {
            let de: StrDeserializer<'_, DeError> = raw.into_deserializer();
            assert_eq!(
                WindowMaterial::deserialize(de).expect("window material deserializes"),
                expected
            );
        }
    }

    #[test]
    fn legacy_settings_migrates_old_default_dns_upstream_only_when_dns_strategy_absent() {
        use serde::de::Deserialize;
        use serde::de::value::{Error as DeError, MapDeserializer};

        // Case 1: v0.4.2 settings without `dns_strategy` and old default 1.1.1.1 -> migrate to 223.5.5.5.
        let legacy_default = vec![("dns_upstream", "https://1.1.1.1/dns-query")];
        let migrated = AppSettings::deserialize(MapDeserializer::<_, DeError>::new(
            legacy_default.into_iter(),
        ))
        .expect("legacy default deserializes");
        assert_eq!(migrated.dns_strategy, DnsConfigStrategy::Subscription);
        assert_eq!(migrated.dns_upstream, DEFAULT_DNS_UPSTREAM);

        // Case 2: v0.4.2 settings without `dns_strategy` and custom upstream -> preserve custom.
        let legacy_custom = vec![("dns_upstream", "https://dns.google/dns-query")];
        let preserved_custom = AppSettings::deserialize(MapDeserializer::<_, DeError>::new(
            legacy_custom.into_iter(),
        ))
        .expect("legacy custom deserializes");
        assert_eq!(
            preserved_custom.dns_strategy,
            DnsConfigStrategy::Subscription
        );
        assert_eq!(
            preserved_custom.dns_upstream,
            "https://dns.google/dns-query"
        );

        // Case 3: new settings with explicit `dns_strategy` and 1.1.1.1 -> preserve 1.1.1.1.
        for (strategy_str, expected_strategy) in [
            ("override", DnsConfigStrategy::Override),
            ("subscription", DnsConfigStrategy::Subscription),
        ] {
            let explicit = vec![
                ("dns_strategy", strategy_str),
                ("dns_upstream", "https://1.1.1.1/dns-query"),
            ];
            let parsed =
                AppSettings::deserialize(MapDeserializer::<_, DeError>::new(explicit.into_iter()))
                    .expect("explicit strategy deserializes");
            assert_eq!(parsed.dns_strategy, expected_strategy);
            assert_eq!(parsed.dns_upstream, "https://1.1.1.1/dns-query");
        }

        let only_null = vec![("dns_strategy", ())];
        let parsed_null =
            AppSettings::deserialize(MapDeserializer::<_, DeError>::new(only_null.into_iter()))
                .expect("null dns_strategy must deserialize cleanly");
        assert_eq!(parsed_null.dns_strategy, DnsConfigStrategy::Subscription);
        assert_eq!(parsed_null.dns_upstream, DEFAULT_DNS_UPSTREAM);
    }

    #[test]
    fn clearing_one_scope_field_preserves_explicit_empty_legacy_lists() {
        use serde::de::value::{Error, MapDeserializer};

        let maps = [(
            "node_recents",
            BTreeMap::from([("a", Vec::<String>::new())]),
        )];
        let mut settings =
            AppSettings::deserialize(MapDeserializer::<_, Error>::new(maps.into_iter())).unwrap();
        settings.active_subscription_id = Some("a".into());
        settings.toggle_favorite_node("node");
        settings.toggle_favorite_node("node");
        assert_eq!(
            settings.subscription_states["a"].node_recents,
            Some(Vec::new())
        );
        settings.active_subscription_id = None;
        settings.toggle_favorite_node("other");
        settings.toggle_favorite_node("other");
        assert!(
            !settings
                .subscription_states
                .contains_key(BOOTSTRAP_RULE_SCOPE)
        );
    }

    #[test]
    fn legacy_node_maps_preserve_disjoint_scopes_and_bootstrap() {
        use serde::de::value::{Error, MapDeserializer};

        let entries = [
            (
                "node_favorites",
                BTreeMap::from([("__default__", vec!["boot"]), ("a", vec!["favorite"])]),
            ),
            ("node_recents", BTreeMap::from([("b", vec!["recent"])])),
            ("proxy_group_orders", BTreeMap::from([("a", vec!["group"])])),
        ];
        let mut settings =
            AppSettings::deserialize(MapDeserializer::<_, Error>::new(entries.into_iter()))
                .unwrap();
        assert_eq!(settings.favorite_nodes(), ["boot"]);
        settings.active_subscription_id = Some("a".into());
        assert_eq!(settings.favorite_nodes(), ["favorite"]);
        assert_eq!(settings.proxy_group_order(), ["group"]);
        assert!(settings.recent_nodes().is_empty());
        settings.active_subscription_id = Some("b".into());
        assert_eq!(settings.recent_nodes(), ["recent"]);
        assert!(settings.favorite_nodes().is_empty());
        assert!(settings.proxy_group_order().is_empty());
        settings.delete_subscription("a");
        settings.prune_orphaned_subscription_state();
        assert_eq!(settings.recent_nodes(), ["recent"]);
        settings.active_subscription_id = Some("  ".into());
        assert_eq!(settings.favorite_nodes(), ["boot"]);
    }

    #[test]
    fn rule_overlays_are_scoped_per_subscription_and_pruned_when_empty() {
        let mut settings = AppSettings::default();
        assert_eq!(settings.active_rule_scope_key(), BOOTSTRAP_RULE_SCOPE);
        assert!(settings.active_rule_overlay().is_none());

        settings
            .active_rule_overlay_mut()
            .record_append("DOMAIN-SUFFIX,boot.test,DIRECT");
        assert!(settings.rule_overlay_for(None).is_some());
        assert!(settings.rule_overlay_for(Some("sub-a")).is_none());

        settings.active_subscription_id = Some("sub-a".into());
        assert_eq!(settings.active_rule_scope_key(), "sub-a");
        assert!(settings.active_rule_overlay().is_none());

        settings
            .active_rule_overlay_mut()
            .record_append("DOMAIN-SUFFIX,a.test,DIRECT");
        assert_eq!(
            settings
                .active_rule_overlay()
                .expect("sub-a overlay")
                .added_rules,
            vec!["DOMAIN-SUFFIX,a.test,DIRECT"]
        );

        settings.active_subscription_id = Some("sub-b".into());
        assert!(settings.active_rule_overlay().is_none());
        assert!(settings.rule_overlay_for(Some("sub-a")).is_some());

        settings.active_rule_overlay_mut().added_rules.clear();
        settings.prune_empty_rule_overlay(Some("sub-b"));
        assert!(!settings.subscription_states.contains_key("sub-b"));
    }

    #[test]
    fn subscription_meta_can_refresh_distinguishes_linked_local_files_from_snapshots() {
        use serde::de::Deserialize;
        use serde::de::value::{Error as DeError, MapDeserializer};

        // Legacy settings.json entry without `has_local_source` defaults to false.
        let legacy_entries: Vec<(&str, &str)> = vec![
            ("id", "local-1"),
            ("name", "Legacy"),
            ("kind", "localfile"),
            ("source_label", "old.yaml"),
        ];
        let de = MapDeserializer::<_, DeError>::new(legacy_entries.into_iter());
        let legacy = SubscriptionMeta::deserialize(de).expect("legacy subscription deserializes");
        assert!(!legacy.has_local_source);
        assert!(!legacy.can_refresh());

        let linked_local = SubscriptionMeta {
            kind: SubscriptionKind::LocalFile,
            has_local_source: true,
            ..SubscriptionMeta::default()
        };
        assert!(linked_local.can_refresh());

        let remote = SubscriptionMeta {
            kind: SubscriptionKind::Remote,
            has_local_source: false,
            ..SubscriptionMeta::default()
        };
        assert!(remote.can_refresh());
    }

    #[test]
    fn node_preferences_follow_the_subscription_and_recent_selection_order() {
        let mut settings = AppSettings::default();
        settings.toggle_favorite_node("bootstrap");
        settings.active_subscription_id = Some("a".into());
        assert!(settings.favorite_nodes().is_empty());
        settings.toggle_favorite_node("日本 01");
        settings.toggle_favorite_node("日本 02");
        settings.toggle_favorite_node("日本 01");
        assert_eq!(settings.favorite_nodes(), ["日本 02"]);
        for i in 0..12 {
            settings.record_recent_node(&i.to_string());
        }
        settings.record_recent_node("8");
        assert_eq!(
            settings.recent_nodes(),
            ["8", "11", "10", "9", "7", "6", "5", "4", "3", "2"]
        );
        settings.active_subscription_id = Some("b".into());
        assert!(settings.favorite_nodes().is_empty());
        assert!(settings.recent_nodes().is_empty());
        settings.active_subscription_id = Some("a".into());
        settings.toggle_favorite_node("日本 02");
        assert!(settings.favorite_nodes().is_empty());
        assert_eq!(
            settings.recent_nodes().first().map(String::as_str),
            Some("8")
        );
    }

    #[test]
    fn deleting_and_pruning_scopes_preserves_bootstrap_active_and_listed_subscriptions() {
        let state = SubscriptionState {
            rule_overlay: Some(RuleOverlay::default()),
            usage_estimate: Some(StatsUsageConfig::default()),
            proxy_group_order: Some(vec!["group".into()]),
            node_favorites: Some(vec!["favorite".into()]),
            node_recents: Some(vec!["recent".into()]),
            dialer_overrides: Some([("exit".into(), "front".into())].into()),
        };
        let mut settings = AppSettings {
            active_subscription_id: Some("active-only".into()),
            subscriptions: ["listed", "gone"]
                .map(|id| SubscriptionMeta {
                    id: id.into(),
                    ..Default::default()
                })
                .into(),
            subscription_states: [
                BOOTSTRAP_RULE_SCOPE,
                "active-only",
                "listed",
                "gone",
                "orphan",
            ]
            .map(|scope| (scope.into(), state.clone()))
            .into(),
            ..Default::default()
        };
        settings.delete_subscription("gone");
        assert!(!settings.subscription_states.contains_key("gone"));
        assert!(settings.subscription_states.contains_key("orphan"));
        settings.prune_orphaned_subscription_state();
        assert_eq!(settings.subscription_states.len(), 3);
        for scope in [BOOTSTRAP_RULE_SCOPE, "active-only", "listed"] {
            assert_eq!(settings.subscription_states.get(scope), Some(&state));
        }
    }

    #[test]
    fn clearing_one_preference_keeps_its_neighbors_until_the_last_one_is_removed() {
        let mut settings = AppSettings::default();
        settings.toggle_favorite_node("node");
        settings.set_proxy_group_order(vec!["group".into()]);
        settings.active_rule_overlay_mut();
        settings.usage_estimate_mut(None);
        settings.set_dialer_override(BOOTSTRAP_RULE_SCOPE.into(), "exit".into(), "front".into());

        settings.prune_empty_rule_overlay(None);
        settings.prune_default_usage_estimate(None);
        settings.set_proxy_group_order(Vec::new());
        settings.remove_dialer_override(BOOTSTRAP_RULE_SCOPE, "exit");
        assert_eq!(settings.favorite_nodes(), ["node"]);
        assert!(settings.usage_estimate(BOOTSTRAP_RULE_SCOPE).is_none());
        settings.toggle_favorite_node("node");
        assert_eq!(settings, AppSettings::default());
    }

    #[test]
    fn system_proxy_bypass_parser_validates_dedups_and_rejects_cli_injection() {
        assert_eq!(DEFAULT_SYSTEM_PROXY_BYPASS.len(), 9);
        assert_eq!(
            AppSettings::default().system_proxy_bypass,
            default_system_proxy_bypass()
        );

        let parsed = parse_system_proxy_bypass_input(
            " 127.0.0.1, localhost\n*.local; 10.0.0.0/8，LOCALHOST；::1 \r\n\n",
        )
        .expect("valid bypass input");
        assert_eq!(
            parsed,
            vec!["127.0.0.1", "localhost", "*.local", "10.0.0.0/8", "::1"]
        );

        assert_eq!(
            parse_system_proxy_bypass_input("  \n , ; ").expect("empty bypass allowed"),
            Vec::<String>::new()
        );

        // Reject whitespace, control chars, NUL, and leading hyphen (CLI flag injection).
        assert!(matches!(
            parse_system_proxy_bypass_input("good.local\nbad host.local"),
            Err(SystemProxyBypassError::ContainsWhitespace { .. })
        ));
        assert!(matches!(
            parse_system_proxy_bypass_input("good.local, -setwebproxy"),
            Err(SystemProxyBypassError::LeadingHyphen { .. })
        ));
        assert!(matches!(
            parse_system_proxy_bypass_input("good\0bad"),
            Err(SystemProxyBypassError::ContainsControlChar { .. })
        ));
        assert!(matches!(
            parse_system_proxy_bypass_input("good\x07bad"),
            Err(SystemProxyBypassError::ContainsControlChar { .. })
        ));
        assert!(matches!(
            parse_system_proxy_bypass_input("good\tbad"),
            Err(SystemProxyBypassError::ContainsControlChar { .. })
        ));
        assert!(matches!(
            validate_system_proxy_bypass_entry(&"a".repeat(MAX_SYSTEM_PROXY_BYPASS_ENTRY_LEN + 1)),
            Err(SystemProxyBypassError::EntryTooLong { .. })
        ));

        let too_many: Vec<String> = (0..=MAX_SYSTEM_PROXY_BYPASS_ENTRIES)
            .map(|i| format!("host-{i}.test"))
            .collect();
        assert!(matches!(
            validate_system_proxy_bypass_entries(&too_many),
            Err(SystemProxyBypassError::TooManyEntries { .. })
        ));
    }

    #[test]
    fn loaded_bypass_counts_only_distinct_valid_entries_and_editor_reports_first_error() {
        let max = MAX_SYSTEM_PROXY_BYPASS_ENTRIES;
        let mut entries = vec![" -flag".into(), "EMPTY".into(), "a\tb".into(), " ".into()];
        for i in 0..=max {
            entries.extend([format!(" Site-{i} "), format!("site-{i}"), "a b".into()]);
        }
        let cleaned = sanitize_loaded_system_proxy_bypass(entries);
        let expected: Vec<_> = (0..max).map(|i| format!("Site-{i}")).collect();
        assert_eq!(cleaned, expected);
        let mut strict = cleaned;
        strict.push("site-0".into());
        assert_eq!(
            validate_system_proxy_bypass_entries(&strict).unwrap(),
            expected
        );
        strict.push("-flag".into());
        assert_eq!(
            validate_system_proxy_bypass_entries(&strict),
            Err(SystemProxyBypassError::LeadingHyphen {
                entry: "-flag".into()
            })
        );
        strict.insert(max, "another".into());
        assert_eq!(
            parse_system_proxy_bypass_input(&strict.join(",")),
            Err(SystemProxyBypassError::TooManyEntries {
                count: max + 1,
                max
            })
        );
    }

    #[test]
    fn six_sparse_maps_keep_explicit_empty_values_until_their_own_cleanup() {
        let scope = BOOTSTRAP_RULE_SCOPE;
        let mut settings = AppSettings::from(RawAppSettings {
            rule_overlays: BTreeMap::from([(scope.into(), RuleOverlay::default())]),
            usage_estimates: BTreeMap::from([(scope.into(), StatsUsageConfig::default())]),
            proxy_group_orders: BTreeMap::from([(scope.into(), vec![])]),
            node_favorites: BTreeMap::from([(scope.into(), vec![])]),
            node_recents: BTreeMap::from([(scope.into(), vec![])]),
            dialer_overrides: BTreeMap::from([(scope.into(), BTreeMap::new())]),
            last_session_outbound_mode: Some("  DiReCT ".into()),
            ..RawAppSettings::default()
        });
        assert_eq!(
            settings.last_session_outbound_mode,
            Some(OutboundMode::Direct)
        );
        let stored = &settings.subscription_states[scope];
        assert_eq!(stored.rule_overlay, Some(RuleOverlay::default()));
        assert_eq!(stored.usage_estimate, Some(StatsUsageConfig::default()));
        assert_eq!(stored.proxy_group_order, Some(vec![]));
        assert_eq!(stored.node_favorites, Some(vec![]));
        assert_eq!(stored.node_recents, Some(vec![]));
        assert_eq!(stored.dialer_overrides, Some(BTreeMap::new()));
        settings.active_subscription_id = Some("other".into());
        settings.prune_empty_rule_overlay(None);
        settings.prune_default_usage_estimate(None);
        settings.remove_dialer_override(scope, "unused");
        settings.remove_usage_estimate("missing");
        settings.set_proxy_group_order(vec![]);
        let stored = &settings.subscription_states[scope];
        assert_eq!(stored.proxy_group_order, Some(vec![]));
        assert_eq!(stored.node_favorites, Some(vec![]));
        assert_eq!(stored.node_recents, Some(vec![]));
        assert!(stored.rule_overlay.is_none() && stored.usage_estimate.is_none());
        assert!(stored.dialer_overrides.is_none());
        assert_eq!(settings.subscription_states.len(), 1);
    }

    #[test]
    fn legacy_and_explicit_empty_system_proxy_bypass_deserialize_compatibly() {
        use serde::de::Deserialize;
        use serde::de::value::{Error as DeError, MapDeserializer};

        // Missing field in legacy settings.json -> 9 default entries.
        let legacy: Vec<(&str, &str)> = vec![("theme", "dark")];
        let parsed =
            AppSettings::deserialize(MapDeserializer::<_, DeError>::new(legacy.into_iter()))
                .expect("legacy settings deserialize");
        assert_eq!(parsed.system_proxy_bypass, default_system_proxy_bypass());

        let null_field = vec![("system_proxy_bypass", ())];
        let parsed_null =
            AppSettings::deserialize(MapDeserializer::<_, DeError>::new(null_field.into_iter()))
                .expect("null system_proxy_bypass deserializes");
        assert_eq!(
            parsed_null.system_proxy_bypass,
            default_system_proxy_bypass()
        );

        // Explicit empty list stays empty, and invalid hand-edited entries are sanitized out.
        let empty_raw = RawAppSettings {
            system_proxy_bypass: Some(Vec::new()),
            ..RawAppSettings::default()
        };
        assert!(
            sanitize_loaded_system_proxy_bypass(empty_raw.system_proxy_bypass.unwrap()).is_empty()
        );

        let dirty = vec![
            "127.0.0.1".into(),
            "-flag".into(),
            "Empty".into(),
            "empty".into(),
            "bad host".into(),
            "bad\0null".into(),
            "127.0.0.1".into(),
            "corp.local".into(),
        ];
        assert_eq!(
            sanitize_loaded_system_proxy_bypass(dirty),
            vec!["127.0.0.1", "corp.local"]
        );
        assert!(matches!(
            parse_system_proxy_bypass_input("Empty"),
            Err(SystemProxyBypassError::ReservedKeyword { .. })
        ));
        assert!(matches!(
            validate_system_proxy_bypass_entry("empty"),
            Err(SystemProxyBypassError::ReservedKeyword { .. })
        ));

        assert!(summarize_system_proxy_bypass(&[]).contains("为空"));
        assert_eq!(
            summarize_system_proxy_bypass(&["127.0.0.1".into(), "localhost".into()]),
            "127.0.0.1, localhost"
        );
        assert_eq!(
            summarize_system_proxy_bypass(&default_system_proxy_bypass()),
            "127.0.0.1, localhost, *.local 等 9 项"
        );
    }

    #[test]
    fn missing_explicit_scope_edits_do_not_redirect_to_an_active_list() {
        let mut settings = AppSettings {
            active_subscription_id: Some("live".into()),
            ..Default::default()
        };
        settings.record_recent_node("a");
        settings.set_proxy_group_order(vec!["g".into()]);
        settings.toggle_favorite_node("x");
        let live = settings.subscription_states["live"].clone();
        settings.active_subscription_id = Some("  ".into());
        settings.record_recent_node("bootstrap");
        settings.remove_dialer_override("missing", "exit");
        settings.remove_usage_estimate("missing");
        settings.prune_default_usage_estimate(None);
        settings.prune_empty_rule_overlay(Some("missing"));
        assert_eq!(settings.subscription_states.len(), 2);
        assert_eq!(settings.subscription_states["live"], live);
        assert_eq!(settings.recent_nodes(), ["bootstrap"]);
        settings.active_subscription_id = Some("live".into());
        settings.record_recent_node("b");
        settings.record_recent_node("a");
        assert_eq!(settings.recent_nodes(), ["a", "b"]);
        assert_eq!(settings.proxy_group_order(), ["g"]);
        assert_eq!(settings.favorite_nodes(), ["x"]);
    }
}
