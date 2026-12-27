//! User settings, subscription metadata (credentials stay in Keychain), and system takeover states.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::rule_overlay::{BOOTSTRAP_RULE_SCOPE, RuleOverlay};
use crate::stats::StatsUsageConfig;
use crate::types::{
    DnsMode, LogLevel, OutboundMode, Port, ThemePreference, UpdateChannel, WindowMaterial,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubscriptionKind {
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

#[must_use]
pub fn classify_subscription_source(raw: &str) -> SubscriptionSourceInputKind {
    use SubscriptionSourceInputKind as Kind;
    let raw = raw.trim().trim_start_matches('\u{feff}').trim();
    let first = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .unwrap_or("");
    let starts = |scheme: &str| {
        first
            .get(..scheme.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(scheme))
    };
    if starts("http://") || starts("https://") {
        Kind::RemoteUrl
    } else if PROXY_URI_SCHEMES.iter().any(|scheme| starts(scheme)) {
        Kind::ProxyLinks
    } else if !raw.contains('\n') && raw.trim_matches(['\'', '"']).starts_with(['/', '~', '.']) {
        Kind::LocalPath
    } else if raw.contains('\n')
        || raw.starts_with('{')
        || first.contains(": ")
        || first.ends_with(':')
    {
        Kind::Yaml
    } else {
        Kind::LocalPath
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
    let classify = |field: &str| match field.to_ascii_lowercase().replace('_', "-").as_str() {
        "password" | "auth" | "auth-str" => Some(CredentialField::Login),
        "authorization" | "proxy-authorization" => Some(CredentialField::Authorization),
        "username"
        | "obfs-password"
        | "uuid"
        | "token"
        | "access-token"
        | "secret"
        | "api-key"
        | "passphrase"
        | "private-key-passphrase"
        | "x-api-key"
        | "private-key"
        | "client-key"
        | "key"
        | "short-id"
        | "pre-shared-key"
        | "preshared-key"
        | "psk" => Some(CredentialField::Value),
        _ => None,
    };
    classify(key).or_else(|| {
        key.rsplit_once('_')
            .and_then(|(_, suffix)| classify(suffix))
    })
}

#[must_use]
pub fn alias_repeats_credential_field(name: &str, key: &str, value: &str) -> bool {
    let repeats = |s: &str| {
        let s = s.trim();
        !s.is_empty() && name.contains(s)
    };
    match credential_field(key) {
        Some(CredentialField::Login) => {
            // Some share links encode the login as a single user:password value.
            repeats(value)
                || value
                    .split_once(':')
                    .is_some_and(|(user, pass)| repeats(user) || repeats(pass))
        }
        Some(CredentialField::Authorization) => {
            repeats(value)
                || value
                    .trim()
                    .split_once(char::is_whitespace)
                    .is_some_and(|(_, token)| repeats(token))
        }
        Some(CredentialField::Value) => repeats(value),
        None => false,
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
    for part in prefix.split_inclusive(char::is_whitespace) {
        let start = end;
        end += part.len();
        let word = part.trim_end();
        let Some((user, value)) = word.split_once(':') else {
            continue;
        };
        if word == part || value.contains('@') {
            return Some(start);
        }
        if value.is_empty() || is_diagnostic_address_or_time(word, user, value, &prefix[end..]) {
            continue;
        }
        return Some(start);
    }
    None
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
    if following.trim().is_empty()
        || (following.trim().eq_ignore_ascii_case("via")
            && following.ends_with(char::is_whitespace))
    {
        return true;
    }
    if !user.eq_ignore_ascii_case("host")
        && !user.eq_ignore_ascii_case("localhost")
        && !user.contains('.')
    {
        return false;
    }
    following.contains(':')
        || following.ends_with(char::is_whitespace)
        || following.split_whitespace().any(|word| {
            matches!(word, "联系人" | "邮箱")
                || word.eq_ignore_ascii_case("contact")
                || word.eq_ignore_ascii_case("email")
        })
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
    let name = name.trim().trim_start_matches('\u{feff}').trim();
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
    let raw = raw.trim().trim_start_matches('\u{feff}').trim();
    if raw.is_empty() {
        return Err("请粘贴订阅链接、节点分享链接、YAML 内容或输入文件路径");
    }
    if raw.len() > 2 * 1024 * 1024 {
        return Err("内容较大，请保存为文件后使用「选择文件」。");
    }
    let kind = classify_subscription_source(raw);
    match kind {
        Kind::RemoteUrl
            if raw.contains(char::is_whitespace)
                || !raw.split_once("://").is_some_and(|(_, rest)| {
                    !rest.is_empty() && !rest.starts_with(['/', '?', '#'])
                }) =>
        {
            Err("请检查订阅链接，每次只能导入一个 HTTP(S) 地址")
        }
        Kind::LocalPath => {
            let path = raw.trim_matches(['\'', '"']);
            if path.contains("://") {
                return Err("不支持此链接，请使用 HTTP(S) 订阅或节点分享链接");
            }
            if !path.starts_with(['/', '~', '.'])
                && ![".yaml", ".yml", ".txt", ".conf"]
                    .iter()
                    .any(|ext| path.to_ascii_lowercase().ends_with(ext))
            {
                return Err("订阅链接需要以 http:// 或 https:// 开头");
            }
            Ok(kind)
        }
        _ => Ok(kind),
    }
}

/// Non-secret metadata for a subscription or local profile.
///
/// The actual subscription URL is treated as a credential and stored in the OS keychain
/// under `subscription:<id>`. For local files imported from disk, the full filesystem path
/// is stored in private (`0600`) app storage rather than `settings.json` (`0644`); only the
/// redacted host or filename and a boolean flag (`has_local_source`) are persisted here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    pub fn validate_edit_name(&self, name: &str, source_changed: bool) -> Result<(), &'static str> {
        validate_name(name, source_changed && name == self.name)
    }

    /// Returns true if this subscription supports manual refresh (`RefreshSubscription`):
    /// either a remote URL subscription or a local-file profile linked to a source file on disk.
    #[must_use]
    pub fn can_refresh(&self) -> bool {
        match self.kind {
            SubscriptionKind::Remote => true,
            SubscriptionKind::LocalFile => self.has_local_source,
        }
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
            .or_else(|| self.userinfo_synced_at_unix.filter(|&ts| ts > 0))?;
        let rel = crate::format::format_relative_unix_opt(at, now_unix)?;
        let sep = if rel.contains('-') { " " } else { "" };
        Some(format!("{rel}{sep}{action}"))
    }
}

impl Default for SubscriptionMeta {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            kind: SubscriptionKind::Remote,
            source_label: String::new(),
            has_local_source: false,
            node_count: 0,
            used_bytes: None,
            total_bytes: None,
            expire_date: None,
            updated_label: None,
            updated_at_unix: None,
            userinfo_synced_at_unix: None,
            usage_sync_error: None,
            display_number: None,
        }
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
    if raw.is_empty() {
        return Err(SystemProxyBypassError::EmptyEntry);
    }
    if raw.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(SystemProxyBypassError::ContainsControlChar {
            entry: raw.to_string(),
        });
    }
    if raw.chars().any(char::is_whitespace) {
        return Err(SystemProxyBypassError::ContainsWhitespace {
            entry: raw.to_string(),
        });
    }
    if raw.starts_with('-') {
        return Err(SystemProxyBypassError::LeadingHyphen {
            entry: raw.to_string(),
        });
    }
    if raw.eq_ignore_ascii_case("empty") {
        return Err(SystemProxyBypassError::ReservedKeyword {
            entry: raw.to_string(),
        });
    }
    if raw.len() > MAX_SYSTEM_PROXY_BYPASS_ENTRY_LEN {
        return Err(SystemProxyBypassError::EntryTooLong {
            entry: raw.to_string(),
            max: MAX_SYSTEM_PROXY_BYPASS_ENTRY_LEN,
        });
    }
    Ok(raw.to_string())
}

/// Validates and deduplicates (ASCII case-insensitively, preserving first-seen order) a list of
/// system-proxy bypass entries.
pub fn validate_system_proxy_bypass_entries(
    entries: &[String],
) -> Result<Vec<String>, SystemProxyBypassError> {
    let mut out = Vec::with_capacity(entries.len());
    let mut seen = HashSet::with_capacity(entries.len());
    for raw in entries {
        let valid = validate_system_proxy_bypass_entry(raw)?;
        if seen.insert(valid.to_ascii_lowercase()) {
            if out.len() >= MAX_SYSTEM_PROXY_BYPASS_ENTRIES {
                return Err(SystemProxyBypassError::TooManyEntries {
                    count: out.len() + 1,
                    max: MAX_SYSTEM_PROXY_BYPASS_ENTRIES,
                });
            }
            out.push(valid);
        }
    }
    Ok(out)
}

/// Parses free-form text from the Settings bypass editor into validated, deduplicated entries.
///
/// Accepts newlines (`\n`/`\r`), commas (`,`/`，`), and semicolons (`;`/`；`) as separators.
/// Empty or separator-only input yields `Ok(vec![])` so the user can intentionally clear bypass.
pub fn parse_system_proxy_bypass_input(raw: &str) -> Result<Vec<String>, SystemProxyBypassError> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for segment in raw.split(['\n', '\r', ',', ';', '，', '；']) {
        let trimmed = segment.trim_matches(' ');
        if trimmed.is_empty() {
            continue;
        }
        let valid = validate_system_proxy_bypass_entry(trimmed)?;
        if seen.insert(valid.to_ascii_lowercase()) {
            if out.len() >= MAX_SYSTEM_PROXY_BYPASS_ENTRIES {
                return Err(SystemProxyBypassError::TooManyEntries {
                    count: out.len() + 1,
                    max: MAX_SYSTEM_PROXY_BYPASS_ENTRIES,
                });
            }
            out.push(valid);
        }
    }
    Ok(out)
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
    let mut out = Vec::with_capacity(entries.len());
    let mut seen = HashSet::with_capacity(entries.len());
    for raw in entries {
        let trimmed = raw.trim_matches(' ');
        if let Ok(valid) = validate_system_proxy_bypass_entry(trimmed)
            && seen.insert(valid.to_ascii_lowercase())
        {
            if out.len() >= MAX_SYSTEM_PROXY_BYPASS_ENTRIES {
                break;
            }
            out.push(valid);
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AppSettings {
    pub privacy_mode: bool,
    pub manual_exit_check: bool,
    pub theme: ThemePreference,
    #[serde(default)]
    pub window_material: WindowMaterial,
    pub mixed_port: Port,
    pub allow_lan: bool,
    /// User-editable macOS system-proxy bypass domains/CIDRs (applied with `/etc/hosts` domains
    /// merged at runtime without mutating this list).
    pub system_proxy_bypass: Vec<String>,
    pub dns_strategy: DnsConfigStrategy,
    pub ipv6: bool,
    pub dns_mode: DnsMode,
    pub dns_upstream: String,
    pub log_level: LogLevel,
    pub launch_at_login: bool,
    pub auto_check_app_update: bool,
    pub update_channel: UpdateChannel,
    /// Last session's desired TUN state, restored on startup/restart/upgrade-restart.
    /// `None` on legacy settings.json written before this field existed (treated as off).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_session_tun_enabled: Option<bool>,
    /// Last session's desired system-proxy state, restored on startup/restart/upgrade-restart.
    /// `None` on legacy settings.json written before this field existed (treated as off).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_session_sysproxy_enabled: Option<bool>,
    /// Last session's desired outbound mode, restored on startup/restart/upgrade-restart.
    /// `None` on legacy settings.json written before this field existed (treated as `Rule`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_session_outbound_mode: Option<OutboundMode>,
    pub active_subscription_id: Option<String>,
    pub subscriptions: Vec<SubscriptionMeta>,
    #[serde(flatten, serialize_with = "serialize_subscription_states")]
    pub subscription_states: BTreeMap<String, SubscriptionState>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubscriptionState {
    pub rule_overlay: Option<RuleOverlay>,
    pub usage_estimate: Option<StatsUsageConfig>,
    pub proxy_group_order: Option<Vec<String>>,
    pub node_favorites: Option<Vec<String>>,
    pub node_recents: Option<Vec<String>>,
    pub dialer_overrides: Option<BTreeMap<String, String>>,
}

fn serialize_subscription_states<S: serde::Serializer>(
    states: &BTreeMap<String, SubscriptionState>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;

    let mut maps = serializer.serialize_map(None)?;
    macro_rules! write_map {
        ($name:literal, $field:ident) => {{
            let entries: BTreeMap<_, _> = states
                .iter()
                .filter_map(|(scope, state)| Some((scope, state.$field.as_ref()?)))
                .collect();
            if !entries.is_empty() {
                maps.serialize_entry($name, &entries)?;
            }
        }};
    }
    write_map!("rule_overlays", rule_overlay);
    write_map!("usage_estimates", usage_estimate);
    write_map!("proxy_group_orders", proxy_group_order);
    write_map!("node_favorites", node_favorites);
    write_map!("node_recents", node_recents);
    write_map!("dialer_overrides", dialer_overrides);
    maps.end()
}

fn deserialize_present_dns_strategy<'de, D>(
    deserializer: D,
) -> Result<Option<DnsConfigStrategy>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptDnsStrategyVisitor;

    impl<'de> serde::de::Visitor<'de> for OptDnsStrategyVisitor {
        type Value = Option<DnsConfigStrategy>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("null or a dns_strategy variant")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2>(self, deserializer: D2) -> Result<Self::Value, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            DnsConfigStrategy::deserialize(deserializer).map(Some)
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            DnsConfigStrategy::deserialize(serde::de::value::StrDeserializer::new(value)).map(Some)
        }
    }

    deserializer.deserialize_option(OptDnsStrategyVisitor)
}

fn deserialize_optional_outbound_mode<'de, D>(
    deserializer: D,
) -> Result<Option<OutboundMode>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptOutboundModeVisitor;

    impl<'de> serde::de::Visitor<'de> for OptOutboundModeVisitor {
        type Value = Option<OutboundMode>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("null or an outbound mode string")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2>(self, deserializer: D2) -> Result<Self::Value, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            deserializer.deserialize_str(Self)
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
            Ok(match value.trim().to_ascii_lowercase().as_str() {
                "rule" => Some(OutboundMode::Rule),
                "global" => Some(OutboundMode::Global),
                "direct" => Some(OutboundMode::Direct),
                _ => None,
            })
        }
    }

    deserializer.deserialize_option(OptOutboundModeVisitor)
}

fn deserialize_optional_string_vec<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<Vec<String>>::deserialize(deserializer)
}

#[derive(Deserialize)]
#[serde(default)]
struct RawAppSettings {
    privacy_mode: bool,
    manual_exit_check: bool,
    theme: ThemePreference,
    #[serde(default)]
    window_material: WindowMaterial,
    mixed_port: Port,
    allow_lan: bool,
    #[serde(default, deserialize_with = "deserialize_optional_string_vec")]
    system_proxy_bypass: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_present_dns_strategy")]
    dns_strategy: Option<DnsConfigStrategy>,
    ipv6: bool,
    dns_mode: DnsMode,
    dns_upstream: String,
    log_level: LogLevel,
    launch_at_login: bool,
    #[serde(default = "default_auto_check_app_update")]
    auto_check_app_update: bool,
    update_channel: UpdateChannel,
    #[serde(default)]
    last_session_tun_enabled: Option<bool>,
    #[serde(default)]
    last_session_sysproxy_enabled: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_optional_outbound_mode")]
    last_session_outbound_mode: Option<OutboundMode>,
    active_subscription_id: Option<String>,
    subscriptions: Vec<SubscriptionMeta>,
    #[serde(default)]
    rule_overlays: BTreeMap<String, RuleOverlay>,
    #[serde(default)]
    usage_estimates: BTreeMap<String, StatsUsageConfig>,
    #[serde(default)]
    proxy_group_orders: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    node_favorites: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    node_recents: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    dialer_overrides: BTreeMap<String, BTreeMap<String, String>>,
}

impl Default for RawAppSettings {
    fn default() -> Self {
        let d = AppSettings::default();
        Self {
            theme: d.theme,
            privacy_mode: d.privacy_mode,
            manual_exit_check: d.manual_exit_check,
            window_material: d.window_material,
            mixed_port: d.mixed_port,
            allow_lan: d.allow_lan,
            system_proxy_bypass: None,
            dns_strategy: None,
            ipv6: d.ipv6,
            dns_mode: d.dns_mode,
            dns_upstream: d.dns_upstream,
            log_level: d.log_level,
            launch_at_login: d.launch_at_login,
            auto_check_app_update: d.auto_check_app_update,
            update_channel: d.update_channel,
            last_session_tun_enabled: d.last_session_tun_enabled,
            last_session_sysproxy_enabled: d.last_session_sysproxy_enabled,
            last_session_outbound_mode: d.last_session_outbound_mode,
            active_subscription_id: d.active_subscription_id,
            subscriptions: d.subscriptions,
            rule_overlays: BTreeMap::new(),
            usage_estimates: BTreeMap::new(),
            proxy_group_orders: BTreeMap::new(),
            node_favorites: BTreeMap::new(),
            node_recents: BTreeMap::new(),
            dialer_overrides: BTreeMap::new(),
        }
    }
}

impl<'de> Deserialize<'de> for AppSettings {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawAppSettings::deserialize(deserializer)?;
        let dns_upstream =
            if raw.dns_strategy.is_none() && raw.dns_upstream == LEGACY_DEFAULT_DNS_UPSTREAM {
                DEFAULT_DNS_UPSTREAM.into()
            } else {
                raw.dns_upstream
            };
        let system_proxy_bypass = match raw.system_proxy_bypass {
            Some(entries) => sanitize_loaded_system_proxy_bypass(entries),
            None => default_system_proxy_bypass(),
        };
        let mut subscription_states = BTreeMap::<String, SubscriptionState>::new();
        for (scope, value) in raw.rule_overlays {
            subscription_states.entry(scope).or_default().rule_overlay = Some(value);
        }
        for (scope, value) in raw.usage_estimates {
            subscription_states.entry(scope).or_default().usage_estimate = Some(value);
        }
        for (scope, value) in raw.proxy_group_orders {
            subscription_states
                .entry(scope)
                .or_default()
                .proxy_group_order = Some(value);
        }
        for (scope, value) in raw.node_favorites {
            subscription_states.entry(scope).or_default().node_favorites = Some(value);
        }
        for (scope, value) in raw.node_recents {
            subscription_states.entry(scope).or_default().node_recents = Some(value);
        }
        for (scope, value) in raw.dialer_overrides {
            subscription_states
                .entry(scope)
                .or_default()
                .dialer_overrides = Some(value);
        }
        Ok(Self {
            theme: raw.theme,
            privacy_mode: raw.privacy_mode,
            manual_exit_check: raw.manual_exit_check,
            window_material: raw.window_material,
            mixed_port: raw.mixed_port,
            allow_lan: raw.allow_lan,
            system_proxy_bypass,
            dns_strategy: raw.dns_strategy.unwrap_or_default(),
            ipv6: raw.ipv6,
            dns_mode: raw.dns_mode,
            dns_upstream,
            log_level: raw.log_level,
            launch_at_login: raw.launch_at_login,
            auto_check_app_update: raw.auto_check_app_update,
            update_channel: raw.update_channel,
            last_session_tun_enabled: raw.last_session_tun_enabled,
            last_session_sysproxy_enabled: raw.last_session_sysproxy_enabled,
            last_session_outbound_mode: raw.last_session_outbound_mode,
            active_subscription_id: raw.active_subscription_id,
            subscriptions: raw.subscriptions,
            subscription_states,
        })
    }
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            privacy_mode: false,
            manual_exit_check: false,
            theme: ThemePreference::Dark,
            window_material: WindowMaterial::Solid,
            mixed_port: Port::DEFAULT_MIXED,
            allow_lan: false,
            system_proxy_bypass: default_system_proxy_bypass(),
            dns_strategy: DnsConfigStrategy::Subscription,
            ipv6: false,
            dns_mode: DnsMode::FakeIp,
            dns_upstream: DEFAULT_DNS_UPSTREAM.into(),
            log_level: LogLevel::Info,
            launch_at_login: false,
            auto_check_app_update: default_auto_check_app_update(),
            update_channel: UpdateChannel::Stable,
            last_session_tun_enabled: None,
            last_session_sysproxy_enabled: None,
            last_session_outbound_mode: None,
            active_subscription_id: None,
            subscriptions: Vec::new(),
            subscription_states: BTreeMap::new(),
        }
    }
}

impl AppSettings {
    #[must_use]
    pub fn subscription_label(&self, sub: &SubscriptionMeta) -> String {
        self.subscription_number(sub)
            .map_or_else(|| sub.name.clone(), |n| format!("{} · {n}", sub.name))
    }

    fn subscription_number(&self, sub: &SubscriptionMeta) -> Option<usize> {
        if sub.display_number.is_some() {
            return sub.display_number;
        }
        let same = self.subscriptions.iter().filter(|s| s.name == sub.name);
        same.clone().nth(1)?;
        let last = same
            .clone()
            .filter_map(|s| s.display_number)
            .max()
            .unwrap_or_default();
        let position = same
            .filter(|s| s.display_number.is_none())
            .position(|s| s.id == sub.id)?;
        Some(last.saturating_add(position + 1))
    }

    fn pin_subscription_numbers(&mut self, index: usize) {
        let name = self.subscriptions[index].name.clone();
        let Some(mut next) = self
            .subscriptions
            .iter()
            .find(|s| s.name == name && s.display_number.is_none())
            .and_then(|sub| self.subscription_number(sub))
        else {
            return;
        };
        for sub in self
            .subscriptions
            .iter_mut()
            .filter(|s| s.name == name && s.display_number.is_none())
        {
            sub.display_number = Some(next);
            next = next.saturating_add(1);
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
        let mut name = base.to_owned();
        let mut number = 1;
        while self.subscriptions.iter().any(|sub| sub.name == name) {
            number += 1;
            name = format!("{base} ({number})");
        }
        name
    }

    #[must_use]
    pub fn subscription_after_deletion(&self, id: &str) -> Option<&SubscriptionMeta> {
        let active = self.active_subscription_id.as_deref()?;
        self.subscriptions.iter().find(|s| {
            if active == id {
                s.id != id
            } else {
                s.id == active
            }
        })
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

    fn active_state(&self) -> Option<&SubscriptionState> {
        self.subscription_states.get(self.active_rule_scope_key())
    }

    fn active_state_mut(&mut self) -> &mut SubscriptionState {
        let scope = self.active_rule_scope_key().to_owned();
        self.subscription_states.entry(scope).or_default()
    }

    fn edit_state(&mut self, scope: String, edit: impl FnOnce(&mut SubscriptionState)) {
        use std::collections::btree_map::Entry;

        let mut entry = match self.subscription_states.entry(scope) {
            Entry::Occupied(entry) => entry,
            Entry::Vacant(entry) => entry.insert_entry(SubscriptionState::default()),
        };
        edit(entry.get_mut());
        if *entry.get() == SubscriptionState::default() {
            entry.remove();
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
        self.active_state()
            .and_then(|s| s.proxy_group_order.as_deref())
            .unwrap_or_default()
    }

    pub fn set_proxy_group_order(&mut self, order: Vec<String>) {
        self.edit_state(self.active_rule_scope_key().to_owned(), |state| {
            state.proxy_group_order = (!order.is_empty()).then_some(order);
        });
    }

    #[must_use]
    pub fn favorite_nodes(&self) -> &[String] {
        self.active_state()
            .and_then(|s| s.node_favorites.as_deref())
            .unwrap_or_default()
    }

    pub fn toggle_favorite_node(&mut self, name: &str) {
        self.edit_state(self.active_rule_scope_key().to_owned(), |state| {
            let nodes = state.node_favorites.get_or_insert_default();
            if let Some(index) = nodes.iter().position(|node| node == name) {
                nodes.remove(index);
                if nodes.is_empty() {
                    state.node_favorites = None;
                }
            } else {
                nodes.push(name.to_owned());
            }
        });
    }

    #[must_use]
    pub fn recent_nodes(&self) -> &[String] {
        self.active_state()
            .and_then(|s| s.node_recents.as_deref())
            .unwrap_or_default()
    }

    pub fn record_recent_node(&mut self, name: &str) {
        const LIMIT: usize = 10;
        let nodes = self.active_state_mut().node_recents.get_or_insert_default();
        nodes.retain(|node| node != name);
        nodes.insert(0, name.to_owned());
        nodes.truncate(LIMIT);
    }

    pub fn active_rule_overlay_mut(&mut self) -> &mut RuleOverlay {
        self.active_state_mut().rule_overlay.get_or_insert_default()
    }

    pub fn prune_empty_rule_overlay(&mut self, subscription_id: Option<&str>) {
        self.edit_state(Self::rule_scope_key(subscription_id).to_owned(), |state| {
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
        self.subscription_states
            .entry(scope)
            .or_default()
            .usage_estimate
            .get_or_insert_default()
    }

    pub fn remove_usage_estimate(&mut self, scope: &str) {
        self.edit_state(scope.to_owned(), |state| state.usage_estimate = None);
    }

    pub fn prune_default_usage_estimate(&mut self, subscription_id: Option<&str>) {
        self.edit_state(Self::rule_scope_key(subscription_id).to_owned(), |state| {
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
        self.subscription_states
            .entry(scope)
            .or_default()
            .dialer_overrides
            .get_or_insert_default()
            .insert(exit, front);
    }

    pub fn remove_dialer_override(&mut self, scope: &str, exit: &str) {
        self.edit_state(scope.to_owned(), |state| {
            if let Some(map) = &mut state.dialer_overrides {
                map.remove(exit);
                if map.is_empty() {
                    state.dialer_overrides = None;
                }
            }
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
        let target = self.display_endpoint();
        match self.kind {
            SystemProxyConflictKind::ActiveLocalProxy => format!(
                "macOS 系统代理当前指向 {target}（该端口有活跃程序监听），Meowoo 当前监听端口为 {}。确认后将把系统代理切换至 Meowoo。",
                self.our_port
            ),
            SystemProxyConflictKind::RemoteProxy => format!(
                "macOS 系统代理当前指向远程地址 {target}，Meowoo 当前监听端口为 {}。确认后将把系统代理切换至 Meowoo。",
                self.our_port
            ),
            SystemProxyConflictKind::PacAutoConfig => format!(
                "macOS 当前启用了{target}，Meowoo 当前监听端口为 {}。确认后将关闭 PAC 并把系统代理切换至 Meowoo。",
                self.our_port
            ),
        }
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
}
