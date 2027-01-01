//! Shared read-model (`AppState`), UI-to-backend commands (`UiCommand`), and backend events.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::api::{
    ConnectionEntry, ConnectionMetadata, ConnectionsSnapshot, CoreCapabilities, CoreConfigSnapshot,
    DelayHistoryEntry, DnsCacheStats, DnsQueryAnswer, DnsResultEntry, LogEntry,
    ProcessMemorySnapshot, ProxiesSnapshot, ProxyNode, RuleEntry, RuleExtra, RuleProviderEntry,
    RuleProvidersSnapshot, RulesSnapshot, StatisticsSnapshot, TrafficSample,
};
use crate::app_update_machine::AppUpdateStatus;
use crate::core_machine::{CoreSession, CoreStatus, UpgradeStage};
use crate::format::{classify_region, country_badge, is_fake_ip};
use crate::rule_overlay::is_fallback;
use crate::settings::{
    AppSettings, DnsConfigStrategy, HelperServiceState, SubscriptionKind, SubscriptionMeta,
    SystemProxyState, SystemProxyTakeoverPrompt, TunStatus,
};
use crate::stats::{
    ResolvedUsageView, SplitPeriodData, StatsRange, StatsRankDimension, StatsState,
    StatsUsageConfig, aggregate_nodes, build_split_period_from_accounting, resolve_node_multiplier,
    resolve_usage_view_with_totals, split_for_dimensions,
};
use crate::traffic_ledger::{TrafficAccountingSummary, TrafficRoute};
use crate::traffic_stats::{TrafficCategory, classify_chains};
use crate::types::{
    CompatibilityStatus, CoreVersion, DnsMode, LogLevel, OutboundMode, Page, Port, RegionFilter,
    ThemePreference, UpdateChannel,
};

pub const TRAFFIC_HISTORY_CAPACITY: usize = 300;
pub const POPOVER_SPARKLINE_HISTORY_CAPACITY: usize = 40;
pub const MAX_LOG_ENTRIES: usize = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToastLevel {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToastNotice {
    pub level: ToastLevel,
    pub title: String,
    /// User-facing concise explanation shown directly on the toast card.
    pub summary: Option<String>,
    /// Optional raw technical diagnostic text shown only after expanding "详情".
    pub detail: Option<String>,
}

impl ToastNotice {
    #[must_use]
    pub fn new(
        level: ToastLevel,
        title: impl Into<String>,
        summary: Option<String>,
        detail: Option<String>,
    ) -> Self {
        use crate::format::redact_urls_in_text;
        let redact = |text: Option<String>| {
            text.map(|s| redact_urls_in_text(&s))
                .filter(|s| !s.trim().is_empty())
        };
        Self {
            level,
            title: redact_urls_in_text(&title.into()),
            summary: redact(summary),
            detail: redact(detail),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitInfo {
    pub name: String,
    pub badge: String,
    pub subtitle: String,
    pub delay_ms: Option<u16>,
    pub route_hops: Vec<String>,
    pub exit_ip: Option<String>,
    pub location: Option<String>,
    pub stability: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleHitSummary {
    pub rule_text: String,
    pub policy: String,
    pub pct: u8,
    pub muted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostTrafficSummary {
    pub host: String,
    pub app: String,
    pub badge_char: String,
    pub total_bytes: u64,
}

/// Top destination host row aggregated for "Today" on the Overview page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodayHostItem {
    pub host: String,
    pub subtitle: String,
    pub badge: String,
    pub total_bytes: u64,
    pub route: TrafficRoute,
}

/// Top rule hit row ranked by "Today" connection count on the Overview page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodayRuleHitItem {
    pub rule_text: String,
    pub policy: String,
    pub connections: u64,
    pub pct: u8,
    pub route: TrafficRoute,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuickSwitchNode {
    pub name: String,
    pub subtitle: Option<String>,
    pub badge: String,
    pub delay_ms: Option<u16>,
    pub selected: bool,
    pub is_group: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreUpdateInfo {
    pub latest_version: String,
    pub channel: UpdateChannel,
    pub compatibility: CompatibilityStatus,
    pub is_newer: bool,
}

impl RulesSnapshot {
    #[must_use]
    pub fn edit_revision(&self, subscription: Option<&str>) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut state = DefaultHasher::new();
        subscription.hash(&mut state);
        for r in &self.rules {
            (&r.rule_type, &r.payload, &r.proxy, r.extra.disabled).hash(&mut state);
        }
        state.finish()
    }
}

/// Commands dispatched from the Rune UI thread to the Tokio backend actor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UiCommand {
    SetMode(OutboundMode),
    ToggleSystemProxy,
    ForceTakeoverSystemProxy,
    ToggleTun,
    InstallHelper,
    UninstallHelper,
    SelectProxy {
        subscription_id: Option<String>,
        group: String,
        node: String,
    },
    SetDialerProxy {
        subscription_id: String,
        exit: String,
        front: Option<String>,
    },
    TestChainDelay {
        subscription_id: Option<String>,
        exit: String,
    },
    TestGroupDelay {
        subscription_id: Option<String>,
        group: String,
    },
    CloseConnection(String),
    CloseAllConnections,
    CloseConnections(Vec<String>),
    RefreshExit,
    SetPrivacyMode(bool),
    SetDomainHistory(bool),
    DiagnoseSite {
        request: u64,
        domain: String,
    },
    ToggleRule {
        revision: u64,
        index: usize,
        disabled: bool,
    },
    ReorderRule {
        revision: u64,
        from: usize,
        to: usize,
    },
    AppendRule {
        request_id: u64,
        subscription_id: Option<String>,
        rule: String,
    },
    RefreshRuleProvider(String),
    RefreshAllRuleProviders,
    QueryDns(String),
    FlushDnsCache,
    FlushFakeIp,
    SetMixedPort(Port),
    SetAllowLan(bool),
    SetSystemProxyBypass(Vec<String>),
    SetDnsStrategy(DnsConfigStrategy),
    SetIpv6(bool),
    SetDnsMode(DnsMode),
    SetDnsUpstream(String),
    SetLogLevel(LogLevel),
    SetShowMenuBarRates(bool),
    SetLaunchAtLogin(bool),
    SetAutoCheckAppUpdate(bool),
    SetUpdateChannel(UpdateChannel),
    CheckAppUpdate,
    RestartToApplyAppUpdate,
    OpenAppReleasePage(String),
    CheckCoreUpdate,
    StartCoreUpgrade {
        version: String,
        channel: UpdateChannel,
    },
    ReloadConfig,
    PreviewSubscription {
        request_id: u64,
        source: String,
    },
    ConfirmSubscription {
        request_id: u64,
        name: String,
        activate: bool,
    },
    DiscardSubscriptionPreview(u64),
    AddRemoteSubscription {
        name: String,
        url: String,
    },
    AddLocalProfile {
        name: String,
        path: String,
    },
    AddProxyLinks {
        name: String,
        content: String,
    },
    SwitchSubscription(String),
    RefreshSubscription(String),
    LoadSubscriptionSource(String),
    EditSubscription {
        id: String,
        name: String,
        source: Option<String>,
    },
    DeleteSubscription(String),
    SaveUsagePreferences {
        request_id: u64,
        subscription_id: String,
        preferences: Option<crate::stats::UsagePreferences>,
    },
    CalibrateSubscriptionUsage {
        subscription_id: String,
        used_bytes: u64,
    },
    SyncSubscriptionUsage {
        request_id: u64,
        subscription_id: String,
    },
    RetryCore,
    OpenLogFolder,
    RevealConfigFile,
    SetTheme(ThemePreference),
    SetWindowMaterial(crate::WindowMaterial),
    SetManualExitCheck(bool),
    SetProxyGroupOrder {
        subscription_id: Option<String>,
        order: Vec<String>,
    },
    ToggleFavoriteNode {
        subscription_id: Option<String>,
        node: String,
    },
    WindowPage(Page),
    SetUiVisibility {
        main_visible: bool,
        popover_visible: bool,
    },
    Quit,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdateRestore {
    #[default]
    Idle,
    Restoring,
    Reconnecting,
    WaitingForPort,
}

impl UpdateRestore {
    #[must_use]
    pub fn is_active(self) -> bool {
        self != Self::Idle
    }
}

/// Coalesced backend updates pushed from the Tokio runtime to the Rune UI thread.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum BackendEvent {
    CoreStatus(CoreStatus),
    Capabilities {
        capabilities: CoreCapabilities,
        dns_stats: Option<DnsCacheStats>,
    },
    Traffic(TrafficSample),
    TrafficAccounting(Box<TrafficAccountingSummary>),
    ProcessMemory(ProcessMemorySnapshot),
    Statistics(StatisticsSnapshot),
    Proxies(ProxiesSnapshot),
    ProxyDialers(BTreeMap<String, String>),
    GroupDelayTesting {
        group: String,
        testing: bool,
    },
    Connections(ConnectionsSnapshot),
    Rules(RulesSnapshot),
    RuleProviders(RuleProvidersSnapshot),
    DnsResults(Vec<DnsResultEntry>),
    DnsQueryAnswer(DnsQueryAnswer),
    LogsBatch(Vec<LogEntry>),
    Config(CoreConfigSnapshot),
    Settings(Box<AppSettings>),
    ActivePort(Port),
    SystemProxy(SystemProxyState),
    SystemProxyTakeoverRequired(SystemProxyTakeoverPrompt),
    Tun(TunStatus),
    HelperService(HelperServiceState),
    SiteDiagnosis(crate::diagnosis::SiteDiagnosis),
    RuleSaved {
        request_id: u64,
        index: Option<usize>,
    },
    PrivacyMode {
        enabled: bool,
        persisted: bool,
    },
    RouteChanged {
        selection_complete: bool,
    },
    ExitChecking(u64),
    ExitIp {
        request: u64,
        checked_at: u64,
        country: Option<String>,
        ip: Option<String>,
        location: Option<String>,
    },
    CoreUpdateChecked(CoreUpdateInfo),
    /// A core update check started (`true`) or ended without a result (`false`, e.g. failure).
    CoreUpdateChecking(bool),
    /// Streaming byte progress of an in-flight core upgrade download.
    /// `total_bytes == 0` means the release path published no size (indeterminate bar).
    CoreUpgradeProgress {
        received_bytes: u64,
        total_bytes: u64,
    },
    /// Live upgrade stage, delivered straight to the UI while the upgrade flow is still running.
    /// (The `CoreEvent::UpgradeStageChanged` path is consumed by the actor loop only after the
    /// flow returns, so it cannot drive a live subtitle.)
    CoreUpgradeStage(UpgradeStage),
    AppUpdateStatus(AppUpdateStatus),
    UpdateRestore(UpdateRestore),
    RequestAppQuitForUpdate,
    Subscriptions(Vec<SubscriptionMeta>, Option<String>),
    UsagePreferencesSaved {
        request_id: u64,
        subscription_id: String,
        result: Result<(), String>,
    },
    SubscriptionUsageSyncFinished {
        request_id: u64,
        subscription_id: String,
    },
    SubscriptionPreview {
        request_id: u64,
        result: Result<crate::settings::SubscriptionPreview, String>,
    },
    SubscriptionImportResult {
        request_id: u64,
        result: Result<String, String>,
    },
    SubscriptionImportFinished {
        ok: bool,
        error: Option<String>,
    },
    SubscriptionSourceLoaded {
        id: String,
        source: Option<String>,
    },
    SubscriptionEditFinished {
        id: String,
        ok: bool,
        error: Option<String>,
    },
    ConfigPath(String),
    SystemHostsRuleCount(usize),
    Toast(ToastNotice),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct ReleasedUsage {
    scope: String,
    raw_bytes: u64,
    weighted_bytes: u64,
}

// Each declaration specifies how its fields enter the popover snapshot.
macro_rules! app_state {
    ($(
        $(#[$meta:meta])* $vis:vis $first:ident $(, $field:ident)*: $ty:ty => $projection:ident;
    )+) => {
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        #[serde(default)]
        pub struct AppState {
            $(
                $(#[$meta])* $vis $first: $ty,
                $($vis $field: $ty,)*
            )+
        }

        impl AppState {
            #[must_use]
            pub fn empty_popover() -> Self {
                Self {
                    $($first: app_state!(@empty $first), $($field: app_state!(@empty $field),)*)+
                }
            }

            #[must_use]
            pub fn popover_snapshot(&self) -> Self {
                Self {
                    $(
                        $first: app_state!(@project self.$first => $projection),
                        $($field: app_state!(@project self.$field => $projection),)*
                    )+
                }
            }
        }
    };
    (@empty core_compatibility) => { CompatibilityStatus::Supported };
    (@empty $field:ident) => { Default::default() };
    (@project $app:ident.$field:ident => empty) => { app_state!(@empty $field) };
    (@project $app:ident.$field:ident => keep) => { $app.$field.clone() };
    (@project $app:ident.$field:ident => sparkline) => { sparkline(&$app.$field) };
    (@project $app:ident.$field:ident => $method:ident) => { $app.$method() };
}

app_state! {
    pub page: Page => empty;
    pub mode: OutboundMode => keep;
    pub settings: AppSettings => keep;
    pub app_version: String => empty;
    pub app_update: AppUpdateStatus => keep;
    pub update_restore: UpdateRestore => keep;
    pub focus_app_update, app_update_confirmed: bool => empty;
    pub core_status: CoreStatus => keep;
    pub core_compatibility: CompatibilityStatus => empty;
    /// Latest streaming byte progress of an in-flight core upgrade download.
    pub core_upgrade_progress: Option<(u64, u64)> => empty;
    /// A core update check is in flight.
    pub core_update_checking: bool => empty;
    pub capabilities: CoreCapabilities => empty;
    pub dns_stats: Option<DnsCacheStats> => empty;
    pub active_port: Option<Port> => keep;
    pub system_proxy: SystemProxyState => keep;
    pub sysproxy_takeover: Option<SystemProxyTakeoverPrompt> => keep;
    pub tun_status: TunStatus => keep;
    pub helper_service: HelperServiceState => keep;
    pub config_path_display: String => empty;

    pub current_down_bps, current_up_bps, current_proxy_bps, current_direct_bps: u64 => keep;
    pub session_down_bytes, session_up_bytes: u64 => empty;
    pub down_history, up_history, proxy_history, direct_history: VecDeque<u64> => sparkline;
    pub traffic_accounting: TrafficAccountingSummary => keep;
    pub client_memory_bytes, core_memory_bytes: Option<u64> => empty;
    pub memory_peak_bytes: u64 => empty;
    pub uptime_secs: u64 => keep;

    pub proxies: ProxiesSnapshot => keep;
    pub proxy_dialers: BTreeMap<String, String> => empty;
    pub statistics: StatisticsSnapshot => empty;
    pub connections: ConnectionsSnapshot => empty;
    pub rules: RulesSnapshot => popover_rules;
    /// Number of leading `/etc/hosts` `DIRECT` prefix rules locked at the top of `rules`.
    pub system_hosts_rule_count: usize => empty;
    pub rule_providers: RuleProvidersSnapshot => empty;
    pub dns_results: Vec<DnsResultEntry> => empty;
    pub dns_answer: Option<DnsQueryAnswer> => empty;
    pub logs: VecDeque<LogEntry> => empty;
    pub exit_ip, exit_location, exit_country: Option<String> => keep;
    pub exit_checked_at: Option<u64> => keep;
    pub exit_pending, exit_failed: bool => keep;
    pub exit_request: Option<u64> => keep;
    pub route_revision: u64 => keep;
    pub core_update: Option<CoreUpdateInfo> => empty;

    pub testing_group: Option<String> => empty;
    pub toast: Option<ToastNotice> => empty;

    pub stats: StatsState => popover_stats;

    // Previous byte totals per connection id for delta speed calculation
    #[serde(serialize_with = "serialize_baseline")]
    prev_conn_bytes: ConnectionTotals => empty;
    // Lightweight per-node proxy totals retained only in `popover_snapshot()` so menubar
    // local estimation stays bit-for-bit identical to main views without cloning connections.
    popover_node_raw_bytes: Vec<NodeBytes> => popover_nodes;
    released_usage: Option<ReleasedUsage> => keep;
}

fn sparkline(history: &VecDeque<u64>) -> VecDeque<u64> {
    let skip = history
        .len()
        .saturating_sub(POPOVER_SPARKLINE_HISTORY_CAPACITY);
    history.iter().skip(skip).copied().collect()
}

type NodeBytes = (Arc<str>, u64);
type ConnectionTotals = HashMap<Arc<str>, (u64, u64)>;

fn serialize_baseline<S: serde::Serializer>(
    totals: &ConnectionTotals,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut rows: Vec<_> = totals.iter().collect();
    rows.sort_unstable_by_key(|(key, _)| *key);
    serializer.collect_map(rows)
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            app_version: env!("CARGO_PKG_VERSION").into(),
            config_path_display: "~/Library/Application Support/Meowoo/config.yaml".into(),
            down_history: VecDeque::from(vec![0; 60]),
            up_history: VecDeque::from(vec![0; 60]),
            proxy_history: VecDeque::from(vec![0; 60]),
            direct_history: VecDeque::from(vec![0; 60]),
            ..Self::empty_popover()
        }
    }
}

impl AppState {
    pub fn select_update_channel(&mut self, channel: UpdateChannel) {
        if self.settings.update_channel != channel {
            self.settings.update_channel = channel;
            self.core_update = None;
            self.core_update_checking = false;
        }
    }

    fn record_totals(&mut self, down: u64, up: u64) {
        if down != 0 {
            self.session_down_bytes = down
        }
        if up != 0 {
            self.session_up_bytes = up
        }
    }

    fn apply_route_config(&mut self, mode: OutboundMode, port: u16) {
        if self.mode != mode || (port != 0 && self.active_mixed_port().get() != port) {
            self.invalidate_route();
        }
        self.mode = mode;
        if let Ok(port) = Port::try_new(port) {
            self.active_port = Some(port);
            if let Some(prompt) = &mut self.sysproxy_takeover {
                prompt.our_port = port.get();
            }
        }
    }

    /// Applies a backend event to UI state on the UI thread.
    pub fn apply_event(&mut self, event: BackendEvent) {
        match event {
            BackendEvent::UpdateRestore(state) => self.update_restore = state,
            BackendEvent::CoreStatus(status) => {
                if !status.is_running() {
                    self.invalidate_route();
                }
                let previous = self.core_status.live_session();
                self.core_status = status;
                self.reconcile_core_session(previous);
            }
            BackendEvent::Capabilities {
                capabilities,
                dns_stats,
            } => {
                (self.capabilities, self.dns_stats) = (capabilities, dns_stats);
            }
            BackendEvent::Traffic(sample) => {
                self.record_totals(sample.down_total, sample.up_total);
                let (proxy, direct) =
                    self.split_live_throughput_bps(sample.down.saturating_add(sample.up));
                self.record_rates(sample.down, sample.up, proxy, direct);
            }
            BackendEvent::TrafficAccounting(summary) => self.traffic_accounting = *summary,
            BackendEvent::ProcessMemory(mem) => {
                self.client_memory_bytes = mem.client_bytes;
                self.core_memory_bytes = mem.core_bytes.filter(|_| self.core_is_serving());
                self.memory_peak_bytes = self.memory_peak_bytes.max(self.total_memory_bytes());
            }
            BackendEvent::Statistics(stats) => {
                self.session_down_bytes = self.session_down_bytes.max(stats.download_total);
                self.session_up_bytes = self.session_up_bytes.max(stats.upload_total);
                self.statistics = stats;
            }
            BackendEvent::ProxyDialers(dialers) => {
                if self.proxy_dialers != dialers {
                    self.invalidate_route();
                }
                self.proxy_dialers = dialers;
            }
            BackendEvent::Proxies(snap) => {
                if snap.changes_route(&self.proxies) {
                    self.invalidate_route();
                }
                self.proxies = snap;
            }
            BackendEvent::GroupDelayTesting { group, testing } => {
                if testing || self.testing_group.as_ref() == Some(&group) {
                    self.testing_group = testing.then_some(group);
                }
            }
            BackendEvent::Connections(mut snap) => {
                let mut next = ConnectionTotals::with_capacity(snap.connections.len());
                for row in &mut snap.connections {
                    let old = self.prev_conn_bytes.get_key_value(row.id.as_str());
                    if !snap.rates_sampled {
                        row.update_rates(old.map(|(_, totals)| *totals));
                    }
                    let id =
                        old.map_or_else(|| Arc::from(row.id.as_str()), |(id, _)| Arc::clone(id));
                    next.insert(id, (row.upload, row.download));
                }
                snap.rates_sampled = true;
                self.prev_conn_bytes = next;
                self.record_totals(snap.download_total, snap.upload_total);
                self.released_usage = None;
                self.popover_node_raw_bytes.clear();
                self.connections = snap;
            }
            BackendEvent::Rules(rules) => self.rules = rules,
            BackendEvent::RuleProviders(providers) => self.rule_providers = providers,
            BackendEvent::DnsResults(results) => self.dns_results = results,
            BackendEvent::DnsQueryAnswer(answer) => self.dns_answer = Some(answer),
            BackendEvent::LogsBatch(batch) => {
                if !batch.is_empty() {
                    self.logs
                        .truncate(MAX_LOG_ENTRIES.saturating_sub(batch.len()));
                    for entry in batch.into_iter().rev().take(MAX_LOG_ENTRIES).rev() {
                        self.logs.push_front(entry);
                    }
                }
            }
            BackendEvent::Config(cfg) => {
                self.apply_route_config(OutboundMode::parse_lenient(&cfg.mode), cfg.mixed_port);
                self.settings.allow_lan = cfg.allow_lan;
                self.settings.log_level = LogLevel::parse_lenient(&cfg.log_level);
            }
            BackendEvent::Settings(mut settings) => {
                if self.settings.active_subscription_id != settings.active_subscription_id {
                    self.invalidate_subscription_snapshots();
                } else if self.settings.manual_exit_check != settings.manual_exit_check
                    || self.settings.active_rule_overlay() != settings.active_rule_overlay()
                {
                    self.invalidate_route();
                }
                self.select_update_channel(settings.update_channel);
                settings.privacy_mode = self.settings.privacy_mode;
                self.settings = *settings;
            }
            BackendEvent::ActivePort(port) => self.apply_route_config(self.mode, port.get()),
            BackendEvent::SystemProxy(state) => {
                if state.other_app_endpoint().is_none() {
                    self.sysproxy_takeover = None;
                }
                self.system_proxy = state;
            }
            BackendEvent::SystemProxyTakeoverRequired(prompt) => {
                self.system_proxy = SystemProxyState::OtherApp {
                    endpoint: prompt.endpoint.clone(),
                };
                self.sysproxy_takeover = Some(prompt);
            }
            BackendEvent::Tun(status) => {
                self.helper_service = match status {
                    TunStatus::InstallingHelper => HelperServiceState::Installing,
                    TunStatus::Running => HelperServiceState::Installed,
                    TunStatus::HelperVersionMismatch {
                        installed,
                        expected,
                    } => HelperServiceState::VersionMismatch {
                        installed,
                        expected,
                    },
                    TunStatus::Off | TunStatus::BlockedByOther { .. } => self.helper_service,
                };
                self.tun_status = status;
            }
            BackendEvent::HelperService(state) => self.helper_service = state,
            BackendEvent::SiteDiagnosis(_) | BackendEvent::RuleSaved { .. } => {}
            BackendEvent::PrivacyMode { enabled, .. } => self.settings.privacy_mode = enabled,
            BackendEvent::RouteChanged { .. } => self.invalidate_route(),
            BackendEvent::ExitChecking(id) => self.reset_exit(Some(id)),
            BackendEvent::ExitIp {
                request,
                ip,
                location,
                country,
                checked_at,
            } => {
                if self.exit_request == Some(request) {
                    self.exit_request = None;
                    self.exit_pending = false;
                    self.exit_failed = ip.is_none();
                    self.exit_checked_at = Some(checked_at);
                    self.exit_ip = ip;
                    self.exit_location = location;
                    self.exit_country = country;
                }
            }
            BackendEvent::CoreUpdateChecked(info) => {
                if info.channel == self.settings.update_channel {
                    self.core_update = Some(info);
                    self.core_update_checking = false;
                }
            }
            BackendEvent::CoreUpdateChecking(on) => {
                if on {
                    self.core_update = None;
                }
                self.core_update_checking = on;
            }
            BackendEvent::CoreUpgradeProgress {
                received_bytes,
                total_bytes,
            } => {
                self.core_upgrade_progress = Some((received_bytes, total_bytes));
            }
            BackendEvent::CoreUpgradeStage(stage) => {
                let previous = self.core_status.live_session();
                if let CoreStatus::Upgrading { stage: current, .. } = &mut self.core_status
                    && stage > *current
                {
                    *current = stage;
                    self.reconcile_core_session(previous);
                }
            }
            BackendEvent::AppUpdateStatus(status) => {
                self.app_update_confirmed = false;
                self.app_update = status;
            }
            BackendEvent::RequestAppQuitForUpdate => {}
            BackendEvent::Subscriptions(subs, active_id) => {
                if self.settings.active_subscription_id != active_id {
                    self.invalidate_subscription_snapshots();
                }
                self.settings.subscriptions = subs;
                self.settings.active_subscription_id = active_id;
            }
            BackendEvent::SubscriptionImportFinished { .. }
            | BackendEvent::SubscriptionPreview { .. }
            | BackendEvent::UsagePreferencesSaved { .. }
            | BackendEvent::SubscriptionUsageSyncFinished { .. }
            | BackendEvent::SubscriptionImportResult { .. }
            | BackendEvent::SubscriptionSourceLoaded { .. }
            | BackendEvent::SubscriptionEditFinished { .. } => {}
            BackendEvent::ConfigPath(path) => self.config_path_display = path,
            BackendEvent::SystemHostsRuleCount(count) => self.system_hosts_rule_count = count,
            BackendEvent::Toast(toast) => self.toast = Some(toast),
        }
    }

    fn invalidate_subscription_snapshots(&mut self) {
        self.invalidate_route();
        self.dns_answer = None;
        self.dns_results.clear();
        self.clear_connection_snapshots();
        self.proxies = ProxiesSnapshot::default();
        self.testing_group = None;
        self.proxy_dialers.clear();
        self.rules = RulesSnapshot::default();
        self.rule_providers = RuleProvidersSnapshot::default();
    }

    fn invalidate_route(&mut self) {
        self.route_revision = self.route_revision.wrapping_add(1);
        self.invalidate_exit();
    }

    pub fn invalidate_exit(&mut self) {
        self.reset_exit(None);
    }

    fn reset_exit(&mut self, request: Option<u64>) {
        self.exit_request = request;
        self.exit_pending = request.is_some();
        self.exit_failed = false;
        self.exit_ip = None;
        self.exit_country = None;
        self.exit_location = None;
        self.exit_checked_at = None;
    }

    #[must_use]
    pub fn core_update_in_progress(&self) -> bool {
        matches!(
            self.core_status,
            CoreStatus::Upgrading { .. } | CoreStatus::RollingBack { .. }
        )
    }

    #[must_use]
    pub fn core_status_label(&self) -> &'static str {
        match self.update_restore {
            UpdateRestore::Reconnecting => "正在重连内核",
            UpdateRestore::WaitingForPort => "端口被占用",
            UpdateRestore::Restoring if !self.core_status.is_running() => "正在恢复代理",
            _ => self.core_status.status_label(),
        }
    }

    #[must_use]
    pub fn update_restore_message(&self) -> Option<String> {
        let port = self.active_mixed_port();
        match self.update_restore {
            UpdateRestore::Idle => None,
            UpdateRestore::Reconnecting => Some(format!("正在重连内核 · 端口 {port}")),
            UpdateRestore::WaitingForPort => Some(format!("端口 {port} 已被占用 · 释放后自动重试")),
            UpdateRestore::Restoring => Some(match self.core_status {
                CoreStatus::Backoff { wait_secs, .. } => {
                    format!("{wait_secs} 秒后重试 · 端口 {port}")
                }
                CoreStatus::Running { .. } => format!("正在恢复系统代理 · {port}"),
                _ => format!("正在恢复代理 · 端口 {port}"),
            }),
        }
    }

    #[must_use]
    pub fn active_mixed_port(&self) -> Port {
        self.active_port.unwrap_or(self.settings.mixed_port)
    }

    #[must_use]
    pub fn listening_port(&self) -> Option<Port> {
        self.active_port
            .filter(|_| self.core_is_serving() && !self.update_restore.is_active())
    }

    /// Partitions a live total throughput sample (`down + up` B/s) into `(proxy_bps, direct_bps)`
    /// while conserving `proxy_bps + direct_bps == total_bps`.
    #[must_use]
    pub fn split_live_throughput_bps(&self, total_bps: u64) -> (u64, u64) {
        if total_bps == 0 || self.mode == OutboundMode::Direct {
            return (0, total_bps);
        }

        let mut proxy = 0u64;
        let mut direct = 0u64;
        for c in &self.connections.connections {
            let speed = c.down_speed.saturating_add(c.up_speed);
            if speed == 0 {
                continue;
            }
            match classify_chains(&c.chains).0 {
                TrafficCategory::Proxy => proxy = proxy.saturating_add(speed),
                TrafficCategory::Direct => direct = direct.saturating_add(speed),
                TrafficCategory::Reject | TrafficCategory::Unattributed => {}
            }
        }
        if proxy == 0 && direct == 0 {
            if !self.proxies.proxies.values().any(ProxyNode::is_leaf_node) {
                return (0, total_bps);
            }
            let today = self.traffic_accounting.today;
            proxy = today.proxy_total();
            direct = today.direct_total();
        }
        let sum = proxy.saturating_add(direct);
        if sum == 0 {
            return (total_bps, 0);
        }
        let proxied = (u128::from(total_bps) * u128::from(proxy) / u128::from(sum)) as u64;
        (proxied, total_bps - proxied)
    }

    #[must_use]
    pub fn active_subscription(&self) -> Option<&SubscriptionMeta> {
        self.settings.active_subscription()
    }

    /// Returns the subscription currently targeted on the Subscription Usage tab.
    #[must_use]
    pub fn stats_target_subscription(&self) -> Option<&SubscriptionMeta> {
        self.stats
            .selected_subscription_id
            .as_deref()
            .and_then(|id| self.settings.subscription(id))
            .or_else(|| self.active_subscription())
            .or_else(|| self.settings.subscriptions.first())
    }

    /// Resolves the split-routing dataset for the active window, preferring explicit fixture data
    /// when loaded and otherwise deriving live analytics from [`TrafficAccountingSummary`] and
    /// active connections.
    #[must_use]
    pub fn resolved_split_period(&self) -> SplitPeriodData {
        self.resolved_split_period_for(self.stats.range)
    }

    /// Resolves the split-routing dataset for a specific [`StatsRange`].
    #[must_use]
    pub fn resolved_split_period_for(&self, range: StatsRange) -> SplitPeriodData {
        if let Some(fixture) = self.stats.split_by_range.get(&range) {
            return fixture.clone();
        }
        build_split_period_from_accounting(range, &self.traffic_accounting, &self.connections)
    }

    /// Current totals and counts, with only the requested live ranking. Fixtures supply history separately.
    #[must_use]
    pub fn split_for_display(
        &self,
        range: StatsRange,
        rank: Option<StatsRankDimension>,
    ) -> SplitPeriodData {
        split_for_dimensions(
            range,
            &self.traffic_accounting,
            &self.connections,
            rank.as_slice(),
        )
    }

    /// Overview needs traffic totals and domain leaders, including the demo snapshot if present.
    #[must_use]
    pub fn overview_split(&self) -> Cow<'_, SplitPeriodData> {
        use StatsRange::Today;
        match self.stats.split_by_range.get(&Today) {
            Some(data) => Cow::Borrowed(data),
            None => Cow::Owned(self.split_for_display(Today, Some(StatsRankDimension::Domain))),
        }
    }

    /// Resolves today's (`StatsRange::Today`) split-routing dataset for the Overview page.
    #[must_use]
    pub fn resolved_today_split(&self) -> SplitPeriodData {
        self.resolved_split_period_for(StatsRange::Today)
    }

    /// Unified subscription usage resolver shared across Overview, Menubar, Settings, and Stats.
    ///
    /// Evaluates authoritative provider headers first, falling back seamlessly to per-subscription
    /// local estimation (usage settings, fixture telemetry, persisted `TrafficAccountingSummary`,
    /// and live connection node breakdown).
    #[must_use]
    pub fn resolve_subscription_usage_view(
        &self,
        sub: Option<&SubscriptionMeta>,
    ) -> ResolvedUsageView {
        let sub_id = sub.map(|s| s.id.as_str());
        let scope_key = AppSettings::rule_scope_key(sub_id);
        let cfg = self.usage_config(scope_key);
        let tel = sub_id.and_then(|id| self.stats.usage_telemetry_by_sub.get(id));
        let ledger = &self.traffic_accounting;
        let proxies = &self.proxies.proxies;
        let accounting = (ledger.as_of_unix > 0
            || !ledger.daily_history.is_empty()
            || !ledger.subscription_usages.is_empty())
        .then_some(ledger);
        let mut nodes = (tel.is_none_or(|t| t.node_raw_bytes.is_empty())
            && sub_id == self.active_subscription().map(|s| s.id.as_str()))
        .then(|| self.node_bytes())
        .flatten();
        if let Some(rows) = &mut nodes
            && !proxies.is_empty()
            && ledger.subscription_daily_history.contains_key(scope_key)
        {
            rows.to_mut()
                .retain(|(name, _)| proxies.contains_key(name.as_ref()));
        }
        let totals = self
            .released_usage
            .as_ref()
            .filter(|usage| {
                usage.scope == scope_key && scope_key == self.settings.active_rule_scope_key()
            })
            .map(|usage| (usage.raw_bytes, usage.weighted_bytes));
        resolve_usage_view_with_totals(sub, cfg, tel, accounting, nodes.as_deref(), totals)
    }

    /// Resolves the subscription usage view model for the currently active subscription
    /// (used by Overview and Menubar).
    #[must_use]
    pub fn resolved_active_subscription_usage(&self) -> ResolvedUsageView {
        self.resolve_subscription_usage_view(self.active_subscription())
    }

    /// Resolves the subscription usage view model for the Stats page, integrating live backend
    /// [`TrafficAccountingSummary`] and real billing-cycle dates when present.
    #[must_use]
    pub fn resolved_stats_usage(&self) -> ResolvedUsageView {
        self.resolve_subscription_usage_view(self.stats_target_subscription())
    }

    pub fn clear_rates(&mut self) {
        self.current_down_bps = 0;
        self.current_up_bps = 0;
        self.current_proxy_bps = 0;
        self.current_direct_bps = 0;
    }

    fn record_rates(&mut self, down: u64, up: u64, proxy: u64, direct: u64) {
        let record = |history: &mut VecDeque<u64>, value| {
            if history.len() >= TRAFFIC_HISTORY_CAPACITY {
                history.pop_front();
            }
            history.push_back(value);
            value
        };
        self.current_down_bps = record(&mut self.down_history, down);
        self.current_up_bps = record(&mut self.up_history, up);
        self.current_proxy_bps = record(&mut self.proxy_history, proxy);
        self.current_direct_bps = record(&mut self.direct_history, direct);
    }

    fn reconcile_core_session(&mut self, previous: Option<CoreSession>) {
        let live = self.core_status.live_session();
        if live.is_none() {
            self.core_memory_bytes = None;
            self.uptime_secs = 0;
            self.clear_rates();
        }
        if live.is_none() || live != previous {
            self.session_down_bytes = 0;
            self.session_up_bytes = 0;
            self.clear_connection_snapshots();
        }
        if let Some(v) = self
            .core_status
            .running_version()
            .and_then(CoreVersion::parse_api_version)
        {
            self.core_compatibility = v.compatibility();
        }
        if matches!(self.core_status, CoreStatus::Upgrading { .. }) {
            if live.is_none() {
                self.core_update = None;
            }
            self.core_update_checking = false;
        } else {
            self.core_upgrade_progress = None;
        }
    }

    pub fn sync_uptime_at(&mut self, now_unix: u64) -> bool {
        let next = self
            .core_status
            .live_session()
            .filter(|session| session.started_at_unix > 0)
            .map_or(0, |session| {
                now_unix.saturating_sub(session.started_at_unix)
            });
        std::mem::replace(&mut self.uptime_secs, next) != next
    }

    pub fn reset_connection_baseline(&mut self) {
        self.prev_conn_bytes = ConnectionTotals::new();
    }

    fn clear_connection_snapshots(&mut self) {
        self.connections = ConnectionsSnapshot::default();
        self.reset_connection_baseline();
        self.popover_node_raw_bytes.clear();
        self.released_usage = None;
    }

    /// Drops foreground tables while preserving totals, routing state.
    pub fn release_transient_buffers(&mut self) {
        if let Some(nodes) = self.node_bytes() {
            let scope = self.settings.active_rule_scope_key();
            let cfg = self.usage_config(scope);
            let mut usage = ReleasedUsage {
                scope: scope.to_owned(),
                raw_bytes: 0,
                weighted_bytes: 0,
            };
            for (name, bytes) in nodes.iter() {
                let (multiplier, _) = resolve_node_multiplier(name, cfg);
                usage.raw_bytes = usage.raw_bytes.saturating_add(*bytes);
                usage.weighted_bytes = usage
                    .weighted_bytes
                    .saturating_add(multiplier.apply_bytes(*bytes));
            }
            if matches!(nodes, Cow::Borrowed(_)) {
                self.popover_node_raw_bytes = Vec::new();
            }
            self.released_usage = Some(usage);
        }
        self.connections.connections = Vec::new();
        self.reset_connection_baseline();
        self.logs = VecDeque::new();
        self.dns_results = Vec::new();
        self.dns_answer = None;
        self.rule_providers.providers.clear();
        self.statistics.proxies.clear();
    }

    fn popover_nodes(&self) -> Vec<NodeBytes> {
        self.node_bytes().unwrap_or_default().into_owned()
    }

    fn popover_rules(&self) -> RulesSnapshot {
        let rule = self.primary_rule().or_else(|| self.rules.rules.first());
        RulesSnapshot {
            rules: rule.cloned().into_iter().collect(),
        }
    }

    fn usage_config(&self, scope: &str) -> &StatsUsageConfig {
        static DEFAULTS: std::sync::LazyLock<StatsUsageConfig> =
            std::sync::LazyLock::new(StatsUsageConfig::default);
        self.settings.usage_estimate(scope).unwrap_or(&DEFAULTS)
    }

    fn node_bytes(&self) -> Option<Cow<'_, [NodeBytes]>> {
        if !self.connections.connections.is_empty() {
            Some(Cow::Owned(aggregate_nodes(&self.connections)))
        } else {
            (!self.popover_node_raw_bytes.is_empty())
                .then_some(Cow::Borrowed(&self.popover_node_raw_bytes))
        }
    }

    fn popover_stats(&self) -> StatsState {
        StatsState {
            usage_telemetry_by_sub: self.stats.usage_telemetry_by_sub.clone(),
            ..Default::default()
        }
    }

    #[must_use]
    pub fn core_is_serving(&self) -> bool {
        self.core_status.live_session().is_some()
    }

    #[must_use]
    pub fn is_taking_over_traffic(&self) -> bool {
        self.core_is_serving() && (self.system_proxy.is_ours() || self.tun_status.is_active())
    }

    /// Combined live memory usage in bytes (client + supervised core when running).
    #[must_use]
    pub fn total_memory_bytes(&self) -> u64 {
        self.client_memory_bytes
            .unwrap_or(0)
            .saturating_add(self.core_memory_bytes.unwrap_or(0))
    }

    /// Whether at least one of client or core memory has a live sample.
    #[must_use]
    pub fn has_memory_sample(&self) -> bool {
        self.client_memory_bytes.is_some() || self.core_memory_bytes.is_some()
    }

    #[must_use]
    pub fn core_version_display(&self) -> String {
        self.core_status
            .running_version()
            .map(|v| v.trim_start_matches('v').to_string())
            .unwrap_or_else(|| "—".into())
    }

    /// Derives the active exit node and full strategy-group hop chain.
    #[must_use]
    pub fn resolved_exit(&self) -> ExitInfo {
        let mut exit = ExitInfo {
            exit_ip: self.exit_ip.clone(),
            location: self.exit_location.clone(),
            ..ExitInfo::default()
        };
        let direct_badge = || self.exit_country.clone().unwrap_or_else(|| "--".into());
        let Some((start, rule)) = self.primary_target() else {
            if self.mode == OutboundMode::Direct {
                exit.name = "DIRECT".into();
                exit.badge = direct_badge();
                exit.subtitle = "直连模式 · 不经过代理节点".into();
                exit.route_hops = vec![exit.name.clone()];
            } else {
                exit.name = "—".into();
                exit.badge = "--".into();
                exit.subtitle = "暂无主策略".into();
            }
            return exit;
        };
        let mut hops = self.proxies.resolve_chain(start);
        exit.name = hops.last().cloned().unwrap_or_else(|| start.into());
        let leaf = self.proxies.proxies.get(&exit.name);
        exit.badge = if exit.name.eq_ignore_ascii_case("DIRECT") {
            direct_badge()
        } else {
            country_badge(&exit.name).into()
        };
        exit.subtitle = match (exit.name.as_str(), leaf) {
            ("DIRECT", _) => "直连 · 不经过代理节点".into(),
            ("REJECT" | "REJECT-DROP", _) => "拒绝连接".into(),
            (_, None) => "代理节点".into(),
            (_, Some(node)) if node.udp => format!("{} · UDP", node.proxy_type),
            (_, Some(node)) => node.proxy_type.clone(),
        };
        exit.delay_ms = leaf.and_then(ProxyNode::latest_delay_ms);
        exit.stability = leaf.and_then(ProxyNode::stability_display);
        let global = self.mode == OutboundMode::Global && start != "GLOBAL";
        if let Some(kind) = rule.or(global.then_some("GLOBAL")) {
            hops.reserve_exact(1);
            hops.insert(0, kind.to_ascii_uppercase());
        }
        exit.route_hops = hops;
        exit
    }

    fn primary_rule(&self) -> Option<&RuleEntry> {
        self.rules.rules.iter().find(|r| {
            !r.extra.disabled
                && r.payload.trim().is_empty()
                && is_fallback(&r.rule_type)
                && !r.proxy.trim().is_empty()
        })
    }

    fn primary_target(&self) -> Option<(&str, Option<&str>)> {
        if self.mode == OutboundMode::Direct {
            return None;
        }
        if self.mode == OutboundMode::Rule && !self.rules.rules.is_empty() {
            return self
                .primary_rule()
                .map(|r| (r.proxy.trim(), Some(r.rule_type.trim())));
        }
        if self.mode == OutboundMode::Global && self.proxies.proxies.contains_key("GLOBAL") {
            return Some(("GLOBAL", None));
        }
        for preferred in ["节点选择", "PROXY", "Proxy", "Select"] {
            if self.selectable_group(preferred).is_some() {
                return Some((preferred, None));
            }
        }
        self.ordered_groups()
            .into_iter()
            .find(|g| g.is_selectable())
            .map(|g| (g.name.as_str(), None))
    }

    #[must_use]
    pub fn primary_chain(&self) -> Vec<String> {
        self.primary_target()
            .map(|(start, _)| self.proxies.resolve_chain(start))
            .unwrap_or_default()
    }

    #[must_use]
    pub fn primary_group_name(&self) -> Option<String> {
        self.primary_name().map(str::to_owned)
    }

    fn primary_name(&self) -> Option<&str> {
        Some(&self.selectable_group(self.primary_target()?.0)?.name)
    }

    fn selectable_group(&self, name: &str) -> Option<&ProxyNode> {
        self.proxy_page_group(name).filter(|g| g.is_selectable())
    }

    /// Visible strategy groups in the user's manual order for the active subscription.
    #[must_use]
    pub fn ordered_groups(&self) -> Vec<&ProxyNode> {
        self.proxies
            .visible_groups_in(self.settings.proxy_group_order())
    }

    #[must_use]
    pub fn global_proxy_group(&self) -> Option<&ProxyNode> {
        self.proxies
            .proxies
            .get("GLOBAL")
            .filter(|g| self.mode == OutboundMode::Global && g.is_selectable())
    }

    #[must_use]
    pub fn proxy_page_group(&self, name: &str) -> Option<&ProxyNode> {
        if name == "GLOBAL" {
            return self.global_proxy_group();
        }
        self.proxies
            .proxies
            .get(name)
            .filter(|g| g.is_group() && !g.hidden.unwrap_or(false))
    }

    #[must_use]
    pub fn default_proxy_group(&self) -> Option<&ProxyNode> {
        self.primary_name()
            .and_then(|name| self.proxy_page_group(name))
            .or_else(|| self.ordered_groups().into_iter().next())
    }

    /// Returns the top 5 fastest/preferred options inside the primary selector group for the menubar flyout.
    #[must_use]
    pub fn quick_switch_nodes(&self) -> Vec<QuickSwitchNode> {
        let proxies = &self.proxies.proxies;
        let Some(group) = self.primary_name().and_then(|name| proxies.get(name)) else {
            return Vec::new();
        };
        let nodes = self
            .proxies
            .members(group)
            .filter(|(name, _)| !matches!(*name, "DIRECT" | "REJECT"))
            .map(|(name, node)| {
                let is_group = node.is_some_and(ProxyNode::is_group);
                let leaf = if is_group {
                    node.and_then(|n| proxies.get(n.now.as_ref()?))
                } else {
                    node
                };
                let delay = leaf.and_then(ProxyNode::latest_delay_ms);
                (name, node, is_group, delay)
            });
        let best = top_five(nodes, |&(_, _, group, delay)| {
            (!group, delay.unwrap_or(u16::MAX))
        });
        let mut result = Vec::with_capacity(best.len());
        for (name, node, is_group, delay_ms) in best {
            let (subtitle, badge) = if is_group {
                (node.and_then(|n| n.now.clone()), "AUTO")
            } else {
                (node.map(|n| n.proxy_type.clone()), country_badge(name))
            };
            result.push(QuickSwitchNode {
                name: name.into(),
                subtitle,
                badge: badge.into(),
                delay_ms,
                selected: group.now.as_deref() == Some(name),
                is_group,
            });
        }
        result
    }

    /// Top 5 rule hit percentages for the Overview card.
    #[must_use]
    pub fn top_rule_hits(&self) -> Vec<RuleHitSummary> {
        let mut total = 0u64;
        let hits = self.rules.rules.iter().filter(|r| {
            total = total.saturating_add(r.extra.hit_count);
            r.extra.hit_count > 0
        });
        top_five(hits, |r| Reverse(r.extra.hit_count))
            .map(|r| RuleHitSummary {
                rule_text: crate::api::rule_label(&r.rule_type, &r.payload),
                policy: r.proxy.clone(),
                pct: ((r.extra.hit_count as f64 / total as f64) * 100.0).round() as u8,
                muted: r.proxy.eq_ignore_ascii_case("DIRECT"),
            })
            .collect()
    }

    /// Top 5 destination hosts by cumulative bytes across active connections.
    #[must_use]
    pub fn top_hosts(&self) -> Vec<HostTrafficSummary> {
        let mut hosts = HashMap::new();
        for conn in &self.connections.connections {
            let (_, total) = hosts
                .entry(conn.metadata.display_host())
                .or_insert_with(|| (conn.metadata.display_process(), 0u64));
            *total = total
                .saturating_add(conn.download)
                .saturating_add(conn.upload);
        }
        top_five(hosts, |&(host, (_, bytes))| (Reverse(bytes), host))
            .map(|(host, (app, total_bytes))| HostTrafficSummary {
                host: host.into(),
                app: app.into(),
                total_bytes,
                badge_char: app
                    .chars()
                    .next()
                    .unwrap_or('?')
                    .to_ascii_uppercase()
                    .to_string(),
            })
            .collect()
    }

    /// Top 5 destination hosts aggregated for "Today" (`StatsRange::Today`) with Proxy/Direct/Reject route tags.
    #[must_use]
    pub fn today_top_hosts(&self) -> Vec<TodayHostItem> {
        let project = |item: crate::SplitRankItem| TodayHostItem {
            route: item.route(),
            host: item.name,
            subtitle: item.subtitle,
            badge: item.badge,
            total_bytes: item.bytes,
        };
        match self.overview_split() {
            Cow::Owned(data) => data.top_domains.into_iter().take(5).map(project).collect(),
            Cow::Borrowed(data) => data
                .top_domains
                .iter()
                .take(5)
                .cloned()
                .map(project)
                .collect(),
        }
    }

    /// Top 5 rule hits for "Today" ranked strictly by connection count (descending).
    #[must_use]
    pub fn today_top_rule_hits(&self) -> Vec<TodayRuleHitItem> {
        crate::stats::today_rule_hits(
            &self.connections,
            self.stats.split_by_range.get(&StatsRange::Today),
        )
    }

    /// Counts `(tcp, udp)` active connections.
    #[must_use]
    pub fn tcp_udp_counts(&self) -> (usize, usize) {
        let rows = &self.connections.connections;
        let udp = rows
            .iter()
            .filter(|c| c.metadata.network.eq_ignore_ascii_case("udp"))
            .count();
        (rows.len() - udp, udp)
    }

    #[must_use]
    pub fn group_region_counts(&self, group: &ProxyNode) -> Vec<(RegionFilter, usize)> {
        let Some(all) = group.all.as_deref() else {
            return Vec::new();
        };
        use crate::types::RegionCode;
        let mut by_region = [0usize; RegionCode::ALL.len()];
        for (name, node) in self.proxies.members(group) {
            if node.is_some_and(ProxyNode::is_leaf_node) {
                by_region[classify_region(name) as usize] += 1;
            }
        }
        let mut counts = Vec::with_capacity(RegionCode::ORDER.len() + 1);
        counts.push((RegionFilter::All, all.len()));
        for region in RegionCode::ORDER {
            let count = by_region[region as usize];
            if count > 0 {
                counts.push((RegionFilter::Region(region), count));
            }
        }
        counts
    }

    /// Builds rich deterministic sample state for headless visual verification (`--scene`).
    #[must_use]
    pub fn demo_fixture(theme: ThemePreference, dns_with_caps: bool) -> Self {
        let mut state = Self {
            core_status: CoreStatus::Running {
                version: "0.30.0".into(),
                pid: Some(4242),
                started_at_unix: 1_764_640_000,
                under_helper: false,
            },
            active_port: Some(Port::DEFAULT_MIXED),
            system_proxy: SystemProxyState::Ours { port: 7890 },
            uptime_secs: 3 * 3600 + 12 * 60 + 49,
            session_down_bytes: 3_446_711_255,
            session_up_bytes: 432_013_312,
            client_memory_bytes: Some(94_162_125),
            core_memory_bytes: Some(9_227_469),
            memory_peak_bytes: 117_440_512,
            exit_ip: Some("203.0.113.24".into()),
            exit_location: Some("日本 · 东京".into()),
            capabilities: CoreCapabilities {
                statistics: true,
                rules_disable: true,
                rules_reorder: true,
                rules_append: true,
                dns_results: true,
                dns_cache_stats: dns_with_caps,
                dns_fakeip_pool_stats: dns_with_caps,
            },
            dns_stats: dns_with_caps.then(|| DnsCacheStats {
                entries: 1_842,
                hit_rate_pct: 91.4,
                fakeip_used: 2_841,
                fakeip_capacity: 65_534,
                fakeip_cidr: "198.18.0.0/16".into(),
            }),
            ..Self::default()
        };

        // Deterministic 5-minute (300-sample) traffic wave so both 60s and 5m windows render real data.
        let mut seed: u64 = 7;
        let mut next_f = || {
            seed = (seed.wrapping_mul(16_807)) % 2_147_483_647;
            (seed - 1) as f64 / 2_147_483_646.0
        };
        let mut base = 9.0e6_f64;
        for _ in 0..TRAFFIC_HISTORY_CAPACITY {
            base = (base + (next_f() - 0.48) * 3.0e6).clamp(2.5e6, 16.5e6);
            let d = (base * (0.8 + next_f() * 0.4)) as u64;
            let u = (base * 0.08 * (0.6 + next_f() * 0.8)) as u64;
            let total = d.saturating_add(u);
            let proxy = (total as f64 * (0.66 + next_f() * 0.16)).round() as u64;
            state.record_rates(d, u, proxy, total.saturating_sub(proxy));
        }

        // Nodes and strategy groups
        let node_defs = [
            ("香港 01", "Shadowsocks", Some(62)),
            ("香港 02", "Trojan", Some(71)),
            ("香港 03", "Shadowsocks", Some(58)),
            ("香港 04", "AnyTLS", Some(184)),
            ("东京 01", "VLESS", Some(44)),
            ("东京 02", "Hysteria2", Some(41)),
            ("东京 03", "VLESS", Some(38)),
            ("大阪 01", "VMess", Some(96)),
            ("新加坡 01", "AnyTLS", Some(79)),
            ("新加坡 02", "Trojan", Some(88)),
            ("新加坡 03", "Shadowsocks", None),
            ("洛杉矶 01", "Hysteria2", Some(162)),
            ("圣何塞 02", "Snell", Some(148)),
            ("纽约 03", "VLESS", Some(231)),
            ("台北 01", "VMess", Some(67)),
            ("台北 02", "Trojan", Some(73)),
            ("伦敦 01", "WireGuard", Some(212)),
            ("法兰克福 01", "VLESS", Some(198)),
        ];
        let proxy = |name: &str, kind: &str| ProxyNode {
            name: name.into(),
            proxy_type: kind.into(),
            alive: true,
            ..Default::default()
        };
        let mut add_proxy = |proxy: ProxyNode| {
            state.proxies.proxies.insert(proxy.name.clone(), proxy);
        };
        let mut all_names = Vec::with_capacity(node_defs.len());
        for (name, kind, delay) in node_defs {
            all_names.push(name.into());
            let start = if delay.is_some() { 25 } else { 27 };
            let history = (start..=27)
                .map(|minute| DelayHistoryEntry {
                    time: format!("2026-12-02T12:{minute}:00Z"),
                    delay: delay.unwrap_or_default(),
                })
                .collect();
            add_proxy(ProxyNode {
                alive: delay.is_some(),
                history,
                udp: true,
                delay,
                ..proxy(name, kind)
            });
        }
        let names = |items: &[&str]| items.iter().copied().map(String::from).collect::<Vec<_>>();
        let mut group = |name: &str, kind: &str, now: &str, members| {
            add_proxy(ProxyNode {
                all: Some(members),
                now: Some(now.into()),
                ..proxy(name, kind)
            });
        };
        let mut selector = names(&["自动选择", "故障转移"]);
        selector.extend(all_names.iter().cloned());
        group("节点选择", "Selector", "自动选择", selector);
        group("自动选择", "URLTest", "东京 03", all_names.clone());
        group("故障转移", "Fallback", "香港 01", all_names.clone());
        group("OpenAI", "Selector", "洛杉矶 01", all_names.clone());
        group("流媒体", "Selector", "新加坡 01", all_names);
        for (name, now, other) in [
            ("国内直连", "DIRECT", "节点选择"),
            ("兜底", "节点选择", "DIRECT"),
        ] {
            group(name, "Selector", now, names(&[now, other]));
        }
        add_proxy(proxy("DIRECT", "Direct"));

        // Connections
        let geosite = |payload| ("GEOSITE", payload, "节点选择");
        let conn_defs = [
            (
                ("rr3---sn-a5mekn.googlevideo.com", "198.18.0.14", "Chrome"),
                geosite("youtube"),
                (1_417_339_207, 14_000_000, 6_200_000, 84_000),
            ),
            (
                ("chatgpt.com", "198.18.0.21", "Safari"),
                ("DOMAIN-SUFFIX", "openai.com", "OpenAI"),
                (171_547_033, 6_815_744, 2_715_811, 31_744),
            ),
            (
                ("audio-ak.spotifycdn.com", "198.18.0.35", "Spotify"),
                ("GEOSITE", "spotify", "流媒体"),
                (283_954_380, 4_100_000, 1_420_000, 18_400),
            ),
            (
                ("api.telegram.org", "198.18.0.17", "Telegram"),
                geosite("telegram"),
                (96_049_561, 11_200_000, 512_000, 42_000),
            ),
            (
                ("github.com", "198.18.0.23", "Code"),
                geosite("github"),
                (70_988_595, 9_300_000, 180_000, 21_000),
            ),
            (
                ("www.bilibili.com", "120.92.78.97", "Chrome"),
                ("GEOIP", "CN", "DIRECT"),
                (58_000_000, 2_100_000, 980_000, 12_000),
            ),
            (
                ("dns.google", "8.8.8.8", "Chrome"),
                ("DOMAIN", "dns.google", "节点选择"),
                (1_240_000, 840_000, 14_000, 9_200),
            ),
        ];
        state.connections.upload_total = state.session_up_bytes;
        state.connections.download_total = state.session_down_bytes;
        state.connections.memory = state.core_memory_bytes.unwrap_or(0);
        state.connections.connections.reserve_exact(conn_defs.len());
        for ((host, ip, process), (rule, payload, target), counters) in conn_defs {
            let (download, upload, down_speed, up_speed) = counters;
            let app = match process {
                "Chrome" => "Google Chrome",
                "Code" => "Visual Studio Code",
                _ => process,
            };
            let mut chains = state.proxies.resolve_chain(target);
            chains.reverse();
            state.connections.connections.push(ConnectionEntry {
                id: format!("c{}", state.connections.connections.len() + 1),
                metadata: ConnectionMetadata {
                    network: if host == "dns.google" { "UDP" } else { "TCP" }.into(),
                    conn_type: "Mixed".into(),
                    source_ip: "127.0.0.1".into(),
                    destination_ip: ip.into(),
                    source_port: 51037,
                    destination_port: 443,
                    host: host.into(),
                    dns_mode: if is_fake_ip(ip) { "fake-ip" } else { "normal" }.into(),
                    process: process.into(),
                    process_path: format!("/Applications/{app}.app"),
                    sniff_host: host.into(),
                    inbound_name: "Mixed".into(),
                    inbound_port: 7890,
                },
                upload,
                download,
                start: "2026-12-02T12:28:00Z".into(),
                chains,
                rule: rule.into(),
                rule_payload: payload.into(),
                down_speed,
                up_speed,
            });
        }

        // Rule providers & rules
        let provs = [
            ("geosite-cn", "Domain", 52_341, "2 小时前更新"),
            ("geoip-cn", "IPCIDR", 8_912, "2 小时前更新"),
            ("openai", "Classical", 86, "昨天更新"),
            ("streaming", "Domain", 1_204, "5 小时前更新"),
        ];
        for (name, behavior, count, updated) in provs {
            state.rule_providers.providers.insert(
                name.into(),
                RuleProviderEntry {
                    name: name.into(),
                    provider_type: "Rule".into(),
                    behavior: behavior.into(),
                    format: "MrsRule".into(),
                    rule_count: count,
                    updated_at: updated.into(),
                    vehicle_type: "HTTP".into(),
                },
            );
        }
        let now = Some(0);
        let rules = [
            ("DOMAIN", "dns.google", "节点选择", 2_310, now),
            ("DOMAIN-SUFFIX", "openai.com", "OpenAI", 18_422, now),
            ("DOMAIN-SUFFIX", "anthropic.com", "OpenAI", 3_120, Some(2)),
            ("DOMAIN-KEYWORD", "ads", "REJECT", 9_841, now),
            ("RULE-SET", "openai", "OpenAI", 4_211, now),
            ("RULE-SET", "streaming", "流媒体", 14_630, now),
            ("GEOSITE", "geolocation-!cn", "节点选择", 46_200, now),
            ("PROCESS-NAME", "Steam", "国内直连", 612, None),
            ("DOMAIN-SUFFIX", "apple.com", "DIRECT", 6_233, now),
            ("IP-CIDR", "192.168.0.0/16", "DIRECT", 3_402, Some(5)),
            ("GEOIP", "CN", "DIRECT", 35_110, now),
            ("MATCH", "", "兜底", 7_420, now),
        ];
        state.rules.rules.reserve_exact(rules.len());
        for (kind, payload, proxy, hit_count, hit_at) in rules {
            let provider = state.rule_providers.providers.get(payload);
            state.rules.rules.push(RuleEntry {
                index: state.rules.rules.len(),
                rule_type: kind.into(),
                payload: payload.into(),
                proxy: proxy.into(),
                size: provider.map_or(0, |p| p.rule_count as i64),
                extra: RuleExtra {
                    disabled: hit_at.is_none(),
                    hit_count,
                    hit_at: match hit_at {
                        Some(0) => "刚刚".into(),
                        Some(minutes) => format!("{minutes} 分钟前"),
                        None => "已停用".into(),
                    },
                    ..Default::default()
                },
            });
        }

        // DNS answer & records
        let fake = "Fake-IP 池";
        let local = crate::settings::DEFAULT_DNS_UPSTREAM;
        let record = |name: &str, ips: &[&str], server: &str, ttl| DnsResultEntry {
            name: name.into(),
            ips: names(ips),
            from_server: Some(server.into()),
            ttl,
        };
        let fake_record = |name, ip: &str, ttl| record(name, &[ip], fake, ttl);
        state.dns_results = vec![
            fake_record("chatgpt.com", "198.18.0.42", 598),
            record(
                "www.bilibili.com",
                &["120.92.78.97", "120.92.78.98"],
                local,
                212,
            ),
            fake_record("api.telegram.org", "198.18.0.17", 431),
            fake_record("github.com", "198.18.0.23", 377),
            record("api.weixin.qq.com", &["101.91.42.232"], local, 88),
            fake_record("nflxvideo.net", "198.18.0.51", 512),
            record(
                "amp-api.music.apple.com",
                &["17.253.144.10", "17.253.144.12"],
                "https://1.1.1.1/dns-query",
                1630,
            ),
        ];

        state.dns_answer = state.dns_results.first().map(|record| DnsQueryAnswer {
            name: record.name.clone(),
            answer: record.ips.first().cloned(),
            is_fake_ip: record.from_server.as_deref() == Some(fake),
            source: "缓存".into(),
            elapsed_ms: 0.2,
            ttl: Some(record.ttl),
        });

        use LogLevel::{Error, Info, Warning};
        let abroad = |host| format!("{host}:443 匹配 GEOSITE,geolocation-!cn → 节点选择 › 东京 03");
        let local = |host| format!("{host}:443 匹配 GEOIP,CN → DIRECT");
        let selection = "自动选择 保持 东京 03 (38 ms)，候选 东京 02 41 ms";
        let timeout = "新加坡 03 连接超时 (5s)，已标记不可用";
        let change = "PUT /proxies/节点选择 → 自动选择";
        let handshake = "香港 02 TLS 握手失败: certificate has expired";
        let logs = [
            ("53.032", Info, "tunnel", abroad("discord.com")),
            ("51.653", Info, "group::urltest", selection.into()),
            ("51.472", Info, "tunnel", abroad("www.google.com")),
            ("50.320", Info, "tunnel", local("api.weixin.qq.com")),
            ("49.716", Warning, "proxy::ss", timeout.into()),
            ("47.659", Info, "api", change.into()),
            ("47.384", Error, "proxy::trojan", handshake.into()),
            ("45.028", Info, "tunnel", abroad("www.google.com")),
            ("44.030", Info, "tunnel", local("www.bilibili.com")),
            ("43.726", Info, "tunnel", abroad("registry.npmjs.org")),
        ];
        state.logs = logs
            .into_iter()
            .enumerate()
            .map(|(index, (time, level, module, message))| LogEntry {
                id: index as u64 + 1,
                timestamp: format!("12:27:{time}"),
                level,
                module: module.into(),
                message,
            })
            .collect();

        // Subscriptions
        let settings = &mut state.settings;
        settings.theme = theme;
        settings.active_subscription_id = Some("nebula".into());
        settings.subscriptions = vec![
            SubscriptionMeta {
                id: "nebula".into(),
                name: "Nebula Cloud".into(),
                kind: SubscriptionKind::Remote,
                source_label: "https://sub.nebula.example".into(),
                node_count: node_defs.len(),
                used_bytes: Some(73_229_192_397),
                total_bytes: Some(214_748_364_800),
                expire_date: Some("2027-03-18".into()),
                updated_label: Some("12 分钟前更新".into()),
                ..Default::default()
            },
            SubscriptionMeta {
                id: "backup-local".into(),
                name: "Backup · 自建".into(),
                kind: SubscriptionKind::LocalFile,
                source_label: "backup.yaml".into(),
                has_local_source: true,
                node_count: 4,
                updated_label: Some("已关联源文件".into()),
                ..Default::default()
            },
        ];

        // Stats fixture (split-routing 4 windows + usage telemetry + local estimate config for backup-local)
        state.stats = StatsState::demo_fixture();
        settings
            .usage_estimate_mut(Some("backup-local"))
            .quota_bytes = Some(200 << 30);

        state
    }
}

// Insert after equal keys so ties preserve the input order.
pub(crate) fn top_five<T, K: Ord>(
    rows: impl IntoIterator<Item = T>,
    key: impl Fn(&T) -> K,
) -> std::vec::IntoIter<T> {
    let mut best = Vec::with_capacity(5);
    for row in rows {
        let rank = key(&row);
        if best.len() < 5 || key(&best[4]) > rank {
            best.truncate(4);
            let index = best.partition_point(|other| key(other) <= rank);
            best.insert(index, row);
        }
    }
    best.into_iter()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{PAC_AUTO_CONFIG_ENDPOINT, SystemProxyConflictKind};

    fn running_status(pid: Option<u32>) -> CoreStatus {
        CoreStatus::Running {
            version: "0.30.0".into(),
            pid,
            started_at_unix: 1_764_640_000,
            under_helper: false,
        }
    }

    #[test]
    fn demo_connections_logs_and_dns_retain_original_record_order() {
        let state = AppState::demo_fixture(ThemePreference::System, true);
        let tokyo = &["东京 03", "自动选择", "节点选择"][..];
        let expected = [
            ("rr3---sn-a5mekn.googlevideo.com", "Google Chrome", tokyo),
            ("chatgpt.com", "Safari", &["洛杉矶 01", "OpenAI"]),
            (
                "audio-ak.spotifycdn.com",
                "Spotify",
                &["新加坡 01", "流媒体"],
            ),
            ("api.telegram.org", "Telegram", tokyo),
            ("github.com", "Visual Studio Code", tokyo),
            ("www.bilibili.com", "Google Chrome", &["DIRECT"]),
            ("dns.google", "Google Chrome", tokyo),
        ];
        let connections = &state.connections.connections;
        assert_eq!(connections.len(), expected.len());
        for (i, (host, app, chain)) in expected.into_iter().enumerate() {
            let row = &connections[i];
            assert_eq!(row.id, format!("c{}", i + 1));
            assert_eq!(row.metadata.host, host);
            assert_eq!(
                row.metadata.process_path,
                format!("/Applications/{app}.app")
            );
            assert_eq!(row.chains, chain);
        }
        assert_eq!(connections[1].metadata.destination_ip, "198.18.0.21");
        let answer = state.dns_answer.as_ref().unwrap();
        assert_eq!(answer.name, "chatgpt.com");
        assert_eq!(answer.answer.as_deref(), Some("198.18.0.42"));
        assert_eq!(answer.ttl, Some(598));
        assert!(answer.is_fake_ip);
        let times = [
            "53.032", "51.653", "51.472", "50.320", "49.716", "47.659", "47.384", "45.028",
            "44.030", "43.726",
        ];
        assert_eq!(state.logs.len(), times.len());
        for (i, time) in times.into_iter().enumerate() {
            assert_eq!(state.logs[i].id, i as u64 + 1);
            assert_eq!(state.logs[i].timestamp, format!("12:27:{time}"));
        }
        let rules = &state.rules.rules;
        assert_eq!(rules[2].extra.hit_at, "2 分钟前");
        assert_eq!(rules[9].extra.hit_at, "5 分钟前");
        assert_eq!(rules[7].extra.hit_at, "已停用");
        assert!(rules[7].extra.disabled);
        assert_eq!(state.active_subscription().unwrap().node_count, 18);
    }

    #[test]
    fn log_batches_keep_the_newest_entries_without_growing_a_full_queue() {
        let mut state = AppState::default();
        let limit = MAX_LOG_ENTRIES as u64;
        let batch = |range: std::ops::Range<u64>| {
            BackendEvent::LogsBatch(
                range
                    .map(|id| LogEntry {
                        id,
                        ..Default::default()
                    })
                    .collect(),
            )
        };
        state.apply_event(batch(0..limit + 5));
        state.logs.shrink_to_fit();
        let capacity = state.logs.capacity();
        state.apply_event(batch(limit + 5..limit + 8));
        state.apply_event(batch(0..0));
        assert_eq!(state.logs.capacity(), capacity);
        assert!(state.logs.iter().map(|row| row.id).eq((8..limit + 8).rev()));
    }

    #[test]
    fn mixed_port_and_mode_invalidate_once_even_with_invalid_config() {
        let mut state = AppState::default();
        for (mode, mixed_port, revision) in [
            ("rule", 0, 0),
            ("rule", 443, 1),
            ("global", 17890, 2),
            ("global", 0, 2),
            ("global", 17890, 2),
        ] {
            state.apply_event(BackendEvent::Config(CoreConfigSnapshot {
                mode: mode.into(),
                mixed_port,
                ..Default::default()
            }));
            assert_eq!(state.route_revision, revision);
            assert_eq!(
                state.active_port,
                (revision >= 2).then_some(Port::DEV_MIXED)
            );
        }
        state.apply_event(BackendEvent::ActivePort(Port::DEV_MIXED));
        assert_eq!(state.route_revision, 2);
        state.apply_event(BackendEvent::ActivePort(Port::DEFAULT_MIXED));
        assert_eq!(state.route_revision, 3);
    }

    #[test]
    fn idle_split_preserves_leaf_requirement_rounding_and_saturated_totals() {
        let mut state = AppState::default();
        state.traffic_accounting.today.proxy_down = 2;
        state.traffic_accounting.today.direct_down = 1;
        assert_eq!(state.split_live_throughput_bps(11), (0, 11));
        state
            .proxies
            .proxies
            .insert("leaf".into(), ProxyNode::default());
        assert_eq!(state.split_live_throughput_bps(11), (7, 4));
        state.traffic_accounting.today.proxy_up = u64::MAX;
        assert_eq!(state.split_live_throughput_bps(u64::MAX), (u64::MAX, 0));
        state.traffic_accounting.today = Default::default();
        assert_eq!(state.split_live_throughput_bps(11), (11, 0));
    }

    #[test]
    fn popover_preserves_all_four_wrapped_history_tails_and_resets_unprojected_fields() {
        let mut state = AppState::default();
        for i in 0..420 {
            state.record_rates(i, i + 1, i + 2, i + 3);
        }
        state.core_compatibility = CompatibilityStatus::BelowMinimum;
        state.session_up_bytes = 45;
        state.client_memory_bytes = Some(55);
        state.exit_pending = true;
        state.exit_request = Some(6);
        let snapshot = state.popover_snapshot();
        assert_eq!(snapshot.core_compatibility, CompatibilityStatus::Supported);
        assert_eq!(
            (snapshot.session_up_bytes, snapshot.client_memory_bytes),
            (0, None)
        );
        assert_eq!(
            (snapshot.exit_pending, snapshot.exit_request),
            (true, Some(6))
        );
        for (i, history) in [
            &snapshot.down_history,
            &snapshot.up_history,
            &snapshot.proxy_history,
            &snapshot.direct_history,
        ]
        .into_iter()
        .enumerate()
        {
            assert!(history.iter().copied().eq((380..420).map(|v| v + i as u64)));
        }
        assert_eq!(snapshot.popover_snapshot(), snapshot);
    }

    #[test]
    fn dual_memory_tracks_combined_total_and_monotonic_peak_across_core_lifecycle() {
        let mut state = AppState::default();
        assert!(!state.has_memory_sample());
        assert_eq!(state.total_memory_bytes(), 0);
        assert_eq!(state.memory_peak_bytes, 0);

        // Before core runs: client memory updates live, core memory stays None even if payload is Some.
        state.apply_event(BackendEvent::ProcessMemory(ProcessMemorySnapshot {
            client_bytes: Some(80_000_000),
            core_bytes: Some(12_000_000),
        }));
        assert!(state.has_memory_sample());
        assert_eq!(state.client_memory_bytes, Some(80_000_000));
        assert_eq!(state.core_memory_bytes, None);
        assert_eq!(state.total_memory_bytes(), 80_000_000);
        assert_eq!(state.memory_peak_bytes, 80_000_000);
        assert!(state.memory_peak_bytes >= state.total_memory_bytes());

        state.apply_event(BackendEvent::CoreStatus(running_status(Some(4242))));
        state.apply_event(BackendEvent::ProcessMemory(ProcessMemorySnapshot {
            client_bytes: Some(90_000_000),
            core_bytes: Some(10_000_000),
        }));
        assert_eq!(state.client_memory_bytes, Some(90_000_000));
        assert_eq!(state.core_memory_bytes, Some(10_000_000));
        assert_eq!(state.total_memory_bytes(), 100_000_000);
        assert_eq!(state.memory_peak_bytes, 100_000_000);

        // Subsequent drop preserves peak >= current.
        state.apply_event(BackendEvent::ProcessMemory(ProcessMemorySnapshot {
            client_bytes: Some(85_000_000),
            core_bytes: Some(8_000_000),
        }));
        assert_eq!(state.total_memory_bytes(), 93_000_000);
        assert_eq!(state.memory_peak_bytes, 100_000_000);
        assert!(state.memory_peak_bytes >= state.total_memory_bytes());

        // Core crashes into Backoff: core memory clears immediately, client memory stays live, peak holds.
        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Backoff {
            attempt: 1,
            wait_secs: 1,
            reason: "exit".into(),
        }));
        assert_eq!(state.core_memory_bytes, None);
        assert_eq!(state.client_memory_bytes, Some(85_000_000));
        assert_eq!(state.total_memory_bytes(), 85_000_000);
        assert_eq!(state.memory_peak_bytes, 100_000_000);

        state.apply_event(BackendEvent::ProcessMemory(ProcessMemorySnapshot {
            client_bytes: Some(110_000_000),
            core_bytes: None,
        }));
        assert_eq!(state.total_memory_bytes(), 110_000_000);
        assert_eq!(state.memory_peak_bytes, 110_000_000);
        assert!(state.memory_peak_bytes >= state.total_memory_bytes());
    }

    #[test]
    fn connection_rates_use_last_duplicate_previous_poll_and_forget_removed_rows() {
        let mut app = AppState::default();
        let event = |rows: &[(&str, u64, u64)], rates_sampled| {
            BackendEvent::Connections(ConnectionsSnapshot {
                connections: rows
                    .iter()
                    .map(|&(id, upload, download)| ConnectionEntry {
                        id: id.into(),
                        upload,
                        download,
                        up_speed: 91,
                        down_speed: 92,
                        ..Default::default()
                    })
                    .collect(),
                rates_sampled,
                ..Default::default()
            })
        };
        app.apply_event(event(
            &[("a", 1, 2), ("b", 3, 4), ("a", 5, 6), ("", 4, 3)],
            false,
        ));
        let id = Arc::clone(app.prev_conn_bytes.get_key_value("a").unwrap().0);
        app.apply_event(event(&[("a", 6, 10), ("a", 12, 4), ("", 8, 0)], false));
        let rates = |app: &AppState| {
            app.connections
                .connections
                .iter()
                .map(|c| (c.up_speed, c.down_speed))
                .collect::<Vec<_>>()
        };
        assert_eq!(rates(&app), [(1, 4), (7, 0), (4, 0)]);
        assert!(Arc::ptr_eq(
            &id,
            app.prev_conn_bytes.get_key_value("a").unwrap().0
        ));
        assert!(!app.prev_conn_bytes.contains_key("b"));
        app.apply_event(event(&[("a", 12, 8)], true));
        assert_eq!(rates(&app), [(91, 92)]);
        app.apply_event(event(&[("a", 20, 12), ("b", 9, 8)], false));
        assert_eq!(rates(&app), [(8, 4), (0, 0)]);
        app.reset_connection_baseline();
        assert_eq!(app.prev_conn_bytes.capacity(), 0);
        app.apply_event(event(&[("a", 30, 22)], false));
        assert_eq!(rates(&app), [(0, 0)]);
    }

    #[test]
    fn connections_snapshot_memory_does_not_clobber_dual_phys_footprint() {
        let mut state = AppState::default();
        state.apply_event(BackendEvent::CoreStatus(running_status(Some(4242))));
        state.apply_event(BackendEvent::ProcessMemory(ProcessMemorySnapshot {
            client_bytes: Some(94_162_125),
            core_bytes: Some(9_227_469),
        }));

        state.apply_event(BackendEvent::Connections(ConnectionsSnapshot {
            rates_sampled: false,
            upload_total: 100,
            download_total: 200,
            memory: 250_000_000,
            connections: Vec::new(),
        }));

        assert_eq!(state.client_memory_bytes, Some(94_162_125));
        assert_eq!(state.core_memory_bytes, Some(9_227_469));
        assert_eq!(state.memory_peak_bytes, 94_162_125 + 9_227_469);
    }

    #[test]
    fn global_proxy_group_is_pinned_outside_saved_order_and_tracks_mode() {
        let mut state = AppState::demo_fixture(ThemePreference::Dark, false);
        let mut snapshot = state.proxies.clone();
        let global = ProxyNode {
            name: "GLOBAL".into(),
            proxy_type: "Selector".into(),
            all: Some(vec!["自动选择".into(), "DIRECT".into(), "香港 02".into()]),
            now: Some("自动选择".into()),
            ..Default::default()
        };
        snapshot.proxies.insert("GLOBAL".into(), global);
        state.apply_event(BackendEvent::Proxies(snapshot));
        assert!(state.global_proxy_group().is_none());
        state.apply_event(BackendEvent::Config(CoreConfigSnapshot {
            mode: "global".into(),
            ..Default::default()
        }));
        assert_eq!(state.default_proxy_group().unwrap().name, "GLOBAL");
        assert!(state.ordered_groups().iter().all(|g| g.name != "GLOBAL"));
        assert_eq!(
            state.group_region_counts(state.default_proxy_group().unwrap()),
            [
                (RegionFilter::All, 3),
                (RegionFilter::Region(crate::RegionCode::Hk), 1),
            ]
        );
        state.mode = OutboundMode::Rule;
        assert_eq!(state.default_proxy_group().unwrap().name, "兜底");
        assert!(state.proxy_page_group("GLOBAL").is_none());
        assert!(state.proxy_page_group("香港 02").is_none());
    }

    #[test]
    fn demo_fixture_provides_deterministic_dual_memory_with_valid_peak() {
        let state = AppState::demo_fixture(ThemePreference::Dark, false);
        assert!(state.client_memory_bytes.is_some_and(|b| b > 0));
        assert!(state.core_memory_bytes.is_some_and(|b| b > 0));
        assert!(state.memory_peak_bytes >= state.total_memory_bytes());
        assert_eq!(
            crate::format::format_bytes(state.total_memory_bytes()),
            "98.6 MB"
        );
        assert_eq!(
            crate::format::format_bytes(state.client_memory_bytes.unwrap_or(0)),
            "89.8 MB"
        );
        assert_eq!(
            crate::format::format_bytes(state.core_memory_bytes.unwrap_or(0)),
            "8.8 MB"
        );
        assert_eq!(
            crate::format::format_bytes(state.memory_peak_bytes),
            "112 MB"
        );
    }

    #[test]
    fn sysproxy_events_track_active_port_and_takeover_prompt_lifecycle() {
        let mut state = AppState::default();
        assert_eq!(state.active_mixed_port(), Port::DEFAULT_MIXED);

        let runtime_port = Port::try_new(17890).expect("valid port");
        state.apply_event(BackendEvent::ActivePort(runtime_port));
        assert_eq!(state.active_mixed_port(), runtime_port);
        assert_eq!(
            state.settings.mixed_port,
            Port::DEFAULT_MIXED,
            "active port must not mutate saved settings.mixed_port"
        );

        state.apply_event(BackendEvent::Config(CoreConfigSnapshot {
            mixed_port: 17890,
            allow_lan: false,
            mode: "rule".into(),
            log_level: "info".into(),
            ..CoreConfigSnapshot::default()
        }));
        assert_eq!(state.active_mixed_port(), runtime_port);
        assert_eq!(
            state.settings.mixed_port,
            Port::DEFAULT_MIXED,
            "BackendEvent::Config must not overwrite saved settings.mixed_port with runtime port"
        );

        let prompt = SystemProxyTakeoverPrompt {
            endpoint: "127.0.0.1:7890".into(),
            our_port: 17890,
            kind: SystemProxyConflictKind::ActiveLocalProxy,
        };
        state.apply_event(BackendEvent::SystemProxyTakeoverRequired(prompt.clone()));
        assert_eq!(
            state.system_proxy,
            SystemProxyState::OtherApp {
                endpoint: "127.0.0.1:7890".into()
            }
        );
        assert_eq!(state.sysproxy_takeover, Some(prompt));

        // Periodic polling returning OtherApp must NOT dismiss an open confirmation prompt.
        state.apply_event(BackendEvent::SystemProxy(SystemProxyState::OtherApp {
            endpoint: PAC_AUTO_CONFIG_ENDPOINT.into(),
        }));
        assert!(state.sysproxy_takeover.is_some());

        // Switching to Ours or Off clears any pending takeover prompt.
        state.apply_event(BackendEvent::SystemProxy(SystemProxyState::Ours {
            port: 17890,
        }));
        assert!(state.sysproxy_takeover.is_none());
    }

    #[test]
    fn primary_rule_follows_the_first_enabled_unconditional_target_in_snapshot_order() {
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        assert_eq!(
            app.resolved_exit().route_hops,
            ["MATCH", "兜底", "节点选择", "自动选择", "东京 03"]
        );
        let rule = |kind: &str, proxy: &str| RuleEntry {
            rule_type: kind.into(),
            proxy: proxy.into(),
            ..Default::default()
        };
        app.rules.rules = vec![
            rule("Match", "节点选择"),
            RuleEntry {
                payload: "condition".into(),
                ..rule("FINAL", "DIRECT")
            },
            rule(" Final ", " OpenAI "),
            rule("MATCH", "流媒体"),
        ];
        app.rules.rules[0].extra.disabled = true;
        assert_eq!(app.primary_group_name().as_deref(), Some("OpenAI"));
        assert_eq!(
            app.resolved_exit().route_hops,
            ["FINAL", "OpenAI", "洛杉矶 01"]
        );
        app.rules.rules[2].extra.disabled = true;
        assert_eq!(app.primary_group_name().as_deref(), Some("流媒体"));
        app.rules.rules[3].extra.disabled = true;
        assert_eq!(app.primary_group_name(), None);
        assert!(app.popover_snapshot().primary_chain().is_empty());
        app.rules.rules.clear();
        assert_eq!(app.primary_group_name().as_deref(), Some("节点选择"));
        assert_eq!(
            app.resolved_exit().route_hops,
            ["节点选择", "自动选择", "东京 03"]
        );
    }

    #[test]
    fn primary_rule_fixed_targets_and_unselectable_groups_never_switch_unrelated_nodes() {
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        app.proxies.proxies.get_mut("OpenAI").unwrap().hidden = Some(true);
        app.proxies.proxies.get_mut("流媒体").unwrap().proxy_type = "LoadBalance".into();
        for (target, leaf) in [
            ("DIRECT", "DIRECT"),
            ("REJECT", "REJECT"),
            ("香港 01", "香港 01"),
            ("OpenAI", "洛杉矶 01"),
            ("流媒体", "新加坡 01"),
        ] {
            app.rules.rules.last_mut().unwrap().proxy = target.into();
            assert_eq!(app.primary_group_name(), None);
            assert!(app.quick_switch_nodes().is_empty());
            assert_eq!(app.resolved_exit().name, leaf);
            assert_eq!(app.popover_snapshot().resolved_exit(), app.resolved_exit());
        }
        app.mode = OutboundMode::Direct;
        assert_eq!(app.resolved_exit().route_hops, ["DIRECT"]);
        assert!(app.quick_switch_nodes().is_empty());
    }

    #[test]
    fn resolved_exit_stability_reflects_real_delay_history_with_no_hardcoded_fallback() {
        let mut state = AppState::default();
        assert_eq!(state.resolved_exit().stability, None);

        // Freshly started real core: strategy group points to an untested proxy node (empty history).
        let mut snap = ProxiesSnapshot::default();
        snap.proxies.insert(
            "DIRECT".into(),
            ProxyNode {
                name: "DIRECT".into(),
                proxy_type: "Direct".into(),
                alive: true,
                ..Default::default()
            },
        );
        snap.proxies.insert(
            "东京 01".into(),
            ProxyNode {
                name: "东京 01".into(),
                proxy_type: "VLESS".into(),
                alive: true,
                udp: true,
                ..Default::default()
            },
        );
        snap.proxies.insert(
            "节点选择".into(),
            ProxyNode {
                name: "节点选择".into(),
                proxy_type: "Selector".into(),
                alive: true,
                all: Some(vec!["东京 01".into(), "DIRECT".into()]),
                now: Some("东京 01".into()),
                ..Default::default()
            },
        );
        state.apply_event(BackendEvent::CoreStatus(running_status(Some(4242))));
        state.apply_event(BackendEvent::Proxies(snap.clone()));

        let initial_exit = state.resolved_exit();
        assert_eq!(initial_exit.name, "东京 01");
        assert_eq!(initial_exit.delay_ms, None);
        assert_eq!(
            initial_exit.stability, None,
            "untested real exit must report None rather than a hardcoded percentage"
        );

        // Observed delay tests (3 passes + 1 timeout) produce 75%.
        let sample = |delay: u16| DelayHistoryEntry {
            time: "2026-12-03T00:00:00Z".into(),
            delay,
        };
        if let Some(node) = snap.proxies.get_mut("东京 01") {
            node.delay = Some(46);
            node.history = vec![sample(44), sample(0), sample(48), sample(46)];
        }
        state.apply_event(BackendEvent::Proxies(snap.clone()));
        let tested_exit = state.resolved_exit();
        assert_eq!(tested_exit.delay_ms, Some(46));
        assert_eq!(tested_exit.stability.as_deref(), Some("75%"));

        state.mode = OutboundMode::Direct;
        assert_eq!(state.resolved_exit().stability, None);
        state.mode = OutboundMode::Rule;

        // Selecting built-in DIRECT inside the primary group also yields None stability.
        if let Some(group) = snap.proxies.get_mut("节点选择") {
            group.now = Some("DIRECT".into());
        }
        state.apply_event(BackendEvent::Proxies(snap));
        assert_eq!(state.resolved_exit().name, "DIRECT");
        assert_eq!(state.resolved_exit().stability, None);

        // Demo fixture derives stability through the same history path (never hardcoded 99.8%).
        let demo = AppState::demo_fixture(ThemePreference::Dark, false);
        assert_eq!(demo.resolved_exit().stability.as_deref(), Some("100%"));
    }

    #[test]
    fn core_version_display_returns_placeholder_until_core_reports_running_version() {
        let mut state = AppState::default();
        assert_eq!(state.core_version_display(), "—");

        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Starting {
            attempt: 1,
        }));
        assert_eq!(state.core_version_display(), "—");

        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "v0.31.2".into(),
            pid: Some(1234),
            started_at_unix: 1_764_640_000,
            under_helper: false,
        }));
        assert_eq!(state.core_version_display(), "0.31.2");
        assert_eq!(
            state.core_compatibility,
            CompatibilityStatus::UnverifiedHigher
        );

        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.30.99+e82adf4".into(),
            pid: Some(1235),
            started_at_unix: 1_764_640_010,
            under_helper: false,
        }));
        assert_eq!(state.core_version_display(), "0.30.99+e82adf4");
        assert_eq!(state.core_compatibility, CompatibilityStatus::Supported);

        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.31.2-alpha+e82adf4".into(),
            pid: Some(1236),
            started_at_unix: 1_764_640_020,
            under_helper: false,
        }));
        assert_eq!(state.core_version_display(), "0.31.2-alpha+e82adf4");
        assert_eq!(
            state.core_compatibility,
            CompatibilityStatus::UnverifiedHigher
        );

        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Stopped));
        assert_eq!(state.core_version_display(), "—");
    }

    #[test]
    fn release_transient_buffers_clears_and_shrinks_while_preserving_totals_and_page() {
        let mut state = AppState::demo_fixture(ThemePreference::Dark, true);
        state.page = Page::Dns;
        state.statistics.download_total = 1024;
        state.statistics.proxies.entry("node".into()).or_default();

        let snapshot = state.connections.clone();
        state.apply_event(BackendEvent::Connections(snapshot));

        assert!(!state.connections.connections.is_empty());
        assert!(!state.logs.is_empty());
        assert!(!state.dns_results.is_empty());
        assert!(!state.prev_conn_bytes.is_empty());
        assert!(!state.rule_providers.providers.is_empty());

        let expected_down = state.session_down_bytes;
        let expected_up = state.session_up_bytes;
        let expected_proxies = state.proxies.proxies.len();
        let expected_rules = state.rules.rules.len();
        let expected_hist = state.down_history.len();

        state.release_transient_buffers();

        assert!(state.connections.connections.is_empty());
        assert_eq!(state.connections.connections.capacity(), 0);
        assert!(state.logs.is_empty());
        assert_eq!(state.logs.capacity(), 0);
        assert!(state.dns_results.is_empty());
        assert_eq!(state.dns_results.capacity(), 0);
        assert!(state.prev_conn_bytes.is_empty());
        assert!(state.rule_providers.providers.is_empty());
        assert!(state.statistics.proxies.is_empty());
        assert_eq!(state.statistics.download_total, 1024);

        assert_eq!(state.session_down_bytes, expected_down);
        assert_eq!(state.session_up_bytes, expected_up);
        assert_eq!(state.proxies.proxies.len(), expected_proxies);
        assert_eq!(state.rules.rules.len(), expected_rules);
        assert_eq!(state.down_history.len(), expected_hist);
        assert_eq!(state.page, Page::Dns);
    }

    #[test]
    fn popover_snapshot_trims_heavy_tables_and_empty_popover_holds_zero_capacity() {
        let state = AppState::demo_fixture(ThemePreference::Dark, true);
        assert!(state.down_history.len() > POPOVER_SPARKLINE_HISTORY_CAPACITY);
        assert!(!state.connections.connections.is_empty());
        assert!(!state.logs.is_empty());
        assert!(!state.rules.rules.is_empty());
        assert!(!state.rule_providers.providers.is_empty());
        assert!(!state.dns_results.is_empty());

        let snap = state.popover_snapshot();

        assert!(snap.connections.connections.is_empty());
        assert_eq!(snap.connections.connections.capacity(), 0);
        assert!(snap.logs.is_empty());
        assert_eq!(snap.logs.capacity(), 0);
        assert_eq!(snap.rules.rules.len(), 1);
        assert_eq!(snap.rules.rules.first(), state.rules.rules.last());
        assert!(snap.rule_providers.providers.is_empty());
        assert!(snap.dns_results.is_empty());
        assert!(snap.dns_answer.is_none());
        assert!(snap.prev_conn_bytes.is_empty());

        assert_eq!(snap.down_history.len(), POPOVER_SPARKLINE_HISTORY_CAPACITY);
        assert_eq!(snap.up_history.len(), POPOVER_SPARKLINE_HISTORY_CAPACITY);
        let expected_tail: Vec<u64> = state
            .down_history
            .iter()
            .skip(state.down_history.len() - POPOVER_SPARKLINE_HISTORY_CAPACITY)
            .copied()
            .collect();
        let actual_tail: Vec<u64> = snap.down_history.iter().copied().collect();
        assert_eq!(actual_tail, expected_tail);

        assert_eq!(snap.resolved_exit(), state.resolved_exit());
        assert_eq!(snap.quick_switch_nodes(), state.quick_switch_nodes());
        assert_eq!(snap.system_proxy, state.system_proxy);
        assert_eq!(snap.tun_status, state.tun_status);
        assert_eq!(snap.mode, state.mode);
        assert_eq!(snap.current_down_bps, state.current_down_bps);
        assert_eq!(snap.current_up_bps, state.current_up_bps);

        let empty = AppState::empty_popover();
        assert!(empty.proxies.proxies.is_empty());
        assert_eq!(empty.down_history.capacity(), 0);
        assert_eq!(empty.up_history.capacity(), 0);
        assert_eq!(empty.connections.connections.capacity(), 0);
        assert_eq!(empty.logs.capacity(), 0);
        assert_eq!(empty.dns_results.capacity(), 0);
    }

    #[test]
    fn uptime_calibrates_from_wall_clock_across_disconnected_intervals_and_preserves_demo_fixture()
    {
        let mut state = AppState::default();
        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.30.0".into(),
            pid: Some(4242),
            started_at_unix: 1_000,
            under_helper: false,
        }));

        for _ in 0..10 {
            state.apply_event(BackendEvent::Traffic(TrafficSample {
                up: 100,
                down: 200,
                ..TrafficSample::default()
            }));
        }
        assert_eq!(state.uptime_secs, 0);

        assert!(state.sync_uptime_at(1_005));
        assert_eq!(state.uptime_secs, 5);
        assert!(!state.sync_uptime_at(1_005));

        assert!(state.sync_uptime_at(2_805));
        assert_eq!(state.uptime_secs, 1_805);

        assert!(state.sync_uptime_at(900));
        assert_eq!(state.uptime_secs, 0);

        state.sync_uptime_at(1_250);
        assert_eq!(state.uptime_secs, 250);
        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Stopped));
        assert_eq!(state.uptime_secs, 0);
        assert!(!state.sync_uptime_at(5_000));
        assert_eq!(state.uptime_secs, 0);

        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.30.0".into(),
            pid: Some(9001),
            started_at_unix: 5_000,
            under_helper: false,
        }));
        assert!(state.sync_uptime_at(5_012));
        assert_eq!(state.uptime_secs, 12);

        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.30.0".into(),
            pid: Some(9002),
            started_at_unix: 0,
            under_helper: false,
        }));
        assert!(state.sync_uptime_at(9_999));
        assert_eq!(state.uptime_secs, 0);
        assert!(!state.sync_uptime_at(10_050));
        assert_eq!(state.uptime_secs, 0);

        let demo = AppState::demo_fixture(ThemePreference::Dark, false);
        assert_eq!(demo.uptime_secs, 3 * 3600 + 12 * 60 + 49);
    }

    #[test]
    fn released_tables_accept_new_snapshots_on_reopen() {
        let mut state = AppState::demo_fixture(ThemePreference::Dark, true);
        let fresh_conns = state.connections.clone();
        let fresh_logs: Vec<LogEntry> = state.logs.iter().cloned().collect();

        state.release_transient_buffers();

        assert!(state.connections.connections.is_empty());
        assert_eq!(state.connections.connections.capacity(), 0);
        assert!(state.logs.is_empty());
        assert_eq!(state.logs.capacity(), 0);

        state.apply_event(BackendEvent::Connections(fresh_conns));
        state.apply_event(BackendEvent::LogsBatch(fresh_logs));

        assert!(!state.connections.connections.is_empty());
        assert!(!state.logs.is_empty());
    }

    #[test]
    fn delayed_statistics_do_not_rewind_live_session_totals() {
        let mut state = AppState::default();
        state.apply_event(BackendEvent::Traffic(TrafficSample {
            up_total: 450,
            down_total: 600,
            ..Default::default()
        }));
        state.apply_event(BackendEvent::Statistics(StatisticsSnapshot {
            upload_total: 50,
            download_total: 100,
            ..Default::default()
        }));
        assert_eq!(
            (state.session_up_bytes, state.session_down_bytes),
            (450, 600)
        );
        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.30.0".into(),
            pid: Some(42),
            started_at_unix: 100,
            under_helper: false,
        }));
        assert_eq!((state.session_up_bytes, state.session_down_bytes), (0, 0));
    }

    #[test]
    fn traffic_accounting_event_updates_state_and_survives_transient_buffer_release() {
        use crate::traffic_ledger::{TrafficAccountingSummary, TrafficSplitBytes};

        let mut state = AppState::default();
        let summary = TrafficAccountingSummary {
            as_of_unix: 1_796_390_400,
            today: TrafficSplitBytes {
                proxy_up: 1_024,
                proxy_down: 4_096,
                direct_up: 512,
                direct_down: 2_048,
            },
            hourly_bucket_count: 3,
            ..TrafficAccountingSummary::default()
        };
        state.apply_event(BackendEvent::TrafficAccounting(Box::new(summary.clone())));
        assert_eq!(state.traffic_accounting, summary);

        state.release_transient_buffers();
        assert_eq!(
            state.traffic_accounting, summary,
            "persisted traffic accounting summary must survive window close/reopen"
        );
    }

    #[test]
    fn unified_subscription_usage_resolution_matches_across_active_stats_and_popover_snapshot() {
        let mut state = AppState::demo_fixture(ThemePreference::Dark, false);

        // 1. ProviderData subscription (nebula)
        state.settings.active_subscription_id = Some("nebula".into());
        state.stats.selected_subscription_id = Some("nebula".into());
        let active_usage = state.resolved_active_subscription_usage();
        let stats_usage = state.resolved_stats_usage();
        let sub_usage = state.resolve_subscription_usage_view(
            state
                .settings
                .subscriptions
                .iter()
                .find(|s| s.id == "nebula"),
        );
        let popover_usage = state
            .popover_snapshot()
            .resolved_active_subscription_usage();
        assert_eq!(active_usage.used_bytes, stats_usage.used_bytes);
        assert_eq!(active_usage.quota_bytes, stats_usage.quota_bytes);
        assert_eq!(active_usage.source_state, stats_usage.source_state);
        assert_eq!(active_usage, sub_usage);
        assert_eq!(popover_usage.used_bytes, active_usage.used_bytes);
        assert_eq!(popover_usage.quota_bytes, active_usage.quota_bytes);
        assert_eq!(popover_usage.source_state, active_usage.source_state);

        // 2. LocalEstimate subscription (backup-local) via fixture telemetry
        state.settings.active_subscription_id = Some("backup-local".into());
        state.stats.selected_subscription_id = Some("backup-local".into());
        let active_est = state.resolved_active_subscription_usage();
        let stats_est = state.resolved_stats_usage();
        let popover_est = state
            .popover_snapshot()
            .resolved_active_subscription_usage();
        assert_eq!(
            active_est.source_state,
            crate::stats::UsageSourceState::LocalEstimate
        );
        assert!(active_est.used_bytes > 0);
        assert_eq!(active_est.used_bytes, stats_est.used_bytes);
        assert_eq!(active_est.quota_bytes, stats_est.quota_bytes);
        assert_eq!(popover_est.used_bytes, active_est.used_bytes);
        assert_eq!(popover_est.quota_bytes, active_est.quota_bytes);
        assert_eq!(popover_est.source_state, active_est.source_state);

        // 3. Live connections with 2x multiplier node & no fixture telemetry: popover_snapshot
        // must still produce bit-for-bit identical weighted local estimate without keeping connections.
        state.stats.usage_telemetry_by_sub.clear();
        state.connections.connections = vec![ConnectionEntry {
            id: "live-2x".into(),
            upload: 200_000_000,
            download: 800_000_000,
            chains: vec!["香港 01 · 2x".into(), "节点选择".into()],
            ..ConnectionEntry::default()
        }];
        let live_main = state.resolved_active_subscription_usage();
        let snap = state.popover_snapshot();
        assert!(snap.connections.connections.is_empty());
        assert_eq!(snap.connections.connections.capacity(), 0);
        let live_popover = snap.resolved_active_subscription_usage();
        assert_eq!(live_main.used_bytes, 2_000_000_000);
        assert_eq!(live_popover.used_bytes, live_main.used_bytes);
        assert_eq!(live_popover.quota_bytes, live_main.quota_bytes);
        assert_eq!(live_popover.source_state, live_main.source_state);
    }

    #[test]
    fn live_traffic_event_conserves_total_across_proxy_and_direct_series() {
        let mut state = AppState::demo_fixture(ThemePreference::Dark, false);
        state.apply_event(BackendEvent::Traffic(TrafficSample {
            down: 8_000_000,
            up: 2_000_000,
            down_total: state.session_down_bytes,
            up_total: state.session_up_bytes,
        }));
        assert_eq!(
            state
                .current_proxy_bps
                .saturating_add(state.current_direct_bps),
            10_000_000,
            "proxy_bps + direct_bps must conserve total throughput"
        );
        assert!(state.current_proxy_bps > 0);
        assert!(state.current_direct_bps > 0);
        assert_eq!(state.proxy_history.back(), Some(&state.current_proxy_bps));
        assert_eq!(state.direct_history.back(), Some(&state.current_direct_bps));

        state.mode = OutboundMode::Direct;
        state.apply_event(BackendEvent::Traffic(TrafficSample {
            down: 4_000_000,
            up: 500_000,
            down_total: state.session_down_bytes,
            up_total: state.session_up_bytes,
        }));
        assert_eq!(state.current_proxy_bps, 0);
        assert_eq!(state.current_direct_bps, 4_500_000);
    }

    #[test]
    fn overview_keeps_tied_rows_stable_and_formats_only_the_five_winners() {
        let mut app = AppState {
            mode: OutboundMode::Global,
            ..AppState::default()
        };
        let names: Vec<_> = ["z", "b", "a", "f", "d", "c", "e"].map(String::from).into();
        for name in &names {
            app.rules.rules.push(RuleEntry {
                rule_type: name.clone(),
                extra: RuleExtra {
                    hit_count: 1,
                    ..Default::default()
                },
                ..Default::default()
            });
            app.connections.connections.push(ConnectionEntry {
                metadata: ConnectionMetadata {
                    host: name.clone(),
                    process: "original".into(),
                    ..Default::default()
                },
                download: u64::MAX,
                ..Default::default()
            });
        }
        let mut last = app.connections.connections[1].clone();
        last.metadata.process = "later".into();
        app.connections.connections.push(last);
        app.proxies.proxies.insert(
            "PROXY".into(),
            ProxyNode {
                name: "PROXY".into(),
                proxy_type: "Selector".into(),
                all: Some(names.clone()),
                ..Default::default()
            },
        );
        let quick = app.quick_switch_nodes();
        assert_eq!(
            quick.iter().map(|n| &n.name).collect::<Vec<_>>(),
            names[..5].iter().collect::<Vec<_>>()
        );
        let hits = app.top_rule_hits();
        assert_eq!(
            hits.iter().map(|h| &h.rule_text).collect::<Vec<_>>(),
            names[..5].iter().collect::<Vec<_>>()
        );
        assert!(hits.iter().all(|h| h.pct == 14));
        let hosts = app.top_hosts();
        assert_eq!(
            hosts.iter().map(|h| h.host.as_str()).collect::<Vec<_>>(),
            ["a", "b", "c", "d", "e"]
        );
        assert_eq!(hosts[1].app, "original");
        assert_eq!(hosts[1].total_bytes, u64::MAX);
    }

    #[test]
    fn rule_leaders_keep_ties_stable_and_count_hidden_rows_in_the_denominator() {
        let mut state = AppState::default();
        let today = state
            .stats
            .split_by_range
            .entry(StatsRange::Today)
            .or_default();
        today.top_rules = ["B", "A", "A", "A", "E", "C", "F", "D"]
            .into_iter()
            .enumerate()
            .map(|(i, rule)| crate::stats::SplitRankItem {
                name: rule.into(),
                subtitle: i.to_string(),
                bytes: if i == 3 { 99 } else { 10 },
                connections: if i == 6 { 0 } else { 1 },
                ..Default::default()
            })
            .collect();
        let rows = state.today_top_rule_hits();
        assert_eq!(
            rows.iter().map(|r| r.policy.as_str()).collect::<Vec<_>>(),
            ["3", "1", "2", "0", "5"]
        );
        assert!(rows.iter().all(|r| r.pct == 14));
        state
            .stats
            .split_by_range
            .entry(StatsRange::Today)
            .or_default()
            .new_connections = 10;
        assert!(state.today_top_rule_hits().iter().all(|r| r.pct == 10));
    }

    #[test]
    fn overview_reuses_only_today_and_does_not_compute_unrelated_live_ranks() {
        let mut app = AppState::demo_fixture(ThemePreference::Light, false);
        app.stats.range = StatsRange::Days90;
        assert!(
            matches!(app.overview_split(),Cow::Borrowed(period) if period == &app.resolved_today_split())
        );
        app.stats.split_by_range.remove(&StatsRange::Today);
        let split = app.overview_split();
        let full = app.resolved_today_split();
        assert!(!full.top_domains.is_empty());
        assert_eq!(split.top_domains, full.top_domains);
        assert_eq!(split.total_bytes, full.total_bytes);
        assert!(
            split.top_apps.is_empty() && split.top_rules.is_empty() && split.top_nodes.is_empty()
        );
    }

    #[test]
    fn today_top_hosts_carry_route_tags_and_today_rule_hits_rank_by_connection_count() {
        let state = AppState::demo_fixture(ThemePreference::Dark, false);
        let hosts = state.today_top_hosts();
        assert_eq!(hosts.len(), 5);
        assert_eq!(hosts[0].host, "api.anthropic.com");
        assert_eq!(hosts[0].route, TrafficRoute::Proxy);
        assert!(
            hosts
                .iter()
                .any(|h| h.host == "www.bilibili.com" && h.route == TrafficRoute::Direct)
        );
        assert!(
            hosts
                .iter()
                .any(|h| h.host == "doubleclick.net" && h.route == TrafficRoute::Reject)
        );

        let rules = state.today_top_rule_hits();
        assert_eq!(rules.len(), 5);
        for pair in rules.windows(2) {
            assert!(
                pair[0].connections >= pair[1].connections,
                "today rule hits must be sorted by connection count descending: {rules:?}"
            );
        }
        assert_eq!(rules[0].rule_text, "GEOSITE,geolocation-!cn");
        assert_eq!(rules[0].connections, 1_310);

        // Live mode: a rule with many small connections must outrank a rule with 1 huge connection.
        let mut live = AppState::default();
        let mut conns = Vec::new();
        conns.push(ConnectionEntry {
            id: "big".into(),
            download: 500_000_000,
            rule: "GEOSITE".into(),
            rule_payload: "youtube".into(),
            chains: vec!["东京 03".into(), "节点选择".into()],
            ..ConnectionEntry::default()
        });
        for i in 0..4 {
            conns.push(ConnectionEntry {
                id: format!("cn-{i}"),
                download: 1_024,
                rule: "GEOIP".into(),
                rule_payload: "CN".into(),
                chains: vec!["DIRECT".into()],
                ..ConnectionEntry::default()
            });
        }
        live.connections.connections = conns;
        let live_rules = live.today_top_rule_hits();
        assert_eq!(live_rules.len(), 2);
        assert_eq!(live_rules[0].rule_text, "GEOIP,CN");
        assert_eq!(live_rules[0].connections, 4);
        assert_eq!(live_rules[0].pct, 80);
        assert_eq!(live_rules[0].route, TrafficRoute::Direct);
        assert_eq!(live_rules[1].rule_text, "GEOSITE,youtube");
        assert_eq!(live_rules[1].connections, 1);
        assert_eq!(live_rules[1].pct, 20);
        assert_eq!(live_rules[1].route, TrafficRoute::Proxy);

        // Zero-byte live DIRECT connections routed via a named policy group must still classify as Direct.
        let mut zero_live = AppState::default();
        zero_live.connections.connections = vec![ConnectionEntry {
            id: "zero-cn".into(),
            metadata: ConnectionMetadata {
                host: "example.cn".into(),
                ..ConnectionMetadata::default()
            },
            upload: 0,
            download: 0,
            rule: "GEOIP".into(),
            rule_payload: "CN".into(),
            chains: vec!["DIRECT".into(), "国内直连".into()],
            ..ConnectionEntry::default()
        }];
        let zero_hosts = zero_live.today_top_hosts();
        assert_eq!(zero_hosts.len(), 1);
        assert_eq!(zero_hosts[0].route, TrafficRoute::Direct);
        let zero_rules = zero_live.today_top_rule_hits();
        assert_eq!(zero_rules.len(), 1);
        assert_eq!(zero_rules[0].route, TrafficRoute::Direct);
    }

    #[test]
    fn old_core_exit_ends_live_readings_even_if_the_upgrade_continues() {
        use crate::{CoreEvent, CoreMachine};

        let mut machine = CoreMachine {
            status: running_status(Some(123)),
        };
        let mut state = AppState::default();
        state.apply_event(BackendEvent::CoreStatus(machine.status.clone()));
        state.system_proxy = SystemProxyState::Ours { port: 7890 };
        state.current_down_bps = 2000;
        state.sync_uptime_at(1_764_640_100);
        machine.step(CoreEvent::UpgradeRequested {
            target_version: "0.31.0".into(),
        });
        state.apply_event(BackendEvent::CoreStatus(machine.status.clone()));
        assert!(state.is_taking_over_traffic());
        machine.step(CoreEvent::ProcessExited {
            reason: "unexpected exit".into(),
            code: Some(1),
        });
        state.apply_event(BackendEvent::CoreStatus(machine.status));
        state.apply_event(BackendEvent::CoreUpgradeStage(UpgradeStage::Verifying));
        assert!(!state.is_taking_over_traffic());
        assert_eq!(state.core_status_label(), "原内核已退出");
        assert_eq!(state.uptime_secs, 0);
        assert_eq!(state.current_down_bps, 0);
    }

    #[test]
    fn preflight_and_canceled_authorization_preserve_live_session_and_retry() {
        let mut state = AppState::default();
        let running = running_status(Some(4242));
        state.apply_event(BackendEvent::CoreStatus(running.clone()));
        state.current_proxy_bps = 123;
        state.current_down_bps = 456;
        state.session_down_bytes = 789;
        state.core_memory_bytes = Some(1024);
        state.sync_uptime_at(1_764_640_100);
        let offer = CoreUpdateInfo {
            latest_version: "0.31.0".into(),
            channel: state.settings.update_channel,
            compatibility: CompatibilityStatus::UnverifiedHigher,
            is_newer: true,
        };
        state.apply_event(BackendEvent::CoreUpdateChecked(offer.clone()));
        let upgrading = CoreStatus::Upgrading {
            previous: crate::PreUpgradeCore::Alive(running.live_session().unwrap()),
            from_version: "0.30.0".into(),
            to_version: offer.latest_version.clone(),
            stage: UpgradeStage::Downloading,
        };
        state.apply_event(BackendEvent::CoreStatus(upgrading.clone()));
        assert_eq!(state.uptime_secs, 100);
        state.apply_event(BackendEvent::CoreUpgradeStage(UpgradeStage::Validating));
        state.apply_event(BackendEvent::CoreUpgradeStage(UpgradeStage::Authorizing));
        assert!(state.sync_uptime_at(1_764_640_120));
        assert_eq!(state.uptime_secs, 120);
        assert!(state.core_is_serving());
        assert_eq!(state.current_proxy_bps, 123);
        assert_eq!(state.current_down_bps, 456);
        assert_eq!(state.core_memory_bytes, Some(1024));
        state.apply_event(BackendEvent::ProcessMemory(ProcessMemorySnapshot {
            client_bytes: Some(512),
            core_bytes: Some(2048),
        }));
        assert_eq!(state.core_memory_bytes, Some(2048));
        state.apply_event(BackendEvent::CoreStatus(running.clone()));
        assert_eq!(state.core_update, Some(offer));
        assert_eq!(state.session_down_bytes, 789);
        assert_eq!(state.uptime_secs, 120);

        state.apply_event(BackendEvent::CoreStatus(upgrading));
        state.apply_event(BackendEvent::CoreUpgradeStage(UpgradeStage::Restarting));
        assert!(!state.core_is_serving());
        assert_eq!(state.current_down_bps, 0);
        assert_eq!(state.uptime_secs, 0);
        assert!(state.core_update.is_none());
        state.apply_event(BackendEvent::CoreStatus(running));
        assert_eq!(state.session_down_bytes, 0);
    }

    #[test]
    fn route_invalidation_preserves_removal_selection_and_leaf_added_semantics() {
        fn snapshot(mut n: u32) -> ProxiesSnapshot {
            let mut snap = ProxiesSnapshot::default();
            for name in ["A", "B", "D", "中"] {
                let value = n % 4;
                n /= 4;
                if value > 0 {
                    let now =
                        [None, None, Some("JP"), Some("US")][value as usize].map(str::to_owned);
                    snap.proxies.insert(
                        name.into(),
                        ProxyNode {
                            name: name.into(),
                            now,
                            ..Default::default()
                        },
                    );
                }
            }
            snap
        }
        let snapshots = (0..256).map(snapshot).collect::<Vec<_>>();
        for old in &snapshots {
            for new in &snapshots {
                let changed = old.proxies.keys().any(|k| !new.proxies.contains_key(k))
                    || new.proxies.iter().any(|(k, v)| {
                        v.now.as_ref() != old.proxies.get(k).and_then(|o| o.now.as_ref())
                    });
                assert_eq!(new.changes_route(old), changed, "old={old:?} new={new:?}");
            }
        }
        let mut app = AppState {
            exit_ip: Some("192.0.2.4".into()),
            ..Default::default()
        };
        app.apply_event(BackendEvent::Proxies(snapshot(5)));
        assert!(app.exit_ip.is_some());
        app.apply_event(BackendEvent::Proxies(snapshot(4)));
        assert!(app.exit_ip.is_none());
        assert_eq!(app.route_revision, 1);
    }

    #[test]
    fn advancing_a_stage_reuses_session_metadata_and_ignores_stale_progress() {
        let mut app = AppState::default();
        let source = String::from("0.30.0");
        let buffer = source.as_ptr();
        app.apply_event(BackendEvent::CoreStatus(CoreStatus::Upgrading {
            previous: crate::PreUpgradeCore::Alive(CoreSession {
                pid: Some(90),
                started_at_unix: 14,
                under_helper: true,
            }),
            from_version: source,
            to_version: "0.31.0".into(),
            stage: UpgradeStage::Verifying,
        }));
        app.apply_event(BackendEvent::CoreUpgradeStage(UpgradeStage::Authorizing));
        assert_eq!(
            app.core_status.running_version().map(str::as_ptr),
            Some(buffer)
        );
        let copy = app.clone();
        for stage in [UpgradeStage::Downloading, UpgradeStage::Authorizing] {
            app.apply_event(BackendEvent::CoreUpgradeStage(stage));
            assert_eq!(app, copy);
        }
    }

    #[test]
    fn core_upgrade_stage_event_advances_the_live_subtitle_only_while_upgrading() {
        let mut state = AppState::default();

        // A stage event outside an upgrade must not resurrect an Upgrading status.
        state.apply_event(BackendEvent::CoreUpgradeStage(UpgradeStage::Restarting));
        assert_eq!(state.core_status, CoreStatus::Stopped);

        state.core_status = CoreStatus::Upgrading {
            previous: crate::PreUpgradeCore::Alive(Default::default()),
            from_version: "0.30.0".into(),
            to_version: "0.31.0".into(),
            stage: UpgradeStage::Downloading,
        };
        for stage in [
            UpgradeStage::Verifying,
            UpgradeStage::Extracting,
            UpgradeStage::Validating,
            UpgradeStage::Authorizing,
            UpgradeStage::Restarting,
            UpgradeStage::HealthChecking,
        ] {
            state.apply_event(BackendEvent::CoreUpgradeStage(stage));
            assert_eq!(
                state.core_status,
                CoreStatus::Upgrading {
                    previous: crate::PreUpgradeCore::Alive(Default::default()),
                    from_version: "0.30.0".into(),
                    to_version: "0.31.0".into(),
                    stage,
                },
                "applied stage must reach the status the Settings row renders"
            );
        }

        // Landing in a running state clears the download progress that fed the bar.
        state.core_upgrade_progress = Some((8, 16));
        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.31.0".into(),
            pid: Some(9),
            started_at_unix: 1,
            under_helper: false,
        }));
        assert_eq!(state.core_upgrade_progress, None);
    }

    #[test]
    fn backend_settings_event_restores_authoritative_settings_after_optimistic_mutation() {
        let mut state = AppState::demo_fixture(ThemePreference::Dark, false);
        let original = state.settings.clone();

        state.settings.dns_strategy = DnsConfigStrategy::Override;
        state.settings.ipv6 = true;
        state.settings.dns_mode = DnsMode::RedirHost;
        state.settings.dns_upstream = "https://1.1.1.1/dns-query".into();
        state.settings.allow_lan = true;

        state.apply_event(BackendEvent::Settings(Box::new(original.clone())));
        assert_eq!(state.settings, original);
    }

    #[test]
    fn toast_notice_new_redacts_embedded_urls_across_all_fields() {
        let toast = ToastNotice::new(
            ToastLevel::Error,
            "同步 https://user:pass@sub.example.com/v1/profile?token=secret1 失败",
            Some("目标 http://127.0.0.1:8080/sub?key=secret2 拒绝连接".into()),
            Some("error for url (https://sub.example.com/private/path?auth=secret3)".into()),
        );
        assert_eq!(toast.title, "同步 https://sub.example.com 失败");
        assert_eq!(
            toast.summary.as_deref(),
            Some("目标 http://127.0.0.1:8080 拒绝连接")
        );
        assert_eq!(
            toast.detail.as_deref(),
            Some("error for url (https://sub.example.com)")
        );
        for leaked in [
            "user:pass",
            "secret1",
            "secret2",
            "secret3",
            "/private/path",
        ] {
            assert!(!toast.title.contains(leaked));
            assert!(!toast.summary.as_deref().unwrap_or("").contains(leaked));
            assert!(!toast.detail.as_deref().unwrap_or("").contains(leaked));
        }
    }

    #[test]
    fn rule_hit_totals_saturate_on_extreme_u64_counts_without_overflow() {
        let mut state = AppState::default();
        state.rules.rules = vec![
            RuleEntry {
                index: 0,
                rule_type: "DOMAIN".into(),
                payload: "a.example".into(),
                proxy: "PROXY".into(),
                size: -1,
                extra: RuleExtra {
                    hit_count: u64::MAX - 10,
                    ..RuleExtra::default()
                },
            },
            RuleEntry {
                index: 1,
                rule_type: "DOMAIN".into(),
                payload: "b.example".into(),
                proxy: "DIRECT".into(),
                size: -1,
                extra: RuleExtra {
                    hit_count: u64::MAX - 10,
                    ..RuleExtra::default()
                },
            },
        ];
        let hits = state.top_rule_hits();
        assert_eq!(hits.len(), 2);

        state.stats.split_by_range.insert(
            StatsRange::Today,
            crate::stats::SplitPeriodData {
                new_connections: 0,
                top_rules: vec![
                    crate::stats::SplitRankItem {
                        name: "MATCH".into(),
                        subtitle: "PROXY".into(),
                        connections: u64::MAX - 5,
                        ..Default::default()
                    },
                    crate::stats::SplitRankItem {
                        name: "GEOIP,CN".into(),
                        subtitle: "DIRECT".into(),
                        connections: u64::MAX - 5,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        );
        let today = state.today_top_rule_hits();
        assert_eq!(today.len(), 2);
    }

    #[test]
    fn core_stop_and_restart_clear_stale_connections_and_session_totals() {
        let mut state = AppState::default();
        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.30.0".into(),
            pid: Some(10),
            started_at_unix: 1_000,
            under_helper: false,
        }));
        state.apply_event(BackendEvent::Connections(ConnectionsSnapshot {
            rates_sampled: false,
            upload_total: 1_000,
            download_total: 5_000,
            memory: 0,
            connections: vec![ConnectionEntry {
                id: "c1".into(),
                upload: 1_000,
                download: 5_000,
                chains: vec!["HK-01".into()],
                ..Default::default()
            }],
        }));
        assert_eq!(state.connections.connections.len(), 1);
        assert_eq!(state.session_down_bytes, 5_000);

        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Stopped));
        assert!(state.connections.connections.is_empty());
        assert!(state.prev_conn_bytes.is_empty());
        assert_eq!((state.session_up_bytes, state.session_down_bytes), (0, 0));

        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.30.0".into(),
            pid: Some(20),
            started_at_unix: 2_000,
            under_helper: false,
        }));
        state.apply_event(BackendEvent::Connections(ConnectionsSnapshot {
            rates_sampled: false,
            upload_total: 200,
            download_total: 800,
            memory: 0,
            connections: vec![ConnectionEntry {
                id: "c2".into(),
                upload: 200,
                download: 800,
                chains: vec!["HK-01".into()],
                ..Default::default()
            }],
        }));
        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.30.0".into(),
            pid: Some(21),
            started_at_unix: 2_010,
            under_helper: false,
        }));
        assert!(state.connections.connections.is_empty());
        assert!(state.prev_conn_bytes.is_empty());
        assert_eq!((state.session_up_bytes, state.session_down_bytes), (0, 0));
    }

    #[test]
    fn late_group_completion_does_not_cancel_a_new_test_or_restore_a_previous_scope() {
        let mut app = AppState::default();
        let event = |group: &str, testing| BackendEvent::GroupDelayTesting {
            group: group.into(),
            testing,
        };
        app.apply_event(event("old", true));
        app.apply_event(event("new", true));
        app.apply_event(event("old", false));
        assert_eq!(app.testing_group.as_deref(), Some("new"));
        app.apply_event(event("new", false));
        assert_eq!(app.testing_group, None);
        app.apply_event(event("old", true));
        app.apply_event(BackendEvent::Subscriptions(vec![], Some("next".into())));
        app.apply_event(event("old", false));
        assert_eq!(app.testing_group, None);
    }

    #[test]
    fn region_counts_exclude_unknown_nodes_and_keep_all_members_in_the_total() {
        let mut app = AppState::default();
        for name in ["unknown", "东京", "香港", "DIRECT"] {
            app.proxies.proxies.insert(
                name.into(),
                ProxyNode {
                    name: name.into(),
                    ..Default::default()
                },
            );
        }
        let group = ProxyNode {
            all: Some(
                ["东京", "unknown", "香港", "missing", "DIRECT", "东京"]
                    .map(String::from)
                    .into(),
            ),
            ..Default::default()
        };
        use crate::RegionCode::{Hk, Jp};
        assert_eq!(
            app.group_region_counts(&group),
            [
                (RegionFilter::All, 6),
                (RegionFilter::Region(Hk), 1),
                (RegionFilter::Region(Jp), 2),
            ]
        );
    }

    #[test]
    fn quick_switch_ranks_group_delay_and_preserves_unresolved_members() {
        let mut app = AppState::default();
        let group = |name: &str, now: &str, members: &[&str]| ProxyNode {
            name: name.into(),
            proxy_type: "Selector".into(),
            all: Some(members.iter().copied().map(String::from).collect()),
            now: Some(now.into()),
            ..Default::default()
        };
        let entries = [
            group(
                "PROXY",
                "missing",
                &["missing", "DIRECT", "REJECT", "leaf", "auto", "stale"],
            ),
            ProxyNode {
                name: "leaf".into(),
                delay: Some(42),
                ..Default::default()
            },
            group("auto", "leaf", &[]),
            group("stale", "gone", &[]),
        ];
        app.proxies.proxies = entries
            .into_iter()
            .map(|node| (node.name.clone(), node))
            .collect();
        let rows = app.quick_switch_nodes();
        assert_eq!(
            rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["auto", "stale", "leaf", "missing"]
        );
        assert_eq!(rows[0].delay_ms, Some(42));
        assert_eq!(rows[1].delay_ms, None);
        assert_eq!(rows[1].subtitle.as_deref(), Some("gone"));
        assert!(rows[3].selected && !rows[3].is_group);
    }
}
