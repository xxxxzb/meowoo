//! UI state wrapper (holds pure `AppState`, Rune `TextEdit` controllers, backend bridge,
//! and multi-window handles for coordinating the native menu bar popover and Dock icon).

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use meowoo_model::format::format_bytes;
use meowoo_model::{
    AppState, AppUpdateStatus, BackendEvent, ColorTheme, CoreStatus, OutboundMode, Page,
    SystemProxyState, ThemePreference, ToastLevel, ToastNotice, TrafficSample,
    USAGE_ALERT_THRESHOLDS, UiCommand, UsageCalibration, UsageSourceState, evaluate_usage_alert,
};
use meowoo_tray::{
    DisplayBounds, PopoverAction, PopoverToggleGate, RawTrayRect, compute_popover_anchor,
};
use rune::{Align, AppHandle, DisplayTarget, OverlayPlacement, ScreenEdge, TextEdit, Tx};

use crate::menubar::{PopoverState, measure_popover_height};
use crate::theme::FLYOUT_WIDTH;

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

/// Live multi-window coordination handles attached to `"main"` outside headless unit tests.
pub(crate) struct DesktopShell {
    pub main_handle: AppHandle<UiState>,
    pub popover_handle: AppHandle<PopoverState>,
    pub toggle_gate: Arc<Mutex<PopoverToggleGate>>,
    pub displays: Vec<DisplayBounds>,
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
    Synced(Option<(bool, bool)>),
    PendingRetry { last_sent: Option<(bool, bool)> },
}

/// Top-level Rune window state.
pub struct UiState {
    pub app: AppState,
    pub bridge: Option<UiBridge>,
    pub(crate) desktop: Option<DesktopShell>,
    pub(crate) window_host: Option<WindowHost>,
    pub(crate) window_control_rx: Option<Receiver<WindowControl>>,
    /// True when hosted inside the thin `meowoo-window` process (tray & backend live in `meowoo`).
    pub(crate) window_mode: bool,
    /// Set on window close or daemon `Shutdown` so `on_quit` never sends `UiCommand::Quit`.
    pub(crate) exiting_window_only: bool,
    /// Prevents sending duplicate `UiCommand::Quit` frames on `Cmd+Q` followed by `on_quit`.
    pub(crate) quit_command_sent: bool,
    /// Renders the standalone macOS menubar flyout scene when enabled (e.g. `--scene menubar`).
    pub menubar_only: bool,
    /// Whether the lightweight toolbar color-theme preset popover is currently open.
    pub theme_popover_open: bool,
    /// Timestamp when the current toast appeared, used to auto-dismiss `Info`/`Success` notices.
    pub toast_shown_at: Option<Instant>,
    /// Tracks an in-flight `ToggleSystemProxy` triggered from the native macOS tray context menu
    /// so a conflict prompt still activates a minimized or occluded main window.
    pending_tray_sysproxy_toggle: bool,
    /// Deterministic headless scene traffic ticks (`overview-5m-live` / `overview-5m-aurora-live`).
    pub(crate) scene_rate_ticks: VecDeque<SceneRateTick>,
    /// Set when the backend has spawned the detached updater helper and requests clean app exit.
    pub(crate) pending_quit_for_update: bool,
    main_visible: bool,
    popover_visible: bool,
    popover_opened_once: bool,
    visibility_sync: VisibilitySync,

    // Rune text-edit controllers synchronized with `app` filter/input fields.
    pub proxy_search_edit: TextEdit,
    pub conn_search_edit: TextEdit,
    pub rule_search_edit: TextEdit,
    pub add_rule_edit: TextEdit,
    pub dns_query_edit: TextEdit,
    pub dns_search_edit: TextEdit,
    pub log_search_edit: TextEdit,
    pub port_edit: TextEdit,
    /// Inline validation error for the Settings mixed-port input (`set-port-in`).
    pub port_error: Option<String>,
    pub sub_name_edit: TextEdit,
    pub sub_source_edit: TextEdit,
    /// Inline validation error for the Settings add-subscription form (`sub-add-form`).
    pub sub_form_error: Option<String>,
    pub empty_sub_url_edit: TextEdit,

    // Stats subscription usage estimation modal & inline calibration state.
    pub stats_config_modal_open: bool,
    /// Pinned target subscription ID captured when opening the modal so background deletions cannot redirect saves.
    pub stats_modal_target_sub_id: Option<String>,
    pub stats_modal_quota_edit: TextEdit,
    pub stats_modal_reset_edit: TextEdit,
    pub stats_modal_auto_mult: bool,
    pub stats_modal_alerts_enabled: bool,
    pub stats_modal_thresholds: Vec<u8>,
    pub stats_modal_error: Option<String>,
    pub stats_calibrate_edit: TextEdit,
    pub stats_calibrate_error: Option<String>,
}

/// Applies optimistic local UI updates shared between the main window and menubar popover.
pub(crate) fn apply_optimistic_command(app: &mut AppState, cmd: &UiCommand) {
    match cmd {
        UiCommand::SetMode(m) => app.mode = *m,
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
        UiCommand::SelectProxy { group, node } => {
            if let Some(g) = app.proxies.proxies.get_mut(group) {
                g.now = Some(node.clone());
            }
        }
        UiCommand::ToggleRule { index, disabled } => {
            if let Some(r) = app.rules.rules.get_mut(*index) {
                r.extra.disabled = *disabled;
            }
        }
        UiCommand::ReorderRule { from, to } => {
            let len = app.rules.rules.len();
            if *from < len && *to < len && from != to {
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
        UiCommand::CloseAllConnections => {
            app.connections.connections.clear();
        }
        UiCommand::SetAllowLan(v) => app.settings.allow_lan = *v,
        UiCommand::SetDnsStrategy(strategy) => app.settings.dns_strategy = *strategy,
        UiCommand::SetIpv6(v) => app.settings.ipv6 = *v,
        UiCommand::SetDnsMode(m) => app.settings.dns_mode = *m,
        UiCommand::SetDnsUpstream(u) => app.settings.dns_upstream = u.clone(),
        UiCommand::SetLogLevel(l) => app.settings.log_level = *l,
        UiCommand::SetLaunchAtLogin(v) => app.settings.launch_at_login = *v,
        UiCommand::SetAutoCheckAppUpdate(v) => app.settings.auto_check_app_update = *v,
        UiCommand::SetUpdateChannel(ch) => app.settings.update_channel = *ch,
        UiCommand::SwitchSubscription(id) => {
            app.settings.active_subscription_id = Some(id.clone());
        }
        UiCommand::DeleteSubscription(id) => {
            app.settings.subscriptions.retain(|s| &s.id != id);
            app.settings.usage_estimates.remove(id);
            if app.settings.active_subscription_id.as_deref() == Some(id.as_str()) {
                app.settings.active_subscription_id =
                    app.settings.subscriptions.first().map(|s| s.id.clone());
            }
        }
        _ => {}
    }
}

pub(crate) fn hide_and_clear_popover(popover_handle: &AppHandle<PopoverState>) {
    popover_handle.hide();
    popover_handle.update(|p, _| {
        p.clear_snapshot();
    });
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl UiState {
    #[must_use]
    pub fn new(app: AppState, bridge: Option<UiBridge>) -> Self {
        let dns_query_edit = TextEdit::new(&app.dns_query_draft);
        let port_edit = TextEdit::new(&app.port_draft);
        Self {
            app,
            bridge,
            desktop: None,
            window_host: None,
            window_control_rx: None,
            window_mode: false,
            exiting_window_only: false,
            quit_command_sent: false,
            menubar_only: false,
            theme_popover_open: false,
            toast_shown_at: None,
            pending_tray_sysproxy_toggle: false,
            scene_rate_ticks: VecDeque::new(),
            pending_quit_for_update: false,
            main_visible: true,
            popover_visible: false,
            popover_opened_once: false,
            visibility_sync: VisibilitySync::Synced(None),
            proxy_search_edit: TextEdit::new(""),
            conn_search_edit: TextEdit::new(""),
            rule_search_edit: TextEdit::new(""),
            add_rule_edit: TextEdit::new(""),
            dns_query_edit,
            dns_search_edit: TextEdit::new(""),
            log_search_edit: TextEdit::new(""),
            port_edit,
            port_error: None,
            sub_name_edit: TextEdit::new(""),
            sub_source_edit: TextEdit::new(""),
            sub_form_error: None,
            empty_sub_url_edit: TextEdit::new(""),
            stats_config_modal_open: false,
            stats_modal_target_sub_id: None,
            stats_modal_quota_edit: TextEdit::new("200"),
            stats_modal_reset_edit: TextEdit::new("1"),
            stats_modal_auto_mult: true,
            stats_modal_alerts_enabled: true,
            stats_modal_thresholds: USAGE_ALERT_THRESHOLDS.to_vec(),
            stats_modal_error: None,
            stats_calibrate_edit: TextEdit::new(""),
            stats_calibrate_error: None,
        }
    }

    pub(crate) fn with_desktop(mut self, desktop: DesktopShell) -> Self {
        self.desktop = Some(desktop);
        self
    }

    pub(crate) fn with_window_host(
        mut self,
        host: WindowHost,
        control_rx: Option<Receiver<WindowControl>>,
    ) -> Self {
        self.window_host = Some(host);
        self.window_control_rx = control_rx;
        self.window_mode = true;
        self
    }

    pub(crate) fn with_initial_main_visible(mut self, main_visible: bool) -> Self {
        self.main_visible = main_visible;
        self
    }

    /// Sends `UiCommand::Quit` at most once (Option 2B: `Cmd+Q` / Dock Quit exits whole Meowoo).
    pub(crate) fn dispatch_app_quit_once(&mut self) {
        if self.quit_command_sent {
            return;
        }
        self.quit_command_sent = true;
        self.dispatch(UiCommand::Quit);
    }

    /// Drains out-of-band window control messages from the resident daemon.
    ///
    /// Returns `(changed, should_quit_window)`.
    pub(crate) fn drain_window_control(&mut self) -> (bool, bool) {
        let mut msgs = Vec::new();
        if let Some(rx) = &self.window_control_rx {
            while let Ok(msg) = rx.try_recv() {
                msgs.push(msg);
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
        (changed, should_quit)
    }

    pub fn dispatch(&mut self, cmd: UiCommand) {
        if matches!(
            cmd,
            UiCommand::ToggleSystemProxy | UiCommand::ForceTakeoverSystemProxy
        ) {
            self.pending_tray_sysproxy_toggle = false;
        }
        apply_optimistic_command(&mut self.app, &cmd);
        if let Some(bridge) = &self.bridge {
            let _ = bridge.command_tx.try_send(cmd);
        }
        self.sync_external_surfaces(false);
    }

    pub(crate) fn dispatch_from_tray_menu(&mut self, cmd: UiCommand) {
        if matches!(cmd, UiCommand::ToggleSystemProxy) {
            self.pending_tray_sysproxy_toggle = true;
        }
        apply_optimistic_command(&mut self.app, &cmd);
        if let Some(bridge) = &self.bridge {
            let _ = bridge.command_tx.try_send(cmd);
        }
        self.sync_external_surfaces(true);
    }

    /// Synchronizes the native menu bar icon/menu and, ONLY while visible, the floating popover.
    /// No-op in thin `meowoo-window` mode because the resident `meowoo` daemon owns `meowoo-tray`.
    pub(crate) fn sync_external_surfaces(&self, force_tray_checks: bool) {
        if self.window_mode {
            return;
        }
        meowoo_tray::sync(&self.app, force_tray_checks);
        if let Some(desk) = &self.desktop
            && self.popover_visible
        {
            let snapshot = self.app.popover_snapshot();
            desk.popover_handle.update(move |p, _| {
                p.app = snapshot;
            });
        }
    }

    pub(crate) fn set_visibility(&mut self, main_visible: bool, popover_visible: bool) {
        let was_hibernating = !self.main_visible && !self.popover_visible;
        let now_hibernating = !main_visible && !popover_visible;
        self.main_visible = main_visible;
        self.popover_visible = popover_visible;
        if !was_hibernating && now_hibernating {
            self.app.current_down_bps = 0;
            self.app.current_up_bps = 0;
            self.app.current_proxy_bps = 0;
            self.app.current_direct_bps = 0;
            meowoo_tray::sync(&self.app, false);
        }
        self.report_visibility();
    }

    pub(crate) fn report_visibility(&mut self) {
        let next = (self.main_visible, self.popover_visible);
        let last_sent = match self.visibility_sync {
            VisibilitySync::Synced(sent) | VisibilitySync::PendingRetry { last_sent: sent } => sent,
        };
        if last_sent == Some(next) {
            self.visibility_sync = VisibilitySync::Synced(last_sent);
            return;
        }
        if let Some(bridge) = &self.bridge {
            match bridge.command_tx.try_send(UiCommand::SetUiVisibility {
                main_visible: next.0,
                popover_visible: next.1,
            }) {
                Ok(()) | Err(TrySendError::Disconnected(_)) => {
                    self.visibility_sync = VisibilitySync::Synced(Some(next));
                }
                Err(TrySendError::Full(_)) => {
                    self.visibility_sync = VisibilitySync::PendingRetry { last_sent };
                }
            }
        } else {
            self.visibility_sync = VisibilitySync::Synced(Some(next));
        }
    }

    #[must_use]
    pub fn has_pending_visibility_report(&self) -> bool {
        self.bridge.is_some() && matches!(self.visibility_sync, VisibilitySync::PendingRetry { .. })
    }

    pub(crate) fn flush_pending_visibility(&mut self) {
        if self.has_pending_visibility_report() {
            self.report_visibility();
        }
    }

    pub(crate) fn on_main_window_closed(&mut self) {
        self.theme_popover_open = false;
        self.stats_config_modal_open = false;
        self.stats_modal_target_sub_id = None;
        self.hide_dock_icon_for_close();
        self.app.release_transient_buffers();
        self.set_visibility(false, self.popover_visible);
    }

    pub(crate) fn on_popover_hidden(&mut self) {
        self.set_visibility(self.main_visible, false);
    }

    pub(crate) fn dismiss_popover(&mut self) {
        if let Some(desk) = &self.desktop {
            if let Ok(mut guard) = desk.toggle_gate.lock() {
                let _ = guard.on_explicit_dismiss();
            }
            hide_and_clear_popover(&desk.popover_handle);
        }
        self.on_popover_hidden();
    }

    pub(crate) fn handle_tray_left_click(&mut self, rect: RawTrayRect) {
        let action = {
            let Some(desk) = &self.desktop else {
                return;
            };
            let action = desk
                .toggle_gate
                .lock()
                .map(|mut g| g.on_tray_left_down(Instant::now()))
                .unwrap_or(PopoverAction::None);

            match action {
                PopoverAction::None => {}
                PopoverAction::Hide => {
                    hide_and_clear_popover(&desk.popover_handle);
                }
                PopoverAction::Open => {
                    let live_displays = meowoo_tray::current_displays();
                    let displays = if live_displays.is_empty() {
                        &desk.displays
                    } else {
                        &live_displays
                    };
                    let anchor = compute_popover_anchor(
                        rect,
                        displays,
                        FLYOUT_WIDTH,
                        self.app.is_taking_over_traffic(),
                    );
                    let snapshot = self.app.popover_snapshot();
                    let first_open_height = (!self.popover_opened_once).then(|| {
                        let scale = displays
                            .iter()
                            .find(|d| d.primary)
                            .or_else(|| displays.first())
                            .map_or(2.0, |d| d.scale as f32);
                        measure_popover_height(snapshot.clone(), scale)
                    });
                    desk.popover_handle.update(move |p, tx| {
                        p.app = snapshot;
                        if let Some(height) = first_open_height {
                            tx.resize_window_instant((FLYOUT_WIDTH, height));
                        }
                    });
                    desk.popover_handle.place(
                        DisplayTarget::Primary,
                        OverlayPlacement::Edge {
                            edge: ScreenEdge::Top,
                            margin: anchor.top_y,
                            align: Align::Start,
                            inset: anchor.left_x,
                        },
                    );
                    desk.popover_handle.open();
                    desk.main_handle.wake();
                }
            }
            action
        };

        match action {
            PopoverAction::None => {}
            PopoverAction::Hide => self.on_popover_hidden(),
            PopoverAction::Open => {
                self.popover_opened_once = true;
                self.set_visibility(self.main_visible, true);
            }
        }
    }

    #[must_use]
    pub fn is_main_window_visible(&self) -> bool {
        self.main_visible
    }

    #[must_use]
    pub fn is_popover_visible(&self) -> bool {
        self.popover_visible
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
        if self.has_auto_dismissing_toast() || self.has_pending_visibility_report() {
            return true;
        }
        self.bridge.is_some() && (self.main_visible || self.popover_visible)
    }

    pub fn sync_live_uptime(&mut self) -> bool {
        self.sync_live_uptime_at(unix_now())
    }

    pub fn sync_live_uptime_at(&mut self, now_unix: u64) -> bool {
        if self.bridge.is_none() {
            return false;
        }
        self.app.sync_uptime_at(now_unix)
    }

    pub fn dismiss_sysproxy_takeover(&mut self) {
        self.app.sysproxy_takeover = None;
        self.sync_external_surfaces(false);
    }

    pub fn confirm_sysproxy_takeover(&mut self) {
        self.app.sysproxy_takeover = None;
        self.dispatch(UiCommand::ForceTakeoverSystemProxy);
    }

    /// Restores the Dock icon, optionally switches page, dismisses the popover, and focuses main.
    pub(crate) fn show_main_window(&mut self, target_page: Option<Page>) {
        if let Some(page) = target_page {
            self.go(page);
        }
        if let Some(desk) = &self.desktop {
            let dismiss = desk
                .toggle_gate
                .lock()
                .map(|mut g| g.on_explicit_dismiss())
                .unwrap_or(PopoverAction::Hide);
            if dismiss == PopoverAction::Hide
                || self.popover_visible
                || desk.popover_handle.is_visible()
            {
                hide_and_clear_popover(&desk.popover_handle);
            }
            desk.main_handle.set_dock_icon(true);
            desk.main_handle.open();
            desk.main_handle.wake();
        }
        self.sync_live_uptime();
        self.set_visibility(true, false);
    }

    pub(crate) fn hide_dock_icon_for_close(&self) {
        if let Some(desk) = &self.desktop {
            desk.main_handle.set_dock_icon(false);
        }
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

    pub(crate) fn handle_tray_app_update_action(&mut self) {
        match self.app.app_update.clone() {
            AppUpdateStatus::ReadyToRestart { .. } => {
                self.dispatch(UiCommand::RestartToApplyAppUpdate);
            }
            AppUpdateStatus::ManualDownloadRequired { release_url, .. } => {
                self.dispatch(UiCommand::OpenAppReleasePage(release_url));
            }
            _ => {
                self.show_main_window(Some(Page::Settings));
                self.dispatch(UiCommand::CheckAppUpdate);
            }
        }
    }

    fn should_drop_hidden_event(&self, ev: &BackendEvent) -> bool {
        match ev {
            BackendEvent::Connections(_)
            | BackendEvent::LogsBatch(_)
            | BackendEvent::DnsResults(_) => !self.main_visible,
            BackendEvent::Traffic(_) => !self.main_visible && !self.popover_visible,
            _ => false,
        }
    }

    pub fn drain_backend_events(&mut self) -> bool {
        let mut changed = false;
        let mut takeover_required = false;
        let mut takeover_from_tray = false;
        let mut check_usage_alert = false;
        let mut events = Vec::new();
        if let Some(bridge) = &self.bridge {
            while let Ok(ev) = bridge.event_rx.try_recv() {
                events.push(ev);
            }
        }
        for ev in events {
            if self.should_drop_hidden_event(&ev) {
                continue;
            }
            let sync_port = matches!(&ev, BackendEvent::Config(_) | BackendEvent::ActivePort(_));
            let is_running_status =
                matches!(&ev, BackendEvent::CoreStatus(CoreStatus::Running { .. }));
            let is_toast = matches!(&ev, BackendEvent::Toast(_));
            let import_succeeded = matches!(
                &ev,
                BackendEvent::SubscriptionImportFinished { ok: true, .. }
            );
            if matches!(
                &ev,
                BackendEvent::TrafficAccounting(_) | BackendEvent::Subscriptions(..)
            ) {
                check_usage_alert = true;
            }
            match &ev {
                BackendEvent::SystemProxyTakeoverRequired(_) => {
                    takeover_required = true;
                    takeover_from_tray |= self.pending_tray_sysproxy_toggle;
                    self.pending_tray_sysproxy_toggle = false;
                }
                BackendEvent::SystemProxy(
                    SystemProxyState::Off | SystemProxyState::Ours { .. },
                ) => {
                    self.pending_tray_sysproxy_toggle = false;
                }
                BackendEvent::Toast(t)
                    if t.level == ToastLevel::Error
                        && matches!(t.title.as_str(), "切换系统代理失败" | "接管系统代理失败") =>
                {
                    self.pending_tray_sysproxy_toggle = false;
                }
                BackendEvent::RequestAppQuitForUpdate => {
                    self.pending_quit_for_update = true;
                }
                _ => {}
            }
            self.app.apply_event(ev);
            if is_running_status {
                self.sync_live_uptime();
            }
            if sync_port {
                self.port_edit.replace_text(&self.app.port_draft);
                self.port_error = None;
            }
            if import_succeeded {
                self.empty_sub_url_edit.clear();
            }
            if is_toast {
                self.toast_shown_at = Some(Instant::now());
            }
            changed = true;
        }
        if check_usage_alert {
            self.evaluate_live_usage_alerts();
        }
        let takeover_active = takeover_required && self.app.sysproxy_takeover.is_some();
        if should_reveal_main_for_takeover(
            takeover_active,
            takeover_from_tray,
            self.is_main_window_visible(),
            self.is_popover_visible(),
        ) {
            self.show_main_window(Some(Page::Settings));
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
        self.app.page = page;
        self.theme_popover_open = false;
        if page != Page::Connections {
            self.app.selected_conn_id = None;
        }
        if page != Page::Settings {
            self.port_error = None;
            self.sub_form_error = None;
        }
        if page != Page::Stats {
            self.stats_config_modal_open = false;
            self.stats_modal_target_sub_id = None;
            self.stats_modal_error = None;
            self.stats_calibrate_error = None;
        }
    }

    /// Evaluates quota threshold alerts on live `BackendEvent::TrafficAccounting` / `Subscriptions`
    /// updates and persists `fired_alerts_by_cycle` whenever a new threshold fires.
    pub fn evaluate_live_usage_alerts(&mut self) {
        let resolved = self.app.resolved_stats_usage();
        let target_id = if resolved.subscription_id.is_empty() {
            None
        } else {
            Some(resolved.subscription_id.as_str())
        };
        let alert_toast = {
            let cfg = self.app.settings.usage_estimate_mut(target_id);
            evaluate_usage_alert(
                &resolved.subscription_name,
                &resolved.cycle_key,
                resolved.used_bytes,
                resolved.quota_bytes,
                cfg,
            )
        };
        if let Some(toast) = alert_toast {
            self.show_toast(toast.level, toast.title, toast.summary);
            let settings = self.app.settings.clone();
            self.dispatch(UiCommand::SaveSettings(settings));
        }
    }

    /// Opens the usage estimation configuration modal prefilled with the active subscription's config.
    pub fn open_stats_usage_modal(&mut self) {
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
        self.stats_modal_auto_mult = cfg.auto_parse_multiplier;
        self.stats_modal_alerts_enabled = cfg.alerts_enabled;
        self.stats_modal_thresholds = if cfg.alert_thresholds_pct.is_empty() {
            USAGE_ALERT_THRESHOLDS.to_vec()
        } else {
            cfg.alert_thresholds_pct
        };
        self.stats_modal_error = None;
        self.stats_config_modal_open = true;
    }

    pub fn close_stats_usage_modal(&mut self) {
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
            // Subscription was deleted in the background while modal was open: abort cleanly.
            self.close_stats_usage_modal();
            self.show_toast(
                ToastLevel::Info,
                "目标订阅已删除",
                Some("已取消保存用量预估设置，未修改其他订阅配置".into()),
            );
            return Err(());
        }
        Ok(self.app.stats_target_subscription().map(|s| s.id.clone()))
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

        let quota_bytes = (quota_gb * 1_073_741_824.0).round() as u64;
        let sub_id = target_id.as_deref();

        // Capture pre-toggle effective used total & auto_parse flag so toggling `auto_parse_multiplier`
        // after calibration cleanly re-anchors `baseline_weighted_bytes` without jumping or swallowing traffic.
        let resolved_before = self.app.resolved_stats_usage();
        let prev_auto_mult = self
            .app
            .settings
            .usage_estimate_for(sub_id)
            .auto_parse_multiplier;

        {
            let cfg = self.app.settings.usage_estimate_mut(sub_id);
            cfg.quota_bytes = Some(quota_bytes);
            cfg.reset_day = reset_day;
            cfg.auto_parse_multiplier = self.stats_modal_auto_mult;
            cfg.alerts_enabled = self.stats_modal_alerts_enabled;
            cfg.alert_thresholds_pct = self.stats_modal_thresholds.clone();
            cfg.normalize_thresholds();
            cfg.clamp_reset_day();
        }

        if prev_auto_mult != self.stats_modal_auto_mult {
            let weighted_after = self.app.resolved_stats_usage().weighted_proxy_bytes;
            let cfg = self.app.settings.usage_estimate_mut(sub_id);
            if let Some(cal) = cfg
                .calibration
                .as_mut()
                .filter(|c| c.cycle_key == resolved_before.cycle_key)
            {
                cal.calibrated_used_bytes = resolved_before.used_bytes;
                cal.baseline_weighted_bytes = weighted_after;
            }
        }

        self.stats_config_modal_open = false;
        self.stats_modal_target_sub_id = None;
        self.stats_modal_error = None;
        self.stats_calibrate_error = None;

        let resolved = self.app.resolved_stats_usage();
        let alert_toast = {
            let cfg = self.app.settings.usage_estimate_mut(sub_id);
            evaluate_usage_alert(
                &resolved.subscription_name,
                &resolved.cycle_key,
                resolved.used_bytes,
                resolved.quota_bytes,
                cfg,
            )
        };
        if let Some(toast) = alert_toast {
            self.show_toast(toast.level, toast.title, toast.summary);
        } else {
            self.show_toast(
                ToastLevel::Success,
                "已保存用量预估设置",
                Some(format!(
                    "{} · 套餐 {} · 每月 {} 日重置",
                    resolved.subscription_name,
                    format_bytes(quota_bytes),
                    reset_day
                )),
            );
        }

        let settings = self.app.settings.clone();
        self.dispatch(UiCommand::SaveSettings(settings));
        if let Some(sub_id) = target_id {
            let ledger_cfg = self
                .app
                .settings
                .usage_estimate_for(Some(sub_id.as_str()))
                .to_ledger_config();
            self.dispatch(UiCommand::ConfigureSubscriptionUsage {
                subscription_id: sub_id,
                config: ledger_cfg,
            });
        }
    }

    pub fn clear_stats_usage_config(&mut self) {
        let Ok(target_id) = self.resolve_pinned_modal_target() else {
            return;
        };
        let sub_id = target_id.as_deref();
        {
            let cfg = self.app.settings.usage_estimate_mut(sub_id);
            cfg.quota_bytes = None;
            cfg.calibration = None;
        }
        self.app.settings.prune_default_usage_estimate(sub_id);
        self.stats_config_modal_open = false;
        self.stats_modal_target_sub_id = None;
        self.stats_modal_error = None;
        self.stats_calibrate_error = None;
        self.stats_calibrate_edit.clear();
        self.show_toast(
            ToastLevel::Info,
            "已清除本地用量预估配置",
            Some("无机场流量头时将回到未设置状态".into()),
        );
        let settings = self.app.settings.clone();
        self.dispatch(UiCommand::SaveSettings(settings));
        if let Some(sub_id) = target_id {
            let ledger_cfg = self
                .app
                .settings
                .usage_estimate_for(Some(sub_id.as_str()))
                .to_ledger_config();
            self.dispatch(UiCommand::ConfigureSubscriptionUsage {
                subscription_id: sub_id,
                config: ledger_cfg,
            });
        }
    }

    /// Commits a one-click calibration: syncs to provider bytes in ProviderData mode,
    /// or pins local estimate to the user-entered GB value in LocalEstimate mode.
    pub fn submit_stats_calibration(&mut self) {
        let resolved_before = self.app.resolved_stats_usage();
        let target_id = self.app.stats_target_subscription().map(|s| s.id.clone());
        let sub_id = target_id.as_deref();

        let (calibrated_bytes, label) = match resolved_before.source_state {
            UsageSourceState::ProviderData => {
                (resolved_before.used_bytes, "已同步机场数据".to_string())
            }
            UsageSourceState::LocalEstimate | UsageSourceState::Unconfigured => {
                let raw = self.stats_calibrate_edit.text.trim();
                let Ok(gb) = raw.parse::<f64>() else {
                    self.stats_calibrate_error =
                        Some("请输入有效的当前已用流量（数字，单位 GB）".into());
                    return;
                };
                if !gb.is_finite() || !(0.0..=100_000.0).contains(&gb) {
                    self.stats_calibrate_error = Some("已用流量需在 0 到 100,000 GB 之间".into());
                    return;
                }
                ((gb * 1_073_741_824.0).round() as u64, "刚刚".to_string())
            }
        };

        {
            let cfg = self.app.settings.usage_estimate_mut(sub_id);
            cfg.calibration = Some(UsageCalibration {
                cycle_key: resolved_before.cycle_key.clone(),
                calibrated_used_bytes: calibrated_bytes,
                baseline_weighted_bytes: resolved_before.weighted_proxy_bytes,
                updated_label: label,
            });
        }
        self.stats_calibrate_error = None;
        self.stats_calibrate_edit.clear();

        let resolved_after = self.app.resolved_stats_usage();
        let alert_toast = {
            let cfg = self.app.settings.usage_estimate_mut(sub_id);
            evaluate_usage_alert(
                &resolved_after.subscription_name,
                &resolved_after.cycle_key,
                resolved_after.used_bytes,
                resolved_after.quota_bytes,
                cfg,
            )
        };
        if let Some(toast) = alert_toast {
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

        let settings = self.app.settings.clone();
        self.dispatch(UiCommand::SaveSettings(settings));
        if let Some(sub_id) = target_id {
            self.dispatch(UiCommand::CalibrateSubscriptionUsage {
                subscription_id: sub_id,
                used_bytes: calibrated_bytes,
            });
        }
    }

    pub fn toggle_theme(&mut self, currently_dark: bool) {
        self.app.settings.theme = if currently_dark {
            ThemePreference::Light
        } else {
            ThemePreference::Dark
        };
        let settings = self.app.settings.clone();
        self.dispatch(UiCommand::SaveSettings(settings));
    }

    pub fn set_color_theme(&mut self, color_theme: ColorTheme) {
        self.app.settings.color_theme = color_theme;
        self.theme_popover_open = false;
        let settings = self.app.settings.clone();
        self.dispatch(UiCommand::SaveSettings(settings));
    }

    pub fn set_mode(&mut self, mode: OutboundMode) {
        self.dispatch(UiCommand::SetMode(mode));
    }
}

/// Decides whether a system-proxy takeover confirmation should focus and reveal the main window.
///
/// Rune's `AppHandle::is_visible()` treats minimized and occluded windows as visible, so a conflict
/// triggered from the native tray context menu must activate the main window unless the floating
/// popover is already visible to show the inline banner.
#[must_use]
pub(crate) fn should_reveal_main_for_takeover(
    takeover_active: bool,
    from_tray_menu: bool,
    main_visible: bool,
    popover_visible: bool,
) -> bool {
    takeover_active && !popover_visible && (!main_visible || from_tray_menu)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::sync::mpsc;

    use meowoo_model::{SystemProxyConflictKind, SystemProxyTakeoverPrompt, ThemePreference};

    use super::*;

    #[test]
    fn takeover_reveal_policy_activates_minimized_or_occluded_main_for_tray_triggers() {
        // Tray menu trigger while main window is minimized/occluded (is_visible() == true) MUST reveal.
        assert!(should_reveal_main_for_takeover(true, true, true, false));
        // Main window hidden/closed -> reveal regardless of trigger.
        assert!(should_reveal_main_for_takeover(true, false, false, false));
        assert!(should_reveal_main_for_takeover(true, true, false, false));
        // Popover visible -> show inline takeover banner without switching to main window.
        assert!(!should_reveal_main_for_takeover(true, true, false, true));
        assert!(!should_reveal_main_for_takeover(true, false, true, true));
        // Direct click inside visible main window -> stay on current page with floating card.
        assert!(!should_reveal_main_for_takeover(true, false, true, false));
        // Same-batch resolution cleared prompt -> never reveal empty settings page.
        assert!(!should_reveal_main_for_takeover(false, true, false, false));
    }

    #[test]
    fn tray_pending_flag_survives_other_app_poll_and_clears_on_resolution() {
        let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(16);
        let bridge = UiBridge {
            command_tx: cmd_tx,
            event_rx: ev_rx,
            on_waker_ready: None,
            on_ready: None,
            on_quit: None,
        };
        let mut ui = UiState::new(
            AppState::demo_fixture(ThemePreference::Dark, false),
            Some(bridge),
        );

        ui.dispatch_from_tray_menu(UiCommand::ToggleSystemProxy);
        assert!(ui.pending_tray_sysproxy_toggle);

        // Preceding OtherApp event (from 4s poll or toggle handler) must NOT clear pending flag.
        ev_tx
            .send(BackendEvent::SystemProxy(SystemProxyState::OtherApp {
                endpoint: "127.0.0.1:7890".into(),
            }))
            .expect("send other app");
        ui.drain_backend_events();
        assert!(ui.pending_tray_sysproxy_toggle);

        // Same batch containing TakeoverRequired followed by Ours leaves sysproxy_takeover empty
        // and consumes the pending tray flag without switching page.
        ui.app.page = Page::Overview;
        ev_tx
            .send(BackendEvent::SystemProxyTakeoverRequired(
                SystemProxyTakeoverPrompt {
                    endpoint: "127.0.0.1:7890".into(),
                    our_port: 17890,
                    kind: SystemProxyConflictKind::ActiveLocalProxy,
                },
            ))
            .expect("send takeover");
        ev_tx
            .send(BackendEvent::SystemProxy(SystemProxyState::Ours {
                port: 17890,
            }))
            .expect("send ours");
        ui.drain_backend_events();
        assert!(!ui.pending_tray_sysproxy_toggle);
        assert!(ui.app.sysproxy_takeover.is_none());
        assert_eq!(ui.app.page, Page::Overview);
    }

    #[test]
    fn visibility_reporting_dedups_and_suppresses_idle_poll_timer_unless_toast_active() {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
        let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(16);
        let bridge = UiBridge {
            command_tx: cmd_tx,
            event_rx: ev_rx,
            on_waker_ready: None,
            on_ready: None,
            on_quit: None,
        };
        let mut ui = UiState::new(
            AppState::demo_fixture(ThemePreference::Dark, false),
            Some(bridge),
        )
        .with_initial_main_visible(false);

        assert!(!ui.should_schedule_poll_timer());

        ui.set_visibility(false, false);
        assert_eq!(
            cmd_rx.try_recv().expect("initial background visibility"),
            UiCommand::SetUiVisibility {
                main_visible: false,
                popover_visible: false,
            }
        );
        ui.set_visibility(false, false);
        assert!(
            cmd_rx.try_recv().is_err(),
            "duplicate visibility suppressed"
        );

        ui.app.toast = Some(ToastNotice {
            level: ToastLevel::Info,
            title: "info".into(),
            summary: None,
            detail: None,
        });
        ui.toast_shown_at = Some(Instant::now());
        assert!(ui.should_schedule_poll_timer());

        ui.app.toast = Some(ToastNotice {
            level: ToastLevel::Error,
            title: "err".into(),
            summary: None,
            detail: None,
        });
        assert!(!ui.should_schedule_poll_timer());
        ui.app.toast = None;
        ui.toast_shown_at = None;

        ui.set_visibility(false, true);
        assert!(ui.should_schedule_poll_timer());
        assert_eq!(
            cmd_rx.try_recv().expect("popover visibility"),
            UiCommand::SetUiVisibility {
                main_visible: false,
                popover_visible: true,
            }
        );

        ui.set_visibility(true, false);
        assert!(ui.should_schedule_poll_timer());
        assert_eq!(
            cmd_rx.try_recv().expect("main visibility"),
            UiCommand::SetUiVisibility {
                main_visible: true,
                popover_visible: false,
            }
        );

        assert!(!ui.app.connections.connections.is_empty());
        assert!(!ui.app.logs.is_empty());
        assert!(!ui.app.dns_results.is_empty());
        ui.on_main_window_closed();

        assert!(ui.app.connections.connections.is_empty());
        assert_eq!(ui.app.connections.connections.capacity(), 0);
        assert!(ui.app.logs.is_empty());
        assert_eq!(ui.app.logs.capacity(), 0);
        assert!(ui.app.dns_results.is_empty());
        assert_eq!(ui.app.dns_results.capacity(), 0);
        assert_eq!(ui.app.current_down_bps, 0);
        assert_eq!(ui.app.current_up_bps, 0);
        assert!(!ui.should_schedule_poll_timer());
        assert_eq!(
            cmd_rx.try_recv().expect("closed visibility"),
            UiCommand::SetUiVisibility {
                main_visible: false,
                popover_visible: false,
            }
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
    fn hidden_ui_drops_in_flight_transient_telemetry_and_hibernating_traffic_but_keeps_control_events()
     {
        use meowoo_model::{DnsResultEntry, LogEntry, TrafficSample};
        use meowoo_tray::StatusBarPresentation;

        let demo = AppState::demo_fixture(ThemePreference::Dark, true);
        let sample_conns = demo.connections.clone();
        let sample_logs: Vec<LogEntry> = demo.logs.iter().cloned().collect();
        let sample_dns: Vec<DnsResultEntry> = demo.dns_results.clone();

        let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
        let bridge = UiBridge {
            command_tx: cmd_tx,
            event_rx: ev_rx,
            on_waker_ready: None,
            on_ready: None,
            on_quit: None,
        };
        let mut ui = UiState::new(demo, Some(bridge));

        ev_tx
            .send(BackendEvent::Connections(sample_conns.clone()))
            .expect("queue connections");
        ev_tx
            .send(BackendEvent::LogsBatch(sample_logs.clone()))
            .expect("queue logs");
        ev_tx
            .send(BackendEvent::DnsResults(sample_dns.clone()))
            .expect("queue dns");
        ev_tx
            .send(BackendEvent::Traffic(TrafficSample {
                up: 180_000,
                down: 4_500_000,
                up_total: 10_000_000,
                down_total: 50_000_000,
            }))
            .expect("queue traffic");

        ui.on_main_window_closed();
        assert!(!ui.drain_backend_events());
        assert!(ui.app.connections.connections.is_empty());
        assert_eq!(ui.app.connections.connections.capacity(), 0);
        assert!(ui.app.logs.is_empty());
        assert_eq!(ui.app.logs.capacity(), 0);
        assert!(ui.app.dns_results.is_empty());
        assert_eq!(ui.app.dns_results.capacity(), 0);
        assert_eq!(ui.app.current_down_bps, 0);
        assert_eq!(ui.app.current_up_bps, 0);
        assert_eq!(
            StatusBarPresentation::from_app(&ui.app),
            StatusBarPresentation::Active {
                up: "0B↑".into(),
                down: "0B↓".into(),
            }
        );

        let conflict = SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into(),
        };
        ev_tx
            .send(BackendEvent::SystemProxy(conflict.clone()))
            .expect("queue sysproxy");
        ev_tx
            .send(BackendEvent::Toast(ToastNotice::new(
                ToastLevel::Info,
                "bg-notice",
                None,
                None,
            )))
            .expect("queue toast");
        assert!(ui.drain_backend_events());
        assert_eq!(ui.app.system_proxy, conflict);
        assert_eq!(
            ui.app.toast.as_ref().map(|t| t.title.as_str()),
            Some("bg-notice")
        );

        ui.set_visibility(false, true);
        ev_tx
            .send(BackendEvent::Connections(sample_conns))
            .expect("queue popover connections");
        ev_tx
            .send(BackendEvent::LogsBatch(sample_logs))
            .expect("queue popover logs");
        ev_tx
            .send(BackendEvent::DnsResults(sample_dns))
            .expect("queue popover dns");
        ev_tx
            .send(BackendEvent::Traffic(TrafficSample {
                up: 256_000,
                down: 8_388_608,
                ..TrafficSample::default()
            }))
            .expect("queue popover traffic");
        assert!(ui.drain_backend_events());
        assert!(ui.app.connections.connections.is_empty());
        assert!(ui.app.logs.is_empty());
        assert!(ui.app.dns_results.is_empty());
        assert_eq!(ui.app.current_down_bps, 8_388_608);
        assert_eq!(ui.app.current_up_bps, 256_000);

        ev_tx
            .send(BackendEvent::Traffic(TrafficSample {
                up: 512_000,
                down: 9_000_000,
                ..TrafficSample::default()
            }))
            .expect("queue late traffic");
        ui.on_popover_hidden();
        assert!(!ui.drain_backend_events());
        assert_eq!(ui.app.current_down_bps, 0);
        assert_eq!(ui.app.current_up_bps, 0);
    }
}
