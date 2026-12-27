//! Complete UI read-model (`AppState`), UI-to-backend commands (`UiCommand`), and backend events.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::api::{
    ConnectionEntry, ConnectionMetadata, ConnectionsSnapshot, CoreCapabilities, CoreConfigSnapshot,
    DelayHistoryEntry, DnsCacheStats, DnsQueryAnswer, DnsResultEntry, LogEntry,
    ProcessMemorySnapshot, ProxiesSnapshot, ProxyNode, RuleEntry, RuleExtra, RuleProviderEntry,
    RuleProvidersSnapshot, RulesSnapshot, StatisticsSnapshot, TrafficSample,
};
use crate::app_update_machine::AppUpdateStatus;
use crate::core_machine::{CoreStatus, UpgradeStage};
use crate::format::{classify_region, country_badge, is_fake_ip};
use crate::rule_overlay::is_fallback;
use crate::settings::{
    AppSettings, DnsConfigStrategy, HelperServiceState, SubscriptionKind, SubscriptionMeta,
    SystemProxyState, SystemProxyTakeoverPrompt, TunStatus,
};
use crate::stats::{
    ResolvedUsageView, SplitPeriodData, StatsRange, StatsState, StatsUsageConfig,
    aggregate_connection_node_bytes, build_split_period_from_accounting,
    resolve_usage_view_with_node_bytes,
};
use crate::traffic_ledger::{TrafficAccountingSummary, TrafficRoute};
use crate::traffic_stats::{TrafficCategory, classify_chains};
use crate::types::{
    CompatibilityStatus, ConnectionFilter, CoreVersion, DnsMode, LogLevel, OutboundMode, Page,
    Port, ProxySort, RegionFilter, ThemePreference, TrafficWindow, UpdateChannel,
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
        let title = crate::format::redact_urls_in_text(&title.into());
        let summary = summary
            .map(|s| crate::format::redact_urls_in_text(&s))
            .filter(|s| !s.trim().is_empty());
        let detail = detail
            .map(|d| crate::format::redact_urls_in_text(&d))
            .filter(|d| !d.trim().is_empty());
        Self {
            level,
            title,
            summary,
            detail,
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
#[serde(default)]
pub struct AppState {
    pub page: Page,
    pub mode: OutboundMode,
    pub settings: AppSettings,
    pub app_version: String,
    pub app_update: AppUpdateStatus,
    pub update_restore: UpdateRestore,
    pub focus_app_update: bool,
    pub app_update_confirmed: bool,
    pub core_status: CoreStatus,
    pub core_compatibility: CompatibilityStatus,
    /// Latest streaming byte progress of an in-flight core upgrade download.
    pub core_upgrade_progress: Option<(u64, u64)>,
    /// A core update check is in flight.
    pub core_update_checking: bool,
    pub capabilities: CoreCapabilities,
    pub dns_stats: Option<DnsCacheStats>,
    pub active_port: Option<Port>,
    pub system_proxy: SystemProxyState,
    pub sysproxy_takeover: Option<SystemProxyTakeoverPrompt>,
    pub tun_status: TunStatus,
    pub helper_service: HelperServiceState,
    pub config_path_display: String,

    pub current_down_bps: u64,
    pub current_up_bps: u64,
    pub current_proxy_bps: u64,
    pub current_direct_bps: u64,
    pub session_down_bytes: u64,
    pub session_up_bytes: u64,
    pub down_history: VecDeque<u64>,
    pub up_history: VecDeque<u64>,
    pub proxy_history: VecDeque<u64>,
    pub direct_history: VecDeque<u64>,
    pub traffic_window: TrafficWindow,
    pub traffic_accounting: TrafficAccountingSummary,
    pub client_memory_bytes: Option<u64>,
    pub core_memory_bytes: Option<u64>,
    pub memory_peak_bytes: u64,
    pub uptime_secs: u64,

    pub proxies: ProxiesSnapshot,
    pub proxy_dialers: BTreeMap<String, String>,
    pub statistics: StatisticsSnapshot,
    pub connections: ConnectionsSnapshot,
    pub rules: RulesSnapshot,
    /// Number of leading `/etc/hosts` `DIRECT` prefix rules locked at the top of `rules`.
    pub system_hosts_rule_count: usize,
    pub rule_providers: RuleProvidersSnapshot,
    pub dns_results: Vec<DnsResultEntry>,
    pub dns_answer: Option<DnsQueryAnswer>,
    pub logs: VecDeque<LogEntry>,
    pub exit_ip: Option<String>,
    pub exit_location: Option<String>,
    pub exit_country: Option<String>,
    pub exit_checked_at: Option<u64>,
    pub exit_pending: bool,
    pub exit_failed: bool,
    pub exit_request: Option<u64>,
    pub route_revision: u64,
    pub core_update: Option<CoreUpdateInfo>,

    pub selected_group: Option<String>,
    pub proxy_region: RegionFilter,
    pub proxy_sort: ProxySort,
    pub proxy_search: String,
    pub testing_group: Option<String>,

    pub conn_filter: ConnectionFilter,
    pub conn_search: String,
    pub conn_paused: bool,
    pub selected_conn_id: Option<String>,

    pub rule_policy_filter: Option<String>,
    pub rule_search: String,
    pub add_rule_open: bool,
    pub add_rule_draft: String,

    pub dns_query_draft: String,
    pub dns_search: String,

    pub log_level_filter: Option<LogLevel>,
    pub log_search: String,
    pub log_paused: bool,

    pub add_sub_open: bool,
    pub add_sub_name: String,
    pub add_sub_source: String,
    pub sub_importing: bool,
    pub empty_sub_error: Option<String>,
    pub port_draft: String,

    pub toast: Option<ToastNotice>,
    pub toast_details_open: bool,

    pub stats: StatsState,

    // Previous byte totals per connection id for delta speed calculation
    prev_conn_bytes: BTreeMap<String, (u64, u64)>,
    // Lightweight per-node proxy totals retained only in `popover_snapshot()` so menubar
    // local estimation stays bit-for-bit identical to main views without cloning connections.
    popover_node_raw_bytes: Vec<(String, u64)>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            page: Page::Overview,
            mode: OutboundMode::Rule,
            settings: AppSettings::default(),
            app_version: env!("CARGO_PKG_VERSION").into(),
            app_update: AppUpdateStatus::Idle,
            update_restore: UpdateRestore::Idle,
            focus_app_update: false,
            app_update_confirmed: false,
            core_status: CoreStatus::Stopped,
            core_compatibility: CompatibilityStatus::Supported,
            core_upgrade_progress: None,
            core_update_checking: false,
            capabilities: CoreCapabilities::default(),
            dns_stats: None,
            active_port: None,
            system_proxy: SystemProxyState::Off,
            sysproxy_takeover: None,
            tun_status: TunStatus::Off,
            helper_service: HelperServiceState::NotInstalled,
            config_path_display: "~/Library/Application Support/Meowoo/config.yaml".into(),
            current_down_bps: 0,
            current_up_bps: 0,
            current_proxy_bps: 0,
            current_direct_bps: 0,
            session_down_bytes: 0,
            session_up_bytes: 0,
            down_history: VecDeque::from(vec![0; 60]),
            up_history: VecDeque::from(vec![0; 60]),
            proxy_history: VecDeque::from(vec![0; 60]),
            direct_history: VecDeque::from(vec![0; 60]),
            traffic_window: TrafficWindow::Wave,
            traffic_accounting: TrafficAccountingSummary::default(),
            client_memory_bytes: None,
            core_memory_bytes: None,
            memory_peak_bytes: 0,
            uptime_secs: 0,
            proxy_dialers: BTreeMap::new(),
            proxies: ProxiesSnapshot::default(),
            statistics: StatisticsSnapshot::default(),
            connections: ConnectionsSnapshot::default(),
            rules: RulesSnapshot::default(),
            system_hosts_rule_count: 0,
            rule_providers: RuleProvidersSnapshot::default(),
            dns_results: Vec::new(),
            dns_answer: None,
            logs: VecDeque::new(),
            exit_ip: None,
            exit_location: None,
            exit_country: None,
            exit_checked_at: None,
            exit_pending: false,
            exit_failed: false,
            exit_request: None,
            route_revision: 0,
            core_update: None,
            selected_group: None,
            proxy_region: RegionFilter::All,
            proxy_sort: ProxySort::ConfigOrder,
            proxy_search: String::new(),
            testing_group: None,
            conn_filter: ConnectionFilter::All,
            conn_search: String::new(),
            conn_paused: false,
            selected_conn_id: None,
            rule_policy_filter: None,
            rule_search: String::new(),
            add_rule_open: false,
            add_rule_draft: String::new(),
            dns_query_draft: "chatgpt.com".into(),
            dns_search: String::new(),
            log_level_filter: Some(LogLevel::Info),
            log_search: String::new(),
            log_paused: false,
            add_sub_open: false,
            add_sub_name: String::new(),
            add_sub_source: String::new(),
            sub_importing: false,
            empty_sub_error: None,
            port_draft: Port::DEFAULT_MIXED.to_string(),
            toast: None,
            toast_details_open: false,
            stats: StatsState::default(),
            prev_conn_bytes: BTreeMap::new(),
            popover_node_raw_bytes: Vec::new(),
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

    /// Applies a backend event to UI state on the UI thread.
    pub fn apply_event(&mut self, event: BackendEvent) {
        match event {
            BackendEvent::UpdateRestore(state) => self.update_restore = state,
            BackendEvent::CoreStatus(status) => {
                if !status.is_running() {
                    self.invalidate_route();
                }
                self.apply_core_status(status);
            }
            BackendEvent::Capabilities {
                capabilities,
                dns_stats,
            } => {
                self.capabilities = capabilities;
                self.dns_stats = dns_stats;
            }
            BackendEvent::Traffic(sample) => {
                self.current_down_bps = sample.down;
                self.current_up_bps = sample.up;
                if sample.down_total > 0 {
                    self.session_down_bytes = sample.down_total;
                }
                if sample.up_total > 0 {
                    self.session_up_bytes = sample.up_total;
                }
                if self.down_history.len() >= TRAFFIC_HISTORY_CAPACITY {
                    self.down_history.pop_front();
                }
                if self.up_history.len() >= TRAFFIC_HISTORY_CAPACITY {
                    self.up_history.pop_front();
                }
                self.down_history.push_back(sample.down);
                self.up_history.push_back(sample.up);

                let (proxy_bps, direct_bps) =
                    self.split_live_throughput_bps(sample.down.saturating_add(sample.up));
                self.current_proxy_bps = proxy_bps;
                self.current_direct_bps = direct_bps;
                if self.proxy_history.len() >= TRAFFIC_HISTORY_CAPACITY {
                    self.proxy_history.pop_front();
                }
                if self.direct_history.len() >= TRAFFIC_HISTORY_CAPACITY {
                    self.direct_history.pop_front();
                }
                self.proxy_history.push_back(proxy_bps);
                self.direct_history.push_back(direct_bps);
            }
            BackendEvent::TrafficAccounting(summary) => {
                self.traffic_accounting = *summary;
            }
            BackendEvent::ProcessMemory(mem) => {
                self.client_memory_bytes = mem.client_bytes;
                self.core_memory_bytes = if self.core_is_serving() {
                    mem.core_bytes
                } else {
                    None
                };
                self.update_memory_peak();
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
                let had_global = self.global_proxy_group().is_some();
                if snap.proxies.iter().any(|(key, node)| {
                    node.now.as_ref()
                        != self
                            .proxies
                            .proxies
                            .get(key)
                            .and_then(|old| old.now.as_ref())
                }) || self
                    .proxies
                    .proxies
                    .keys()
                    .any(|key| !snap.proxies.contains_key(key))
                {
                    self.invalidate_route();
                }
                self.proxies = snap;
                if !had_global && self.global_proxy_group().is_some() {
                    self.selected_group = Some("GLOBAL".into());
                } else if self
                    .selected_group
                    .as_deref()
                    .and_then(|name| self.proxy_page_group(name))
                    .is_none()
                {
                    self.selected_group = self.default_proxy_group().map(|g| g.name.clone());
                }
            }
            BackendEvent::GroupDelayTesting { group, testing } => {
                if testing {
                    self.testing_group = Some(group);
                } else if self.testing_group.as_deref() == Some(group.as_str()) {
                    self.testing_group = None;
                }
            }
            BackendEvent::Connections(mut snap) => {
                if self.conn_paused {
                    self.prev_conn_bytes.clear();
                    return;
                }
                let mut next_prev = BTreeMap::new();
                for conn in &mut snap.connections {
                    if let Some(&(prev_up, prev_down)) = self.prev_conn_bytes.get(&conn.id) {
                        conn.up_speed = conn.upload.saturating_sub(prev_up);
                        conn.down_speed = conn.download.saturating_sub(prev_down);
                    } else {
                        conn.up_speed = 0;
                        conn.down_speed = 0;
                    }
                    next_prev.insert(conn.id.clone(), (conn.upload, conn.download));
                }
                self.prev_conn_bytes = next_prev;
                if snap.download_total > 0 {
                    self.session_down_bytes = snap.download_total;
                }
                if snap.upload_total > 0 {
                    self.session_up_bytes = snap.upload_total;
                }
                if let Some(sel) = &self.selected_conn_id
                    && !snap.connections.iter().any(|c| &c.id == sel)
                {
                    self.selected_conn_id = None;
                }
                self.connections = snap;
            }
            BackendEvent::Rules(rules) => {
                self.rules = rules;
            }
            BackendEvent::RuleProviders(providers) => {
                self.rule_providers = providers;
            }
            BackendEvent::DnsResults(results) => {
                self.dns_results = results;
            }
            BackendEvent::DnsQueryAnswer(answer) => {
                self.dns_answer = Some(answer);
            }
            BackendEvent::LogsBatch(batch) => {
                for entry in batch {
                    self.logs.push_front(entry);
                    while self.logs.len() > MAX_LOG_ENTRIES {
                        self.logs.pop_back();
                    }
                }
            }
            BackendEvent::Config(cfg) => {
                let mode = OutboundMode::parse_lenient(&cfg.mode);
                if self.mode != mode
                    || (cfg.mixed_port != 0 && self.active_mixed_port().get() != cfg.mixed_port)
                {
                    self.invalidate_route();
                }
                self.set_proxy_mode(mode);
                if let Ok(port) = Port::try_new(cfg.mixed_port) {
                    self.active_port = Some(port);
                    self.port_draft = port.to_string();
                    if let Some(prompt) = &mut self.sysproxy_takeover {
                        prompt.our_port = port.get();
                    }
                }
                self.settings.allow_lan = cfg.allow_lan;
                self.settings.log_level = LogLevel::parse_lenient(&cfg.log_level);
            }
            BackendEvent::Settings(settings) => {
                if self.settings.active_subscription_id != settings.active_subscription_id {
                    self.invalidate_subscription_snapshots();
                } else if self.settings.manual_exit_check != settings.manual_exit_check
                    || self.settings.active_rule_overlay() != settings.active_rule_overlay()
                {
                    self.invalidate_route();
                }
                self.select_update_channel(settings.update_channel);
                let privacy = self.settings.privacy_mode;
                self.settings = *settings;
                self.settings.privacy_mode = privacy;
            }
            BackendEvent::ActivePort(port) => {
                if self.active_mixed_port() != port {
                    self.invalidate_route();
                }
                self.active_port = Some(port);
                self.port_draft = port.to_string();
                if let Some(prompt) = &mut self.sysproxy_takeover {
                    prompt.our_port = port.get();
                }
            }
            BackendEvent::SystemProxy(state) => {
                if !matches!(&state, SystemProxyState::OtherApp { .. }) {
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
                match &status {
                    TunStatus::InstallingHelper => {
                        self.helper_service = HelperServiceState::Installing;
                    }
                    TunStatus::Running => {
                        self.helper_service = HelperServiceState::Installed;
                    }
                    TunStatus::HelperVersionMismatch {
                        installed,
                        expected,
                    } => {
                        self.helper_service = HelperServiceState::VersionMismatch {
                            installed: *installed,
                            expected: *expected,
                        };
                    }
                    TunStatus::Off | TunStatus::BlockedByOther { .. } => {}
                }
                self.tun_status = status;
            }
            BackendEvent::HelperService(state) => {
                self.helper_service = state;
            }
            BackendEvent::SiteDiagnosis(_) | BackendEvent::RuleSaved { .. } => {}
            BackendEvent::PrivacyMode { enabled, .. } => self.settings.privacy_mode = enabled,
            BackendEvent::RouteChanged { .. } => self.invalidate_route(),
            BackendEvent::ExitChecking(id) => {
                self.invalidate_exit();
                self.exit_pending = true;
                self.exit_request = Some(id);
            }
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
                let mut status = self.core_status.clone();
                if let CoreStatus::Upgrading { stage: current, .. } = &mut status
                    && stage > *current
                {
                    *current = stage;
                    self.apply_core_status(status);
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
            BackendEvent::SubscriptionImportFinished { ok, error } => {
                self.sub_importing = false;
                if ok {
                    self.empty_sub_error = None;
                } else if self.page == Page::Proxies && self.proxies.leaf_node_count() == 0 {
                    self.empty_sub_error = error;
                }
            }
            BackendEvent::SubscriptionPreview { .. }
            | BackendEvent::UsagePreferencesSaved { .. }
            | BackendEvent::SubscriptionUsageSyncFinished { .. }
            | BackendEvent::SubscriptionImportResult { .. }
            | BackendEvent::SubscriptionSourceLoaded { .. }
            | BackendEvent::SubscriptionEditFinished { .. } => {}
            BackendEvent::ConfigPath(path) => {
                self.config_path_display = path;
            }
            BackendEvent::SystemHostsRuleCount(count) => {
                self.system_hosts_rule_count = count;
            }
            BackendEvent::Toast(toast) => {
                self.toast = Some(toast);
                self.toast_details_open = false;
            }
        }
    }

    fn invalidate_subscription_snapshots(&mut self) {
        self.invalidate_route();
        self.proxies = ProxiesSnapshot::default();
        self.selected_group = None;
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
        self.exit_request = None;
        self.exit_pending = false;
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
            UpdateRestore::WaitingForPort => "等待端口释放",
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
            UpdateRestore::WaitingForPort => Some(format!("等待端口 {port} 释放")),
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

    /// Partitions a live total throughput sample (`down + up` B/s) into `(proxy_bps, direct_bps)`
    /// while conserving `proxy_bps + direct_bps == total_bps`.
    #[must_use]
    pub fn split_live_throughput_bps(&self, total_bps: u64) -> (u64, u64) {
        if total_bps == 0 {
            return (0, 0);
        }
        if self.mode == OutboundMode::Direct {
            return (0, total_bps);
        }

        let mut conn_proxy = 0u64;
        let mut conn_direct = 0u64;
        for c in &self.connections.connections {
            let speed = c.down_speed.saturating_add(c.up_speed);
            if speed == 0 {
                continue;
            }
            match classify_chains(&c.chains).0 {
                TrafficCategory::Proxy => conn_proxy = conn_proxy.saturating_add(speed),
                TrafficCategory::Direct => conn_direct = conn_direct.saturating_add(speed),
                TrafficCategory::Reject | TrafficCategory::Unattributed => {}
            }
        }
        let conn_sum = conn_proxy.saturating_add(conn_direct);
        if conn_sum > 0 {
            let proxy_bps =
                ((u128::from(total_bps) * u128::from(conn_proxy)) / u128::from(conn_sum)) as u64;
            return (proxy_bps, total_bps.saturating_sub(proxy_bps));
        }

        if self.proxies.leaf_node_count() == 0 {
            return (0, total_bps);
        }

        let today = self.traffic_accounting.today;
        let today_sum = today.proxy_total().saturating_add(today.direct_total());
        if today_sum > 0 {
            let proxy_bps = ((u128::from(total_bps) * u128::from(today.proxy_total()))
                / u128::from(today_sum)) as u64;
            return (proxy_bps, total_bps.saturating_sub(proxy_bps));
        }

        (total_bps, 0)
    }

    #[must_use]
    pub fn active_subscription(&self) -> Option<&SubscriptionMeta> {
        let id = self.settings.active_subscription_id.as_deref()?;
        self.settings.subscriptions.iter().find(|s| s.id == id)
    }

    /// Returns the subscription currently targeted on the Subscription Usage tab.
    #[must_use]
    pub fn stats_target_subscription(&self) -> Option<&SubscriptionMeta> {
        if let Some(id) = self.stats.selected_subscription_id.as_deref()
            && let Some(sub) = self.settings.subscriptions.iter().find(|s| s.id == id)
        {
            return Some(sub);
        }
        self.active_subscription()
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
        let cfg = self.settings.usage_estimate_for(sub_id);
        let tel = sub_id.and_then(|id| self.stats.usage_telemetry_by_sub.get(id));
        let accounting = (self.traffic_accounting.as_of_unix > 0
            || !self.traffic_accounting.daily_history.is_empty()
            || !self.traffic_accounting.subscription_usages.is_empty())
        .then_some(&self.traffic_accounting);
        let mut conn_nodes =
            if sub_id != self.active_subscription().map(|active| active.id.as_str()) {
                None
            } else if !self.connections.connections.is_empty() {
                Some(aggregate_connection_node_bytes(&self.connections))
            } else if !self.popover_node_raw_bytes.is_empty() {
                Some(self.popover_node_raw_bytes.clone())
            } else {
                None
            };
        let scope_key = AppSettings::rule_scope_key(sub_id);
        if let Some(nodes) = &mut conn_nodes
            && self
                .traffic_accounting
                .subscription_daily_history
                .contains_key(scope_key)
            && !self.proxies.proxies.is_empty()
        {
            nodes.retain(|(name, _)| self.proxies.proxies.contains_key(name));
        }
        resolve_usage_view_with_node_bytes(sub, &cfg, tel, accounting, conn_nodes.as_deref())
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

    fn apply_core_status(&mut self, status: CoreStatus) {
        let previous = self.core_status.live_session();
        self.core_status = status;
        let live = self.core_status.live_session();
        let upgrading = matches!(self.core_status, CoreStatus::Upgrading { .. });
        if live.is_none() {
            self.core_memory_bytes = None;
            self.uptime_secs = 0;
            self.current_down_bps = 0;
            self.current_up_bps = 0;
            self.current_proxy_bps = 0;
            self.current_direct_bps = 0;
        }
        if live.is_none() || live != previous {
            self.session_down_bytes = 0;
            self.session_up_bytes = 0;
            self.connections = ConnectionsSnapshot::default();
            self.prev_conn_bytes.clear();
            self.selected_conn_id = None;
        }
        if let Some(v) = self
            .core_status
            .running_version()
            .and_then(CoreVersion::parse_api_version)
        {
            self.core_compatibility = v.compatibility();
        }
        if upgrading {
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
        if self.uptime_secs == next {
            return false;
        }
        self.uptime_secs = next;
        true
    }

    /// Drops foreground tables while preserving totals, routing state and page drafts.
    pub fn release_transient_buffers(&mut self) {
        self.connections.connections = Vec::new();
        self.prev_conn_bytes.clear();
        self.selected_conn_id = None;
        self.conn_paused = false;
        self.logs = VecDeque::new();
        self.log_paused = false;
        self.dns_results = Vec::new();
        self.rule_providers.providers.clear();
        self.statistics.proxies.clear();
    }

    /// Keep at most one rule so a snapshot without a fallback stays distinct from missing rules.
    #[must_use]
    pub fn popover_snapshot(&self) -> Self {
        let take_tail = |src: &VecDeque<u64>| -> VecDeque<u64> {
            let skip = src.len().saturating_sub(POPOVER_SPARKLINE_HISTORY_CAPACITY);
            src.iter().skip(skip).copied().collect()
        };
        let popover_node_raw_bytes = if !self.connections.connections.is_empty() {
            aggregate_connection_node_bytes(&self.connections)
        } else {
            self.popover_node_raw_bytes.clone()
        };
        let popover_stats = StatsState {
            usage_telemetry_by_sub: self.stats.usage_telemetry_by_sub.clone(),
            ..StatsState::default()
        };
        Self {
            mode: self.mode,
            settings: self.settings.clone(),
            app_update: self.app_update.clone(),
            update_restore: self.update_restore,
            core_status: self.core_status.clone(),
            uptime_secs: self.uptime_secs,
            active_port: self.active_port,
            system_proxy: self.system_proxy.clone(),
            sysproxy_takeover: self.sysproxy_takeover.clone(),
            tun_status: self.tun_status.clone(),
            helper_service: self.helper_service,
            current_down_bps: self.current_down_bps,
            current_up_bps: self.current_up_bps,
            current_proxy_bps: self.current_proxy_bps,
            current_direct_bps: self.current_direct_bps,
            down_history: take_tail(&self.down_history),
            up_history: take_tail(&self.up_history),
            proxy_history: take_tail(&self.proxy_history),
            direct_history: take_tail(&self.direct_history),
            traffic_accounting: self.traffic_accounting.clone(),
            proxies: self.proxies.clone(),
            rules: RulesSnapshot {
                rules: self
                    .primary_rule()
                    .or_else(|| self.rules.rules.first())
                    .cloned()
                    .into_iter()
                    .collect(),
            },
            exit_ip: self.exit_ip.clone(),
            exit_location: self.exit_location.clone(),
            exit_country: self.exit_country.clone(),
            exit_checked_at: self.exit_checked_at,
            exit_pending: self.exit_pending,
            exit_failed: self.exit_failed,
            exit_request: self.exit_request,
            route_revision: self.route_revision,
            stats: popover_stats,
            popover_node_raw_bytes,
            ..Self::empty_popover()
        }
    }

    /// Minimal zero-buffer state used for a dismissed or not-yet-opened popover.
    #[must_use]
    pub fn empty_popover() -> Self {
        Self {
            page: Page::Overview,
            mode: OutboundMode::Rule,
            settings: AppSettings::default(),
            app_version: String::new(),
            app_update: AppUpdateStatus::Idle,
            update_restore: UpdateRestore::Idle,
            focus_app_update: false,
            app_update_confirmed: false,
            core_status: CoreStatus::Stopped,
            core_compatibility: CompatibilityStatus::Supported,
            core_upgrade_progress: None,
            core_update_checking: false,
            capabilities: CoreCapabilities::default(),
            dns_stats: None,
            active_port: None,
            system_proxy: SystemProxyState::Off,
            sysproxy_takeover: None,
            tun_status: TunStatus::Off,
            helper_service: HelperServiceState::NotInstalled,
            config_path_display: String::new(),
            current_down_bps: 0,
            current_up_bps: 0,
            current_proxy_bps: 0,
            current_direct_bps: 0,
            session_down_bytes: 0,
            session_up_bytes: 0,
            down_history: VecDeque::new(),
            up_history: VecDeque::new(),
            proxy_history: VecDeque::new(),
            direct_history: VecDeque::new(),
            traffic_window: TrafficWindow::Wave,
            traffic_accounting: TrafficAccountingSummary::default(),
            client_memory_bytes: None,
            core_memory_bytes: None,
            memory_peak_bytes: 0,
            uptime_secs: 0,
            proxy_dialers: BTreeMap::new(),
            proxies: ProxiesSnapshot::default(),
            statistics: StatisticsSnapshot::default(),
            connections: ConnectionsSnapshot::default(),
            rules: RulesSnapshot::default(),
            system_hosts_rule_count: 0,
            rule_providers: RuleProvidersSnapshot::default(),
            dns_results: Vec::new(),
            dns_answer: None,
            logs: VecDeque::new(),
            exit_ip: None,
            exit_location: None,
            exit_country: None,
            exit_checked_at: None,
            exit_pending: false,
            exit_failed: false,
            exit_request: None,
            route_revision: 0,
            core_update: None,
            selected_group: None,
            proxy_region: RegionFilter::All,
            proxy_sort: ProxySort::ConfigOrder,
            proxy_search: String::new(),
            testing_group: None,
            conn_filter: ConnectionFilter::All,
            conn_search: String::new(),
            conn_paused: false,
            selected_conn_id: None,
            rule_policy_filter: None,
            rule_search: String::new(),
            add_rule_open: false,
            add_rule_draft: String::new(),
            dns_query_draft: String::new(),
            dns_search: String::new(),
            log_level_filter: Some(LogLevel::Info),
            log_search: String::new(),
            log_paused: false,
            add_sub_open: false,
            add_sub_name: String::new(),
            add_sub_source: String::new(),
            sub_importing: false,
            empty_sub_error: None,
            port_draft: String::new(),
            toast: None,
            toast_details_open: false,
            stats: StatsState::default(),
            prev_conn_bytes: BTreeMap::new(),
            popover_node_raw_bytes: Vec::new(),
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

    fn update_memory_peak(&mut self) {
        let total = self.total_memory_bytes();
        if total > self.memory_peak_bytes {
            self.memory_peak_bytes = total;
        }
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
        if self.mode == OutboundMode::Direct {
            return ExitInfo {
                name: "DIRECT".into(),
                badge: self.exit_country.clone().unwrap_or_else(|| "--".into()),
                subtitle: "直连模式 · 不经过代理节点".into(),
                delay_ms: None,
                route_hops: vec!["DIRECT".into()],
                exit_ip: self.exit_ip.clone(),
                location: self.exit_location.clone(),
                stability: None,
            };
        }
        let Some((start, rule)) = self.primary_target() else {
            return ExitInfo {
                name: "—".into(),
                badge: "--".into(),
                subtitle: "暂无主策略".into(),
                delay_ms: None,
                route_hops: Vec::new(),
                exit_ip: self.exit_ip.clone(),
                location: self.exit_location.clone(),
                stability: None,
            };
        };
        let chain = self.proxies.resolve_chain(start);
        let leaf_name = chain.last().cloned().unwrap_or_else(|| start.into());
        let leaf = self.proxies.proxies.get(&leaf_name);
        let badge = if leaf_name.eq_ignore_ascii_case("DIRECT") {
            self.exit_country.clone().unwrap_or_else(|| "--".into())
        } else {
            country_badge(&leaf_name).to_string()
        };
        let subtitle = match leaf_name.as_str() {
            "DIRECT" => "直连 · 不经过代理节点".into(),
            "REJECT" | "REJECT-DROP" => "拒绝连接".into(),
            _ => leaf.map_or_else(
                || "代理节点".into(),
                |node| {
                    let mut parts = vec![node.proxy_type.clone()];
                    if node.udp {
                        parts.push("UDP".into());
                    }
                    parts.join(" · ")
                },
            ),
        };
        let delay_ms = leaf.and_then(ProxyNode::latest_delay_ms);
        let stability = leaf.and_then(ProxyNode::stability_display);
        let mut route_hops = Vec::with_capacity(chain.len() + 1);
        if let Some(kind) = rule {
            route_hops.push(kind.to_ascii_uppercase());
        } else if self.mode == OutboundMode::Global && start != "GLOBAL" {
            route_hops.push("GLOBAL".into());
        }
        route_hops.extend(chain);
        ExitInfo {
            name: leaf_name,
            badge,
            subtitle,
            delay_ms,
            route_hops,
            exit_ip: self.exit_ip.clone(),
            location: self.exit_location.clone(),
            stability,
        }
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
            if self
                .proxy_page_group(preferred)
                .is_some_and(ProxyNode::is_selectable)
            {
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
        let (target, _) = self.primary_target()?;
        self.proxy_page_group(target)
            .filter(|g| g.is_selectable())
            .map(|g| g.name.clone())
    }

    /// Visible strategy groups in the user's manual order for the active subscription.
    #[must_use]
    pub fn ordered_groups(&self) -> Vec<&ProxyNode> {
        self.proxies
            .visible_groups_in(self.settings.proxy_group_order())
    }

    pub fn set_proxy_mode(&mut self, mode: OutboundMode) {
        if self.mode != mode {
            self.mode = mode;
            if mode == OutboundMode::Global || self.selected_group.as_deref() == Some("GLOBAL") {
                self.selected_group = self.default_proxy_group().map(|g| g.name.clone());
                self.proxy_region = RegionFilter::All;
            }
        }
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
        self.primary_group_name()
            .and_then(|name| self.proxy_page_group(&name))
            .or_else(|| self.ordered_groups().into_iter().next())
    }

    #[must_use]
    pub fn selected_proxy_group(&self) -> Option<&ProxyNode> {
        self.selected_group
            .as_deref()
            .and_then(|name| self.proxy_page_group(name))
            .or_else(|| self.default_proxy_group())
    }

    /// Returns the top 5 fastest/preferred options inside the primary selector group for the menubar flyout.
    #[must_use]
    pub fn quick_switch_nodes(&self) -> Vec<QuickSwitchNode> {
        let Some(group_name) = self.primary_group_name() else {
            return Vec::new();
        };
        let Some(group) = self.proxies.proxies.get(&group_name) else {
            return Vec::new();
        };
        let Some(all) = &group.all else {
            return Vec::new();
        };
        let current = group.now.as_deref();
        let mut items: Vec<QuickSwitchNode> = all
            .iter()
            .filter(|name| !matches!(name.as_str(), "DIRECT" | "REJECT"))
            .map(|name| {
                let node = self.proxies.proxies.get(name);
                let is_group = node.is_some_and(ProxyNode::is_group);
                let subtitle = if is_group {
                    node.and_then(|n| n.now.clone())
                } else {
                    node.map(|n| n.proxy_type.clone())
                };
                let delay_ms = if is_group {
                    node.and_then(|n| n.now.as_deref())
                        .and_then(|leaf| self.proxies.proxies.get(leaf))
                        .and_then(ProxyNode::latest_delay_ms)
                } else {
                    node.and_then(ProxyNode::latest_delay_ms)
                };
                let badge = if is_group {
                    "AUTO".into()
                } else {
                    country_badge(name).into()
                };
                QuickSwitchNode {
                    name: name.clone(),
                    subtitle,
                    badge,
                    delay_ms,
                    selected: current == Some(name.as_str()),
                    is_group,
                }
            })
            .collect();
        items.sort_by_key(|item| (!item.is_group, item.delay_ms.unwrap_or(u16::MAX)));
        items.truncate(5);
        items
    }

    /// Top 5 rule hit percentages for the Overview card.
    #[must_use]
    pub fn top_rule_hits(&self) -> Vec<RuleHitSummary> {
        let total = self
            .rules
            .rules
            .iter()
            .fold(0u64, |acc, r| acc.saturating_add(r.extra.hit_count));
        if total == 0 {
            return Vec::new();
        }
        let mut sorted: Vec<&RuleEntry> = self
            .rules
            .rules
            .iter()
            .filter(|r| r.extra.hit_count > 0)
            .collect();
        sorted.sort_by_key(|r| std::cmp::Reverse(r.extra.hit_count));
        sorted
            .into_iter()
            .take(5)
            .map(|r| {
                let pct = ((r.extra.hit_count as f64 / total as f64) * 100.0).round() as u8;
                let rule_text = if r.payload.is_empty() {
                    r.rule_type.clone()
                } else {
                    format!("{},{}", r.rule_type, r.payload)
                };
                RuleHitSummary {
                    rule_text,
                    policy: r.proxy.clone(),
                    pct,
                    muted: r.proxy.eq_ignore_ascii_case("DIRECT"),
                }
            })
            .collect()
    }

    /// Top 5 destination hosts by cumulative bytes across active connections.
    #[must_use]
    pub fn top_hosts(&self) -> Vec<HostTrafficSummary> {
        let mut map: BTreeMap<String, (String, u64)> = BTreeMap::new();
        for conn in &self.connections.connections {
            let host = conn.metadata.display_host().to_string();
            let app = conn.metadata.display_process().to_string();
            let bytes = conn.download.saturating_add(conn.upload);
            let entry = map.entry(host).or_insert((app, 0));
            entry.1 = entry.1.saturating_add(bytes);
        }
        let mut rows: Vec<HostTrafficSummary> = map
            .into_iter()
            .map(|(host, (app, total_bytes))| {
                let badge_char = app
                    .chars()
                    .next()
                    .unwrap_or('?')
                    .to_ascii_uppercase()
                    .to_string();
                HostTrafficSummary {
                    host,
                    app,
                    badge_char,
                    total_bytes,
                }
            })
            .collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.total_bytes));
        rows.truncate(5);
        rows
    }

    /// Top 5 destination hosts aggregated for "Today" (`StatsRange::Today`) with Proxy/Direct/Reject route tags.
    #[must_use]
    pub fn today_top_hosts(&self) -> Vec<TodayHostItem> {
        let today = self.resolved_today_split();
        today
            .top_domains
            .into_iter()
            .take(5)
            .map(|item| {
                let route = classify_rank_item_route(&item);
                TodayHostItem {
                    host: item.name,
                    subtitle: item.subtitle,
                    badge: item.badge,
                    total_bytes: item.bytes,
                    route,
                }
            })
            .collect()
    }

    /// Top 5 rule hits for "Today" ranked strictly by connection count (descending).
    #[must_use]
    pub fn today_top_rule_hits(&self) -> Vec<TodayRuleHitItem> {
        let (mut items, total_connections) = if let Some(fixture) =
            self.stats.split_by_range.get(&StatsRange::Today)
        {
            let rows: Vec<(String, String, u64, u64, TrafficRoute)> = fixture
                .top_rules
                .iter()
                .filter(|r| r.connections > 0)
                .map(|r| {
                    (
                        r.name.clone(),
                        r.subtitle.clone(),
                        r.connections,
                        r.bytes,
                        classify_rank_item_route(r),
                    )
                })
                .collect();
            let sum = rows.iter().fold(0u64, |acc, r| acc.saturating_add(r.2));
            (rows, fixture.new_connections.max(sum))
        } else {
            // Live mode: aggregate directly across all connections so high-connection,
            // low-byte rules are never truncated before sorting by connection count.
            #[derive(Default)]
            struct RuleAcc {
                policy: String,
                conns: u64,
                bytes: u64,
                proxy_bytes: u64,
                direct_bytes: u64,
                proxy_conns: u64,
                direct_conns: u64,
                reject_conns: u64,
            }
            let mut by_rule: BTreeMap<String, RuleAcc> = BTreeMap::new();
            let mut total = 0u64;
            for conn in &self.connections.connections {
                total = total.saturating_add(1);
                let rule_key = if conn.rule_payload.is_empty() {
                    if conn.rule.is_empty() {
                        "MATCH".to_string()
                    } else {
                        conn.rule.clone()
                    }
                } else {
                    format!("{},{}", conn.rule, conn.rule_payload)
                };
                let policy = conn
                    .chains
                    .last()
                    .cloned()
                    .unwrap_or_else(|| "DIRECT".into());
                let bytes = conn.upload.saturating_add(conn.download);
                let (cat, _) = classify_chains(&conn.chains);
                let entry = by_rule.entry(rule_key).or_insert_with(|| RuleAcc {
                    policy,
                    ..RuleAcc::default()
                });
                entry.conns = entry.conns.saturating_add(1);
                entry.bytes = entry.bytes.saturating_add(bytes);
                match cat {
                    TrafficCategory::Proxy => {
                        entry.proxy_bytes = entry.proxy_bytes.saturating_add(bytes);
                        entry.proxy_conns = entry.proxy_conns.saturating_add(1);
                    }
                    TrafficCategory::Direct => {
                        entry.direct_bytes = entry.direct_bytes.saturating_add(bytes);
                        entry.direct_conns = entry.direct_conns.saturating_add(1);
                    }
                    TrafficCategory::Reject => {
                        entry.reject_conns = entry.reject_conns.saturating_add(1);
                    }
                    TrafficCategory::Unattributed => {}
                }
            }
            let rows: Vec<(String, String, u64, u64, TrafficRoute)> = by_rule
                .into_iter()
                .map(|(rule_text, acc)| {
                    let route =
                        if acc.reject_conns > 0 && acc.proxy_conns == 0 && acc.direct_conns == 0 {
                            TrafficRoute::Reject
                        } else if acc.direct_bytes > acc.proxy_bytes
                            || (acc.direct_bytes == acc.proxy_bytes
                                && (acc.direct_conns > acc.proxy_conns
                                    || (acc.direct_conns == acc.proxy_conns
                                        && acc.policy.eq_ignore_ascii_case("DIRECT"))))
                        {
                            TrafficRoute::Direct
                        } else if acc.policy.eq_ignore_ascii_case("REJECT") {
                            TrafficRoute::Reject
                        } else {
                            TrafficRoute::Proxy
                        };
                    (rule_text, acc.policy, acc.conns, acc.bytes, route)
                })
                .collect();
            (rows, total)
        };

        if total_connections == 0 || items.is_empty() {
            return Vec::new();
        }
        items.sort_by(|a, b| {
            b.2.cmp(&a.2)
                .then_with(|| b.3.cmp(&a.3))
                .then_with(|| a.0.cmp(&b.0))
        });
        items
            .into_iter()
            .take(5)
            .map(|(rule_text, policy, connections, _bytes, route)| {
                let pct = ((connections as f64 / total_connections as f64) * 100.0)
                    .round()
                    .clamp(0.0, 100.0) as u8;
                TodayRuleHitItem {
                    rule_text,
                    policy,
                    connections,
                    pct,
                    route,
                }
            })
            .collect()
    }

    /// Counts `(tcp, udp)` active connections.
    #[must_use]
    pub fn tcp_udp_counts(&self) -> (usize, usize) {
        let mut tcp = 0;
        let mut udp = 0;
        for c in &self.connections.connections {
            if c.metadata.network.eq_ignore_ascii_case("udp") {
                udp += 1;
            } else {
                tcp += 1;
            }
        }
        (tcp, udp)
    }

    /// Region counts for the currently selected group's members.
    #[must_use]
    pub fn selected_group_region_counts(&self) -> Vec<(RegionFilter, usize)> {
        let Some(all) = self.selected_proxy_group().and_then(|g| g.all.as_deref()) else {
            return Vec::new();
        };
        let mut by_region = [0usize; crate::types::RegionCode::ORDER.len()];
        for name in all {
            if !self
                .proxies
                .proxies
                .get(name)
                .is_some_and(ProxyNode::is_leaf_node)
            {
                continue;
            }
            match classify_region(name) {
                crate::types::RegionCode::Hk => by_region[0] += 1,
                crate::types::RegionCode::Jp => by_region[1] += 1,
                crate::types::RegionCode::Sg => by_region[2] += 1,
                crate::types::RegionCode::Us => by_region[3] += 1,
                crate::types::RegionCode::Tw => by_region[4] += 1,
                crate::types::RegionCode::Eu => by_region[5] += 1,
                crate::types::RegionCode::Other => {}
            }
        }
        let mut counts = Vec::with_capacity(crate::types::RegionCode::ORDER.len() + 1);
        counts.push((RegionFilter::All, all.len()));
        for (region, count) in crate::types::RegionCode::ORDER.into_iter().zip(by_region) {
            if count > 0 {
                counts.push((RegionFilter::Region(region), count));
            }
        }
        counts
    }

    /// Builds rich deterministic sample state for headless visual verification (`--scene`).
    #[must_use]
    pub fn demo_fixture(theme: ThemePreference, dns_with_caps: bool) -> Self {
        let mut state = Self::default();
        state.settings.theme = theme;
        state.core_status = CoreStatus::Running {
            version: "0.30.0".into(),
            pid: Some(4242),
            started_at_unix: 1_764_640_000,
            under_helper: false,
        };
        state.system_proxy = SystemProxyState::Ours { port: 7890 };
        state.uptime_secs = 3 * 3600 + 12 * 60 + 49;
        state.session_down_bytes = 3_446_711_255;
        state.session_up_bytes = 432_013_312;
        state.client_memory_bytes = Some(94_162_125);
        state.core_memory_bytes = Some(9_227_469);
        state.memory_peak_bytes = 117_440_512;
        state.exit_ip = Some("203.0.113.24".into());
        state.exit_location = Some("日本 · 东京".into());
        state.capabilities = CoreCapabilities {
            statistics: true,
            rules_disable: true,
            rules_reorder: true,
            rules_append: true,
            dns_results: true,
            dns_cache_stats: dns_with_caps,
            dns_fakeip_pool_stats: dns_with_caps,
        };
        if dns_with_caps {
            state.dns_stats = Some(DnsCacheStats {
                entries: 1_842,
                hit_rate_pct: 91.4,
                fakeip_used: 2_841,
                fakeip_capacity: 65_534,
                fakeip_cidr: "198.18.0.0/16".into(),
            });
        }

        // Deterministic 5-minute (300-sample) traffic wave so both 60s and 5m windows render real data.
        let mut seed: u64 = 7;
        let mut next_f = || {
            seed = (seed.wrapping_mul(16_807)) % 2_147_483_647;
            (seed - 1) as f64 / 2_147_483_646.0
        };
        let mut down_hist = VecDeque::with_capacity(TRAFFIC_HISTORY_CAPACITY);
        let mut up_hist = VecDeque::with_capacity(TRAFFIC_HISTORY_CAPACITY);
        let mut proxy_hist = VecDeque::with_capacity(TRAFFIC_HISTORY_CAPACITY);
        let mut direct_hist = VecDeque::with_capacity(TRAFFIC_HISTORY_CAPACITY);
        let mut base = 9.0e6_f64;
        for _ in 0..TRAFFIC_HISTORY_CAPACITY {
            base = (base + (next_f() - 0.48) * 3.0e6).clamp(2.5e6, 16.5e6);
            let d = (base * (0.8 + next_f() * 0.4)) as u64;
            let u = (base * 0.08 * (0.6 + next_f() * 0.8)) as u64;
            let total = d.saturating_add(u);
            let proxy_share = 0.66 + next_f() * 0.16;
            let p_bps = (total as f64 * proxy_share).round() as u64;
            let dir_bps = total.saturating_sub(p_bps);
            down_hist.push_back(d);
            up_hist.push_back(u);
            proxy_hist.push_back(p_bps);
            direct_hist.push_back(dir_bps);
        }
        state.current_down_bps = *down_hist.back().unwrap_or(&13_002_342);
        state.current_up_bps = *up_hist.back().unwrap_or(&966_656);
        state.current_proxy_bps = *proxy_hist.back().unwrap_or(&10_240_000);
        state.current_direct_bps = *direct_hist.back().unwrap_or(&3_728_998);
        state.down_history = down_hist;
        state.up_history = up_hist;
        state.proxy_history = proxy_hist;
        state.direct_history = direct_hist;

        // Nodes and strategy groups
        let node_defs: &[(&str, &str, Option<u16>, bool)] = &[
            ("香港 01", "Shadowsocks", Some(62), true),
            ("香港 02", "Trojan", Some(71), true),
            ("香港 03", "Shadowsocks", Some(58), true),
            ("香港 04", "AnyTLS", Some(184), true),
            ("东京 01", "VLESS", Some(44), true),
            ("东京 02", "Hysteria2", Some(41), true),
            ("东京 03", "VLESS", Some(38), true),
            ("大阪 01", "VMess", Some(96), true),
            ("新加坡 01", "AnyTLS", Some(79), true),
            ("新加坡 02", "Trojan", Some(88), true),
            ("新加坡 03", "Shadowsocks", None, false),
            ("洛杉矶 01", "Hysteria2", Some(162), true),
            ("圣何塞 02", "Snell", Some(148), true),
            ("纽约 03", "VLESS", Some(231), true),
            ("台北 01", "VMess", Some(67), true),
            ("台北 02", "Trojan", Some(73), true),
            ("伦敦 01", "WireGuard", Some(212), true),
            ("法兰克福 01", "VLESS", Some(198), true),
        ];
        let all_names: Vec<String> = node_defs.iter().map(|(n, ..)| (*n).into()).collect();
        for &(name, kind, delay, alive) in node_defs {
            let history = match delay {
                Some(ms) => vec![
                    DelayHistoryEntry {
                        time: "2026-12-02T12:25:00Z".into(),
                        delay: ms,
                    },
                    DelayHistoryEntry {
                        time: "2026-12-02T12:26:00Z".into(),
                        delay: ms,
                    },
                    DelayHistoryEntry {
                        time: "2026-12-02T12:27:00Z".into(),
                        delay: ms,
                    },
                ],
                None => vec![DelayHistoryEntry {
                    time: "2026-12-02T12:27:00Z".into(),
                    delay: 0,
                }],
            };
            state.proxies.proxies.insert(
                name.into(),
                ProxyNode {
                    name: name.into(),
                    proxy_type: kind.into(),
                    alive,
                    history,
                    udp: true,
                    delay,
                    ..Default::default()
                },
            );
        }
        let mut selector_members = vec!["自动选择".into(), "故障转移".into()];
        selector_members.extend(all_names.iter().cloned());
        let group_defs: &[(&str, &str, &str, Vec<String>)] = &[
            ("节点选择", "Selector", "自动选择", selector_members),
            ("自动选择", "URLTest", "东京 03", all_names.clone()),
            ("故障转移", "Fallback", "香港 01", all_names.clone()),
            ("OpenAI", "Selector", "洛杉矶 01", all_names.clone()),
            ("流媒体", "Selector", "新加坡 01", all_names.clone()),
            (
                "国内直连",
                "Selector",
                "DIRECT",
                vec!["DIRECT".into(), "节点选择".into()],
            ),
            (
                "兜底",
                "Selector",
                "节点选择",
                vec!["节点选择".into(), "DIRECT".into()],
            ),
        ];
        for (name, kind, now, members) in group_defs {
            state.proxies.proxies.insert(
                (*name).into(),
                ProxyNode {
                    name: (*name).into(),
                    proxy_type: (*kind).into(),
                    alive: true,
                    all: Some(members.clone()),
                    now: Some((*now).into()),
                    ..Default::default()
                },
            );
        }
        state.proxies.proxies.insert(
            "DIRECT".into(),
            ProxyNode {
                name: "DIRECT".into(),
                proxy_type: "Direct".into(),
                alive: true,
                ..Default::default()
            },
        );
        state.selected_group = Some("自动选择".into());

        // Connections
        let conn_defs = [
            (
                "c1",
                "rr3---sn-a5mekn.googlevideo.com",
                443,
                "Chrome",
                "/Applications/Google Chrome.app",
                "TCP",
                "GEOSITE",
                "youtube",
                vec!["东京 03", "自动选择", "节点选择"],
                1_417_339_207u64,
                14_000_000u64,
                6_200_000u64,
                84_000u64,
                "198.18.0.14",
            ),
            (
                "c2",
                "chatgpt.com",
                443,
                "Safari",
                "/Applications/Safari.app",
                "TCP",
                "DOMAIN-SUFFIX",
                "openai.com",
                vec!["洛杉矶 01", "OpenAI"],
                171_547_033,
                6_815_744,
                2_715_811,
                31_744,
                "198.18.0.21",
            ),
            (
                "c3",
                "audio-ak.spotifycdn.com",
                443,
                "Spotify",
                "/Applications/Spotify.app",
                "TCP",
                "GEOSITE",
                "spotify",
                vec!["新加坡 01", "流媒体"],
                283_954_380,
                4_100_000,
                1_420_000,
                18_400,
                "198.18.0.35",
            ),
            (
                "c4",
                "api.telegram.org",
                443,
                "Telegram",
                "/Applications/Telegram.app",
                "TCP",
                "GEOSITE",
                "telegram",
                vec!["东京 03", "自动选择", "节点选择"],
                96_049_561,
                11_200_000,
                512_000,
                42_000,
                "198.18.0.17",
            ),
            (
                "c5",
                "github.com",
                443,
                "Code",
                "/Applications/Visual Studio Code.app",
                "TCP",
                "GEOSITE",
                "github",
                vec!["东京 03", "自动选择", "节点选择"],
                70_988_595,
                9_300_000,
                180_000,
                21_000,
                "198.18.0.23",
            ),
            (
                "c6",
                "www.bilibili.com",
                443,
                "Chrome",
                "/Applications/Google Chrome.app",
                "TCP",
                "GEOIP",
                "CN",
                vec!["DIRECT"],
                58_000_000,
                2_100_000,
                980_000,
                12_000,
                "120.92.78.97",
            ),
            (
                "c7",
                "dns.google",
                443,
                "Chrome",
                "/Applications/Google Chrome.app",
                "UDP",
                "DOMAIN",
                "dns.google",
                vec!["东京 03", "自动选择", "节点选择"],
                1_240_000,
                840_000,
                14_000,
                9_200,
                "8.8.8.8",
            ),
        ];
        state.connections = ConnectionsSnapshot {
            upload_total: state.session_up_bytes,
            download_total: state.session_down_bytes,
            memory: state.core_memory_bytes.unwrap_or(0),
            connections: conn_defs
                .into_iter()
                .map(
                    |(
                        id,
                        host,
                        port,
                        proc_name,
                        proc_path,
                        net,
                        rule,
                        payload,
                        chains,
                        down,
                        up,
                        ds,
                        us,
                        dst_ip,
                    )| {
                        ConnectionEntry {
                            id: id.into(),
                            metadata: ConnectionMetadata {
                                network: net.into(),
                                conn_type: "Mixed".into(),
                                source_ip: "127.0.0.1".into(),
                                destination_ip: dst_ip.into(),
                                source_port: 51037,
                                destination_port: port,
                                host: host.into(),
                                dns_mode: if is_fake_ip(dst_ip) {
                                    "fake-ip".into()
                                } else {
                                    "normal".into()
                                },
                                process: proc_name.into(),
                                process_path: proc_path.into(),
                                sniff_host: host.into(),
                                inbound_name: "Mixed".into(),
                                inbound_port: 7890,
                            },
                            upload: up,
                            download: down,
                            start: "2026-12-02T12:28:00Z".into(),
                            chains: chains.into_iter().map(String::from).collect(),
                            rule: rule.into(),
                            rule_payload: payload.into(),
                            down_speed: ds,
                            up_speed: us,
                        }
                    },
                )
                .collect(),
        };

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
        let rule_defs = [
            (
                "DOMAIN",
                "dns.google",
                "节点选择",
                2_310u64,
                "刚刚",
                false,
                0i64,
            ),
            (
                "DOMAIN-SUFFIX",
                "openai.com",
                "OpenAI",
                18_422,
                "刚刚",
                false,
                0,
            ),
            (
                "DOMAIN-SUFFIX",
                "anthropic.com",
                "OpenAI",
                3_120,
                "2 分钟前",
                false,
                0,
            ),
            ("DOMAIN-KEYWORD", "ads", "REJECT", 9_841, "刚刚", false, 0),
            ("RULE-SET", "openai", "OpenAI", 4_211, "刚刚", false, 86),
            (
                "RULE-SET",
                "streaming",
                "流媒体",
                14_630,
                "刚刚",
                false,
                1_204,
            ),
            (
                "GEOSITE",
                "geolocation-!cn",
                "节点选择",
                46_200,
                "刚刚",
                false,
                0,
            ),
            ("PROCESS-NAME", "Steam", "国内直连", 612, "已停用", true, 0),
            (
                "DOMAIN-SUFFIX",
                "apple.com",
                "DIRECT",
                6_233,
                "刚刚",
                false,
                0,
            ),
            (
                "IP-CIDR",
                "192.168.0.0/16",
                "DIRECT",
                3_402,
                "5 分钟前",
                false,
                0,
            ),
            ("GEOIP", "CN", "DIRECT", 35_110, "刚刚", false, 0),
            ("MATCH", "", "兜底", 7_420, "刚刚", false, 0),
        ];
        state.rules.rules = rule_defs
            .into_iter()
            .enumerate()
            .map(
                |(index, (ty, payload, proxy, hits, hit_at, disabled, size))| RuleEntry {
                    index,
                    rule_type: ty.into(),
                    payload: payload.into(),
                    proxy: proxy.into(),
                    size,
                    extra: RuleExtra {
                        disabled,
                        hit_count: hits,
                        hit_at: hit_at.into(),
                        miss_count: 0,
                        miss_at: String::new(),
                    },
                },
            )
            .collect();

        // DNS answer & records
        state.dns_answer = Some(DnsQueryAnswer {
            name: "chatgpt.com".into(),
            answer: Some("198.18.0.42".into()),
            is_fake_ip: true,
            source: "缓存".into(),
            elapsed_ms: 0.2,
            ttl: Some(598),
        });
        state.dns_results = vec![
            DnsResultEntry {
                name: "chatgpt.com".into(),
                ips: vec!["198.18.0.42".into()],
                from_server: Some("Fake-IP 池".into()),
                ttl: 598,
            },
            DnsResultEntry {
                name: "www.bilibili.com".into(),
                ips: vec!["120.92.78.97".into(), "120.92.78.98".into()],
                from_server: Some("https://223.5.5.5/dns-query".into()),
                ttl: 212,
            },
            DnsResultEntry {
                name: "api.telegram.org".into(),
                ips: vec!["198.18.0.17".into()],
                from_server: Some("Fake-IP 池".into()),
                ttl: 431,
            },
            DnsResultEntry {
                name: "github.com".into(),
                ips: vec!["198.18.0.23".into()],
                from_server: Some("Fake-IP 池".into()),
                ttl: 377,
            },
            DnsResultEntry {
                name: "api.weixin.qq.com".into(),
                ips: vec!["101.91.42.232".into()],
                from_server: Some("https://223.5.5.5/dns-query".into()),
                ttl: 88,
            },
            DnsResultEntry {
                name: "nflxvideo.net".into(),
                ips: vec!["198.18.0.51".into()],
                from_server: Some("Fake-IP 池".into()),
                ttl: 512,
            },
            DnsResultEntry {
                name: "amp-api.music.apple.com".into(),
                ips: vec!["17.253.144.10".into(), "17.253.144.12".into()],
                from_server: Some("https://1.1.1.1/dns-query".into()),
                ttl: 1630,
            },
        ];

        // Logs
        let log_defs = [
            (
                "12:27:53.032",
                LogLevel::Info,
                "tunnel",
                "discord.com:443 匹配 GEOSITE,geolocation-!cn → 节点选择 › 东京 03",
            ),
            (
                "12:27:51.653",
                LogLevel::Info,
                "group::urltest",
                "自动选择 保持 东京 03 (38 ms)，候选 东京 02 41 ms",
            ),
            (
                "12:27:51.472",
                LogLevel::Info,
                "tunnel",
                "www.google.com:443 匹配 GEOSITE,geolocation-!cn → 节点选择 › 东京 03",
            ),
            (
                "12:27:50.320",
                LogLevel::Info,
                "tunnel",
                "api.weixin.qq.com:443 匹配 GEOIP,CN → DIRECT",
            ),
            (
                "12:27:49.716",
                LogLevel::Warning,
                "proxy::ss",
                "新加坡 03 连接超时 (5s)，已标记不可用",
            ),
            (
                "12:27:47.659",
                LogLevel::Info,
                "api",
                "PUT /proxies/节点选择 → 自动选择",
            ),
            (
                "12:27:47.384",
                LogLevel::Error,
                "proxy::trojan",
                "香港 02 TLS 握手失败: certificate has expired",
            ),
            (
                "12:27:45.028",
                LogLevel::Info,
                "tunnel",
                "www.google.com:443 匹配 GEOSITE,geolocation-!cn → 节点选择 › 东京 03",
            ),
            (
                "12:27:44.030",
                LogLevel::Info,
                "tunnel",
                "www.bilibili.com:443 匹配 GEOIP,CN → DIRECT",
            ),
            (
                "12:27:43.726",
                LogLevel::Info,
                "tunnel",
                "registry.npmjs.org:443 匹配 GEOSITE,geolocation-!cn → 节点选择 › 东京 03",
            ),
        ];
        for (idx, (ts, lv, module, msg)) in log_defs.into_iter().enumerate() {
            state.logs.push_back(LogEntry {
                id: idx as u64 + 1,
                timestamp: ts.into(),
                level: lv,
                module: module.into(),
                message: msg.into(),
            });
        }

        // Subscriptions
        state.settings.active_subscription_id = Some("nebula".into());
        state.settings.subscriptions = vec![
            SubscriptionMeta {
                id: "nebula".into(),
                name: "Nebula Cloud".into(),
                kind: SubscriptionKind::Remote,
                source_label: "https://sub.nebula.example".into(),
                has_local_source: false,
                node_count: 18,
                used_bytes: Some(73_229_192_397),
                total_bytes: Some(214_748_364_800),
                expire_date: Some("2027-03-18".into()),
                updated_label: Some("12 分钟前更新".into()),
                updated_at_unix: None,
                userinfo_synced_at_unix: None,
                usage_sync_error: None,
                display_number: None,
            },
            SubscriptionMeta {
                id: "backup-local".into(),
                name: "Backup · 自建".into(),
                kind: SubscriptionKind::LocalFile,
                source_label: "backup.yaml".into(),
                has_local_source: true,
                node_count: 4,
                used_bytes: None,
                total_bytes: None,
                expire_date: None,
                updated_label: Some("已关联源文件".into()),
                updated_at_unix: None,
                userinfo_synced_at_unix: None,
                usage_sync_error: None,
                display_number: None,
            },
        ];

        // Stats fixture (split-routing 4 windows + usage telemetry + local estimate config for backup-local)
        state.stats = StatsState::demo_fixture();
        *state.settings.usage_estimate_mut(Some("backup-local")) = StatsUsageConfig {
            quota_bytes: Some(200 * 1_073_741_824),
            reset_day: 1,
            auto_parse_multiplier: true,
            ..StatsUsageConfig::default()
        };

        state
    }
}

fn classify_rank_item_route(item: &crate::stats::SplitRankItem) -> TrafficRoute {
    if (item.blocked_count > 0 && item.proxy_bytes == 0 && item.direct_bytes == 0)
        || item.badge.eq_ignore_ascii_case("RJ")
        || item.subtitle.eq_ignore_ascii_case("REJECT")
        || item.name.eq_ignore_ascii_case("REJECT")
    {
        return TrafficRoute::Reject;
    }
    if item.direct_bytes > item.proxy_bytes
        || (item.direct_bytes == 0
            && item.proxy_bytes == 0
            && (item.badge.eq_ignore_ascii_case("CN")
                || item.subtitle.eq_ignore_ascii_case("DIRECT")
                || item.name.eq_ignore_ascii_case("DIRECT")))
    {
        return TrafficRoute::Direct;
    }
    TrafficRoute::Proxy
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
    fn connections_snapshot_memory_does_not_clobber_dual_phys_footprint() {
        let mut state = AppState::default();
        state.apply_event(BackendEvent::CoreStatus(running_status(Some(4242))));
        state.apply_event(BackendEvent::ProcessMemory(ProcessMemorySnapshot {
            client_bytes: Some(94_162_125),
            core_bytes: Some(9_227_469),
        }));

        state.apply_event(BackendEvent::Connections(ConnectionsSnapshot {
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
    fn global_proxy_group_is_pinned_outside_saved_order_and_tracks_mode_and_snapshots() {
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
        state.apply_event(BackendEvent::Proxies(snapshot.clone()));
        assert!(state.global_proxy_group().is_none());
        state.apply_event(BackendEvent::Config(CoreConfigSnapshot {
            mode: "global".into(),
            ..Default::default()
        }));
        assert_eq!(state.selected_group.as_deref(), Some("GLOBAL"));
        assert!(state.ordered_groups().iter().all(|g| g.name != "GLOBAL"));
        assert_eq!(
            state.selected_group_region_counts(),
            [
                (RegionFilter::All, 3),
                (RegionFilter::Region(crate::RegionCode::Hk), 1),
            ]
        );
        state.selected_group = Some("OpenAI".into());
        state.apply_event(BackendEvent::Proxies(snapshot.clone()));
        assert_eq!(state.selected_group.as_deref(), Some("OpenAI"));
        snapshot.proxies.get_mut("OpenAI").unwrap().hidden = Some(true);
        state.apply_event(BackendEvent::Proxies(snapshot));
        assert_eq!(state.selected_group.as_deref(), Some("GLOBAL"));
        state.set_proxy_mode(OutboundMode::Rule);
        assert_eq!(state.selected_group.as_deref(), Some("兜底"));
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

        let fallback = Port::try_new(17890).expect("valid port");
        state.apply_event(BackendEvent::ActivePort(fallback));
        assert_eq!(state.active_mixed_port(), fallback);
        assert_eq!(state.port_draft, "17890");
        assert_eq!(
            state.settings.mixed_port,
            Port::DEFAULT_MIXED,
            "temporary fallback active port must not mutate saved settings.mixed_port"
        );

        // Live core config snapshot reporting the fallback mixed port must ALSO preserve saved settings.mixed_port.
        state.apply_event(BackendEvent::Config(CoreConfigSnapshot {
            mixed_port: 17890,
            allow_lan: false,
            mode: "rule".into(),
            log_level: "info".into(),
            ..CoreConfigSnapshot::default()
        }));
        assert_eq!(state.active_mixed_port(), fallback);
        assert_eq!(state.port_draft, "17890");
        assert_eq!(
            state.settings.mixed_port,
            Port::DEFAULT_MIXED,
            "BackendEvent::Config must not overwrite saved settings.mixed_port with runtime fallback port"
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
    fn release_transient_buffers_clears_and_shrinks_while_preserving_totals_and_drafts() {
        let mut state = AppState::demo_fixture(ThemePreference::Dark, true);
        state.dns_query_draft = "openai.com".into();
        state.add_rule_draft = "DOMAIN-SUFFIX,rust-lang.org,节点选择".into();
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
        assert_eq!(state.dns_query_draft, "openai.com");
        assert_eq!(state.add_rule_draft, "DOMAIN-SUFFIX,rust-lang.org,节点选择");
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
    fn release_transient_buffers_resets_paused_flags_and_selection_for_reopen() {
        let mut state = AppState::demo_fixture(ThemePreference::Dark, true);
        let fresh_conns = state.connections.clone();
        let fresh_logs: Vec<LogEntry> = state.logs.iter().cloned().collect();
        let first_id = fresh_conns.connections[0].id.clone();

        state.conn_paused = true;
        state.log_paused = true;
        state.selected_conn_id = Some(first_id);

        state.release_transient_buffers();

        assert!(!state.conn_paused);
        assert!(!state.log_paused);
        assert!(state.selected_conn_id.is_none());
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
        state.selected_conn_id = Some("old".into());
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
        assert!(state.selected_conn_id.is_none());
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
        state.selected_conn_id = Some("live".into());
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
        assert_eq!(state.selected_conn_id.as_deref(), Some("live"));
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
        assert!(state.selected_conn_id.is_none());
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
    fn core_stop_and_restart_clear_stale_connections_selection_and_session_totals() {
        let mut state = AppState::default();
        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.30.0".into(),
            pid: Some(10),
            started_at_unix: 1_000,
            under_helper: false,
        }));
        state.apply_event(BackendEvent::Connections(ConnectionsSnapshot {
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
        state.selected_conn_id = Some("c1".into());
        assert_eq!(state.connections.connections.len(), 1);
        assert_eq!(state.session_down_bytes, 5_000);

        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Stopped));
        assert!(state.connections.connections.is_empty());
        assert!(state.prev_conn_bytes.is_empty());
        assert!(state.selected_conn_id.is_none());
        assert_eq!((state.session_up_bytes, state.session_down_bytes), (0, 0));

        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.30.0".into(),
            pid: Some(20),
            started_at_unix: 2_000,
            under_helper: false,
        }));
        state.apply_event(BackendEvent::Connections(ConnectionsSnapshot {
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
        state.selected_conn_id = Some("c2".into());
        state.apply_event(BackendEvent::CoreStatus(CoreStatus::Running {
            version: "0.30.0".into(),
            pid: Some(21),
            started_at_unix: 2_010,
            under_helper: false,
        }));
        assert!(state.connections.connections.is_empty());
        assert!(state.prev_conn_bytes.is_empty());
        assert!(state.selected_conn_id.is_none());
        assert_eq!((state.session_up_bytes, state.session_down_bytes), (0, 0));
    }

    #[test]
    fn connection_pause_resume_rebaselines_without_multi_second_speed_spike() {
        let mut state = AppState::default();
        let snap = |up, down| ConnectionsSnapshot {
            upload_total: up,
            download_total: down,
            memory: 0,
            connections: vec![ConnectionEntry {
                id: "c1".into(),
                upload: up,
                download: down,
                chains: vec!["HK-01".into()],
                ..Default::default()
            }],
        };

        state.apply_event(BackendEvent::Connections(snap(100, 1_000)));
        state.apply_event(BackendEvent::Connections(snap(150, 1_500)));
        assert_eq!(state.connections.connections[0].up_speed, 50);
        assert_eq!(state.connections.connections[0].down_speed, 500);

        state.conn_paused = true;
        state.apply_event(BackendEvent::Connections(snap(10_000, 100_000)));
        assert_eq!(state.connections.connections[0].download, 1_500);

        state.conn_paused = false;
        state.apply_event(BackendEvent::Connections(snap(10_500, 105_000)));
        assert_eq!(state.connections.connections[0].up_speed, 0);
        assert_eq!(state.connections.connections[0].down_speed, 0);

        state.apply_event(BackendEvent::Connections(snap(10_600, 105_800)));
        assert_eq!(state.connections.connections[0].up_speed, 100);
        assert_eq!(state.connections.connections[0].down_speed, 800);
    }
}
