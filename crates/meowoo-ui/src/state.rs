//! UI state wrapper (holds pure `AppState`, Rune `TextEdit` controllers, IPC UI bridge,
//! and thin single-window host control for `meowoo-window`).

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, TrySendError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use meowoo_model::format::format_bytes;
use meowoo_model::{
    AppSettings, AppState, BackendEvent, CoreStatus, OutboundMode, Page, ResolvedUsageView,
    SubscriptionKind, SubscriptionMeta, SubscriptionPreview, SystemProxyState, ThemePreference,
    ToastLevel, ToastNotice, TrafficSample, TrafficWindow, USAGE_ALERT_THRESHOLDS, UiCommand,
    UsageCalibration, UsagePreferences, UsageSourceState, format_system_proxy_bypass_for_editor,
};
use rune::{AppHandle, TextEdit, Tx};

const TOAST_AUTO_DISMISS: Duration = Duration::from_millis(4500);

pub type WakeFn = Box<dyn Fn() + Send + Sync>;
pub type WakerRegistrar = Box<dyn FnOnce(WakeFn) + Send>;
pub type ReadyCallback = Box<dyn FnOnce() + Send>;
pub type QuitCallback = Box<dyn Fn() + Send + Sync>;

/// Non-Rune channel bundle connecting the Tokio backend actor to the Rune UI loop.
pub struct UiBridge {
    pub command_tx: SyncSender<UiCommand>,
    pub event_rx: Receiver<BackendEvent>,
    pub on_waker_ready: Option<WakerRegistrar>,
    pub on_ready: Option<ReadyCallback>,
    pub on_quit: Option<QuitCallback>,
}

/// Out-of-band window lifecycle commands pushed from the resident `meowoo` daemon over `ui.sock`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowControl {
    /// Raise and focus the main window, optionally navigating to `page`.
    FocusMain { page: Option<Page> },
    /// Exit the thin UI window process cleanly without sending `UiCommand::Quit` to the daemon.
    ShutdownWindow,
}

/// Thin single-window host handle used by `meowoo-window` (tray & backend live in resident `meowoo`).
pub(crate) struct WindowHost {
    pub main_handle: AppHandle<UiState>,
}

/// Deterministic traffic tick used solely by headless verification scenes (`overview-5m-*live`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct SceneRateTick {
    pub at_secs: f64,
    pub down_bps: u64,
    pub up_bps: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VisibilitySync {
    Idle,
    Sent,
    PendingRetry,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubscriptionFormErrorField {
    Name,
    Source,
}

pub(crate) fn next_request_id() -> u64 {
    static NEXT_REQUEST: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
    (u64::from(std::process::id()) << 32)
        | u64::from(NEXT_REQUEST.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

struct PendingUsageSave {
    request_id: u64,
    subscription_id: String,
    preferences: Option<UsagePreferences>,
}

pub(crate) struct PendingRule {
    pub request_id: u64,
    pub draft: String,
    pub subscription_id: Option<String>,
    pub submitted_at: Instant,
}

/// Top-level Rune window state for `meowoo-window`.
pub struct UiState {
    pub app: AppState,
    pub(crate) exit_stability: crate::exit_stability::ExitStability,
    pub bridge: Option<UiBridge>,
    pub(crate) window_host: Option<WindowHost>,
    pub(crate) window_control_rx: Option<Receiver<WindowControl>>,
    /// Set on window close or daemon `Shutdown` so `on_quit` never sends `UiCommand::Quit`.
    pub(crate) exiting_window_only: bool,
    /// Prevents sending duplicate `UiCommand::Quit` frames on `Cmd+Q` followed by `on_quit`.
    pub(crate) quit_command_sent: bool,
    /// Renders the headless-only macOS menubar flyout scene when enabled (e.g. `--scene menubar`).
    pub menubar_only: bool,
    /// Timestamp when the current toast appeared, used to auto-dismiss `Info`/`Success` notices.
    pub toast_shown_at: Option<Instant>,
    /// Deterministic headless scene traffic ticks (`overview-5m-live`).
    pub(crate) scene_rate_ticks: VecDeque<SceneRateTick>,
    /// Set when the backend has spawned the detached updater helper and requests clean window exit.
    pub(crate) pending_quit_for_update: bool,
    pub(crate) backend_disconnected: bool,
    visibility_sync: VisibilitySync,
    page_sync_pending: bool,
    pub(crate) overview_data_rev: u64,
    pub(crate) chain_target: Option<String>,
    pub(crate) chain_expanded: bool,
    pub(crate) chain_editor: Option<crate::pages::chains::ChainEditor>,
    pub(crate) chain_search: TextEdit,

    // Rune text-edit controllers synchronized with `app` filter/input fields.
    pub proxy_search_edit: TextEdit,
    pub(crate) node_filter: crate::pages::proxies::NodeFilter,
    pub(crate) proxy_names_expanded: bool,
    pub(crate) focus_proxy_group: bool,
    pub conn_search_edit: TextEdit,
    pub rule_search_edit: TextEdit,
    pub add_rule_edit: TextEdit,
    pub dns_query_edit: TextEdit,
    pub dns_search_edit: TextEdit,
    pub(crate) dns_limit: usize,
    pub log_search_edit: TextEdit,
    pub conn_limit: usize,
    pub confirm_connections: Option<(Vec<String>, usize)>,
    pub log_limit: usize,
    pub log_expanded: Option<u64>,
    pub frozen_logs: Option<VecDeque<meowoo_model::LogEntry>>,
    pub privacy_unconfirmed: bool,
    pending_selections: usize,
    last_selection: Instant,
    pub site_request: Option<(u64, String)>,
    pub site_report: Option<meowoo_model::diagnosis::SiteDiagnosis>,
    pub(crate) pending_rule: Option<PendingRule>,
    pub rule_limit: usize,
    pub port_edit: TextEdit,
    /// Inline validation error for the Settings mixed-port input (`set-port-in`).
    pub port_error: Option<String>,
    pub sysproxy_bypass_open: bool,
    pub sysproxy_bypass_edit: TextEdit,
    /// Inline validation error for the Settings system-proxy bypass form (`set-sysproxy-bypass-form`).
    pub sysproxy_bypass_error: Option<String>,
    pub sub_name_edit: TextEdit,
    pub sub_source_edit: TextEdit,
    sub_request: Option<u64>,
    pub(crate) sub_preview: Option<SubscriptionPreview>,
    pub(crate) imported_sub_id: Option<String>,
    pub(crate) sub_switch_pending: bool,
    pub(crate) sub_proxy_pending: bool,
    pub(crate) sub_more_id: Option<String>,
    pub(crate) sub_delete_id: Option<String>,
    pub editing_sub_id: Option<String>,
    pub sub_edit_name_edit: TextEdit,
    pub sub_edit_source_edit: TextEdit,
    pub sub_edit_loaded_source: Option<String>,
    pub sub_edit_source_dirty: bool,
    pub sub_edit_saving: bool,
    pub sub_edit_error: Option<String>,
    pub sub_edit_error_field: Option<SubscriptionFormErrorField>,
    pub sub_edit_session: u64,
    pub sub_edit_active_session: Option<u64>,
    pub sub_edit_inflight: VecDeque<(String, u64)>,

    pub stats_config_modal_open: bool,
    /// Pinned target subscription ID captured when opening the modal so background deletions cannot redirect saves.
    pub stats_modal_target_sub_id: Option<String>,
    pub stats_modal_quota_edit: TextEdit,
    pub stats_modal_reset_edit: TextEdit,
    pub stats_modal_zone_edit: TextEdit,
    pub stats_modal_auto_mult: bool,
    pub stats_modal_alerts_enabled: bool,
    pub stats_modal_system_notifications: bool,
    pub stats_modal_thresholds: Vec<u8>,
    pub stats_modal_error: Option<String>,
    pub stats_calibrate_edit: TextEdit,
    pub stats_calibrate_error: Option<String>,
    /// Subscription ID currently undergoing a real remote `SyncSubscriptionUsage` probe.
    pub(crate) usage_sync: Option<(u64, String)>,
    pending_usage_save: Option<PendingUsageSave>,
    pub stats_usage_details_expanded: bool,

    /// Proxies-page strategy group held by a press or being dragged into a new place.
    pub group_drag: Option<GroupDrag>,
    /// A group drag just dropped: the release's own `on_press` (queued after the drag's `Up`)
    /// must not select the row. Cleared by the next press-down.
    pub(crate) group_drop_swallows_press: bool,

    pub(crate) traffic_wave_phase: f32,
    pub(crate) traffic_wave_proxy_amp: f32,
    pub(crate) traffic_wave_direct_amp: f32,
    pub(crate) traffic_wave_last_clock: Option<f64>,
}

fn apply_optimistic_command(app: &mut AppState, cmd: &UiCommand) {
    match cmd {
        UiCommand::SetMode(m) => app.set_proxy_mode(*m),
        UiCommand::ToggleSystemProxy => {
            app.sysproxy_takeover = None;
            app.system_proxy = if app.system_proxy.is_ours() {
                SystemProxyState::Off
            } else {
                SystemProxyState::Ours {
                    port: app.active_mixed_port().get(),
                }
            };
        }
        UiCommand::ForceTakeoverSystemProxy => {
            app.sysproxy_takeover = None;
            app.system_proxy = SystemProxyState::Ours {
                port: app.active_mixed_port().get(),
            };
        }
        UiCommand::SelectProxy { group, node, .. } => {
            if let Some(g) = app.proxies.proxies.get_mut(group) {
                g.now = Some(node.clone());
            }
        }
        UiCommand::ToggleRule {
            index, disabled, ..
        } => {
            if *index >= app.system_hosts_rule_count
                && let Some(r) = app.rules.rules.get_mut(*index)
            {
                r.extra.disabled = *disabled;
            }
        }
        UiCommand::ReorderRule { from, to, .. } => {
            let len = app.rules.rules.len();
            if *from >= app.system_hosts_rule_count
                && *to >= app.system_hosts_rule_count
                && *from < len
                && *to < len
                && from != to
            {
                let item = app.rules.rules.remove(*from);
                app.rules.rules.insert(*to, item);
                for (i, r) in app.rules.rules.iter_mut().enumerate() {
                    r.index = i;
                }
            }
        }
        UiCommand::CloseConnection(id) => {
            app.connections.connections.retain(|c| &c.id != id);
        }
        UiCommand::CloseConnections(ids) => {
            let closing: std::collections::HashSet<_> = ids.iter().collect();
            app.connections
                .connections
                .retain(|c| !closing.contains(&c.id));
            if app
                .selected_conn_id
                .as_ref()
                .is_some_and(|id| closing.contains(id))
            {
                app.selected_conn_id = None;
            }
        }
        UiCommand::RefreshExit => {
            app.invalidate_exit();
            app.exit_pending = true;
        }
        UiCommand::CloseAllConnections => {
            app.connections.connections.clear();
        }
        UiCommand::SetAllowLan(v) => app.settings.allow_lan = *v,
        UiCommand::SetSystemProxyBypass(entries) => {
            app.settings.system_proxy_bypass = entries.clone();
        }
        UiCommand::SetDnsStrategy(strategy) => app.settings.dns_strategy = *strategy,
        UiCommand::SetIpv6(v) => app.settings.ipv6 = *v,
        UiCommand::SetDnsMode(m) => app.settings.dns_mode = *m,
        UiCommand::SetDnsUpstream(u) => app.settings.dns_upstream = u.clone(),
        UiCommand::SetLogLevel(l) => app.settings.log_level = *l,
        UiCommand::SetLaunchAtLogin(v) => app.settings.launch_at_login = *v,
        UiCommand::SetAutoCheckAppUpdate(v) => app.settings.auto_check_app_update = *v,
        UiCommand::SetUpdateChannel(ch) => app.select_update_channel(*ch),
        UiCommand::SwitchSubscription(id) => {
            app.settings.active_subscription_id = Some(id.clone());
        }
        UiCommand::EditSubscription {
            id,
            name,
            source: None,
        } => {
            app.settings.rename_subscription(id, name.clone());
        }
        UiCommand::SetPrivacyMode(enabled) => app.settings.privacy_mode = *enabled,
        UiCommand::SetTheme(theme) => app.settings.theme = *theme,
        UiCommand::SetWindowMaterial(material) => app.settings.window_material = *material,
        UiCommand::SetManualExitCheck(manual) => app.settings.manual_exit_check = *manual,
        UiCommand::SetProxyGroupOrder {
            subscription_id,
            order,
        } if *subscription_id == app.settings.active_subscription_id => {
            app.settings.set_proxy_group_order(order.clone())
        }
        UiCommand::ToggleFavoriteNode {
            subscription_id,
            node,
        } if *subscription_id == app.settings.active_subscription_id => {
            app.settings.toggle_favorite_node(node)
        }
        UiCommand::DeleteSubscription(id) => app.settings.delete_subscription(id),
        _ => {}
    }
}

fn event_affects_overview_panels(ev: &BackendEvent) -> bool {
    match ev {
        BackendEvent::CoreStatus(_)
        | BackendEvent::CoreUpgradeStage(_)
        | BackendEvent::TrafficAccounting(_)
        | BackendEvent::ProcessMemory(_)
        | BackendEvent::Statistics(_)
        | BackendEvent::ProxyDialers(_)
        | BackendEvent::Proxies(_)
        | BackendEvent::Connections(_)
        | BackendEvent::Rules(_)
        | BackendEvent::GroupDelayTesting { .. }
        | BackendEvent::LogsBatch(_)
        | BackendEvent::Config(_)
        | BackendEvent::Settings(_)
        | BackendEvent::ActivePort(_)
        | BackendEvent::PrivacyMode { .. }
        | BackendEvent::RouteChanged { .. }
        | BackendEvent::ExitChecking(_)
        | BackendEvent::ExitIp { .. }
        | BackendEvent::Subscriptions(..) => true,
        BackendEvent::SiteDiagnosis(_)
        | BackendEvent::RuleSaved { .. }
        | BackendEvent::Capabilities { .. }
        | BackendEvent::Traffic(_)
        | BackendEvent::RuleProviders(_)
        | BackendEvent::DnsResults(_)
        | BackendEvent::DnsQueryAnswer(_)
        | BackendEvent::SystemProxy(_)
        | BackendEvent::SystemProxyTakeoverRequired(_)
        | BackendEvent::Tun(_)
        | BackendEvent::HelperService(_)
        | BackendEvent::CoreUpdateChecked(_)
        | BackendEvent::CoreUpdateChecking(_)
        | BackendEvent::CoreUpgradeProgress { .. }
        | BackendEvent::AppUpdateStatus(_)
        | BackendEvent::UpdateRestore(_)
        | BackendEvent::RequestAppQuitForUpdate
        | BackendEvent::SubscriptionPreview { .. }
        | BackendEvent::UsagePreferencesSaved { .. }
        | BackendEvent::SubscriptionUsageSyncFinished { .. }
        | BackendEvent::SubscriptionImportResult { .. }
        | BackendEvent::SubscriptionImportFinished { .. }
        | BackendEvent::SubscriptionSourceLoaded { .. }
        | BackendEvent::SubscriptionEditFinished { .. }
        | BackendEvent::ConfigPath(_)
        | BackendEvent::SystemHostsRuleCount(_)
        | BackendEvent::Toast(_) => false,
    }
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Points the pointer travels before a press on a group row becomes a drag.
const GROUP_DRAG_SLOP: f32 = 4.0;

/// A strategy group row held on the Proxies page: a press until it travels
/// [`GROUP_DRAG_SLOP`], then a drag carrying it from index `from` to `to`, rows `pitch` apart.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GroupDrag {
    pub from: usize,
    pub to: usize,
    pub dy: f32,
    pub pitch: f32,
    pub dragging: bool,
}

impl GroupDrag {
    #[must_use]
    pub fn press(index: usize) -> Self {
        Self {
            from: index,
            to: index,
            dy: 0.0,
            pitch: 1.0,
            dragging: false,
        }
    }

    /// The pointer is `dy` from the press; rows are `row_h` tall with `gap` between them.
    pub fn follow(&mut self, count: usize, dy: f32, row_h: f32, gap: f32) {
        if !self.dragging {
            if dy.abs() < GROUP_DRAG_SLOP {
                return;
            }
            self.dragging = true;
            self.pitch = (row_h + gap).max(1.0);
        }
        self.dy = dy;
        let max = count.saturating_sub(1) as f32;
        self.to = (self.from as f32 + (dy / self.pitch).round()).clamp(0.0, max) as usize;
    }

    /// How far row `index` sits from its place: the dragged row follows the pointer and the
    /// rows between its place and the target step toward the gap it left.
    #[must_use]
    pub fn shift(&self, index: usize) -> f32 {
        if !self.dragging {
            0.0
        } else if index == self.from {
            self.dy
        } else if self.from < index && index <= self.to {
            -self.pitch
        } else if self.to <= index && index < self.from {
            self.pitch
        } else {
            0.0
        }
    }
}

impl UiState {
    #[must_use]
    pub fn new(app: AppState, bridge: Option<UiBridge>) -> Self {
        let dns_query_edit = TextEdit::new(&app.dns_query_draft);
        let port_edit = TextEdit::new(&app.port_draft);
        let sysproxy_bypass_edit = TextEdit::new(format_system_proxy_bypass_for_editor(
            &app.settings.system_proxy_bypass,
        ));
        let wave_active = app.core_is_serving();
        let traffic_wave_proxy_amp =
            crate::chart::target_traffic_wave_amplitude(app.current_proxy_bps, wave_active, 7.0);
        let traffic_wave_direct_amp =
            crate::chart::target_traffic_wave_amplitude(app.current_direct_bps, wave_active, 2.5);
        Self {
            app,
            exit_stability: Default::default(),
            bridge,
            window_host: None,
            window_control_rx: None,
            exiting_window_only: false,
            quit_command_sent: false,
            menubar_only: false,
            toast_shown_at: None,
            scene_rate_ticks: VecDeque::new(),
            pending_quit_for_update: false,
            backend_disconnected: false,
            visibility_sync: VisibilitySync::Idle,
            page_sync_pending: false,
            overview_data_rev: 0,
            chain_target: None,
            chain_expanded: false,
            chain_editor: None,
            chain_search: TextEdit::new(""),
            proxy_search_edit: TextEdit::new(""),
            node_filter: Default::default(),
            proxy_names_expanded: false,
            focus_proxy_group: false,
            conn_search_edit: TextEdit::new(""),
            rule_search_edit: TextEdit::new(""),
            add_rule_edit: TextEdit::new(""),
            dns_query_edit,
            dns_search_edit: TextEdit::new(""),
            dns_limit: crate::pages::dns::RECORD_PAGE_SIZE,
            log_search_edit: TextEdit::new(""),
            conn_limit: 120,
            confirm_connections: None,
            log_limit: 150,
            log_expanded: None,
            frozen_logs: None,
            privacy_unconfirmed: false,
            pending_selections: 0,
            last_selection: Instant::now(),
            site_request: None,
            site_report: None,
            pending_rule: None,
            rule_limit: 150,
            port_edit,
            port_error: None,
            sysproxy_bypass_open: false,
            sysproxy_bypass_edit,
            sysproxy_bypass_error: None,
            sub_name_edit: TextEdit::new(""),
            sub_source_edit: TextEdit::new("").secure(),
            sub_request: None,
            sub_preview: None,
            imported_sub_id: None,
            sub_switch_pending: false,
            sub_proxy_pending: false,
            sub_more_id: None,
            sub_delete_id: None,
            editing_sub_id: None,
            sub_edit_name_edit: TextEdit::new(""),
            sub_edit_source_edit: TextEdit::new("").secure(),
            sub_edit_loaded_source: None,
            sub_edit_source_dirty: false,
            sub_edit_saving: false,
            sub_edit_error: None,
            sub_edit_error_field: None,
            sub_edit_session: 0,
            sub_edit_active_session: None,
            sub_edit_inflight: VecDeque::new(),
            stats_config_modal_open: false,
            stats_modal_target_sub_id: None,
            stats_modal_quota_edit: TextEdit::new("200"),
            stats_modal_reset_edit: TextEdit::new("1"),
            stats_modal_zone_edit: TextEdit::new("+00:00"),
            stats_modal_auto_mult: true,
            stats_modal_alerts_enabled: true,
            stats_modal_system_notifications: false,
            stats_modal_thresholds: USAGE_ALERT_THRESHOLDS.to_vec(),
            stats_modal_error: None,
            stats_calibrate_edit: TextEdit::new(""),
            stats_calibrate_error: None,
            usage_sync: None,
            pending_usage_save: None,
            stats_usage_details_expanded: false,
            group_drag: None,
            group_drop_swallows_press: false,
            traffic_wave_phase: 1.25,
            traffic_wave_proxy_amp,
            traffic_wave_direct_amp,
            traffic_wave_last_clock: None,
        }
    }

    pub(crate) fn with_window_host(
        mut self,
        host: WindowHost,
        control_rx: Option<Receiver<WindowControl>>,
    ) -> Self {
        self.window_host = Some(host);
        self.window_control_rx = control_rx;
        self
    }

    #[must_use]
    pub fn overview_data_rev(&self) -> u64 {
        self.overview_data_rev
    }

    pub(crate) fn bump_overview_rev(&mut self) {
        self.overview_data_rev = self.overview_data_rev.wrapping_add(1);
    }

    fn resolve_usage_for_target(&self, target_id: Option<&str>) -> ResolvedUsageView {
        let sub =
            target_id.and_then(|id| self.app.settings.subscriptions.iter().find(|s| s.id == id));
        self.app.resolve_subscription_usage_view(sub)
    }

    /// Sends `UiCommand::Quit` at most once (Option 2B: `Cmd+Q` / Dock Quit exits whole Meowoo).
    pub(crate) fn dispatch_app_quit_once(&mut self) {
        let _ = self.dispatch_app_quit_once_with_retry(5, Duration::from_millis(4));
    }

    pub(crate) fn dispatch_app_quit_once_with_retry(
        &mut self,
        attempts: usize,
        backoff: Duration,
    ) -> bool {
        if self.quit_command_sent {
            return true;
        }
        let Some(bridge) = &self.bridge else {
            self.quit_command_sent = true;
            return true;
        };
        let tries = attempts.max(1);
        for attempt in 0..tries {
            match bridge.command_tx.try_send(UiCommand::Quit) {
                Ok(()) | Err(TrySendError::Disconnected(_)) => {
                    self.quit_command_sent = true;
                    return true;
                }
                Err(TrySendError::Full(_)) => {
                    if attempt + 1 < tries && !backoff.is_zero() {
                        std::thread::sleep(backoff);
                    }
                }
            }
        }
        false
    }

    /// Drains out-of-band window control messages from the resident daemon.
    ///
    /// Returns `(changed, should_quit_window)`.
    pub(crate) fn drain_window_control(&mut self) -> (bool, bool) {
        let mut msgs = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = &self.window_control_rx {
            loop {
                match rx.try_recv() {
                    Ok(msg) => msgs.push(msg),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        let mut changed = false;
        let mut should_quit = false;
        for msg in msgs {
            match msg {
                WindowControl::FocusMain { page } => {
                    if let Some(target_page) = page {
                        self.go(target_page);
                    }
                    if let Some(host) = &self.window_host {
                        host.main_handle.open();
                        host.main_handle.wake();
                    }
                    changed = true;
                }
                WindowControl::ShutdownWindow => {
                    self.exiting_window_only = true;
                    should_quit = true;
                }
            }
        }
        if disconnected {
            self.exiting_window_only = true;
            should_quit = true;
            changed = true;
        }
        (changed, should_quit)
    }

    pub(crate) fn proxy_selection_key(&self, key: &str) -> String {
        match &self.app.settings.active_subscription_id {
            Some(id) => format!("{key}-{id}"),
            None => key.into(),
        }
    }

    pub fn dispatch(&mut self, cmd: UiCommand) -> bool {
        if let UiCommand::SelectProxy {
            subscription_id, ..
        }
        | UiCommand::TestChainDelay {
            subscription_id, ..
        }
        | UiCommand::TestGroupDelay {
            subscription_id, ..
        } = &cmd
            && subscription_id != &self.app.settings.active_subscription_id
        {
            self.show_toast(ToastLevel::Warning, "订阅已切换，请重新选择节点", None);
            return false;
        }
        if let UiCommand::SetPrivacyMode(enabled) = &cmd {
            self.app.settings.privacy_mode = *enabled;
            self.privacy_unconfirmed = *enabled && self.bridge.is_some();
        }
        let changing_subscription = matches!(&cmd, UiCommand::SwitchSubscription(id)
            if self.app.settings.active_subscription_id.as_ref() != Some(id))
            || matches!(&cmd, UiCommand::DeleteSubscription(id)
                if self.app.settings.active_subscription_id.as_ref() == Some(id));
        let has_bridge = self.bridge.is_some();
        let optimistic = if let Some(bridge) = &self.bridge {
            let optimistic = cmd.clone();
            match bridge.command_tx.try_send(cmd) {
                Ok(()) => optimistic,
                Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => return false,
            }
        } else {
            cmd
        };

        if has_bridge
            && matches!(
                optimistic,
                UiCommand::SelectProxy { .. } | UiCommand::SetMode(_)
            )
        {
            self.pending_selections = self.pending_selections.saturating_add(1);
            self.last_selection = Instant::now();
        }
        if changing_subscription
            || matches!(
                &optimistic,
                UiCommand::SelectProxy { .. }
                    | UiCommand::SetMode(_)
                    | UiCommand::SetDialerProxy { .. }
            )
            || matches!(&optimistic,UiCommand::SetManualExitCheck(manual) if *manual != self.app.settings.manual_exit_check)
        {
            self.app.invalidate_exit();
            self.site_request = None;
            self.site_report = None;
        }
        if changing_subscription {
            self.exit_stability.reset(unix_now(), has_bridge);
        }
        if has_bridge && self.imported_sub_id.is_some() {
            match &optimistic {
                UiCommand::SwitchSubscription(_) => self.sub_switch_pending = true,
                UiCommand::ToggleSystemProxy | UiCommand::ForceTakeoverSystemProxy => {
                    self.sub_proxy_pending = self.app.core_status.is_running();
                }
                _ => {}
            }
        }
        if !has_bridge || !changing_subscription {
            apply_optimistic_command(&mut self.app, &optimistic);
        }
        self.bump_overview_rev();
        true
    }

    /// Moves the strategy group at `from` to `to` in the visible order and saves that order
    /// for the active subscription.
    pub fn move_proxy_group(&mut self, from: usize, to: usize) {
        let mut names: Vec<String> = self
            .app
            .ordered_groups()
            .iter()
            .map(|g| g.name.clone())
            .collect();
        if from == to || from >= names.len() || to >= names.len() {
            return;
        }
        let moved = names.remove(from);
        names.insert(to, moved);
        self.dispatch(UiCommand::SetProxyGroupOrder {
            subscription_id: self.app.settings.active_subscription_id.clone(),
            order: names,
        });
    }

    /// Notifies the resident daemon that `meowoo-window` is visible so it upgrades telemetry
    /// streams from `Hibernate` to `StreamProfile::Full` (retrying in `on_poll` if full).
    pub(crate) fn report_main_visible(&mut self) {
        if self.visibility_sync == VisibilitySync::Sent {
            return;
        }
        if let Some(bridge) = &self.bridge {
            match bridge.command_tx.try_send(UiCommand::SetUiVisibility {
                main_visible: true,
                popover_visible: false,
            }) {
                Ok(()) | Err(TrySendError::Disconnected(_)) => {
                    self.visibility_sync = VisibilitySync::Sent;
                }
                Err(TrySendError::Full(_)) => {
                    self.visibility_sync = VisibilitySync::PendingRetry;
                }
            }
        } else {
            self.visibility_sync = VisibilitySync::Sent;
        }
    }

    #[must_use]
    pub fn has_pending_visibility_report(&self) -> bool {
        self.bridge.is_some() && self.visibility_sync == VisibilitySync::PendingRetry
    }

    pub(crate) fn flush_pending_visibility(&mut self) {
        if self.has_pending_visibility_report() {
            self.report_main_visible();
        }
        if self.page_sync_pending {
            self.report_page();
        }
    }

    fn report_page(&mut self) {
        self.page_sync_pending = self.bridge.as_ref().is_some_and(|bridge| {
            matches!(
                bridge
                    .command_tx
                    .try_send(UiCommand::WindowPage(self.app.page)),
                Err(TrySendError::Full(_))
            )
        });
    }

    #[must_use]
    pub(crate) fn apply_scene_rate_ticks(&mut self, clock: f64, tx: &mut Tx) -> bool {
        let mut changed = false;
        while self
            .scene_rate_ticks
            .front()
            .is_some_and(|tick| tick.at_secs <= clock + 1e-6)
        {
            if let Some(tick) = self.scene_rate_ticks.pop_front() {
                self.app.apply_event(BackendEvent::Traffic(TrafficSample {
                    down: tick.down_bps,
                    up: tick.up_bps,
                    down_total: self.app.session_down_bytes.saturating_add(tick.down_bps),
                    up_total: self.app.session_up_bytes.saturating_add(tick.up_bps),
                }));
                changed = true;
            }
        }
        if let Some(next) = self.scene_rate_ticks.front() {
            let wait_secs = (next.at_secs - clock).max(0.01);
            tx.wake_after(Duration::from_secs_f64(wait_secs));
        }
        changed
    }

    #[must_use]
    pub fn should_schedule_poll_timer(&self) -> bool {
        self.bridge.is_some() || self.has_auto_dismissing_toast()
    }

    pub(crate) fn shows_overview_welcome(&self) -> bool {
        self.app.settings.subscriptions.is_empty()
            && self.app.connections.connections.is_empty()
            && !self.app.is_taking_over_traffic()
            && self.app.session_down_bytes == 0
            && self.app.session_up_bytes == 0
            && !self
                .app
                .proxies
                .proxies
                .values()
                .any(|node| node.is_leaf_node())
    }

    /// Returns true while the live main window is viewing Overview in `TrafficWindow::Wave` mode
    /// with an active core so the 176pt live waveform updates smoothly at 60fps.
    #[must_use]
    pub fn should_animate_traffic_wave(&self) -> bool {
        self.bridge.is_some()
            && !self.menubar_only
            && !self.app.settings.privacy_mode
            && self.app.page == Page::Overview
            && self.app.traffic_window == TrafficWindow::Wave
            && self.app.core_is_serving()
            && !self.shows_overview_welcome()
    }

    /// Advances the Overview live traffic waveform phase and eases both Proxy/Direct amplitudes
    /// toward real-time throughput using Rune's logical clock.
    pub fn advance_traffic_wave(&mut self, clock: f64) -> bool {
        let active = self.app.core_is_serving();
        let target_proxy =
            crate::chart::target_traffic_wave_amplitude(self.app.current_proxy_bps, active, 7.0);
        let target_direct =
            crate::chart::target_traffic_wave_amplitude(self.app.current_direct_bps, active, 2.5);

        let dt = self
            .traffic_wave_last_clock
            .map(|prev| (clock - prev).clamp(0.0, 0.1) as f32)
            .unwrap_or(1.0 / 60.0);
        self.traffic_wave_last_clock = Some(clock);

        if active {
            let energy = (target_proxy.max(target_direct) / 64.0).clamp(0.0, 1.0);
            let speed = 1.45 + energy * 1.15;
            self.traffic_wave_phase =
                (self.traffic_wave_phase + dt * speed) % (std::f32::consts::TAU * 100.0);
        }
        let blend = (dt * 6.5).clamp(0.05, 1.0);
        self.traffic_wave_proxy_amp += (target_proxy - self.traffic_wave_proxy_amp) * blend;
        self.traffic_wave_direct_amp += (target_direct - self.traffic_wave_direct_amp) * blend;
        true
    }

    pub fn sync_live_uptime(&mut self) -> bool {
        self.sync_live_uptime_at(unix_now())
    }

    pub fn sync_live_uptime_at(&mut self, now_unix: u64) -> bool {
        if self.bridge.is_none() {
            return false;
        }
        let expired = self.exit_stability.expire(now_unix);
        let uptime_changed = self.app.sync_uptime_at(now_unix);
        if expired {
            self.bump_overview_rev();
        }
        uptime_changed || expired
    }

    pub fn dismiss_sysproxy_takeover(&mut self) {
        self.app.sysproxy_takeover = None;
    }

    pub fn confirm_sysproxy_takeover(&mut self) {
        self.dispatch(UiCommand::ForceTakeoverSystemProxy);
    }

    pub fn show_toast(
        &mut self,
        level: ToastLevel,
        title: impl Into<String>,
        summary: Option<String>,
    ) {
        self.show_toast_with_detail(level, title, summary, None);
    }

    pub fn show_toast_with_detail(
        &mut self,
        level: ToastLevel,
        title: impl Into<String>,
        summary: Option<String>,
        detail: Option<String>,
    ) {
        self.app.toast = Some(ToastNotice::new(level, title, summary, detail));
        self.app.toast_details_open = false;
        self.toast_shown_at = Some(Instant::now());
    }

    pub fn maybe_auto_dismiss_toast(&mut self) -> bool {
        let Some(toast) = &self.app.toast else {
            self.toast_shown_at = None;
            return false;
        };
        if toast.level == ToastLevel::Error || self.app.toast_details_open {
            return false;
        }
        let shown = *self.toast_shown_at.get_or_insert_with(Instant::now);
        if shown.elapsed() >= TOAST_AUTO_DISMISS {
            self.app.toast = None;
            self.toast_shown_at = None;
            return true;
        }
        false
    }

    pub fn has_auto_dismissing_toast(&self) -> bool {
        self.app
            .toast
            .as_ref()
            .is_some_and(|t| t.level != ToastLevel::Error && !self.app.toast_details_open)
    }

    pub fn drain_backend_events(&mut self) -> bool {
        let mut changed = false;
        let mut events = Vec::new();
        let mut disconnected = false;
        if let Some(bridge) = &self.bridge {
            loop {
                match bridge.event_rx.try_recv() {
                    Ok(ev) => events.push(ev),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        let latest_stats = events
            .iter()
            .rposition(|event| matches!(event, BackendEvent::Statistics(_)));
        let mut overview_changed = false;
        let mut route_snapshot = false;
        for (index, ev) in events.into_iter().enumerate() {
            match &ev {
                BackendEvent::DnsQueryAnswer(answer)
                    if !answer
                        .name
                        .trim_end_matches('.')
                        .eq_ignore_ascii_case(self.app.dns_query_draft.trim_end_matches('.')) =>
                {
                    continue;
                }
                BackendEvent::PrivacyMode { enabled, persisted } => {
                    if *enabled != self.app.settings.privacy_mode {
                        continue;
                    }
                    self.privacy_unconfirmed = *enabled && !persisted;
                }
                BackendEvent::RouteChanged { selection_complete } => {
                    if *selection_complete {
                        self.pending_selections = self.pending_selections.saturating_sub(1);
                    }
                    route_snapshot = true;
                }
                BackendEvent::ExitChecking(_) | BackendEvent::ExitIp { .. }
                    if self.pending_selections != 0 =>
                {
                    continue;
                }
                _ => {}
            }
            if event_affects_overview_panels(&ev) {
                overview_changed = true;
            }
            let sync_port = matches!(&ev, BackendEvent::Config(_) | BackendEvent::ActivePort(_));
            let is_running_status =
                matches!(&ev, BackendEvent::CoreStatus(CoreStatus::Running { .. }));
            let status_changed = matches!(
                &ev,
                BackendEvent::CoreStatus(_) | BackendEvent::CoreUpgradeStage(_)
            );
            let is_toast = matches!(&ev, BackendEvent::Toast(_));
            let subscriptions_changed = matches!(
                &ev,
                BackendEvent::Settings(_) | BackendEvent::Subscriptions(..)
            );
            match ev {
                BackendEvent::SubscriptionUsageSyncFinished {
                    request_id,
                    subscription_id,
                } => {
                    if self
                        .usage_sync
                        .as_ref()
                        .is_some_and(|(req, id)| *req == request_id && *id == subscription_id)
                    {
                        self.usage_sync = None;
                        changed = true;
                    }
                    continue;
                }
                BackendEvent::UsagePreferencesSaved {
                    request_id,
                    subscription_id,
                    result,
                } => {
                    if self.pending_usage_save.as_ref().is_some_and(|p| {
                        p.request_id == request_id && p.subscription_id == subscription_id
                    }) && let Some(pending) = self.pending_usage_save.take()
                        && self.stats_config_modal_open
                    {
                        match result {
                            Ok(()) => self.finish_usage_save(pending.preferences.as_ref()),
                            Err(error) => self.stats_modal_error = Some(error),
                        }
                        changed = true;
                    }
                    continue;
                }
                BackendEvent::SubscriptionPreview { request_id, result } => {
                    if self.sub_request == Some(request_id) && self.sub_preview.is_none() {
                        self.app.sub_importing = false;
                        match result {
                            Ok(preview) => self.sub_preview = Some(preview),
                            Err(error) => {
                                self.sub_request = None;
                                self.app.empty_sub_error = Some(error);
                            }
                        }
                        changed = true;
                    }
                    continue;
                }
                BackendEvent::SubscriptionImportResult { request_id, result } => {
                    if self.sub_request == Some(request_id) && self.saving_subscription() {
                        self.app.sub_importing = false;
                        match result {
                            Ok(id) => {
                                self.sub_request = None;
                                self.cancel_subscription_import();
                                self.imported_sub_id = Some(id);
                            }
                            Err(error) => self.app.empty_sub_error = Some(error),
                        }
                        changed = true;
                    }
                    continue;
                }
                BackendEvent::SubscriptionImportFinished { .. } if self.sub_request.is_some() => {
                    continue;
                }
                BackendEvent::Subscriptions(..) => self.sub_switch_pending = false,
                BackendEvent::SystemProxy(_) | BackendEvent::SystemProxyTakeoverRequired(_) => {
                    self.sub_proxy_pending = false;
                }
                _ => {}
            }
            if matches!(&ev, BackendEvent::RequestAppQuitForUpdate) {
                self.pending_quit_for_update = true;
            }
            if !matches!(&ev, BackendEvent::Statistics(_)) || latest_stats == Some(index) {
                self.exit_stability.observe(&self.app, &ev, unix_now());
            }
            let mut loaded_source: Option<(String, Option<String>)> = None;
            let mut edit_finished: Option<(String, bool, Option<String>)> = None;
            match &ev {
                BackendEvent::SubscriptionSourceLoaded { id, source } => {
                    loaded_source = Some((id.clone(), source.clone()));
                }
                BackendEvent::SubscriptionEditFinished { id, ok, error } => {
                    edit_finished = Some((id.clone(), *ok, error.clone()));
                }
                _ => {}
            }
            match &ev {
                BackendEvent::SiteDiagnosis(report)
                    if self.site_request.as_ref().is_some_and(|(request, domain)| {
                        *request == report.request && *domain == report.domain
                    }) =>
                {
                    self.site_request = None;
                    self.site_report = Some(report.clone());
                }
                BackendEvent::RuleSaved { request_id, index }
                    if self
                        .pending_rule
                        .as_ref()
                        .is_some_and(|pending| pending.request_id == *request_id) =>
                {
                    if let Some(PendingRule {
                        draft,
                        subscription_id: sub,
                        ..
                    }) = self.pending_rule.take()
                        && sub == self.app.settings.active_subscription_id
                        && self.add_rule_edit.text.is_empty()
                        && (index.is_none() || !self.app.add_rule_open)
                    {
                        if let Some(index) = index
                            && self.app.page == Page::Rules
                        {
                            self.focus_rule(&format!("#{}", index + 1));
                        } else if index.is_none() {
                            self.add_rule_edit.replace_text(draft);
                            self.app.add_rule_open = true;
                        }
                    }
                }
                BackendEvent::CoreStatus(status) if !status.is_running() => {
                    self.site_request = None;
                    self.site_report = None;
                }
                BackendEvent::Proxies(_)
                | BackendEvent::Config(_)
                | BackendEvent::Settings(_)
                | BackendEvent::Subscriptions(..)
                | BackendEvent::ActivePort(_)
                | BackendEvent::ProxyDialers(_) => route_snapshot = true,
                _ => {}
            }
            let previous_route = self.app.route_revision;
            self.app.apply_event(ev);
            if self.app.route_revision != previous_route {
                self.site_request = None;
                self.site_report = None;
            }
            if let Some((id, source)) = loaded_source
                && self.editing_sub_id.as_deref() == Some(id.as_str())
            {
                self.sub_edit_loaded_source = source.clone();
                if !self.sub_edit_source_dirty
                    && let Some(src) = source
                {
                    self.sub_edit_source_edit.replace_text(&src);
                }
            }
            if let Some((id, ok, error)) = edit_finished {
                let finished_session = self
                    .sub_edit_inflight
                    .iter()
                    .position(|(eid, _)| eid == &id)
                    .and_then(|pos| self.sub_edit_inflight.remove(pos))
                    .map(|(_, session)| session);
                let matches_active = self.editing_sub_id.as_deref() == Some(id.as_str())
                    && (finished_session.is_none()
                        || finished_session == self.sub_edit_active_session);
                if matches_active {
                    self.sub_edit_saving = false;
                    if ok {
                        self.close_subscription_edit();
                    } else {
                        self.sub_edit_error_field = Some(SubscriptionFormErrorField::Source);
                        self.sub_edit_error = error;
                    }
                }
            }
            if self
                .editing_sub_id
                .as_ref()
                .is_some_and(|id| !self.app.settings.subscriptions.iter().any(|s| &s.id == id))
            {
                self.close_subscription_edit();
            }
            if subscriptions_changed {
                for opened in [
                    &mut self.sub_delete_id,
                    &mut self.sub_more_id,
                    &mut self.imported_sub_id,
                ] {
                    if opened.as_ref().is_some_and(|id| {
                        !self.app.settings.subscriptions.iter().any(|s| &s.id == id)
                    }) {
                        *opened = None;
                    }
                }
            }
            if status_changed && !self.app.core_is_serving() {
                self.sub_proxy_pending = false;
                self.app.testing_group = None;
            }
            if is_running_status {
                self.sync_live_uptime();
            }
            if sync_port && !self.port_edit.focused {
                self.port_edit.replace_text(&self.app.port_draft);
                self.port_error = None;
            }
            if is_toast {
                self.toast_shown_at = Some(Instant::now());
            }
            changed = true;
        }
        if self.pending_selections != 0 && self.last_selection.elapsed() >= Duration::from_secs(30)
        {
            self.pending_selections = 0;
            self.app.invalidate_exit();
            route_snapshot = true;
            changed = true;
        }
        if self
            .pending_rule
            .as_ref()
            .is_some_and(|pending| pending.submitted_at.elapsed() >= Duration::from_secs(30))
            && let Some(PendingRule {
                draft,
                subscription_id: sub,
                ..
            }) = self.pending_rule.take()
        {
            if self.app.settings.active_subscription_id == sub && self.add_rule_edit.text.is_empty()
            {
                self.add_rule_edit.replace_text(draft);
                self.app.add_rule_open = true;
            }
            self.show_toast(
                ToastLevel::Warning,
                "尚未收到保存结果",
                Some("请先核对规则列表，避免重复添加".into()),
            );
            changed = true;
        }
        if route_snapshot
            && self.pending_selections == 0
            && !disconnected
            && self.app.core_is_serving()
            && !self.menubar_only
            && !self.app.settings.manual_exit_check
            && !self.app.settings.privacy_mode
            && !self.app.exit_pending
            && self.app.exit_checked_at.is_none()
            && self.app.exit_ip.is_none()
            && self.app.active_subscription().is_some()
            && !self.app.proxies.proxies.is_empty()
        {
            self.dispatch(UiCommand::RefreshExit);
        }
        if overview_changed {
            self.bump_overview_rev();
        }
        if disconnected {
            self.backend_disconnected = true;
            self.exiting_window_only = true;
            changed = true;
        }
        // A snapshot that empties the list or drops the held row unmounts it mid-drag, so its
        // release never arrives.
        if self.group_drag.is_some_and(|d| {
            self.app.proxies.leaf_node_count() == 0 || d.from >= self.app.ordered_groups().len()
        }) {
            self.group_drag = None;
        }
        changed
    }

    pub fn resolve_dark(&self, system_dark: bool) -> bool {
        match self.app.settings.theme {
            ThemePreference::System => system_dark,
            ThemePreference::Dark => true,
            ThemePreference::Light => false,
        }
    }

    pub fn focus_rule(&mut self, query: &str) {
        self.app.rule_policy_filter = None;
        self.app.rule_search = query.to_string();
        self.rule_search_edit.replace_text(query);
    }

    pub fn go(&mut self, page: Page) {
        self.confirm_connections = None;
        if self.app.page != page {
            if page == Page::Proxies && self.app.global_proxy_group().is_some() {
                self.app.selected_group = Some("GLOBAL".into());
                self.clear_proxy_filters();
            }
            self.app.page = page;
            if self.window_control_rx.is_some() {
                self.report_page();
            }
        }
        self.chain_editor = None;
        self.sub_source_edit.set_revealed(false);
        if page == Page::Overview {
            self.bump_overview_rev();
        }
        // A row unmounted mid-drag never hears its release; drop the drag with it.
        self.group_drag = None;
        self.group_drop_swallows_press = false;
        if page != Page::Connections {
            self.app.selected_conn_id = None;
        }
        if page != Page::Settings {
            self.port_error = None;
            self.close_sysproxy_bypass_edit();
            self.sub_more_id = None;
            self.sub_delete_id = None;
            self.close_subscription_edit();
        }
        if page != Page::Stats {
            self.pending_usage_save = None;
            self.stats_config_modal_open = false;
            self.stats_modal_target_sub_id = None;
            self.stats_modal_error = None;
            self.stats_calibrate_error = None;
        }
    }

    pub fn open_sysproxy_bypass_edit(&mut self) {
        self.sysproxy_bypass_open = true;
        self.sysproxy_bypass_error = None;
        self.sysproxy_bypass_edit
            .replace_text(format_system_proxy_bypass_for_editor(
                &self.app.settings.system_proxy_bypass,
            ));
    }

    pub fn close_sysproxy_bypass_edit(&mut self) {
        self.sysproxy_bypass_open = false;
        self.sysproxy_bypass_error = None;
    }

    pub(crate) fn saving_subscription(&self) -> bool {
        self.app.sub_importing && self.sub_preview.is_some()
    }

    pub(crate) fn invalidate_subscription_preview(&mut self) {
        if self.saving_subscription() {
            return;
        }
        if let Some(id) = self.sub_request.take() {
            self.dispatch(UiCommand::DiscardSubscriptionPreview(id));
        }
        self.sub_preview = None;
        self.app.sub_importing = false;
        self.app.empty_sub_error = None;
        self.imported_sub_id = None;
        self.sub_switch_pending = false;
        self.sub_proxy_pending = false;
    }

    pub(crate) fn cancel_subscription_import(&mut self) {
        if self.saving_subscription() {
            return;
        }
        self.invalidate_subscription_preview();
        self.app.add_sub_open = false;
        self.sub_source_edit.set_revealed(false);
        self.sub_source_edit.clear();
        self.sub_name_edit.clear();
    }

    pub(crate) fn set_import_source(&mut self, source: &str) {
        if self.saving_subscription() {
            return;
        }
        self.invalidate_subscription_preview();
        self.sub_source_edit.set_revealed(false);
        self.sub_source_edit.replace_text(source.trim());
    }

    pub(crate) fn preview_subscription(&mut self) {
        if self.app.sub_importing || self.sub_preview.is_some() {
            return;
        }
        self.sub_source_edit.set_revealed(false);
        let source = self.sub_source_edit.text.trim();
        if let Err(msg) = meowoo_model::validate_subscription_input(source) {
            self.app.empty_sub_error = Some(msg.into());
            return;
        }
        let request_id = next_request_id();
        let source = source.to_owned();
        if self.dispatch(UiCommand::PreviewSubscription { request_id, source }) {
            self.app.sub_importing = true;
            self.app.empty_sub_error = None;
            self.sub_request = Some(request_id);
        } else {
            self.app.empty_sub_error = Some("无法连接后台，请重试。".into());
        }
    }

    pub(crate) fn confirm_subscription(&mut self, activate: bool) {
        let Some(request_id) = self.sub_request else {
            return;
        };
        if self.app.sub_importing || self.sub_preview.is_none() {
            return;
        }
        self.sub_source_edit.set_revealed(false);
        let name = self.sub_name_edit.text.trim().to_owned();
        if meowoo_model::settings::subscription_name_contains_source(&name) {
            self.app.empty_sub_error = Some("请将链接或配置粘贴到来源输入框。".into());
            return;
        }
        if self.dispatch(UiCommand::ConfirmSubscription {
            request_id,
            name,
            activate,
        }) {
            self.app.empty_sub_error = None;
            self.app.sub_importing = true;
        } else {
            self.app.empty_sub_error = Some("无法连接后台，请重试。".into());
        }
    }

    pub fn begin_subscription_edit(&mut self, sub: &SubscriptionMeta) {
        if self.saving_subscription() {
            return;
        }
        self.app.add_sub_open = false;
        self.sub_source_edit.set_revealed(false);
        self.sub_more_id = None;
        self.sub_edit_source_edit.set_revealed(false);
        self.sub_edit_session = self.sub_edit_session.wrapping_add(1);
        self.sub_edit_active_session = Some(self.sub_edit_session);
        self.editing_sub_id = Some(sub.id.clone());
        self.sub_edit_name_edit.replace_text(&sub.name);
        self.sub_edit_source_edit.clear();
        self.sub_edit_loaded_source = None;
        self.sub_edit_source_dirty = false;
        self.sub_edit_saving = false;
        self.sub_edit_error = None;
        self.sub_edit_error_field = None;
        if sub.kind == SubscriptionKind::Remote || sub.has_local_source {
            self.dispatch(UiCommand::LoadSubscriptionSource(sub.id.clone()));
        }
    }

    pub fn close_subscription_edit(&mut self) {
        self.editing_sub_id = None;
        self.sub_edit_active_session = None;
        self.sub_edit_source_edit.set_revealed(false);
        self.sub_edit_name_edit.clear();
        self.sub_edit_source_edit.clear();
        self.sub_edit_loaded_source = None;
        self.sub_edit_source_dirty = false;
        self.sub_edit_saving = false;
        self.sub_edit_error = None;
        self.sub_edit_error_field = None;
    }

    fn preview_usage_alert(&mut self, usage: &ResolvedUsageView) -> Option<ToastNotice> {
        if self.bridge.is_some() {
            return None;
        }
        let cfg = self
            .app
            .settings
            .usage_estimate_mut(Some(&usage.subscription_id));
        usage.take_usage_alert(cfg).map(|(_, toast)| toast)
    }

    pub fn open_stats_usage_modal(&mut self) {
        self.pending_usage_save = None;
        let sub = self.app.stats_target_subscription();
        let sub_id_owned = sub.map(|s| s.id.clone());
        let sub_id = sub_id_owned.as_deref();
        let cfg = self.app.settings.usage_estimate_for(sub_id);
        let quota_gb_str = cfg
            .quota_bytes
            .or_else(|| sub.and_then(|s| s.total_bytes))
            .filter(|&b| b > 0)
            .map(|b| {
                let gb = b as f64 / 1_073_741_824.0;
                if (gb - gb.round()).abs() < 0.01 {
                    format!("{:.0}", gb.round())
                } else {
                    format!("{gb:.1}")
                }
            })
            .unwrap_or_default();
        self.stats_modal_target_sub_id = sub_id_owned;
        self.stats_modal_quota_edit.replace_text(&quota_gb_str);
        self.stats_modal_reset_edit
            .replace_text(cfg.reset_day.clamp(1, 31).to_string());
        self.stats_modal_zone_edit
            .replace_text(cfg.reset_offset.to_string().trim_start_matches("UTC"));
        self.stats_modal_auto_mult = cfg.auto_parse_multiplier;
        self.stats_modal_alerts_enabled = cfg.alerts_enabled;
        self.stats_modal_system_notifications = cfg.system_notifications_enabled;
        self.stats_modal_thresholds = if cfg.alert_thresholds_pct.is_empty() {
            USAGE_ALERT_THRESHOLDS.to_vec()
        } else {
            cfg.alert_thresholds_pct
        };
        self.stats_modal_error = None;
        self.stats_config_modal_open = true;
    }

    pub fn close_stats_usage_modal(&mut self) {
        self.pending_usage_save = None;
        self.stats_config_modal_open = false;
        self.stats_modal_target_sub_id = None;
        self.stats_modal_error = None;
    }

    pub fn toggle_stats_modal_threshold(&mut self, threshold: u8) {
        if let Some(pos) = self
            .stats_modal_thresholds
            .iter()
            .position(|&t| t == threshold)
        {
            if self.stats_modal_thresholds.len() > 1 {
                self.stats_modal_thresholds.remove(pos);
            }
        } else {
            self.stats_modal_thresholds.push(threshold);
            self.stats_modal_thresholds.sort_unstable();
            self.stats_modal_thresholds.dedup();
        }
        self.stats_modal_error = None;
    }

    fn resolve_pinned_modal_target(&mut self) -> Result<Option<String>, ()> {
        if let Some(pinned) = &self.stats_modal_target_sub_id {
            if self
                .app
                .settings
                .subscriptions
                .iter()
                .any(|s| &s.id == pinned)
            {
                return Ok(Some(pinned.clone()));
            }
            self.close_stats_usage_modal();
            self.show_toast(
                ToastLevel::Info,
                "目标订阅已删除",
                Some("已取消保存用量预估设置，未修改其他订阅配置".into()),
            );
            return Err(());
        }
        Ok(None)
    }

    pub fn save_stats_usage_modal(&mut self) {
        let Ok(target_id) = self.resolve_pinned_modal_target() else {
            return;
        };
        let quota_raw = self.stats_modal_quota_edit.text.trim();
        let Ok(quota_gb) = quota_raw.parse::<f64>() else {
            self.stats_modal_error = Some("请输入有效的套餐总额（数字，单位 GB）".into());
            return;
        };
        if !quota_gb.is_finite() || quota_gb <= 0.0 || quota_gb > 100_000.0 {
            self.stats_modal_error = Some("套餐总额需大于 0 且不超过 100,000 GB".into());
            return;
        }
        let reset_raw = self.stats_modal_reset_edit.text.trim();
        let Ok(reset_day) = reset_raw.parse::<u8>() else {
            self.stats_modal_error = Some("每月重置日需为 1 到 31 之间的整数".into());
            return;
        };
        if !(1..=31).contains(&reset_day) {
            self.stats_modal_error = Some("每月重置日需在 1 到 31 之间".into());
            return;
        }
        let zone = match self
            .stats_modal_zone_edit
            .text
            .parse::<meowoo_model::BillingOffset>()
        {
            Ok(offset) => offset,
            Err(message) => {
                self.stats_modal_error = Some(message.into());
                return;
            }
        };

        let quota_bytes = (quota_gb * 1_073_741_824.0).round() as u64;
        self.submit_usage_save(
            target_id.as_deref(),
            Some(UsagePreferences {
                quota_bytes,
                reset_day,
                reset_offset: zone,
                auto_parse_multiplier: self.stats_modal_auto_mult,
                alerts_enabled: self.stats_modal_alerts_enabled,
                system_notifications_enabled: self.stats_modal_system_notifications,
                alert_thresholds_pct: self.stats_modal_thresholds.clone(),
            }),
        );
    }

    pub fn clear_stats_usage_config(&mut self) {
        if let Ok(target) = self.resolve_pinned_modal_target() {
            self.submit_usage_save(target.as_deref(), None);
        }
    }

    pub(crate) fn saving_usage(&self) -> bool {
        self.pending_usage_save.is_some()
    }

    fn submit_usage_save(&mut self, sub_id: Option<&str>, preferences: Option<UsagePreferences>) {
        if self.saving_usage() {
            return;
        }
        self.stats_modal_error = None;
        if self.bridge.is_some() {
            let request_id = next_request_id();
            let subscription_id = AppSettings::rule_scope_key(sub_id).to_owned();
            if self.dispatch(UiCommand::SaveUsagePreferences {
                request_id,
                subscription_id: subscription_id.clone(),
                preferences: preferences.clone(),
            }) {
                self.pending_usage_save = Some(PendingUsageSave {
                    request_id,
                    subscription_id,
                    preferences,
                });
            } else {
                self.stats_modal_error = Some("用量设置未能提交，请重试".into());
            }
            return;
        }

        let before = self.resolve_usage_for_target(sub_id);
        let cfg = self.app.settings.usage_estimate_mut(sub_id);
        if let Some(prefs) = &preferences {
            let changed = cfg.auto_parse_multiplier != prefs.auto_parse_multiplier;
            if let Err(error) = prefs.apply_to(cfg, self.app.traffic_accounting.as_of_unix) {
                self.stats_modal_error = Some(error.into());
                return;
            }
            if changed {
                let after = self.resolve_usage_for_target(sub_id);
                let cfg = self.app.settings.usage_estimate_mut(sub_id);
                if let Some(cal) = cfg
                    .calibration
                    .as_mut()
                    .filter(|c| c.cycle_key == before.cycle_key)
                {
                    cal.calibrated_used_bytes = before.used_bytes;
                    cal.baseline_weighted_bytes = after.weighted_proxy_bytes;
                }
            }
        } else {
            cfg.quota_bytes = None;
            cfg.calibration = None;
            self.app.settings.prune_default_usage_estimate(sub_id);
        }
        self.finish_usage_save(preferences.as_ref());
    }

    fn finish_usage_save(&mut self, preferences: Option<&UsagePreferences>) {
        let resolved = self.resolve_usage_for_target(self.stats_modal_target_sub_id.as_deref());
        self.close_stats_usage_modal();
        self.stats_calibrate_error = None;
        let Some(prefs) = preferences else {
            self.stats_calibrate_edit.clear();
            self.show_toast(
                ToastLevel::Info,
                "已清除本地用量预估配置",
                Some("无机场流量头时将回到未设置状态".into()),
            );
            return;
        };
        if let Some(toast) = self.preview_usage_alert(&resolved) {
            self.show_toast(toast.level, toast.title, toast.summary);
        } else {
            self.show_toast(
                ToastLevel::Success,
                "已保存用量预估设置",
                Some(format!(
                    "{} · 套餐 {} · 每月 {} 日重置（{}）",
                    resolved.subscription_name,
                    format_bytes(prefs.quota_bytes),
                    prefs.reset_day,
                    prefs.reset_offset
                )),
            );
        }
    }

    pub(crate) fn syncing_subscription(&self) -> Option<&str> {
        self.usage_sync.as_ref().map(|(_, id)| id.as_str())
    }

    fn request_usage_sync(&mut self, subscription_id: String) {
        let request_id = next_request_id();
        if self.dispatch(UiCommand::SyncSubscriptionUsage {
            request_id,
            subscription_id: subscription_id.clone(),
        }) {
            self.usage_sync = Some((request_id, subscription_id));
        } else {
            self.stats_calibrate_error = Some("同步未能提交，请重试".into());
        }
    }

    /// Commits a one-click calibration:
    /// - In `ProviderData` mode, dispatches a real remote `SyncSubscriptionUsage` probe to the
    ///   backend (never fakes local success).
    /// - In `LocalEstimate` / `Unconfigured` mode, pins the local baseline to the user-entered GB.
    pub fn submit_stats_calibration(&mut self) {
        let target_id = self.app.stats_target_subscription().map(|s| s.id.clone());
        let sub_id = target_id.as_deref();
        let resolved_before = self.resolve_usage_for_target(sub_id);

        if resolved_before.source_state == UsageSourceState::ProviderData {
            if self.usage_sync.is_some() {
                return;
            }
            self.stats_calibrate_error = None;
            if let Some(id) = target_id {
                self.request_usage_sync(id);
            }
            return;
        }

        let raw = self.stats_calibrate_edit.text.trim();
        let Ok(gb) = raw.parse::<f64>() else {
            self.stats_calibrate_error = Some("请输入有效的当前已用流量（数字，单位 GB）".into());
            return;
        };
        if !gb.is_finite() || !(0.0..=100_000.0).contains(&gb) {
            self.stats_calibrate_error = Some("已用流量需在 0 到 100,000 GB 之间".into());
            return;
        }
        let calibrated_bytes = (gb * 1_073_741_824.0).round() as u64;
        let scope = AppSettings::rule_scope_key(sub_id);
        if self.bridge.is_some() {
            if self.dispatch(UiCommand::CalibrateSubscriptionUsage {
                subscription_id: scope.into(),
                used_bytes: calibrated_bytes,
            }) {
                self.stats_calibrate_error = None;
                self.stats_calibrate_edit.clear();
                self.show_toast(ToastLevel::Info, "校准请求已提交", None);
            } else {
                self.stats_calibrate_error = Some("校准未能提交，请重试".into());
            }
            return;
        }
        let ledger_ts = self
            .app
            .traffic_accounting
            .subscription_usages
            .get(scope)
            .map_or(0, |s| s.calibration.calibrated_at_unix);
        let anchored_at_unix = self
            .app
            .traffic_accounting
            .as_of_unix
            .max(ledger_ts)
            .saturating_add(1);

        {
            let cfg = self.app.settings.usage_estimate_mut(sub_id);
            cfg.calibration = Some(UsageCalibration {
                cycle_key: resolved_before.cycle_key.clone(),
                calibrated_used_bytes: calibrated_bytes,
                baseline_weighted_bytes: resolved_before.weighted_proxy_bytes,
                updated_label: "刚刚".to_string(),
                anchored_at_unix,
            });
        }

        let resolved_after = self.resolve_usage_for_target(sub_id);
        self.stats_calibrate_error = None;
        self.stats_calibrate_edit.clear();

        if let Some(toast) = self.preview_usage_alert(&resolved_after) {
            self.show_toast(toast.level, toast.title, toast.summary);
        } else {
            self.show_toast(
                ToastLevel::Success,
                "已校准本周期已用流量",
                Some(format!(
                    "{} 当前基准已设为 {}",
                    resolved_after.subscription_name,
                    format_bytes(calibrated_bytes)
                )),
            );
        }
    }

    /// Triggers a real remote `SyncSubscriptionUsage` retry for a degraded remote subscription.
    pub fn retry_stats_provider_sync(&mut self) {
        if self.usage_sync.is_some() {
            return;
        }
        self.stats_calibrate_error = None;
        if let Some(id) = self.app.stats_target_subscription().map(|s| s.id.clone()) {
            self.request_usage_sync(id);
        }
    }

    pub fn toggle_theme(&mut self, currently_dark: bool) {
        let theme = if currently_dark {
            ThemePreference::Light
        } else {
            ThemePreference::Dark
        };
        self.dispatch(UiCommand::SetTheme(theme));
    }

    pub fn set_mode(&mut self, mode: OutboundMode) {
        self.dispatch(UiCommand::SetMode(mode));
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::sync::mpsc;

    use meowoo_model::ThemePreference;

    use super::*;

    #[test]
    fn missing_acknowledgements_do_not_lock_future_exit_checks_or_rule_edits() {
        let (cmd_tx, _cmd_rx) = mpsc::sync_channel(8);
        let (tx, event_rx) = mpsc::sync_channel(8);
        let mut state = UiState::new(
            AppState::demo_fixture(ThemePreference::Dark, false),
            Some(UiBridge {
                command_tx: cmd_tx,
                event_rx,
                on_waker_ready: None,
                on_ready: None,
                on_quit: None,
            }),
        );
        state.app.settings.manual_exit_check = true;
        assert!(state.dispatch(UiCommand::SetMode(OutboundMode::Rule)));
        state.last_selection -= Duration::from_secs(31);
        let raw = "DOMAIN,draft.test,DIRECT";
        state.pending_rule = Some(PendingRule {
            request_id: 56,
            draft: raw.into(),
            subscription_id: state.app.settings.active_subscription_id.clone(),
            submitted_at: state.last_selection,
        });
        tx.send(BackendEvent::ExitChecking(3)).unwrap();
        assert!(state.drain_backend_events());
        assert!(state.app.exit_request.is_none());
        assert_eq!(state.add_rule_edit.text, raw);
        assert!(state.pending_rule.is_none());
        tx.send(BackendEvent::ExitChecking(4)).unwrap();
        assert!(state.drain_backend_events());
        assert_eq!(state.app.exit_request, Some(4));
    }

    #[test]
    fn visibility_reporting_dedups_and_headless_mode_suppresses_idle_poll_timer() {
        let mut headless = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
        assert!(
            !headless.should_schedule_poll_timer(),
            "headless scene without bridge or toast must not schedule poll timer"
        );

        headless.app.toast = Some(ToastNotice {
            level: ToastLevel::Info,
            title: "info".into(),
            summary: None,
            detail: None,
        });
        headless.toast_shown_at = Some(Instant::now());
        assert!(headless.should_schedule_poll_timer());

        headless.app.toast = Some(ToastNotice {
            level: ToastLevel::Error,
            title: "err".into(),
            summary: None,
            detail: None,
        });
        assert!(!headless.should_schedule_poll_timer());

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
        let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(16);
        let bridge = UiBridge {
            command_tx: cmd_tx,
            event_rx: ev_rx,
            on_waker_ready: None,
            on_ready: None,
            on_quit: None,
        };
        let mut live = UiState::new(
            AppState::demo_fixture(ThemePreference::Dark, false),
            Some(bridge),
        );
        assert!(live.should_schedule_poll_timer());

        live.report_main_visible();
        assert_eq!(
            cmd_rx.try_recv().expect("initial main visibility"),
            UiCommand::SetUiVisibility {
                main_visible: true,
                popover_visible: false,
            }
        );
        live.report_main_visible();
        assert!(
            cmd_rx.try_recv().is_err(),
            "duplicate visibility report suppressed"
        );
    }

    #[test]
    fn live_uptime_syncs_from_wall_clock_for_bridged_state_and_stays_frozen_in_demo_scene() {
        let mut demo = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
        let original = demo.app.uptime_secs;
        assert!(!demo.sync_live_uptime_at(2_000_000_000));
        assert_eq!(demo.app.uptime_secs, original);

        let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(8);
        let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(8);
        let bridge = UiBridge {
            command_tx: cmd_tx,
            event_rx: ev_rx,
            on_waker_ready: None,
            on_ready: None,
            on_quit: None,
        };
        let mut live = UiState::new(AppState::default(), Some(bridge));
        live.app
            .apply_event(BackendEvent::CoreStatus(CoreStatus::Running {
                version: "0.30.0".into(),
                pid: Some(77),
                started_at_unix: 10_000,
                under_helper: false,
            }));
        assert!(live.sync_live_uptime_at(10_420));
        assert_eq!(live.app.uptime_secs, 420);
    }

    #[test]
    fn traffic_wave_animates_only_on_live_overview_wave_mode_with_running_core() {
        let demo = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
        assert!(
            !demo.should_animate_traffic_wave(),
            "headless demo scene without bridge must stay frozen at rest"
        );

        let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(8);
        let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(8);
        let bridge = UiBridge {
            command_tx: cmd_tx,
            event_rx: ev_rx,
            on_waker_ready: None,
            on_ready: None,
            on_quit: None,
        };
        let mut live = UiState::new(
            AppState::demo_fixture(ThemePreference::Dark, false),
            Some(bridge),
        );
        assert_eq!(live.app.traffic_window, TrafficWindow::Wave);
        assert!(live.should_animate_traffic_wave());

        let phase0 = live.traffic_wave_phase;
        assert!(live.advance_traffic_wave(1.0));
        assert!(live.advance_traffic_wave(1.016));
        assert!(
            live.traffic_wave_phase > phase0,
            "wave phase should advance smoothly with logical clock"
        );

        live.app.traffic_window = TrafficWindow::Seconds60;
        assert!(!live.should_animate_traffic_wave());

        live.app.traffic_window = TrafficWindow::Wave;
        live.app.page = Page::Proxies;
        assert!(!live.should_animate_traffic_wave());

        live.app.page = Page::Overview;
        live.app.core_status = CoreStatus::Stopped;
        assert!(!live.should_animate_traffic_wave());
    }

    #[test]
    fn pending_subscription_edits_keep_original_numbering() {
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        app.settings.subscriptions = ["a", "b", "c"]
            .map(|id| SubscriptionMeta {
                id: id.into(),
                name: "测试".into(),
                ..Default::default()
            })
            .into();
        let label = |state: &AppState| {
            state
                .settings
                .subscription_label(state.settings.subscriptions.last().unwrap())
        };
        assert_eq!(label(&app), "测试 · 3");
        apply_optimistic_command(&mut app, &UiCommand::DeleteSubscription("a".into()));
        assert_eq!(label(&app), "测试 · 3");
        apply_optimistic_command(
            &mut app,
            &UiCommand::EditSubscription {
                id: "b".into(),
                name: "备份".into(),
                source: None,
            },
        );
        assert_eq!(label(&app), "测试 · 3");
    }

    #[test]
    fn optimistic_delete_subscription_cleans_all_per_subscription_maps() {
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        let target_id = app.settings.subscriptions[0].id.clone();
        app.settings
            .rule_overlays
            .entry(target_id.clone())
            .or_default()
            .record_append("DOMAIN-SUFFIX,example.test,DIRECT");
        app.settings
            .usage_estimates
            .insert(target_id.clone(), Default::default());
        app.settings
            .proxy_group_orders
            .insert(target_id.clone(), vec!["节点选择".into()]);
        app.settings
            .node_favorites
            .insert(target_id.clone(), vec!["香港 01".into()]);
        app.settings
            .node_recents
            .insert(target_id.clone(), vec!["日本 01".into()]);

        apply_optimistic_command(&mut app, &UiCommand::DeleteSubscription(target_id.clone()));

        assert!(!app.settings.rule_overlays.contains_key(&target_id));
        assert!(!app.settings.usage_estimates.contains_key(&target_id));
        assert!(!app.settings.proxy_group_orders.contains_key(&target_id));
        assert!(!app.settings.node_favorites.contains_key(&target_id));
        assert!(!app.settings.node_recents.contains_key(&target_id));
    }

    #[test]
    fn dispatch_returns_false_and_skips_optimistic_state_when_channel_is_full_or_disconnected() {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(1);
        let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(8);
        let bridge = UiBridge {
            command_tx: cmd_tx.clone(),
            event_rx: ev_rx,
            on_waker_ready: None,
            on_ready: None,
            on_quit: None,
        };
        let mut ui = UiState::new(
            AppState::demo_fixture(ThemePreference::Dark, false),
            Some(bridge),
        );
        ui.app.mode = OutboundMode::Rule;

        cmd_tx.try_send(UiCommand::ReloadConfig).expect("fill slot");
        let rev_before = ui.overview_data_rev();
        assert!(!ui.dispatch(UiCommand::SetMode(OutboundMode::Global)));
        assert_eq!(ui.app.mode, OutboundMode::Rule);
        assert_eq!(ui.overview_data_rev(), rev_before);

        assert_eq!(cmd_rx.try_recv().ok(), Some(UiCommand::ReloadConfig));
        assert!(ui.dispatch(UiCommand::SetMode(OutboundMode::Global)));
        assert_eq!(ui.app.mode, OutboundMode::Global);
        assert_eq!(
            cmd_rx.try_recv().ok(),
            Some(UiCommand::SetMode(OutboundMode::Global))
        );
        assert!(ui.overview_data_rev() > rev_before);

        drop(cmd_rx);
        assert!(!ui.dispatch(UiCommand::SetMode(OutboundMode::Direct)));
        assert_eq!(ui.app.mode, OutboundMode::Global);

        let mut demo = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
        demo.app.mode = OutboundMode::Rule;
        assert!(demo.dispatch(UiCommand::SetMode(OutboundMode::Direct)));
        assert_eq!(demo.app.mode, OutboundMode::Direct);

        let (full_tx, _full_rx) = mpsc::sync_channel::<UiCommand>(1);
        let (_full_ev_tx, full_ev_rx) = mpsc::sync_channel::<BackendEvent>(8);
        full_tx
            .try_send(UiCommand::ReloadConfig)
            .expect("fill slot");
        let mut full_ui = UiState::new(
            AppState::demo_fixture(ThemePreference::Dark, false),
            Some(UiBridge {
                command_tx: full_tx,
                event_rx: full_ev_rx,
                on_waker_ready: None,
                on_ready: None,
                on_quit: None,
            }),
        );
        full_ui.app.sysproxy_takeover = Some(meowoo_model::SystemProxyTakeoverPrompt {
            endpoint: "127.0.0.1:7890".into(),
            our_port: 17890,
            kind: meowoo_model::SystemProxyConflictKind::ActiveLocalProxy,
        });
        full_ui.confirm_sysproxy_takeover();
        assert!(
            full_ui.app.sysproxy_takeover.is_some(),
            "failed ForceTakeoverSystemProxy dispatch must keep takeover prompt"
        );
        full_ui.open_stats_usage_modal();
        let prev_quota = full_ui
            .app
            .settings
            .usage_estimate_for(full_ui.stats_modal_target_sub_id.as_deref())
            .quota_bytes;
        full_ui.stats_modal_quota_edit.replace_text("777");
        full_ui.save_stats_usage_modal();
        assert!(
            full_ui.stats_config_modal_open,
            "failed SaveUsagePreferences dispatch must keep usage modal open and roll back settings"
        );
        assert_eq!(
            full_ui
                .app
                .settings
                .usage_estimate_for(full_ui.stats_modal_target_sub_id.as_deref())
                .quota_bytes,
            prev_quota
        );
    }

    #[test]
    fn quit_dispatch_retries_on_full_channel_and_never_permanently_swallows_cmd_q() {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(1);
        let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(8);
        cmd_tx.try_send(UiCommand::ReloadConfig).expect("fill slot");
        let mut ui = UiState::new(
            AppState::demo_fixture(ThemePreference::Dark, false),
            Some(UiBridge {
                command_tx: cmd_tx,
                event_rx: ev_rx,
                on_waker_ready: None,
                on_ready: None,
                on_quit: None,
            }),
        );
        assert!(!ui.dispatch_app_quit_once_with_retry(2, Duration::ZERO));
        assert!(!ui.quit_command_sent);

        assert_eq!(cmd_rx.try_recv().ok(), Some(UiCommand::ReloadConfig));
        assert!(ui.dispatch_app_quit_once_with_retry(2, Duration::ZERO));
        assert!(ui.quit_command_sent);
        assert_eq!(cmd_rx.try_recv().ok(), Some(UiCommand::Quit));

        let (cmd_tx2, cmd_rx2) = mpsc::sync_channel::<UiCommand>(1);
        let (_ev_tx2, ev_rx2) = mpsc::sync_channel::<BackendEvent>(8);
        cmd_tx2
            .try_send(UiCommand::ReloadConfig)
            .expect("fill slot");
        let mut ui2 = UiState::new(
            AppState::demo_fixture(ThemePreference::Dark, false),
            Some(UiBridge {
                command_tx: cmd_tx2,
                event_rx: ev_rx2,
                on_waker_ready: None,
                on_ready: None,
                on_quit: None,
            }),
        );
        let ready = std::sync::Arc::new(std::sync::Barrier::new(2));
        let drainer_ready = std::sync::Arc::clone(&ready);
        let drainer = std::thread::spawn(move || {
            drainer_ready.wait();
            std::thread::sleep(Duration::from_millis(5));
            let first = cmd_rx2.recv().expect("drain filler");
            let second = cmd_rx2.recv().expect("receive retried Quit");
            (first, second)
        });
        ready.wait();
        assert!(ui2.dispatch_app_quit_once_with_retry(50, Duration::from_millis(2)));
        assert!(ui2.quit_command_sent);
        let (first, second) = drainer.join().expect("join drainer");
        assert_eq!(first, UiCommand::ReloadConfig);
        assert_eq!(second, UiCommand::Quit);
    }

    #[test]
    fn disconnected_backend_and_window_control_channels_trigger_clean_window_exit() {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(8);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(8);
        let mut ui = UiState::new(
            AppState::demo_fixture(ThemePreference::Dark, false),
            Some(UiBridge {
                command_tx: cmd_tx,
                event_rx: ev_rx,
                on_waker_ready: None,
                on_ready: None,
                on_quit: None,
            }),
        );
        drop(ev_tx);
        assert!(ui.drain_backend_events());
        assert!(ui.backend_disconnected);
        assert!(ui.exiting_window_only);
        let mut tx = Tx::default();
        assert!(crate::on_poll(&mut ui, 0.1, &mut tx));
        crate::on_window_quit(&mut ui, &mut tx);
        assert!(
            cmd_rx.try_recv().is_err(),
            "exiting due to dead daemon must not send UiCommand::Quit"
        );

        let (ctrl_tx, ctrl_rx) = mpsc::sync_channel::<WindowControl>(8);
        let mut ui_ctrl = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
        ui_ctrl.window_control_rx = Some(ctrl_rx);
        drop(ctrl_tx);
        assert_eq!(ui_ctrl.drain_window_control(), (true, true));
        assert!(ui_ctrl.exiting_window_only);
    }
}
