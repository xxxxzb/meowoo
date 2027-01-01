//! UI state wrapper (holds pure `AppState`, Rune `TextEdit` controllers, IPC UI bridge,
//! and thin single-window host control for `meowoo-window`).

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, TrySendError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use meowoo_model::format::format_bytes;
use meowoo_model::{
    AppSettings, AppState, BackendEvent, OutboundMode, Page, ResolvedUsageView, StatsUsageConfig,
    SystemProxyState, ThemePreference, ToastLevel, ToastNotice, TrafficSample, TrafficWindow,
    TunStatus, USAGE_ALERT_THRESHOLDS, UiCommand, UsageCalibration, UsagePreferences,
    UsageSourceState, format_system_proxy_bypass_for_editor,
};
use rune::{AppHandle, TextEdit, Tx};

macro_rules! state_fields {
    ($name:ident { $($fields:tt)* }) => {
        state_fields! { pub(crate) struct $name() { $($fields)* } }
        impl Default for $name {
            fn default() -> Self {
                Self::init()
            }
        }
    };
    ($(#[$doc:meta])* $vis:vis struct $name:ident($($arg:ident: $arg_ty:ty),* $(,)?) {
        $($(#[$meta:meta])* $access:vis $field:ident: $ty:ty $(= $initial:expr)?,)+
    }) => {
        $(#[$doc])*
        $vis struct $name {
            $($(#[$meta])* $access $field: $ty,)+
        }

        impl $name {
            pub(super) fn init($($arg: $arg_ty),*) -> Self {
                Self {
                    $($field: state_fields!(@value $($initial)?),)+
                }
            }
        }
    };
    (@value) => { Default::default() };
    (@value $initial:expr) => { $initial };
}

mod proxies;
mod subscriptions;
mod tables;

pub use proxies::GroupDrag;
pub(crate) use proxies::ProxyState;
pub use subscriptions::SubscriptionFormErrorField;
use subscriptions::SubscriptionState;
pub(crate) use tables::PendingRule;
use tables::{ConnectionsState, DnsState, LogsState, RulesState};

pub(crate) fn has_leaf_nodes(app: &AppState) -> bool {
    app.proxies
        .proxies
        .values()
        .any(meowoo_model::ProxyNode::is_leaf_node)
}

pub(crate) fn subscription_changed(app: &AppState, event: &BackendEvent) -> bool {
    let next = match event {
        BackendEvent::Settings(settings) => &settings.active_subscription_id,
        BackendEvent::Subscriptions(_, id) => id,
        _ => return false,
    };
    next != &app.settings.active_subscription_id
}

pub(crate) fn usage_config<'a>(
    settings: &'a AppSettings,
    scope: &str,
) -> std::borrow::Cow<'a, StatsUsageConfig> {
    settings
        .usage_estimate(scope)
        .map(std::borrow::Cow::Borrowed)
        .unwrap_or_default()
}

pub(crate) const BYTES_PER_GB: f64 = 1_073_741_824.0;

pub(crate) fn quota_gb_label(bytes: u64, integer_tolerance: f64) -> String {
    let gb = bytes as f64 / BYTES_PER_GB;
    if (gb - gb.round()).abs() < integer_tolerance {
        format!("{:.0}", gb.round())
    } else {
        format!("{gb:.1}")
    }
}

pub(crate) fn quota_label(used: u64, total: u64) -> String {
    format!("{} / {}", format_bytes(used), format_bytes(total))
}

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

pub(crate) fn next_request_id() -> u64 {
    static NEXT_REQUEST: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
    (u64::from(std::process::id()) << 32)
        | u64::from(NEXT_REQUEST.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

type UsageReceipt = (u64, u8, meowoo_model::BillingOffset);

enum UsageAmount {
    Quota,
    Calibration,
}

fn usage_bytes(input: &str, amount: UsageAmount) -> Result<u64, &'static str> {
    let quota = matches!(amount, UsageAmount::Quota);
    let gb = match input.trim().parse::<f64>() {
        Err(_) if quota => return Err("请输入有效的套餐总额（数字，单位 GB）"),
        Err(_) => return Err("请输入有效的当前已用流量（数字，单位 GB）"),
        Ok(gb) if (0.0..=100_000.0).contains(&gb) && (!quota || gb > 0.0) => gb,
        Ok(_) if quota => return Err("套餐总额需大于 0 且不超过 100,000 GB"),
        Ok(_) => return Err("已用流量需在 0 到 100,000 GB 之间"),
    };
    Ok((gb * BYTES_PER_GB).round() as u64)
}

fn take_reply(pending: &mut Option<(u64, String)>, request: u64, target: &str) -> bool {
    pending
        .take_if(|(id, name)| *id == request && name == target)
        .is_some()
}

struct PendingUsageSave {
    request_id: u64,
    subscription_id: String,
    receipt: Option<UsageReceipt>,
}

state_fields! {
    /// Top-level Rune window state for `meowoo-window`.
    pub struct UiState(
        app: AppState,
        bridge: Option<UiBridge>,
        proxy: ProxyState,
        port_edit: TextEdit,
        sysproxy_bypass_edit: TextEdit,
        wave: [f32; 2],
    ) {
        pub app: AppState = app,
        pub(crate) exit_stability: crate::exit_stability::ExitStability,
        pub bridge: Option<UiBridge> = bridge,
        pub(crate) window_host: Option<AppHandle<UiState>>,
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
        visibility_sync: VisibilitySync = VisibilitySync::Idle,
        page_sync_pending: bool,
        pub(crate) overview_data_rev: u64,
        pub(crate) chain_target: Option<String>,
        pub(crate) chain_expanded: bool,
        pub(crate) chain_editor: Option<crate::pages::chains::ChainEditor>,
        pub(crate) chain_search: TextEdit = TextEdit::new(""),

        pub(crate) proxy: ProxyState = proxy,
        pub(crate) connections: ConnectionsState,
        pub(crate) logs: LogsState,
        pub(crate) dns: DnsState,
        pub(crate) rules: RulesState,
        pub(crate) subscriptions: SubscriptionState,
        pub traffic_window: TrafficWindow = TrafficWindow::Wave,
        pub toast_details_open: bool,
        pub site_request: Option<(u64, String)>,
        pub site_report: Option<meowoo_model::diagnosis::SiteDiagnosis>,
        pub privacy_unconfirmed: bool,
        pending_selections: usize,
        last_selection: Instant = Instant::now(),
        pub port_edit: TextEdit = port_edit,
        /// Inline validation error for the Settings mixed-port input (`set-port-in`).
        pub port_error: Option<String>,
        pub sysproxy_bypass_open: bool,
        pub sysproxy_bypass_edit: TextEdit = sysproxy_bypass_edit,
        /// Inline validation error for the Settings system-proxy bypass form (`set-sysproxy-bypass-form`).
        pub sysproxy_bypass_error: Option<String>,

        pub stats_config_modal_open: bool,
        /// Pinned target subscription ID captured when opening the modal so background deletions cannot redirect saves.
        pub stats_modal_target_sub_id: Option<String>,
        pub stats_modal_quota_edit: TextEdit = TextEdit::new("200"),
        pub stats_modal_reset_edit: TextEdit = TextEdit::new("1"),
        pub stats_modal_zone_edit: TextEdit = TextEdit::new("+00:00"),
        pub stats_modal_auto_mult: bool = true,
        pub stats_modal_alerts_enabled: bool = true,
        pub stats_modal_system_notifications: bool,
        pub stats_modal_thresholds: Vec<u8> = USAGE_ALERT_THRESHOLDS.to_vec(),
        pub stats_modal_error: Option<String>,
        pub stats_calibrate_edit: TextEdit = TextEdit::new(""),
        pub stats_calibrate_error: Option<String>,
        /// Subscription ID currently undergoing a real remote `SyncSubscriptionUsage` probe.
        pub(crate) usage_sync: Option<(u64, String)>,
        pending_usage_save: Option<PendingUsageSave>,
        pub stats_usage_details_expanded: bool,

        pub(crate) traffic_wave_phase: f32 = 1.25,
        pub(crate) traffic_wave_proxy_amp: f32 = wave[0],
        pub(crate) traffic_wave_direct_amp: f32 = wave[1],
        pub(crate) traffic_wave_last_clock: Option<f64>,
    }
}

pub(crate) fn wave_targets(app: &AppState) -> [f32; 2] {
    let active = app.core_is_serving();
    [(app.current_proxy_bps, 7.0), (app.current_direct_bps, 2.5)]
        .map(|(bps, floor)| crate::chart::target_traffic_wave_amplitude(bps, active, floor))
}

fn apply_optimistic_command(app: &mut AppState, cmd: UiCommand) {
    use UiCommand::*;
    let settings = &mut app.settings;
    let rules = &mut app.rules.rules;
    let editable = app.system_hosts_rule_count..rules.len();
    let connections = &mut app.connections.connections;
    match cmd {
        SetMode(m) => app.mode = m,
        ToggleSystemProxy | ForceTakeoverSystemProxy => {
            app.sysproxy_takeover = None;
            app.system_proxy = if matches!(cmd, ToggleSystemProxy) && app.system_proxy.is_ours() {
                SystemProxyState::Off
            } else {
                SystemProxyState::Ours {
                    port: app.active_mixed_port().get(),
                }
            };
        }
        SelectProxy { group, node, .. } => {
            if let Some(g) = app.proxies.proxies.get_mut(&group) {
                g.now = Some(node);
            }
        }
        ToggleRule {
            index, disabled, ..
        } if editable.contains(&index) => {
            rules[index].extra.disabled = disabled;
        }
        ReorderRule { from, to, .. }
            if from != to && editable.contains(&from) && editable.contains(&to) =>
        {
            let item = rules.remove(from);
            rules.insert(to, item);
            for (i, rule) in rules.iter_mut().enumerate() {
                rule.index = i;
            }
        }
        CloseConnection(id) => connections.retain(|c| c.id != id),
        CloseConnections(ids) => {
            let closing: std::collections::HashSet<_> = ids.iter().collect();
            connections.retain(|c| !closing.contains(&c.id));
        }
        RefreshExit => {
            app.invalidate_exit();
            app.exit_pending = true;
        }
        CloseAllConnections => connections.clear(),
        SetAllowLan(v) => settings.allow_lan = v,
        SetSystemProxyBypass(entries) => settings.system_proxy_bypass = entries,
        SetDnsStrategy(strategy) => settings.dns_strategy = strategy,
        SetIpv6(v) => settings.ipv6 = v,
        SetDnsMode(m) => settings.dns_mode = m,
        SetDnsUpstream(u) => settings.dns_upstream = u,
        SetLogLevel(l) => settings.log_level = l,
        SetShowMenuBarRates(v) => settings.show_menu_bar_rates = v,
        SetLaunchAtLogin(v) => settings.launch_at_login = v,
        SetAutoCheckAppUpdate(v) => settings.auto_check_app_update = v,
        SetUpdateChannel(ch) => app.select_update_channel(ch),
        SwitchSubscription(id) => settings.active_subscription_id = Some(id),
        EditSubscription {
            id,
            name,
            source: None,
        } => {
            settings.rename_subscription(&id, name);
        }
        SetTheme(theme) => settings.theme = theme,
        SetWindowMaterial(material) => settings.window_material = material,
        SetManualExitCheck(manual) => settings.manual_exit_check = manual,
        SetProxyGroupOrder {
            subscription_id,
            order,
        } if subscription_id == settings.active_subscription_id => {
            settings.set_proxy_group_order(order)
        }
        ToggleFavoriteNode {
            subscription_id,
            node,
        } if subscription_id == settings.active_subscription_id => {
            settings.toggle_favorite_node(&node)
        }
        DeleteSubscription(id) => settings.delete_subscription(&id),
        _ => {}
    }
}

fn drain<T>(rx: Option<&Receiver<T>>) -> (Vec<T>, bool) {
    let mut batch = Vec::new();
    let Some(rx) = rx else { return (batch, false) };
    loop {
        match rx.try_recv() {
            Ok(message) => batch.push(message),
            Err(error) => return (batch, error == TryRecvError::Disconnected),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EventImpact {
    /// No model reconciliation. The flag requests a redraw for a matched reply.
    Consumed(bool),
    WindowOnly,
    Overview,
    Route,
    Port,
    Subscriptions,
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl UiState {
    #[must_use]
    pub fn new(app: AppState, bridge: Option<UiBridge>) -> Self {
        let proxy = if bridge.is_some() {
            ProxyState::init(app.default_proxy_group())
        } else {
            ProxyState::demo(&app)
        };
        let port_edit = TextEdit::new(app.active_mixed_port().to_string());
        let sysproxy_bypass_edit = TextEdit::new(format_system_proxy_bypass_for_editor(
            &app.settings.system_proxy_bypass,
        ));
        let wave = wave_targets(&app);
        let mut state = Self::init(app, bridge, proxy, port_edit, sysproxy_bypass_edit, wave);
        if state.app.toast.is_none() {
            state.app.toast = state.port_conflict_notice();
        }
        state
    }

    pub(crate) fn with_window_host(
        mut self,
        host: AppHandle<UiState>,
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

    pub(crate) fn subscription(&self, id: &str) -> Option<&meowoo_model::SubscriptionMeta> {
        self.app.settings.subscription(id)
    }

    fn resolve_usage_for_target(&self, target_id: Option<&str>) -> ResolvedUsageView {
        self.app
            .resolve_subscription_usage_view(target_id.and_then(|id| self.subscription(id)))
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
        for attempt in 1..=attempts.max(1) {
            if !self.report_needs_retry(UiCommand::Quit) {
                self.quit_command_sent = true;
                return true;
            }
            if attempt < attempts && !backoff.is_zero() {
                std::thread::sleep(backoff);
            }
        }
        false
    }

    /// Drains out-of-band window control messages from the resident daemon.
    ///
    /// Returns `(changed, should_quit_window)`.
    pub(crate) fn drain_window_control(&mut self) -> (bool, bool) {
        let (msgs, disconnected) = drain(self.window_control_rx.as_ref());
        let mut changed = disconnected;
        let mut should_quit = disconnected;
        for msg in msgs {
            match msg {
                WindowControl::FocusMain { page } => {
                    if let Some(target_page) = page {
                        self.go(target_page);
                    }
                    if let Some(host) = &self.window_host {
                        host.open();
                        host.wake();
                    }
                    changed = true;
                }
                WindowControl::ShutdownWindow => should_quit = true,
            }
        }
        self.exiting_window_only |= should_quit;
        (changed, should_quit)
    }

    pub(crate) fn proxy_selection_key(&self, key: &str) -> String {
        match &self.app.settings.active_subscription_id {
            Some(id) => format!("{key}-{id}"),
            None => key.into(),
        }
    }

    pub fn dispatch(&mut self, cmd: UiCommand) -> bool {
        use UiCommand::*;
        let active = &self.app.settings.active_subscription_id;
        let changing_subscription = match &cmd {
            SelectProxy {
                subscription_id, ..
            }
            | TestChainDelay {
                subscription_id, ..
            }
            | TestGroupDelay {
                subscription_id, ..
            } if subscription_id != active => {
                self.show_toast(ToastLevel::Warning, "订阅已切换，请重新选择节点", None);
                return false;
            }
            SwitchSubscription(id) => active.as_ref() != Some(id),
            DeleteSubscription(id) => active.as_ref() == Some(id),
            _ => false,
        };
        if let SetPrivacyMode(enabled) = &cmd {
            self.app.settings.privacy_mode = *enabled;
            self.privacy_unconfirmed = *enabled && self.bridge.is_some();
        }
        let has_bridge = self.bridge.is_some();
        if let Some(bridge) = &self.bridge {
            // No optimistic copy of credentials or request payloads is needed.
            if matches!(
                cmd,
                AddRemoteSubscription { .. }
                    | AddLocalProfile { .. }
                    | AddProxyLinks { .. }
                    | PreviewSubscription { .. }
                    | ConfirmSubscription { .. }
                    | EditSubscription {
                        source: Some(_),
                        ..
                    }
                    | SaveUsagePreferences { .. }
                    | SyncSubscriptionUsage { .. }
                    | CalibrateSubscriptionUsage { .. }
            ) {
                if bridge.command_tx.try_send(cmd).is_err() {
                    return false;
                }
                self.bump_overview_rev();
                return true;
            }
            if bridge.command_tx.try_send(cmd.clone()).is_err() {
                return false;
            }
        }
        let selecting = matches!(cmd, SelectProxy { .. } | SetMode(_));
        if has_bridge && selecting {
            self.pending_selections = self.pending_selections.saturating_add(1);
            self.last_selection = Instant::now();
        }
        if changing_subscription
            || selecting
            || matches!(cmd, SetDialerProxy { .. })
            || matches!(&cmd, SetManualExitCheck(manual) if *manual != self.app.settings.manual_exit_check)
        {
            self.app.invalidate_exit();
            self.site_request = None;
            self.site_report = None;
        }
        if changing_subscription {
            self.exit_stability.reset(unix_now(), has_bridge);
        }
        if has_bridge && self.subscriptions.imported_id.is_some() {
            match &cmd {
                SwitchSubscription(_) => self.subscriptions.switch_pending = true,
                ToggleSystemProxy | ForceTakeoverSystemProxy => {
                    self.subscriptions.proxy_pending = self.app.core_status.is_running();
                }
                _ => {}
            }
        }
        if !has_bridge || !changing_subscription {
            let previous = self.app.mode;
            let closing = matches!(cmd, CloseConnections(_));
            apply_optimistic_command(&mut self.app, cmd);
            self.proxy.mode_changed(&self.app, previous);
            if closing {
                self.connections.reconcile(&self.app);
            }
        }
        self.bump_overview_rev();
        true
    }

    /// Notifies the resident daemon that `meowoo-window` is visible so it upgrades telemetry
    /// streams from `Hibernate` to `StreamProfile::Full` (retrying in `on_poll` if full).
    pub(crate) fn report_main_visible(&mut self) {
        if self.visibility_sync != VisibilitySync::Sent {
            self.visibility_sync = if self.report_needs_retry(UiCommand::SetUiVisibility {
                main_visible: true,
                popover_visible: false,
            }) {
                VisibilitySync::PendingRetry
            } else {
                VisibilitySync::Sent
            };
        }
    }

    fn report_needs_retry(&self, cmd: UiCommand) -> bool {
        self.bridge.as_ref().is_some_and(|bridge| {
            matches!(bridge.command_tx.try_send(cmd), Err(TrySendError::Full(_)))
        })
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
        self.page_sync_pending = self.report_needs_retry(UiCommand::WindowPage(self.app.page));
    }

    #[must_use]
    pub(crate) fn apply_scene_rate_ticks(&mut self, clock: f64, tx: &mut Tx) -> bool {
        let mut changed = false;
        while let Some(tick) = self
            .scene_rate_ticks
            .pop_front_if(|tick| tick.at_secs <= clock + 1e-6)
        {
            self.app.apply_event(BackendEvent::Traffic(TrafficSample {
                down: tick.down_bps,
                up: tick.up_bps,
                down_total: self.app.session_down_bytes.saturating_add(tick.down_bps),
                up_total: self.app.session_up_bytes.saturating_add(tick.up_bps),
            }));
            changed = true;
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
            && !has_leaf_nodes(&self.app)
    }

    /// Returns true while the live main window is viewing Overview in `TrafficWindow::Wave` mode
    /// with an active core so the 176pt live waveform updates smoothly at 60fps.
    #[must_use]
    pub fn should_animate_traffic_wave(&self) -> bool {
        self.bridge.is_some()
            && !self.menubar_only
            && !self.app.settings.privacy_mode
            && self.app.page == Page::Overview
            && self.traffic_window == TrafficWindow::Wave
            && self.app.core_is_serving()
            && !self.shows_overview_welcome()
    }

    /// Advances the Overview live traffic waveform phase and eases both Proxy/Direct amplitudes
    /// toward real-time throughput using Rune's logical clock.
    pub fn advance_traffic_wave(&mut self, clock: f64) -> bool {
        let active = self.app.core_is_serving();
        let [target_proxy, target_direct] = wave_targets(&self.app);
        let dt = self
            .traffic_wave_last_clock
            .replace(clock)
            .map_or(1.0 / 60.0, |prev| (clock - prev).clamp(0.0, 0.1) as f32);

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
        self.receive_toast(ToastNotice::new(level, title, summary, detail));
    }

    pub(crate) fn port_conflict_notice(&self) -> Option<ToastNotice> {
        (self.app.update_restore == meowoo_model::UpdateRestore::WaitingForPort).then(|| {
            let port = self.app.active_mixed_port();
            ToastNotice::new(
                ToastLevel::Warning,
                format!("代理端口 {port} 已被占用"),
                Some("释放端口后会自动重试，也可以在设置中修改代理端口。".into()),
                None,
            )
        })
    }

    fn receive_toast(&mut self, notice: ToastNotice) {
        self.app.toast = Some(notice);
        self.toast_details_open = false;
        self.toast_shown_at = Some(Instant::now());
    }

    pub(crate) fn dismiss_toast(&mut self) {
        self.app.toast = None;
        self.toast_details_open = false;
        self.toast_shown_at = None;
    }

    pub fn maybe_auto_dismiss_toast(&mut self) -> bool {
        if self.app.toast.is_none() {
            self.toast_shown_at = None;
        }
        if !self.has_auto_dismissing_toast() {
            return false;
        }
        let shown = *self.toast_shown_at.get_or_insert_with(Instant::now);
        if shown.elapsed() >= TOAST_AUTO_DISMISS {
            self.dismiss_toast();
            return true;
        }
        false
    }

    pub fn has_auto_dismissing_toast(&self) -> bool {
        self.app
            .toast
            .as_ref()
            .is_some_and(|t| t.level != ToastLevel::Error && !self.toast_details_open)
    }

    fn apply_window_event(&mut self, event: BackendEvent) -> EventImpact {
        use BackendEvent::*;
        use EventImpact::{Consumed, Overview, Port, Route, WindowOnly};
        match event {
            Connections(_) if self.connections.paused => {
                self.app.reset_connection_baseline();
                return Overview;
            }
            Connections(_) | CoreStatus(_) | CoreUpgradeStage(_) => {
                let running = matches!(event, CoreStatus(meowoo_model::CoreStatus::Running { .. }));
                let status_changed = !matches!(event, Connections(_));
                self.app.apply_event(event);
                self.connections.reconcile(&self.app);
                if status_changed && !self.app.core_is_serving() {
                    self.subscriptions.proxy_pending = false;
                    self.app.testing_group = None;
                }
                if running {
                    self.sync_live_uptime();
                }
                return Overview;
            }
            Proxies(_) => {
                let had_global = self.app.global_proxy_group().is_some();
                self.app.apply_event(event);
                self.proxy.reconcile(&self.app, had_global);
                return Route;
            }
            Config(_) => {
                let previous = self.app.mode;
                self.app.apply_event(event);
                self.proxy.mode_changed(&self.app, previous);
                return Port;
            }
            Settings(_) | Subscriptions(..) => {
                if matches!(event, Subscriptions(..)) {
                    self.subscriptions.switch_pending = false;
                }
                if subscription_changed(&self.app, &event) {
                    self.proxy.selected_group = None;
                }
                return self.project(event, EventImpact::Subscriptions);
            }
            SiteDiagnosis(report) => {
                if take_reply(&mut self.site_request, report.request, &report.domain) {
                    self.site_report = Some(report);
                }
            }
            RuleSaved { request_id, index } => self.rules.acknowledge(&self.app, request_id, index),
            RequestAppQuitForUpdate => self.pending_quit_for_update = true,
            DnsQueryAnswer(ref answer)
                if !answer
                    .name
                    .trim_end_matches('.')
                    .eq_ignore_ascii_case(self.dns.submitted.trim_end_matches('.')) =>
            {
                return Consumed(false);
            }
            PrivacyMode { enabled, persisted } => {
                if enabled != self.app.settings.privacy_mode {
                    return Consumed(false);
                }
                self.privacy_unconfirmed = enabled && !persisted;
                return self.project(event, Overview);
            }
            RouteChanged { selection_complete } => {
                if selection_complete {
                    self.pending_selections = self.pending_selections.saturating_sub(1);
                }
                return self.project(event, Route);
            }
            ExitChecking(_) | ExitIp { .. } if self.pending_selections != 0 => {
                return Consumed(false);
            }
            SubscriptionUsageSyncFinished {
                request_id,
                subscription_id,
            } => {
                let matched = take_reply(&mut self.usage_sync, request_id, &subscription_id);
                return Consumed(matched);
            }
            UsagePreferencesSaved {
                request_id,
                subscription_id,
                result,
            } => {
                if let Some(pending) = self
                    .pending_usage_save
                    .take_if(|p| p.request_id == request_id && p.subscription_id == subscription_id)
                    && self.stats_config_modal_open
                {
                    match result {
                        Ok(()) => self.finish_usage_save(pending.receipt),
                        Err(error) => self.stats_modal_error = Some(error),
                    }
                    return Consumed(true);
                }
                return Consumed(false);
            }
            SubscriptionPreview { request_id, result } => {
                return Consumed(self.subscriptions.finish_preview(request_id, result));
            }
            SubscriptionImportResult { request_id, result } => {
                return Consumed(self.finish_subscription_import(request_id, result));
            }
            SubscriptionImportFinished { .. } if self.subscriptions.request.is_some() => {
                return Consumed(false);
            }
            SubscriptionImportFinished { ok, error } => {
                self.subscriptions
                    .finish_legacy_import(&self.app, ok, error);
            }
            SubscriptionSourceLoaded { id, source } => self.subscriptions.load_source(&id, source),
            SubscriptionEditFinished { id, ok, error } => {
                self.subscriptions.finish_edit(&id, ok, error)
            }
            Toast(notice) => self.receive_toast(notice),
            SystemProxy(_) | SystemProxyTakeoverRequired(_) => {
                self.subscriptions.proxy_pending = false;
                self.app.apply_event(event);
            }
            UpdateRestore(_) | ActivePort(_) => {
                let impact = if matches!(event, ActivePort(_)) {
                    Port
                } else {
                    WindowOnly
                };
                let previous = self.port_conflict_notice();
                self.app.apply_event(event);
                let current = self.port_conflict_notice();
                if previous != current {
                    if let Some(notice) = current {
                        self.receive_toast(notice);
                    } else if self.app.toast == previous {
                        self.dismiss_toast();
                    }
                }
                return impact;
            }
            ProxyDialers(_) => return self.project(event, Route),
            TrafficAccounting(_)
            | ProcessMemory(_)
            | Statistics(_)
            | Rules(_)
            | GroupDelayTesting { .. }
            | LogsBatch(_)
            | ExitChecking(_)
            | ExitIp { .. } => return self.project(event, Overview),
            Capabilities { .. }
            | Traffic(_)
            | RuleProviders(_)
            | DnsResults(_)
            | DnsQueryAnswer(_)
            | Tun(_)
            | HelperService(_)
            | CoreUpdateChecked(_)
            | CoreUpdateChecking(_)
            | CoreUpgradeProgress { .. }
            | AppUpdateStatus(_)
            | ConfigPath(_)
            | SystemHostsRuleCount(_) => self.app.apply_event(event),
        }
        WindowOnly
    }

    fn project(&mut self, event: BackendEvent, impact: EventImpact) -> EventImpact {
        self.app.apply_event(event);
        impact
    }

    pub fn drain_backend_events(&mut self) -> bool {
        use EventImpact::*;
        let (events, disconnected) = drain(self.bridge.as_ref().map(|b| &b.event_rx));
        let mut changed = disconnected;
        let latest_stats = events
            .iter()
            .rposition(|event| matches!(event, BackendEvent::Statistics(_)));
        let mut overview_changed = false;
        let mut route_snapshot = false;
        for (index, ev) in events.into_iter().enumerate() {
            if !matches!(ev, BackendEvent::Statistics(_)) || latest_stats == Some(index) {
                self.exit_stability.observe(&self.app, &ev, unix_now());
            }
            let previous_route = self.app.route_revision;
            let impact = self.apply_window_event(ev);
            if let Consumed(redraw) = impact {
                changed |= redraw;
                continue;
            }
            overview_changed |= impact != WindowOnly;
            route_snapshot |= matches!(impact, Route | Port | Subscriptions);
            if self.app.route_revision != previous_route {
                self.site_request = None;
                self.site_report = None;
            }
            self.subscriptions
                .reconcile(&self.app.settings.subscriptions, impact == Subscriptions);
            if impact == Port && !self.port_edit.focused {
                self.port_edit
                    .replace_text(self.app.active_mixed_port().to_string());
                self.port_error = None;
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
        if self.rules.expire_pending(&self.app) {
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
        self.backend_disconnected |= disconnected;
        self.exiting_window_only |= disconnected;
        // A snapshot that empties the list or drops the held row unmounts it mid-drag, so its
        // release never arrives.
        if self.proxy.drag.is_some_and(|d| {
            !has_leaf_nodes(&self.app) || d.from >= self.app.proxies.visible_groups().len()
        }) {
            self.proxy.drag = None;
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

    pub fn go(&mut self, page: Page) {
        self.connections.confirm = None;
        if self.app.page != page {
            if page == Page::Proxies && self.app.global_proxy_group().is_some() {
                self.proxy.selected_group = Some("GLOBAL".into());
                self.clear_proxy_filters();
            }
            self.app.page = page;
            if self.window_control_rx.is_some() {
                self.report_page();
            }
        }
        self.chain_editor = None;
        self.subscriptions.source_edit.set_revealed(false);
        if page == Page::Overview {
            self.bump_overview_rev();
        }
        // A row unmounted mid-drag never hears its release; drop the drag with it.
        self.proxy.drag = None;
        self.proxy.drop_swallows_press = false;
        if page != Page::Connections {
            self.connections.selected_id = None;
        }
        if page != Page::Settings {
            self.port_error = None;
            self.close_sysproxy_bypass_edit();
            self.subscriptions.more_id = None;
            self.subscriptions.delete_id = None;
            self.subscriptions.close_edit();
        }
        if page != Page::Stats {
            self.close_stats_usage_modal();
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

    fn usage_success(
        &mut self,
        target: Option<&str>,
        title: &str,
        summary: impl FnOnce(&str) -> String,
    ) {
        let usage = self.resolve_usage_for_target(target);
        if self.bridge.is_none() {
            let id = usage.subscription_id.as_str();
            let cfg = self.app.settings.usage_estimate_mut(Some(id));
            if let Some((_, toast)) = usage.take_usage_alert(cfg) {
                return self.show_toast(toast.level, toast.title, toast.summary);
            }
        }
        let message = summary(&usage.subscription_name);
        self.show_toast(ToastLevel::Success, title, Some(message));
    }

    pub fn open_stats_usage_modal(&mut self) {
        self.pending_usage_save = None;
        let sub = self.app.stats_target_subscription();
        let scope = AppSettings::rule_scope_key(sub.map(|s| s.id.as_str()));
        let cfg = usage_config(&self.app.settings, scope);
        let quota_gb_str = cfg
            .quota_bytes
            .or_else(|| sub.and_then(|s| s.total_bytes))
            .filter(|&b| b > 0)
            .map(|bytes| quota_gb_label(bytes, 0.01))
            .unwrap_or_default();
        self.stats_modal_target_sub_id = sub.map(|s| s.id.clone());
        self.stats_modal_quota_edit.replace_text(quota_gb_str);
        self.stats_modal_reset_edit
            .replace_text(cfg.reset_day.clamp(1, 31).to_string());
        self.stats_modal_zone_edit
            .replace_text(cfg.reset_offset.to_string().trim_start_matches("UTC"));
        self.stats_modal_auto_mult = cfg.auto_parse_multiplier;
        self.stats_modal_alerts_enabled = cfg.alerts_enabled;
        self.stats_modal_system_notifications = cfg.system_notifications_enabled;
        self.stats_modal_thresholds
            .clone_from(&cfg.alert_thresholds_pct);
        if self.stats_modal_thresholds.is_empty() {
            self.stats_modal_thresholds.extend(USAGE_ALERT_THRESHOLDS);
        }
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
        let thresholds = &mut self.stats_modal_thresholds;
        if let Some(pos) = thresholds.iter().position(|&t| t == threshold) {
            if thresholds.len() > 1 {
                thresholds.remove(pos);
            }
        } else {
            thresholds.push(threshold);
            thresholds.sort_unstable();
            thresholds.dedup();
        }
        self.stats_modal_error = None;
    }

    pub fn save_stats_usage_modal(&mut self) {
        self.submit_usage_save(self.usage_preferences().map(Some));
    }

    pub fn clear_stats_usage_config(&mut self) {
        self.submit_usage_save(Ok(None));
    }

    fn usage_preferences(&self) -> Result<UsagePreferences, &'static str> {
        let quota_bytes = usage_bytes(&self.stats_modal_quota_edit.text, UsageAmount::Quota)?;
        let reset = self.stats_modal_reset_edit.text.trim();
        let reset_day = reset
            .parse::<u8>()
            .map_err(|_| "每月重置日需为 1 到 31 之间的整数")?;
        if !(1..=31).contains(&reset_day) {
            return Err("每月重置日需在 1 到 31 之间");
        }
        Ok(UsagePreferences {
            quota_bytes,
            reset_day,
            reset_offset: self.stats_modal_zone_edit.text.parse()?,
            auto_parse_multiplier: self.stats_modal_auto_mult,
            alerts_enabled: self.stats_modal_alerts_enabled,
            system_notifications_enabled: self.stats_modal_system_notifications,
            alert_thresholds_pct: self.stats_modal_thresholds.clone(),
        })
    }

    pub(crate) fn saving_usage(&self) -> bool {
        self.pending_usage_save.is_some()
    }

    fn submit_usage_save(&mut self, input: Result<Option<UsagePreferences>, &'static str>) {
        if let Some(id) = &self.stats_modal_target_sub_id
            && self.subscription(id).is_none()
        {
            self.close_stats_usage_modal();
            self.show_toast(
                ToastLevel::Info,
                "目标订阅已删除",
                Some("已取消保存用量预估设置，未修改其他订阅配置".into()),
            );
            return;
        }
        if let Err(error) = input.and_then(|prefs| self.commit_usage(prefs)) {
            self.stats_modal_error = Some(error.into());
        }
    }

    fn commit_usage(&mut self, preferences: Option<UsagePreferences>) -> Result<(), &'static str> {
        if self.saving_usage() {
            return Ok(());
        }
        let sub_id = self.stats_modal_target_sub_id.as_deref();
        let scope = AppSettings::rule_scope_key(sub_id);
        self.stats_modal_error = None;
        let receipt = preferences
            .as_ref()
            .map(|p| (p.quota_bytes, p.reset_day, p.reset_offset));
        if self.bridge.is_some() {
            let request_id = next_request_id();
            let subscription_id = scope.to_owned();
            if !self.dispatch(UiCommand::SaveUsagePreferences {
                request_id,
                subscription_id: subscription_id.clone(),
                preferences,
            }) {
                return Err("用量设置未能提交，请重试");
            }
            self.pending_usage_save = Some(PendingUsageSave {
                request_id,
                subscription_id,
                receipt,
            });
            return Ok(());
        }

        if let Some(prefs) = preferences {
            let reweight = self.app.settings.usage_estimate(scope).is_some_and(|cfg| {
                cfg.calibration.is_some()
                    && cfg.auto_parse_multiplier != prefs.auto_parse_multiplier
            });
            let before = reweight.then(|| {
                let usage = self.resolve_usage_for_target(sub_id);
                (usage.cycle_key, usage.used_bytes)
            });
            let cfg = self.app.settings.usage_estimate_mut(sub_id);
            prefs.apply_to(cfg, self.app.traffic_accounting.as_of_unix)?;
            if let Some((cycle, used)) = before {
                let weighted = self.resolve_usage_for_target(sub_id).weighted_proxy_bytes;
                let cfg = self.app.settings.existing_usage_estimate_mut(scope);
                if let Some(cal) = cfg.and_then(|cfg| cfg.calibration.as_mut())
                    && cal.cycle_key == cycle
                {
                    cal.calibrated_used_bytes = used;
                    cal.baseline_weighted_bytes = weighted;
                }
            }
        } else {
            let cfg = self.app.settings.usage_estimate_mut(sub_id);
            cfg.quota_bytes = None;
            cfg.calibration = None;
            self.app.settings.prune_default_usage_estimate(sub_id);
        }
        self.finish_usage_save(receipt);
        Ok(())
    }

    fn finish_usage_save(&mut self, receipt: Option<UsageReceipt>) {
        let target = self.stats_modal_target_sub_id.take();
        self.close_stats_usage_modal();
        self.stats_calibrate_error = None;
        let Some((quota, day, offset)) = receipt else {
            self.stats_calibrate_edit.clear();
            self.show_toast(
                ToastLevel::Info,
                "已清除本地用量预估配置",
                Some("无机场流量头时将回到未设置状态".into()),
            );
            return;
        };
        self.usage_success(target.as_deref(), "已保存用量预估设置", |name| {
            let quota = format_bytes(quota);
            format!("{name} · 套餐 {quota} · 每月 {day} 日重置（{offset}）")
        });
    }

    pub(crate) fn syncing_subscription(&self) -> Option<&str> {
        self.usage_sync.as_ref().map(|(_, id)| id.as_str())
    }

    /// Triggers a real remote sync for a provider subscription.
    pub fn retry_stats_provider_sync(&mut self) {
        if self.usage_sync.is_some() {
            return;
        }
        self.stats_calibrate_error = None;
        let Some(target) = self.app.stats_target_subscription() else {
            return;
        };
        let subscription_id = target.id.clone();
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
        let target = self.app.stats_target_subscription();
        let before = self.app.resolve_subscription_usage_view(target);
        if before.source_state == UsageSourceState::ProviderData {
            return self.retry_stats_provider_sync();
        }
        let sub_id = target.map(|_| before.subscription_id.as_str());
        let scope = AppSettings::rule_scope_key(sub_id);
        let calibrated_used_bytes =
            match usage_bytes(&self.stats_calibrate_edit.text, UsageAmount::Calibration) {
                Ok(bytes) => bytes,
                Err(error) => {
                    self.stats_calibrate_error = Some(error.into());
                    return;
                }
            };
        let live = self.bridge.is_some();
        if live
            && !self.dispatch(UiCommand::CalibrateSubscriptionUsage {
                subscription_id: scope.into(),
                used_bytes: calibrated_used_bytes,
            })
        {
            self.stats_calibrate_error = Some("校准未能提交，请重试".into());
            return;
        }
        self.stats_calibrate_error = None;
        self.stats_calibrate_edit.clear();
        if live {
            return self.show_toast(ToastLevel::Info, "校准请求已提交", None);
        }
        let accounting = &self.app.traffic_accounting;
        let ledger_ts = accounting
            .subscription_usages
            .get(scope)
            .map_or(0, |s| s.calibration.calibrated_at_unix);
        let anchored_at_unix = accounting.as_of_unix.max(ledger_ts).saturating_add(1);
        self.app.settings.usage_estimate_mut(sub_id).calibration = Some(UsageCalibration {
            cycle_key: before.cycle_key,
            calibrated_used_bytes,
            baseline_weighted_bytes: before.weighted_proxy_bytes,
            updated_label: "刚刚".into(),
            anchored_at_unix,
        });

        self.usage_success(sub_id, "已校准本周期已用流量", |name| {
            format!(
                "{name} 当前基准已设为 {}",
                format_bytes(calibrated_used_bytes)
            )
        });
    }

    pub fn toggle_theme(&mut self, currently_dark: bool) {
        let theme = if currently_dark {
            ThemePreference::Light
        } else {
            ThemePreference::Dark
        };
        self.dispatch(UiCommand::SetTheme(theme));
    }

    pub(crate) fn toggle_system_proxy(&mut self) {
        self.dispatch(UiCommand::ToggleSystemProxy);
    }

    pub(crate) fn tun_busy(&self) -> bool {
        self.app.tun_status.is_busy() || self.app.helper_service.is_busy()
    }

    pub(crate) fn tun_warning(&self) -> bool {
        matches!(
            self.app.tun_status,
            TunStatus::BlockedByOther { .. } | TunStatus::HelperVersionMismatch { .. }
        )
    }

    pub(crate) fn toggle_tun(&mut self) {
        if !self.tun_busy() {
            self.dispatch(UiCommand::ToggleTun);
        }
    }

    pub fn set_mode(&mut self, mode: OutboundMode) {
        self.dispatch(UiCommand::SetMode(mode));
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::sync::mpsc;

    use meowoo_model::{CoreStatus, SubscriptionMeta, ThemePreference};

    use super::*;

    #[test]
    fn new_window_preserves_editor_modes_carets_and_table_defaults() {
        let ui = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
        for edit in [
            &ui.chain_search,
            &ui.proxy.search,
            &ui.logs.search,
            &ui.connections.search,
            &ui.dns.search,
            &ui.rules.search,
            &ui.rules.draft,
            &ui.stats_calibrate_edit,
            &ui.subscriptions.name_edit,
            &ui.subscriptions.edit_name,
        ] {
            assert!(*edit == TextEdit::new(""));
        }
        for edit in [&ui.subscriptions.source_edit, &ui.subscriptions.edit_source] {
            assert!(*edit == TextEdit::new("").secure());
        }
        assert!(ui.port_edit == TextEdit::new(ui.app.active_mixed_port().to_string()));
        assert!(
            ui.sysproxy_bypass_edit
                == TextEdit::new(format_system_proxy_bypass_for_editor(
                    &ui.app.settings.system_proxy_bypass
                ))
        );
        assert!(ui.dns.query == TextEdit::new("chatgpt.com"));
        assert_eq!(ui.dns.submitted, ui.dns.query.text);
        assert_eq!(ui.dns.limit, crate::pages::dns::RECORD_PAGE_SIZE);
        assert_eq!(
            (ui.connections.limit, ui.logs.limit, ui.rules.limit),
            (120, 150, 150)
        );
        assert_eq!(ui.logs.level, Some(meowoo_model::LogLevel::Info));
        assert!(ui.stats_modal_quota_edit == TextEdit::new("200"));
        assert!(ui.stats_modal_reset_edit == TextEdit::new("1"));
        assert!(ui.stats_modal_zone_edit == TextEdit::new("+00:00"));
        assert!(ui.stats_modal_auto_mult && ui.stats_modal_alerts_enabled);
        assert!(!ui.stats_modal_system_notifications);
        assert_eq!(ui.stats_modal_thresholds, USAGE_ALERT_THRESHOLDS);
    }

    #[test]
    fn focused_drafts_survive_port_refresh_and_switch_until_target_removal() {
        let (command_tx, _commands) = mpsc::sync_channel(8);
        let (events, event_rx) = mpsc::sync_channel(8);
        let mut ui = UiState::new(
            AppState::demo_fixture(ThemePreference::Dark, false),
            Some(UiBridge {
                command_tx,
                event_rx,
                on_waker_ready: None,
                on_ready: None,
                on_quit: None,
            }),
        );
        ui.go(Page::Settings);
        let id = ui.app.active_subscription().unwrap().id.clone();
        let mut subs = ui.app.settings.subscriptions.clone();
        let other = subs.iter().find(|s| s.id != id).unwrap().id.clone();
        ui.open_subscription_edit(&id, "draft", false);
        ui.port_edit.replace_text("7");
        ui.port_edit.focused = true;
        ui.port_error = Some("editing".into());
        let edit = &mut ui.subscriptions.edit_source;
        edit.replace_text("edited");
        edit.set_selection(2, 4);
        edit.focused = true;
        edit.set_revealed(true);
        let draft = edit.clone();
        ui.subscriptions.edit_source_dirty = true;
        events
            .send(BackendEvent::ActivePort(
                meowoo_model::Port::try_new(8123).unwrap(),
            ))
            .unwrap();
        events
            .send(BackendEvent::Subscriptions(
                subs.clone(),
                Some(other.clone()),
            ))
            .unwrap();
        events
            .send(BackendEvent::SubscriptionSourceLoaded {
                id: id.clone(),
                source: Some("late".into()),
            })
            .unwrap();
        assert!(ui.drain_backend_events());
        assert_eq!(ui.port_edit.text, "7");
        assert_eq!(ui.port_error.as_deref(), Some("editing"));
        assert!(ui.subscriptions.edit_source == draft);
        assert_eq!(ui.subscriptions.editing_id.as_ref(), Some(&id));
        assert!(ui.proxy.selected_group.is_none());
        subs.retain(|sub| sub.id != id);
        ui.port_edit.focused = false;
        events
            .send(BackendEvent::Subscriptions(subs, Some(other)))
            .unwrap();
        events
            .send(BackendEvent::ActivePort(
                meowoo_model::Port::try_new(8124).unwrap(),
            ))
            .unwrap();
        assert!(ui.drain_backend_events());
        assert_eq!(ui.port_edit.text, "8124");
        assert!(ui.port_error.is_none());
        assert!(ui.subscriptions.editing_id.is_none());
        assert!(ui.subscriptions.edit_source.text.is_empty());
        assert!(!ui.subscriptions.edit_source.is_revealed());
        assert!(ui.subscriptions.edit_source.is_secure());
    }

    #[test]
    fn save_receipt_uses_submitted_amount_and_cycle_even_after_draft_changes() {
        let (command_tx, commands) = mpsc::sync_channel(4);
        let (events, event_rx) = mpsc::sync_channel(4);
        let mut ui = UiState::new(
            AppState::demo_fixture(ThemePreference::Light, false),
            Some(UiBridge {
                command_tx,
                event_rx,
                on_waker_ready: None,
                on_ready: None,
                on_quit: None,
            }),
        );
        ui.open_stats_usage_modal();
        ui.stats_modal_quota_edit.replace_text("24");
        ui.stats_modal_reset_edit.replace_text("9");
        ui.stats_modal_zone_edit.replace_text("+05:30");
        ui.save_stats_usage_modal();
        let UiCommand::SaveUsagePreferences {
            request_id,
            subscription_id,
            ..
        } = commands.try_recv().unwrap()
        else {
            panic!("expected usage settings");
        };
        ui.stats_modal_quota_edit.replace_text("99");
        ui.stats_modal_reset_edit.replace_text("13");
        ui.stats_modal_zone_edit.replace_text("-03:00");
        for id in ["unrelated", subscription_id.as_str()] {
            events
                .send(BackendEvent::UsagePreferencesSaved {
                    request_id,
                    subscription_id: id.into(),
                    result: Ok(()),
                })
                .unwrap();
            assert_eq!(ui.drain_backend_events(), id == subscription_id);
            assert_eq!(ui.saving_usage(), id != subscription_id);
        }
        let message = ui.app.toast.unwrap().summary.unwrap();
        assert!(message.contains(&format_bytes(24 << 30)));
        assert!(message.ends_with("每月 9 日重置（UTC+05:30）"));
    }

    #[test]
    fn connection_pause_resume_rebaselines_without_multi_second_speed_spike() {
        use meowoo_model::{ConnectionEntry, ConnectionsSnapshot};
        let mut state = UiState::new(AppState::default(), None);
        let snap = |up, down| ConnectionsSnapshot {
            rates_sampled: false,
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

        state.apply_window_event(BackendEvent::Connections(snap(100, 1_000)));
        state.apply_window_event(BackendEvent::Connections(snap(150, 1_500)));
        assert_eq!(state.app.connections.connections[0].up_speed, 50);
        assert_eq!(state.app.connections.connections[0].down_speed, 500);

        state.connections.selected_id = Some("c1".into());
        state.connections.paused = true;
        state.apply_window_event(BackendEvent::Connections(snap(10_000, 100_000)));
        assert_eq!(state.app.connections.connections[0].download, 1_500);

        assert_eq!(state.connections.selected_id.as_deref(), Some("c1"));
        state.connections.paused = false;
        state.apply_window_event(BackendEvent::Connections(snap(10_500, 105_000)));
        assert_eq!(state.app.connections.connections[0].up_speed, 0);
        assert_eq!(state.app.connections.connections[0].down_speed, 0);

        state.apply_window_event(BackendEvent::Connections(snap(10_600, 105_800)));
        assert_eq!(state.app.connections.connections[0].up_speed, 100);
        assert_eq!(state.app.connections.connections[0].down_speed, 800);
        state.apply_window_event(BackendEvent::Connections(ConnectionsSnapshot::default()));
        assert!(state.connections.selected_id.is_none());
    }

    #[test]
    fn proxy_selection_tracks_global_mode_and_hidden_groups() {
        use meowoo_model::{CoreConfigSnapshot, ProxyNode, RegionCode, RegionFilter};
        let mut ui = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
        assert_eq!(ui.proxy.selected_group.as_deref(), Some("自动选择"));
        let mut snapshot = ui.app.proxies.clone();
        snapshot.proxies.insert(
            "GLOBAL".into(),
            ProxyNode {
                name: "GLOBAL".into(),
                proxy_type: "Selector".into(),
                all: Some(vec!["自动选择".into(), "DIRECT".into()]),
                now: Some("自动选择".into()),
                ..Default::default()
            },
        );
        ui.proxy.region = RegionFilter::Region(RegionCode::Jp);
        ui.apply_window_event(BackendEvent::Config(CoreConfigSnapshot {
            mode: "global".into(),
            ..Default::default()
        }));
        assert_eq!(ui.proxy.region, RegionFilter::All);
        ui.apply_window_event(BackendEvent::Proxies(snapshot.clone()));
        assert_eq!(ui.proxy.selected_group.as_deref(), Some("GLOBAL"));
        ui.proxy.selected_group = Some("OpenAI".into());
        ui.apply_window_event(BackendEvent::Proxies(snapshot.clone()));
        assert_eq!(ui.proxy.selected_group.as_deref(), Some("OpenAI"));
        snapshot.proxies.get_mut("OpenAI").unwrap().hidden = Some(true);
        ui.apply_window_event(BackendEvent::Proxies(snapshot));
        assert_eq!(ui.proxy.selected_group.as_deref(), Some("GLOBAL"));
        ui.set_mode(OutboundMode::Rule);
        assert_eq!(ui.proxy.selected_group.as_deref(), Some("兜底"));
    }

    #[test]
    fn selection_survives_live_upgrade_and_clears_when_the_session_ends() {
        use meowoo_model::{PreUpgradeCore, UpgradeStage};
        let mut ui = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
        ui.connections.selected_id = Some("c1".into());
        let previous = PreUpgradeCore::Alive(ui.app.core_status.live_session().unwrap());
        ui.apply_window_event(BackendEvent::CoreStatus(CoreStatus::Upgrading {
            previous,
            from_version: "0.30.0".into(),
            to_version: "0.31.0".into(),
            stage: UpgradeStage::Authorizing,
        }));
        assert_eq!(ui.connections.selected_id.as_deref(), Some("c1"));
        ui.apply_window_event(BackendEvent::CoreUpgradeStage(UpgradeStage::Restarting));
        assert!(ui.connections.selected_id.is_none());
    }

    #[test]
    fn reopening_a_window_keeps_the_page_and_notice_but_gets_fresh_controls() {
        let mut app = AppState::demo_fixture(ThemePreference::Dark, true);
        app.page = Page::Connections;
        app.apply_event(BackendEvent::Toast(ToastNotice::new(
            ToastLevel::Error,
            "测试",
            None,
            Some("详情".into()),
        )));
        app.active_port = Some(meowoo_model::Port::try_new(17890).unwrap());
        let mut first = UiState::new(app, None);
        first.port_edit.replace_text("20000");
        first.logs.frozen = Some(first.app.logs.clone());
        first.dns.query.replace_text("openai.com");
        first.toast_details_open = true;
        first.connections.paused = true;
        first.connections.selected_id = Some("c1".into());
        first.rules.draft.replace_text("DOMAIN,example.org,DIRECT");
        first.app.release_transient_buffers();
        assert_eq!(first.rules.draft.text, "DOMAIN,example.org,DIRECT");
        assert_eq!(first.dns.query.text, "openai.com");
        let second = UiState::new(first.app, None);
        assert_eq!(second.port_edit.text, "17890");
        assert_eq!(second.dns.query.text, "chatgpt.com");
        assert!(second.logs.frozen.is_none());
        assert_eq!(second.app.page, Page::Connections);
        assert_eq!(second.app.toast.as_ref().unwrap().title, "测试");
        assert!(!second.toast_details_open);
        assert!(!second.connections.paused);
        assert!(second.connections.selected_id.is_none());
        assert!(second.rules.draft.text.is_empty());
    }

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
        state.rules.pending = Some(PendingRule {
            request_id: 56,
            draft: raw.into(),
            subscription_id: state.app.settings.active_subscription_id.clone(),
            submitted_at: state.last_selection,
        });
        tx.send(BackendEvent::ExitChecking(3)).unwrap();
        assert!(state.drain_backend_events());
        assert!(state.app.exit_request.is_none());
        assert_eq!(state.rules.draft.text, raw);
        assert!(state.rules.pending.is_none());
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
        assert_eq!(live.traffic_window, TrafficWindow::Wave);
        assert!(live.should_animate_traffic_wave());

        let phase0 = live.traffic_wave_phase;
        assert!(live.advance_traffic_wave(1.0));
        assert!(live.advance_traffic_wave(1.016));
        assert!(
            live.traffic_wave_phase > phase0,
            "wave phase should advance smoothly with logical clock"
        );

        live.traffic_window = TrafficWindow::Seconds60;
        assert!(!live.should_animate_traffic_wave());

        live.traffic_window = TrafficWindow::Wave;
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
        apply_optimistic_command(&mut app, UiCommand::DeleteSubscription("a".into()));
        assert_eq!(label(&app), "测试 · 3");
        apply_optimistic_command(
            &mut app,
            UiCommand::EditSubscription {
                id: "b".into(),
                name: "备份".into(),
                source: None,
            },
        );
        assert_eq!(label(&app), "测试 · 3");
    }

    #[test]
    fn optimistic_delete_subscription_clears_its_scope() {
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        let target_id = app.settings.subscriptions[0].id.clone();
        let state = app
            .settings
            .subscription_states
            .entry(target_id.clone())
            .or_default();
        state
            .rule_overlay
            .get_or_insert_default()
            .record_append("DOMAIN-SUFFIX,example.test,DIRECT");
        state.usage_estimate = Some(Default::default());
        state.proxy_group_order = Some(vec!["节点选择".into()]);
        state.node_favorites = Some(vec!["香港 01".into()]);
        state.node_recents = Some(vec!["日本 01".into()]);
        state.dialer_overrides = Some([("出口".into(), "前置".into())].into());

        apply_optimistic_command(&mut app, UiCommand::DeleteSubscription(target_id.clone()));

        assert!(!app.settings.subscription_states.contains_key(&target_id));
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

    #[test]
    fn stale_replies_do_not_reconcile_an_edit_or_invalidate_the_overview() {
        let (command_tx, _commands) = mpsc::sync_channel(2);
        let (events, event_rx) = mpsc::sync_channel(8);
        let mut ui = UiState::new(
            AppState::default(),
            Some(UiBridge {
                command_tx,
                event_rx,
                on_waker_ready: None,
                on_ready: None,
                on_quit: None,
            }),
        );
        let revision = ui.overview_data_rev();
        ui.subscriptions.editing_id = Some("removed".into());
        ui.subscriptions.request = Some(12);
        ui.pending_selections = 1;
        for stale in [
            BackendEvent::SubscriptionImportFinished {
                ok: true,
                error: None,
            },
            BackendEvent::PrivacyMode {
                enabled: true,
                persisted: false,
            },
            BackendEvent::ExitChecking(7),
        ] {
            events.send(stale).unwrap();
        }
        assert!(!ui.drain_backend_events());
        assert!(!ui.privacy_unconfirmed);
        assert!(!ui.app.exit_pending);
        assert_eq!(ui.subscriptions.request, Some(12));
        assert_eq!(ui.subscriptions.editing_id.as_deref(), Some("removed"));
        assert_eq!(ui.overview_data_rev(), revision);
        events
            .send(BackendEvent::RouteChanged {
                selection_complete: true,
            })
            .unwrap();
        events.send(BackendEvent::ExitChecking(8)).unwrap();
        assert!(ui.drain_backend_events());
        assert!(ui.app.exit_pending);
        assert!(ui.subscriptions.editing_id.is_none());
        assert_ne!(ui.overview_data_rev(), revision);
    }

    #[test]
    fn pending_events_are_matched_and_applied_in_order_before_disconnect() {
        let (command_tx, commands) = mpsc::sync_channel(2);
        let (events, event_rx) = mpsc::sync_channel(8);
        let mut ui = UiState::new(
            AppState::demo_fixture(ThemePreference::Dark, false),
            Some(UiBridge {
                command_tx,
                event_rx,
                on_waker_ready: None,
                on_ready: None,
                on_quit: None,
            }),
        );
        let report = |request, domain: &str| {
            BackendEvent::SiteDiagnosis(meowoo_model::diagnosis::SiteDiagnosis {
                request,
                domain: domain.into(),
                ..Default::default()
            })
        };
        let ack = |request_id, id: &str| BackendEvent::SubscriptionUsageSyncFinished {
            request_id,
            subscription_id: id.into(),
        };
        ui.usage_sync = Some((42, "nebula".into()));
        ui.site_request = Some((7, "example.test".into()));
        events.send(ack(41, "nebula")).unwrap();
        events.send(ack(42, "other")).unwrap();
        assert!(!ui.drain_backend_events());
        assert_eq!(ui.syncing_subscription(), Some("nebula"));
        events.send(report(6, "example.test")).unwrap();
        events.send(report(7, "wrong.test")).unwrap();
        ui.drain_backend_events();
        assert!(ui.site_request.is_some() && ui.site_report.is_none());
        events.send(report(7, "example.test")).unwrap();
        assert!(ui.drain_backend_events());
        assert!(ui.site_request.is_none());
        assert_eq!(ui.site_report.as_ref().unwrap().domain, "example.test");
        events
            .send(BackendEvent::RouteChanged {
                selection_complete: false,
            })
            .unwrap();
        events.send(report(7, "example.test")).unwrap();
        events.send(ack(42, "nebula")).unwrap();
        drop(events);
        assert!(ui.drain_backend_events());
        assert!(ui.site_report.is_none());
        assert!(ui.syncing_subscription().is_none());
        assert!(ui.backend_disconnected && ui.exiting_window_only);
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn usage_input_errors_keep_their_priority_and_reject_nonfinite_quotas() {
        let mut ui = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
        ui.open_stats_usage_modal();
        ui.stats_modal_zone_edit.replace_text("+14:01");
        for (quota, reset, expected) in [
            ("bad", "bad", "请输入有效的套餐总额（数字，单位 GB）"),
            ("NaN", "bad", "套餐总额需大于 0 且不超过 100,000 GB"),
            ("inf", "bad", "套餐总额需大于 0 且不超过 100,000 GB"),
            ("100000", "bad", "每月重置日需为 1 到 31 之间的整数"),
            ("0.5", "32", "每月重置日需在 1 到 31 之间"),
            (
                "0.5",
                "31",
                "重置时区请输入 −12:00 至 +14:00 的 UTC 偏移，如 +08:00 或 +05:30",
            ),
        ] {
            ui.stats_modal_quota_edit.replace_text(quota);
            ui.stats_modal_reset_edit.replace_text(reset);
            ui.save_stats_usage_modal();
            assert_eq!(ui.stats_modal_error.as_deref(), Some(expected));
            assert!(ui.stats_config_modal_open && !ui.saving_usage());
        }
        ui.stats_modal_zone_edit.replace_text("+14:00");
        let prefs = ui.usage_preferences().unwrap();
        assert_eq!(prefs.quota_bytes, 1 << 29);
        assert_eq!(prefs.reset_day, 31);
        assert_eq!(prefs.reset_offset.to_string(), "UTC+14:00");
    }

    #[test]
    fn full_import_channel_keeps_masking_and_allows_retries_of_both_steps() {
        let (command_tx, rx) = mpsc::sync_channel(1);
        let (_events, event_rx) = mpsc::sync_channel(1);
        command_tx.try_send(UiCommand::ReloadConfig).unwrap();
        let mut ui = UiState::new(
            AppState::default(),
            Some(UiBridge {
                command_tx,
                event_rx,
                on_waker_ready: None,
                on_ready: None,
                on_quit: None,
            }),
        );
        ui.set_import_source("https://example.invalid/sub");
        ui.subscriptions.source_edit.set_revealed(true);
        ui.preview_subscription();
        assert!(ui.subscriptions.source_edit.is_secure());
        assert!(!ui.subscriptions.source_edit.is_revealed());
        assert_eq!(
            ui.subscriptions.import_error.as_deref(),
            Some("无法连接后台，请重试。")
        );
        assert!(ui.subscriptions.request.is_none() && !ui.subscriptions.importing);
        assert_eq!(rx.try_recv().unwrap(), UiCommand::ReloadConfig);
        ui.preview_subscription();
        let id = ui.subscriptions.request.unwrap();
        assert!(ui.subscriptions.import_error.is_none());
        assert!(ui.subscriptions.finish_preview(
            id,
            Ok(meowoo_model::SubscriptionPreview {
                kind: meowoo_model::SubscriptionSourceInputKind::RemoteUrl,
                source_label: "example.invalid".into(),
                suggested_name: "Example".into(),
                node_count: 1,
            })
        ));
        ui.confirm_subscription(true);
        assert_eq!(ui.subscriptions.request, Some(id));
        assert!(!ui.saving_subscription());
        assert!(ui.subscriptions.preview.is_some());
        assert!(
            matches!(rx.try_recv(),Ok(UiCommand::PreviewSubscription{request_id,..}) if request_id==id)
        );
        ui.confirm_subscription(true);
        assert!(ui.saving_subscription());
        assert!(ui.subscriptions.import_error.is_none());
        assert!(
            matches!(rx.try_recv(),Ok(UiCommand::ConfirmSubscription{request_id,activate:true,..}) if request_id==id)
        );
    }
}
