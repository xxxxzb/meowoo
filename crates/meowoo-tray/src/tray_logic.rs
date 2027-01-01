//! Pure, platform-agnostic menu bar logic: multi-display popover anchor placement,
//! blur/re-click suppression state machine, status-bar presentation diffing, and
//! 2x Retina template RGBA rasterization.

use std::iter::zip;
use std::num::NonZeroU16;
use std::time::{Duration, Instant};

use meowoo_model::format::format_rate_compact;
use meowoo_model::{
    AppState, AppUpdateStatus, CoreStatus, HelperServiceState, OutboundMode, ProxyNode,
    SystemProxyState, TunStatus,
};

use crate::quick_actions::{TrayQuickActions, menu_label, menu_name};

/// Default logical width (in points) of the Meowoo menu bar flyout popover.
pub const DEFAULT_POPOVER_WIDTH_PT: f32 = 340.0;

/// Default blur-suppression window preventing click-on-status-item flicker when AppKit
/// resigns popover key focus immediately before delivering `TrayIconEvent::Click`.
pub const BLUR_SUPPRESS_WINDOW: Duration = Duration::from_millis(250);

/// Backing scale factor for dynamically rasterized macOS template status-bar icons.
pub const STATUS_ICON_SCALE: f64 = 2.0;

const ICON_HEIGHT_PX: u32 = 44;
const ICON_ONLY_WIDTH_PX: u32 = 44;
const ACTIVE_RATE_WIDTH_PX: u32 = 62;
const ACTIVE_LEFT_BLOCK_PX: u32 = 34;
const ACTIVE_RIGHT_PAD_PX: u32 = 2;

const SCREEN_MARGIN_PT: f64 = 8.0;
const ANCHOR_GAP_PT: f64 = 6.0;
const ACTIVE_ESTIMATED_HEIGHT_PT: f64 = 708.0;
const INACTIVE_ESTIMATED_HEIGHT_PT: f64 = 668.0;
/// Boundary separating 1x (`22..=38px`) and 2x Retina (`44..=76px`) macOS menu bars.
const RETINA_BAR_HEIGHT_THRESHOLD_PX: f64 = 42.0;

const INACTIVE_ALPHA_SCALE: f32 = 0.55;
const RATE_TEXT_ALPHA_SCALE: f32 = 0.92;
const IDLE_RATE_TEXT_ALPHA_SCALE: f32 = 0.45;

/// Global top-down logical bounds of a display (`CGDisplayBounds` points on macOS).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub scale: f64,
    pub primary: bool,
}

/// Raw AppKit `NSScreen` frame in bottom-up global points (origin at the primary display's
/// bottom-left corner, matching `NSScreen::screens` order where index `0` is primary).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AppKitScreenFrame {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub scale: f64,
}

/// Converts AppKit bottom-up `NSScreen` frames (`NSScreen::screens` order, index `0` = primary)
/// into top-down global [`DisplayBounds`] matching `CGDisplayBounds`.
#[must_use]
pub fn display_bounds_from_appkit_screens(screens: &[AppKitScreenFrame]) -> Vec<DisplayBounds> {
    let Some(primary_h) = screens.first().filter(|s| s.height > 0.0).map(|s| s.height) else {
        return Vec::new();
    };
    screens
        .iter()
        .enumerate()
        .filter(|(_, s)| s.width > 0.0 && s.height > 0.0 && s.scale > 0.0)
        .map(|(idx, s)| DisplayBounds {
            x: s.x,
            y: primary_h - s.y - s.height,
            width: s.width,
            height: s.height,
            scale: s.scale,
            primary: idx == 0,
        })
        .collect()
}

/// Raw physical rectangle reported by `tray-icon` on macOS (`get_tray_rect`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RawTrayRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Global top-down logical top-left coordinate for `OverlayPlacement::Edge` on `DisplayTarget::Primary`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AnchorPoint {
    pub left_x: f32,
    pub top_y: f32,
}

/// Resolves a raw `tray-icon` physical rect back into global top-down logical points,
/// centers a popover of `popover_width_pt` beneath the status item, and clamps within the matched display.
#[must_use]
pub fn compute_popover_anchor(
    raw: RawTrayRect,
    displays: &[DisplayBounds],
    popover_width_pt: f32,
    taking_over: bool,
) -> AnchorPoint {
    let width = f64::from(popover_width_pt);
    let logical = |scale: f64| {
        let center = raw.x / scale + raw.width / scale * 0.5;
        (center, raw.y / scale, raw.height / scale)
    };
    let mut best = None;
    let mut score = f64::INFINITY;
    for d in displays {
        if d.scale <= 0.0 || d.width <= 0.0 || d.height <= 0.0 {
            continue;
        }
        let rect @ (center, top, bar) = logical(d.scale);
        let offset = (top - d.y).abs();
        if (d.x - 4.0..=d.x + d.width + 4.0).contains(&center)
            && offset <= 20.0
            && (20.0..=50.0).contains(&bar)
        {
            // Classic and notched menu bars are 24pt and 37pt respectively.
            let error = (bar - 24.0).abs().min((bar - 37.0).abs()) * 4.0 + offset;
            if error < score {
                score = error;
                best = Some((rect, d));
            }
        }
    }
    let ((center, top, bar), display) = if let Some((rect, d)) = best {
        (rect, Some(d))
    } else {
        let scale = if raw.height >= RETINA_BAR_HEIGHT_THRESHOLD_PX {
            2.0
        } else {
            1.0
        };
        let rect @ (center, top, bar) = logical(scale);
        let display = displays.iter().find(|d| {
            d.width > 0.0
                && d.height > 0.0
                && (d.x..=d.x + d.width).contains(&center)
                && (d.y..=d.y + d.height).contains(&(top + bar * 0.5))
        });
        (rect, display)
    };
    let mut x = center - width * 0.5;
    let mut y = top + bar + ANCHOR_GAP_PT;
    if let Some(d) = display {
        let height = if taking_over {
            ACTIVE_ESTIMATED_HEIGHT_PT
        } else {
            INACTIVE_ESTIMATED_HEIGHT_PT
        };
        let min_x = d.x + SCREEN_MARGIN_PT;
        let min_y = d.y + bar.max(24.0) + 2.0;
        x = x.clamp(min_x, (d.x + d.width - width - SCREEN_MARGIN_PT).max(min_x));
        y = y.clamp(
            min_y,
            (d.y + d.height - height - SCREEN_MARGIN_PT).max(min_y),
        );
    }
    AnchorPoint {
        left_x: x as f32,
        top_y: y as f32,
    }
}

/// Lifecycle phase of the floating menubar popover.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PopoverPhase {
    Closed,
    Open,
    /// Dismissed by focus loss; suppresses an immediate tray left-click caused by the same press.
    BlurSuppressed {
        at: Instant,
    },
}

/// Action emitted by [`PopoverToggleGate`] transitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PopoverAction {
    None,
    Open,
    Hide,
}

/// State machine preventing blur/re-click flicker races between AppKit focus loss and tray clicks.
#[derive(Clone, Copy, Debug)]
pub struct PopoverToggleGate {
    phase: PopoverPhase,
    suppress_window: Duration,
}

impl Default for PopoverToggleGate {
    fn default() -> Self {
        Self::new(BLUR_SUPPRESS_WINDOW)
    }
}

impl PopoverToggleGate {
    #[must_use]
    pub const fn new(suppress_window: Duration) -> Self {
        Self {
            phase: PopoverPhase::Closed,
            suppress_window,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub const fn phase(&self) -> PopoverPhase {
        self.phase
    }

    #[must_use]
    pub const fn is_open(&self) -> bool {
        matches!(self.phase, PopoverPhase::Open)
    }

    /// Handles a tray primary-button press (`MouseButtonState::Down`).
    #[must_use]
    pub fn on_tray_left_down(&mut self, now: Instant) -> PopoverAction {
        let suppressed = matches!(self.phase, PopoverPhase::BlurSuppressed { at }
            if now.saturating_duration_since(at) < self.suppress_window);
        if self.is_open() || suppressed {
            return self.on_explicit_dismiss();
        }
        self.phase = PopoverPhase::Open;
        PopoverAction::Open
    }

    /// Closes an open popover before AppKit tracks the native context menu.
    #[must_use]
    pub fn on_tray_right_down(&mut self) -> PopoverAction {
        self.on_explicit_dismiss()
    }

    /// Handles `on_focus(false)` on the popover window.
    #[must_use]
    pub fn on_focus_lost(&mut self, now: Instant) -> PopoverAction {
        if !self.is_open() {
            return PopoverAction::None;
        }
        self.phase = PopoverPhase::BlurSuppressed { at: now };
        PopoverAction::Hide
    }

    /// Handles an explicit user dismissal (`Escape`, `Cmd+O`, `Cmd+,`, or navigation button).
    #[must_use]
    pub fn on_explicit_dismiss(&mut self) -> PopoverAction {
        if std::mem::replace(&mut self.phase, PopoverPhase::Closed) == PopoverPhase::Open {
            PopoverAction::Hide
        } else {
            PopoverAction::None
        }
    }
}

/// Deduplication key for the native menu bar status item image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatusBarPresentation {
    /// Neither system proxy nor TUN is active: dimmed paw icon with no rate readout.
    Inactive,
    IconOnly,
    /// Taking over traffic: full-contrast paw icon + two stacked right-aligned rate lines.
    Active {
        up: String,
        down: String,
        idle: bool,
    },
}

impl StatusBarPresentation {
    #[must_use]
    pub fn from_rates(taking_over: bool, up_bps: u64, down_bps: u64) -> Self {
        Self::from_rates_with_idle(taking_over, up_bps, down_bps, false)
    }

    #[must_use]
    pub fn from_rates_with_idle(taking_over: bool, up_bps: u64, down_bps: u64, idle: bool) -> Self {
        if taking_over {
            Self::Active {
                up: format_rate_compact(up_bps) + "↑",
                down: format_rate_compact(down_bps) + "↓",
                idle,
            }
        } else {
            Self::Inactive
        }
    }

    #[must_use]
    pub fn from_app(app: &AppState) -> Self {
        let active = app.is_taking_over_traffic();
        if app.settings.show_menu_bar_rates {
            Self::from_rates(active, app.current_up_bps, app.current_down_bps)
        } else {
            Self::icon_only(active)
        }
    }

    #[must_use]
    pub fn icon_only(active: bool) -> Self {
        if active {
            Self::IconOnly
        } else {
            Self::Inactive
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct RateChannel {
    ema: f64,
    zero_streak: u8,
}

impl RateChannel {
    fn update(&mut self, raw_bps: u64) {
        if raw_bps < StatusBarRateSmoother::NOISE_FLOOR_BPS {
            self.zero_streak = self.zero_streak.saturating_add(1);
            self.ema *= 1.0 - StatusBarRateSmoother::FALL_ALPHA;
            if self.zero_streak >= StatusBarRateSmoother::ZERO_SNAP_TICKS
                || self.ema < StatusBarRateSmoother::NOISE_FLOOR_BPS as f64
            {
                self.ema = 0.0;
            }
        } else {
            self.zero_streak = 0;
            let sample = raw_bps as f64;
            let alpha = if sample >= self.ema {
                StatusBarRateSmoother::RISE_ALPHA
            } else {
                StatusBarRateSmoother::FALL_ALPHA
            };
            self.ema += alpha * (sample - self.ema);
        }
    }

    fn bps(self) -> u64 {
        self.ema.round().max(0.0) as u64
    }
}

/// Pure, deterministic asymmetric EMA smoother for the macOS menu bar traffic readout.
///
/// Absorbs sub-1 KiB/s background noise and 1-second traffic gaps without polluting `AppState`
/// raw rates or charts, snaps cleanly to `0K` on sustained drops, and dims the readout when idle.
#[derive(Clone, Copy, Debug, Default)]
pub struct StatusBarRateSmoother {
    up: RateChannel,
    down: RateChannel,
    idle_streak: u8,
    active: bool,
}

impl StatusBarRateSmoother {
    /// Raw samples below 1 KiB/s are treated as zero noise.
    pub const NOISE_FLOOR_BPS: u64 = 1_024;
    /// Fast attack factor so new bursts appear immediately.
    pub const RISE_ALPHA: f64 = 0.65;
    /// Moderate decay factor so 1-second traffic gaps do not flash to `0K`.
    pub const FALL_ALPHA: f64 = 0.45;
    /// Consecutive zero/noise ticks before snapping a decaying channel cleanly to `0.0`.
    pub const ZERO_SNAP_TICKS: u8 = 3;
    /// Consecutive ticks displaying `0K` in both directions before dimming the rate text.
    pub const IDLE_DIM_AFTER_TICKS: u8 = 3;

    #[must_use]
    pub const fn new() -> Self {
        let zero = RateChannel {
            ema: 0.0,
            zero_streak: 0,
        };
        Self {
            up: zero,
            down: zero,
            idle_streak: 0,
            active: false,
        }
    }

    /// Resets both directional channels and idle tracking to zero.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Advances the smoother by one traffic tick and returns the resulting presentation.
    #[must_use]
    pub fn on_traffic_tick(
        &mut self,
        taking_over: bool,
        up_bps: u64,
        down_bps: u64,
    ) -> StatusBarPresentation {
        if !taking_over {
            self.reset();
            return StatusBarPresentation::Inactive;
        }
        self.active = true;
        self.up.update(up_bps);
        self.down.update(down_bps);
        self.idle_streak = if self.up.bps().max(self.down.bps()) < Self::NOISE_FLOOR_BPS {
            self.idle_streak.saturating_add(1)
        } else {
            0
        };
        self.current_presentation(true)
    }

    /// Formats the current smoothed state without advancing ticks or mutating internal state.
    #[must_use]
    pub fn current_presentation(&self, taking_over: bool) -> StatusBarPresentation {
        StatusBarPresentation::from_rates_with_idle(
            taking_over,
            self.up.bps(),
            self.down.bps(),
            self.idle_streak >= Self::IDLE_DIM_AFTER_TICKS,
        )
    }

    /// Synchronizes presentation on non-traffic events (mode/proxy/takeover changes) without
    /// advancing the EMA when already active.
    #[must_use]
    pub fn sync_non_traffic(
        &mut self,
        taking_over: bool,
        up_bps: u64,
        down_bps: u64,
    ) -> StatusBarPresentation {
        if taking_over && self.active {
            self.current_presentation(true)
        } else {
            self.on_traffic_tick(taking_over, up_bps, down_bps)
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct TrayMenuSnapshot {
    pub status_line: TrayStatusLine,
    pub quick: TrayQuickActions,
    pub checks: TrayMenuChecks,
    pub tun: TrayTunItem,
    pub mode: OutboundMode,
    pub groups: TrayProxyGroupsSnapshot,
    pub update: TrayAppUpdateItem,
}

impl TrayMenuSnapshot {
    #[must_use]
    pub fn from_app(app: &AppState) -> Self {
        let restoring = app.update_restore.is_active();
        Self {
            status_line: TrayStatusLine::from_app(app),
            quick: TrayQuickActions::from_app(app),
            checks: TrayMenuChecks::from_app(app),
            tun: TrayTunItem::new(&app.tun_status, app.helper_service, restoring),
            mode: app.mode,
            groups: TrayProxyGroupsSnapshot::from_app(app),
            update: TrayAppUpdateItem::project(
                &app.app_update,
                restoring,
                app.core_update_in_progress(),
            ),
        }
    }
}

/// Native right-click menu checkmark snapshot used to suppress redundant menu updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrayMenuChecks {
    pub proxy_enabled: bool,
    pub system_proxy: bool,
    pub tun: bool,
}

impl TrayMenuChecks {
    #[must_use]
    pub fn proxy_title(self) -> &'static str {
        if self.proxy_enabled {
            "系统代理"
        } else {
            "系统代理（恢复中）"
        }
    }

    #[must_use]
    pub fn from_app(app: &AppState) -> Self {
        Self {
            proxy_enabled: !app.update_restore.is_active(),
            system_proxy: app.system_proxy.is_ours(),
            tun: app.tun_status.is_active(),
        }
    }
}

/// Dynamic title, checkmark, and enabled state for the native tray menu's TUN entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayTunItem {
    pub title: String,
    pub checked: bool,
    pub enabled: bool,
}

impl TrayTunItem {
    #[must_use]
    pub fn from_status(status: &TunStatus, helper: HelperServiceState) -> Self {
        Self::new(status, helper, false)
    }

    fn new(status: &TunStatus, helper: HelperServiceState, restoring: bool) -> Self {
        let removing = helper == HelperServiceState::Uninstalling;
        let title = match status {
            _ if restoring => "TUN 模式（恢复中）",
            _ if removing => "正在卸载特权助手…",
            TunStatus::Off | TunStatus::Running => "TUN 模式",
            TunStatus::InstallingHelper => "正在安装特权助手…",
            TunStatus::BlockedByOther { .. } => "TUN 模式（被占用）",
            TunStatus::HelperVersionMismatch { .. } => "TUN 模式（助手需修复）",
        };
        Self {
            title: title.into(),
            checked: !removing && status.is_active(),
            enabled: !restoring && !removing && !status.is_busy(),
        }
    }
}

/// Dynamic title and enabled state for the native tray menu's application update entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayAppUpdateItem {
    pub title: String,
    pub enabled: bool,
}

impl TrayAppUpdateItem {
    #[must_use]
    pub fn from_status(status: &AppUpdateStatus) -> Self {
        Self::project(status, false, false)
    }

    fn project(status: &AppUpdateStatus, restoring: bool, upgrading: bool) -> Self {
        use AppUpdateStatus::*;
        let (title, enabled) = match status {
            ReadyToRestart { .. } if restoring => ("代理恢复后可重启应用".into(), false),
            ReadyToRestart { .. } if upgrading => ("内核更新完成后可重启应用".into(), false),
            ReadyToRestart { version, .. } => (format!("重启更新 Meowoo v{version}"), true),
            ManualDownloadRequired { version, .. } => (format!("下载新版本 v{version}…"), true),
            Checking { .. } => ("正在检查应用更新…".into(), false),
            Downloading { version, .. } => (format!("正在下载 Meowoo v{version}…"), false),
            Verifying { version } => (format!("正在校验 Meowoo v{version}…"), false),
            Installing { version } => (format!("正在安装 Meowoo v{version}…"), false),
            Idle | UpToDate { .. } | Failed { .. } => ("检查应用更新…".into(), true),
        };
        Self { title, enabled }
    }
}

/// Port and connection state at the top of the native menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayStatusLine {
    pub title: String,
}

impl TrayStatusLine {
    #[must_use]
    pub fn from_app(app: &AppState) -> Self {
        if let Some(mut title) = app.update_restore_message() {
            if app.update_restore == meowoo_model::UpdateRestore::WaitingForPort {
                title.insert_str(0, "⚠️ ");
            }
            return Self { title };
        }
        use CoreStatus::*;
        let title = match &app.core_status {
            Running { .. } => {
                let port = app
                    .listening_port()
                    .map_or_else(|| "端口待确认".into(), |p| format!("端口　{p}"));
                match app.system_proxy {
                    SystemProxyState::OtherApp { .. } => format!("{port} · 系统代理被占用"),
                    SystemProxyState::Off if !app.tun_status.is_active() => {
                        format!("{port} · 未接管流量")
                    }
                    _ => port,
                }
            }
            Starting { .. } => "内核启动中…".into(),
            Stopped => "内核已停止".into(),
            Backoff { .. } => "内核异常，等待重试…".into(),
            GaveUp { .. } => "内核启动失败".into(),
            Upgrading { stage, .. } if stage.is_pre_swap() && !app.core_is_serving() => {
                format!("原内核已退出 · {}", stage.label())
            }
            Upgrading { stage, .. } => match app.listening_port() {
                Some(port) => format!("端口　{port} · {}", stage.label()),
                None => stage.label().into(),
            },
            RollingBack { .. } => "正在回滚代理内核…".into(),
        };
        Self { title }
    }
}

/// Single candidate proxy node entry inside a native tray strategy-group submenu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayProxyNodeItem {
    pub name: String,
    pub label: String,
    pub selected: bool,
}

/// Single selectable strategy group rendered as a submenu inside the native tray menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayProxyGroupItem {
    pub name: String,
    pub title: String,
    pub nodes: Vec<TrayProxyNodeItem>,
}

/// Action required to synchronize the native tray `策略组` submenu against a new snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyMenuSyncAction {
    /// Structure, labels, and checkmarks match with no forced reset, or both snapshots are empty.
    Noop,
    /// Group and node topology match; update titles, labels, and checkmarks in-place.
    UpdateInPlace,
    /// Subscription or group/node structure changed; tear down and rebuild the submenu.
    Rebuild,
}

impl ProxyMenuSyncAction {
    pub(crate) fn rows<T: Eq, K: Eq>(
        old: &[T],
        new: &[T],
        changed: bool,
        key: fn(&T) -> &K,
    ) -> Self {
        if old.len() != new.len() {
            return Self::Rebuild;
        }
        // The equal prefix already has matching targets. Check only keys from the first edit on.
        let first = if changed {
            0
        } else if let Some(i) = zip(old, new).position(|(a, b)| a != b) {
            i
        } else {
            return Self::Noop;
        };
        if zip(&old[first..], &new[first..]).all(|(a, b)| key(a) == key(b)) {
            Self::UpdateInPlace
        } else {
            Self::Rebuild
        }
    }
}

/// Diffable snapshot of selectable proxy groups for the native tray `策略组` submenu.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrayProxyGroupsSnapshot {
    pub subscription_id: Option<String>,
    pub groups: Vec<TrayProxyGroupItem>,
}

impl TrayProxyGroupsSnapshot {
    #[must_use]
    pub fn has_same_structure(&self, other: &Self) -> bool {
        self.subscription_id == other.subscription_id
            && self.diff_action(other, true) != ProxyMenuSyncAction::Rebuild
    }

    #[must_use]
    pub fn diff_action(&self, next: &Self, force_checks: bool) -> ProxyMenuSyncAction {
        use ProxyMenuSyncAction::*;
        if self.groups.is_empty() && next.groups.is_empty() {
            return Noop;
        }
        if self.subscription_id != next.subscription_id || self.groups.len() != next.groups.len() {
            return Rebuild;
        }
        let mut action = Noop;
        for (a, b) in zip(&self.groups, &next.groups) {
            if a.name != b.name {
                return Rebuild;
            }
            let changed = force_checks || action == UpdateInPlace || a.title != b.title;
            action = ProxyMenuSyncAction::rows(&a.nodes, &b.nodes, changed, |n| &n.name);
            if action == Rebuild {
                break;
            }
        }
        action
    }

    #[must_use]
    pub fn from_app(app: &AppState) -> Self {
        let privacy = app.settings.privacy_mode;
        let mut groups = Vec::new();
        let ordered = app
            .global_proxy_group()
            .into_iter()
            .chain(app.ordered_groups());
        for (index, group) in ordered.filter(|g| g.is_selectable()).enumerate() {
            let Some(candidates) = group.all.as_ref().filter(|nodes| !nodes.is_empty()) else {
                continue;
            };
            let title = if privacy {
                format!("策略组 {}", index + 1)
            } else if let Some(now) = group.now.as_deref().filter(|s| !s.is_empty()) {
                format!("{} ({})", menu_name(&group.name), menu_name(now))
            } else {
                menu_name(&group.name)
            };
            groups.push(TrayProxyGroupItem {
                name: group.name.clone(),
                title,
                nodes: menu_nodes(app, candidates, group.now.as_ref()),
            });
        }
        Self {
            subscription_id: app.settings.active_subscription_id.clone(),
            groups,
        }
    }
}

fn menu_nodes(
    app: &AppState,
    candidates: &[String],
    selected: Option<&String>,
) -> Vec<TrayProxyNodeItem> {
    let proxies = &app.proxies.proxies;
    let dense = candidates.len() >= proxies.len().div_ceil(2);
    let mut entries = proxies.iter().peekable();
    let mut scan_delay = |name: &String| {
        while entries.next_if(|(key, _)| *key < name).is_some() {}
        entries
            .peek()
            .filter(|(key, _)| *key == name)
            .and_then(|(_, node)| node.latest_delay_ms())
    };
    let sorted = dense && candidates.is_sorted();
    // Sort positions only. Store delays in menu order, including duplicate and missing names.
    let mut delays = Vec::new();
    if dense
        && !sorted
        && proxies.len() > 128
        && let Ok(count) = u16::try_from(candidates.len())
    {
        let mut order: Vec<_> = (0..count).collect();
        order.sort_unstable_by_key(|&i| &candidates[usize::from(i)]);
        delays.resize(candidates.len(), None);
        for i in order {
            let i = usize::from(i);
            delays[i] = scan_delay(&candidates[i]).and_then(NonZeroU16::new);
        }
    }
    let mut nodes = Vec::with_capacity(candidates.len());
    for (index, name) in candidates.iter().enumerate() {
        let delay = if sorted {
            scan_delay(name)
        } else if let Some(&delay) = delays.get(index) {
            delay.map(NonZeroU16::get)
        } else {
            proxies.get(name).and_then(ProxyNode::latest_delay_ms)
        };
        let label = match (app.settings.privacy_mode, delay) {
            (false, _) => menu_label(name, delay),
            (true, Some(ms)) => format!("选项 {}  ({ms} ms)", index + 1),
            (true, None) => format!("选项 {}", index + 1),
        };
        nodes.push(TrayProxyNodeItem {
            name: name.clone(),
            label,
            selected: selected == Some(name),
        });
    }
    nodes
}

/// Straight-RGBA 2x Retina bitmap for macOS template `NSStatusItem` imagery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusBarBitmap {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Rasterizes the macOS menu bar template icon at 2x Retina resolution (22pt logical height).
#[must_use]
pub fn rasterize_status_bar_icon(presentation: &StatusBarPresentation) -> StatusBarBitmap {
    let StatusBarPresentation::Active { up, down, idle } = presentation else {
        let opacity = if matches!(presentation, StatusBarPresentation::Inactive) {
            INACTIVE_ALPHA_SCALE
        } else {
            1.0
        };
        return StatusBarBitmap::with_paw(ICON_ONLY_WIDTH_PX, 4, opacity);
    };
    let lines = [
        (up, measure_line(up), 4.0),
        (down, measure_line(down), 25.0),
    ];
    let right = ACTIVE_LEFT_BLOCK_PX + ACTIVE_RATE_WIDTH_PX.max(lines[0].1).max(lines[1].1);
    let mut bitmap = StatusBarBitmap::with_paw(right + ACTIVE_RIGHT_PAD_PX, 0, 1.0);
    let opacity = if *idle {
        IDLE_RATE_TEXT_ALPHA_SCALE
    } else {
        RATE_TEXT_ALPHA_SCALE
    };
    for (text, width, y) in lines {
        draw_rate_line(&mut bitmap, text, right as f32 - width as f32, y, opacity);
    }
    bitmap
}

// Fixed 2x template, cropped to its ink bounds. Space is clear, A..P are
// 1..16 covered samples from the original 4x4 supersampled paw (548a3715).
const PAW: [&[u8; 28]; 24] = [
    b"         CD      DC         ",
    b"        JPPNC  CNPPJ        ",
    b"       FPPPPM  MPPPPF       ",
    b"       KPPPPPEEPPPPPK       ",
    b"       LPPPPPHHPPPPPL       ",
    b"       LPPPPPLLPPPPPL       ",
    b"  BD   JPPPPPHHPPPPPJ   DB  ",
    b" FPPNC BPPPPPDDPPPPPB CNPPF ",
    b"BPPPPOB FPPPJ  JPPPF BOPPPPB",
    b"EPPPPPJ  DHF    FHD  JPPPPPE",
    b"FPPPPPN              NPPPPPF",
    b"CPPPPPP    BGHHGB    PPPPPPC",
    b" MPPPPN  CLPPPPPPLC  NPPPPM ",
    b" COPPPH FPPPPPPPPPPF HPPPOC ",
    b"  CKLH FPPPPPPPPPPPPF HLKC  ",
    b"      BOPPPPPPPPPPPPOB      ",
    b"      JPPPPPPPPPPPPPPJ      ",
    b"      OPPPPPPPPPPPPPPO      ",
    b"      PPPPPPPPPPPPPPPP      ",
    b"      PPPPPPPPPPPPPPPP      ",
    b"      NPPPPPPPPPPPPPPN      ",
    b"      GPPPPPPPPPPPPPPG      ",
    b"       HPPPPNIINPPPPH       ",
    b"        ADDC    CDDA        ",
];
type Point = (f32, f32);

impl StatusBarBitmap {
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            rgba: vec![0; width as usize * height as usize * 4],
        }
    }

    fn with_paw(width: u32, left: usize, opacity: f32) -> Self {
        let mut bitmap = Self::new(width, ICON_HEIGHT_PX);
        let (pixels, _) = bitmap.rgba.as_chunks_mut::<4>();
        let rows = pixels.chunks_exact_mut(width as usize).skip(10);
        for (row, line) in PAW.into_iter().zip(rows) {
            for (&sample, pixel) in row.iter().zip(&mut line[left + 4..]) {
                pixel[3] = paw_alpha(sample.saturating_sub(b'@'), opacity);
            }
        }
        bitmap
    }

    fn blend_pixel(&mut self, x: usize, y: usize, coverage: u8) {
        let alpha = &mut self.rgba[(y * self.width as usize + x) * 4 + 3];
        *alpha = (*alpha).max(coverage);
    }

    fn draw_segment(&mut self, (x0, y0): Point, (x1, y1): Point, radius: f32, opacity: f32) {
        let bounds = |a: f32, b: f32, limit: u32| {
            // Pixel centers lie at n + 0.5. Outside this interval coverage is zero.
            let lo = (a.min(b) - radius - 0.6).round() as usize;
            let hi = (a.max(b) + radius + 0.6).round() as usize;
            lo..hi.min(limit as usize)
        };
        let xs = bounds(x0, x1, self.width);
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len_sq = (dx * dx + dy * dy).max(1e-6);
        for py in bounds(y0, y1, self.height) {
            let cy = py as f32 + 0.5;
            for start in xs.clone().step_by(4) {
                // Compute four independent samples so LLVM can vectorize the stroke math.
                let alphas: [u8; 4] = std::array::from_fn(|offset| {
                    let cx = (start + offset) as f32 + 0.5;
                    let t = (((cx - x0) * dx + (cy - y0) * dy) / len_sq).clamp(0.0, 1.0);
                    let x = cx - (x0 + t * dx);
                    let y = cy - (y0 + t * dy);
                    let dist = (x * x + y * y).sqrt();
                    let cov = (0.6 - (dist - radius)).clamp(0.0, 1.0) * opacity;
                    (cov * 255.0).round() as u8
                });
                for (i, alpha) in alphas.into_iter().take(xs.end - start).enumerate() {
                    self.blend_pixel(start + i, py, alpha);
                }
            }
        }
    }
}

fn paw_alpha(hits: u8, opacity: f32) -> u8 {
    (f32::from(hits) / 16.0 * opacity * 255.0).round() as u8
}

fn glyph_advance(ch: char) -> u32 {
    match ch {
        '.' => 6,
        'M' => 13,
        'B' | 'K' | 'G' => 12,
        '↑' | '↓' => 10,
        _ => 11,
    }
}

fn measure_line(text: &str) -> u32 {
    text.chars().map(glyph_advance).sum()
}

fn draw_rate_line(canvas: &mut StatusBarBitmap, text: &str, mut x: f32, top_y: f32, opacity: f32) {
    for ch in text.chars() {
        draw_glyph(canvas, ch, x, top_y, opacity);
        x += glyph_advance(ch) as f32;
    }
}

/// Renders a crisp 2x-Retina rounded-stroke glyph in a ~`10×15 px` cell (`5×7.5 pt`).
fn draw_glyph(canvas: &mut StatusBarBitmap, ch: char, ox: f32, oy: f32, op: f32) {
    let r = 1.05_f32;
    let line = |c: &mut StatusBarBitmap, points: &[Point]| {
        for &[(x, y), (u, v)] in points.array_windows() {
            c.draw_segment((ox + x, oy + y), (ox + u, oy + v), r, op);
        }
    };
    let arc = |c: &mut StatusBarBitmap, cx: f32, cy: f32, rx: f32, ry: f32, a0: f32, a1: f32| {
        const STEPS: usize = 12;
        let point = |i| {
            let t = i as f32 / STEPS as f32;
            let rad = (a0 + (a1 - a0) * t).to_radians();
            (ox + cx + rx * rad.cos(), oy + cy + ry * rad.sin())
        };
        let mut prev = point(0);
        for next in (1..=STEPS).map(point) {
            c.draw_segment(prev, next, r, op);
            prev = next;
        }
    };

    match ch {
        '0' => {
            arc(canvas, 5.0, 4.5, 3.3, 3.3, 180.0, 360.0);
            arc(canvas, 5.0, 10.5, 3.3, 3.3, 0.0, 180.0);
            line(canvas, &[(1.7, 4.5), (1.7, 10.5)]);
            line(canvas, &[(8.3, 4.5), (8.3, 10.5)]);
        }
        '1' => {
            line(canvas, &[(2.7, 3.6), (5.5, 1.3), (5.5, 13.7)]);
            line(canvas, &[(2.6, 13.7), (8.2, 13.7)]);
        }
        '2' => {
            arc(canvas, 5.0, 4.4, 3.2, 3.1, 195.0, 385.0);
            line(canvas, &[(7.9, 5.7), (1.8, 13.7), (8.4, 13.7)]);
        }
        '3' => {
            arc(canvas, 4.9, 4.3, 3.2, 3.0, 200.0, 450.0);
            arc(canvas, 4.9, 10.5, 3.4, 3.3, 270.0, 520.0);
        }
        '4' => {
            line(canvas, &[(6.8, 1.3), (1.5, 9.8), (8.8, 9.8)]);
            line(canvas, &[(6.8, 1.3), (6.8, 13.7)]);
        }
        '5' => {
            line(canvas, &[(8.0, 1.4), (2.3, 1.4), (2.0, 6.9)]);
            arc(canvas, 4.9, 10.2, 3.4, 3.6, 235.0, 515.0);
        }
        '6' => {
            arc(canvas, 5.2, 4.6, 3.3, 3.3, 180.0, 330.0);
            line(canvas, &[(1.9, 4.6), (1.9, 10.3)]);
            arc(canvas, 5.1, 10.3, 3.2, 3.5, 0.0, 360.0);
        }
        '7' => line(canvas, &[(1.7, 1.4), (8.4, 1.4), (3.8, 13.7)]),
        '8' => {
            arc(canvas, 5.0, 4.3, 3.0, 3.0, 0.0, 360.0);
            arc(canvas, 5.0, 10.5, 3.4, 3.3, 0.0, 360.0);
        }
        '9' => {
            arc(canvas, 4.9, 4.7, 3.2, 3.4, 0.0, 360.0);
            line(canvas, &[(8.1, 4.7), (8.1, 10.4)]);
            arc(canvas, 4.8, 10.4, 3.3, 3.3, 0.0, 150.0);
        }
        '.' => {
            let dot = (ox + 3.0, oy + 13.2);
            canvas.draw_segment(dot, dot, 1.35, op);
        }
        'B' => {
            line(canvas, &[(2.0, 1.4), (2.0, 13.7)]);
            line(canvas, &[(2.0, 1.4), (5.8, 1.4)]);
            arc(canvas, 5.8, 4.4, 2.8, 3.0, 270.0, 450.0);
            line(canvas, &[(2.0, 7.4), (6.1, 7.4)]);
            arc(canvas, 6.1, 10.55, 3.1, 3.15, 270.0, 450.0);
            line(canvas, &[(2.0, 13.7), (6.1, 13.7)]);
        }
        'K' => {
            line(canvas, &[(2.0, 1.4), (2.0, 13.7)]);
            line(canvas, &[(8.8, 1.4), (2.2, 8.0)]);
            line(canvas, &[(4.3, 6.0), (9.0, 13.7)]);
        }
        'M' => line(
            canvas,
            &[
                (1.8, 13.7),
                (1.8, 1.4),
                (6.0, 9.2),
                (10.2, 1.4),
                (10.2, 13.7),
            ],
        ),
        'G' => {
            arc(canvas, 5.5, 7.55, 3.8, 6.2, 20.0, 330.0);
            line(canvas, &[(5.8, 7.8), (9.1, 7.8), (9.1, 13.2)]);
        }
        '↑' | '↓' => {
            let (top, bottom, wing) = if ch == '↑' {
                (1.8, 13.5, 5.0)
            } else {
                (1.5, 13.2, 10.0)
            };
            let tip = if ch == '↑' { top } else { bottom };
            line(canvas, &[(5.2, top), (5.2, bottom)]);
            for x in [2.1, 8.3] {
                line(canvas, &[(x, wing), (5.2, tip)]);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meowoo_model::{SystemProxyState, ThemePreference, TunStatus};

    #[test]
    fn template_pixels_cover_every_rate_glyph_in_both_opacities() {
        let active = |idle| StatusBarPresentation::Active {
            up: "0123456789.↑".into(),
            down: "BKMG↓".into(),
            idle,
        };
        let fingerprints =
            [StatusBarPresentation::Inactive, active(false), active(true)].map(|p| {
                let bitmap = rasterize_status_bar_icon(&p);
                bitmap.rgba.iter().fold(0xcbf29ce484222325_u64, |hash, &b| {
                    (hash ^ u64::from(b)).wrapping_mul(0x100000001b3)
                })
            });
        assert_eq!(
            fingerprints,
            [
                6363700458513070117,
                12765077681606175379,
                18108057374196101209
            ]
        );
    }

    #[test]
    fn popover_anchor_centers_and_clamps_on_primary_display() {
        let displays = [DisplayBounds {
            x: 0.0,
            y: 0.0,
            width: 1512.0,
            height: 982.0,
            scale: 2.0,
            primary: true,
        }];
        // Status item near center of 2x Retina notch menu bar (logical x=900, y=0, w=54, h=37).
        let raw = RawTrayRect {
            x: 1800.0,
            y: 0.0,
            width: 108.0,
            height: 74.0,
        };
        let anchor = compute_popover_anchor(raw, &displays, DEFAULT_POPOVER_WIDTH_PT, true);
        assert!((anchor.left_x - (900.0 + 27.0 - 170.0)).abs() < 0.01);
        assert!((anchor.top_y - 43.0).abs() < 0.01);

        let wide_anchor = compute_popover_anchor(raw, &displays, 420.0, true);
        assert!((wide_anchor.left_x - (900.0 + 27.0 - 210.0)).abs() < 0.01);

        let right_edge_raw = RawTrayRect {
            x: 1450.0 * 2.0,
            y: 0.0,
            width: 44.0 * 2.0,
            height: 37.0 * 2.0,
        };
        let clamped =
            compute_popover_anchor(right_edge_raw, &displays, DEFAULT_POPOVER_WIDTH_PT, true);
        assert!((clamped.left_x - (1512.0 - 340.0 - 8.0)).abs() < 0.01);
    }

    #[test]
    fn popover_anchor_disambiguates_mixed_dpi_and_negative_secondary_monitors() {
        // Left 2x laptop (-1512..0) + primary 1x desktop monitor (0..1920).
        let displays = [
            DisplayBounds {
                x: -1512.0,
                y: 0.0,
                width: 1512.0,
                height: 982.0,
                scale: 2.0,
                primary: false,
            },
            DisplayBounds {
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
                scale: 1.0,
                primary: true,
            },
        ];

        // Status item on left negative-origin 2x monitor at logical (-200, 0, 54, 24).
        let left_raw = RawTrayRect {
            x: -400.0,
            y: 0.0,
            width: 108.0,
            height: 48.0,
        };
        let left_anchor =
            compute_popover_anchor(left_raw, &displays, DEFAULT_POPOVER_WIDTH_PT, true);
        // Logical center = -173 -> raw left = -343, clamped inside [-1504, -348].
        assert!((left_anchor.left_x - (-348.0)).abs() < 0.01);
        assert!((left_anchor.top_y - 30.0).abs() < 0.01);

        // Mixed-DPI ambiguity: 2x primary (0..1512) + 1x right monitor (1512..3432).
        // Clicking logical x=1200 on the 2x primary yields physical x=2400, h=48.
        // Without height scoring, x=2400 would falsely land inside the 1x monitor's [1512..3432].
        let right_mix = [
            DisplayBounds {
                x: 0.0,
                y: 0.0,
                width: 1512.0,
                height: 982.0,
                scale: 2.0,
                primary: true,
            },
            DisplayBounds {
                x: 1512.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
                scale: 1.0,
                primary: false,
            },
        ];
        let ambiguous_raw = RawTrayRect {
            x: 2400.0,
            y: 0.0,
            width: 108.0,
            height: 48.0,
        };
        let resolved =
            compute_popover_anchor(ambiguous_raw, &right_mix, DEFAULT_POPOVER_WIDTH_PT, true);
        // Must resolve onto the 2x primary (logical x=1200, w=54 -> center 1227 -> left 1057),
        // NOT the 1x right monitor!
        assert!((resolved.left_x - (1200.0 + 27.0 - 170.0)).abs() < 0.01);
        assert!((resolved.top_y - 30.0).abs() < 0.01);
    }

    #[test]
    fn popover_anchor_fallback_handles_hotplug_clamshell_mixed_dpi_and_22pt_status_bar() {
        let laptop_2x = [DisplayBounds {
            x: 0.0,
            y: 0.0,
            width: 1512.0,
            height: 982.0,
            scale: 2.0,
            primary: true,
        }];
        let desktop_1x = [DisplayBounds {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
            scale: 1.0,
            primary: true,
        }];

        let cases: &[(&str, RawTrayRect, &[DisplayBounds], f32, f32)] = &[
            (
                "hotplug 2x monitor right [1512..4072]",
                RawTrayRect {
                    x: 3600.0 * 2.0,
                    y: 0.0,
                    width: 54.0 * 2.0,
                    height: 24.0 * 2.0,
                },
                &laptop_2x,
                3457.0,
                30.0,
            ),
            (
                "hotplug 2x monitor left [-1920..0]",
                RawTrayRect {
                    x: -200.0 * 2.0,
                    y: 0.0,
                    width: 54.0 * 2.0,
                    height: 24.0 * 2.0,
                },
                &laptop_2x,
                -343.0,
                30.0,
            ),
            (
                "hotplug 2x monitor above [y=-1440..0]",
                RawTrayRect {
                    x: 1000.0 * 2.0,
                    y: -1440.0 * 2.0,
                    width: 54.0 * 2.0,
                    height: 24.0 * 2.0,
                },
                &laptop_2x,
                857.0,
                -1410.0,
            ),
            (
                "clamshell 2560x1440 2x after 1512x982 startup",
                RawTrayRect {
                    x: 2200.0 * 2.0,
                    y: 0.0,
                    width: 54.0 * 2.0,
                    height: 24.0 * 2.0,
                },
                &laptop_2x,
                2057.0,
                30.0,
            ),
            (
                "hotplug 1x monitor right on 2x MacBook",
                RawTrayRect {
                    x: 2800.0,
                    y: 0.0,
                    width: 54.0,
                    height: 24.0,
                },
                &laptop_2x,
                2657.0,
                30.0,
            ),
            (
                "22pt NSStatusBar (44px) on 2x Retina with empty displays",
                RawTrayRect {
                    x: 1200.0 * 2.0,
                    y: 0.0,
                    width: 54.0 * 2.0,
                    height: 22.0 * 2.0,
                },
                &[],
                1057.0,
                28.0,
            ),
            (
                "22pt NSStatusBar (44px) on hotplug 2x right with 1x primary",
                RawTrayRect {
                    x: 3000.0 * 2.0,
                    y: 0.0,
                    width: 54.0 * 2.0,
                    height: 22.0 * 2.0,
                },
                &desktop_1x,
                2857.0,
                28.0,
            ),
        ];

        for &(label, raw, displays, want_x, want_y) in cases {
            let got = compute_popover_anchor(raw, displays, DEFAULT_POPOVER_WIDTH_PT, true);
            assert!(
                (got.left_x - want_x).abs() < 0.01 && (got.top_y - want_y).abs() < 0.01,
                "{label}: got ({}, {}), want ({want_x}, {want_y})",
                got.left_x,
                got.top_y
            );
        }
    }

    #[test]
    fn appkit_screen_frames_convert_bottom_up_to_top_down_display_bounds() {
        // Primary: 1512x982 2x at AppKit (0, 0).
        // Right top-aligned: 2560x1440 2x at AppKit (1512, 982 - 1440 = -458) -> top-down y = 0.
        // Left bottom-aligned: 1920x1080 1x at AppKit (-1920, 0) -> top-down y = 982 - 1080 = -98.
        // Above primary: 2560x1440 2x at AppKit (0, 982) -> top-down y = -1440.
        // Below primary: 1920x1080 1x at AppKit (0, -1080) -> top-down y = 982.
        let frames = [
            AppKitScreenFrame {
                x: 0.0,
                y: 0.0,
                width: 1512.0,
                height: 982.0,
                scale: 2.0,
            },
            AppKitScreenFrame {
                x: 1512.0,
                y: -458.0,
                width: 2560.0,
                height: 1440.0,
                scale: 2.0,
            },
            AppKitScreenFrame {
                x: -1920.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
                scale: 1.0,
            },
            AppKitScreenFrame {
                x: 0.0,
                y: 982.0,
                width: 2560.0,
                height: 1440.0,
                scale: 2.0,
            },
            AppKitScreenFrame {
                x: 0.0,
                y: -1080.0,
                width: 1920.0,
                height: 1080.0,
                scale: 1.0,
            },
        ];

        let displays = display_bounds_from_appkit_screens(&frames);
        assert_eq!(
            displays,
            vec![
                DisplayBounds {
                    x: 0.0,
                    y: 0.0,
                    width: 1512.0,
                    height: 982.0,
                    scale: 2.0,
                    primary: true,
                },
                DisplayBounds {
                    x: 1512.0,
                    y: 0.0,
                    width: 2560.0,
                    height: 1440.0,
                    scale: 2.0,
                    primary: false,
                },
                DisplayBounds {
                    x: -1920.0,
                    y: -98.0,
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.0,
                    primary: false,
                },
                DisplayBounds {
                    x: 0.0,
                    y: -1440.0,
                    width: 2560.0,
                    height: 1440.0,
                    scale: 2.0,
                    primary: false,
                },
                DisplayBounds {
                    x: 0.0,
                    y: 982.0,
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.0,
                    primary: false,
                },
            ]
        );

        // Live right-monitor near-edge click clamps to the right monitor [1512..4072], not primary.
        let right_edge_click = RawTrayRect {
            x: 4000.0 * 2.0,
            y: 0.0,
            width: 54.0 * 2.0,
            height: 24.0 * 2.0,
        };
        let clamped =
            compute_popover_anchor(right_edge_click, &displays, DEFAULT_POPOVER_WIDTH_PT, true);
        assert!((clamped.left_x - (1512.0 + 2560.0 - 340.0 - 8.0)).abs() < 0.01);
        assert!((clamped.top_y - 30.0).abs() < 0.01);

        // Live monitor above primary anchors at its own top menu bar (-1440 + 24 + 6 = -1410).
        let above_click = RawTrayRect {
            x: 1000.0 * 2.0,
            y: -1440.0 * 2.0,
            width: 54.0 * 2.0,
            height: 24.0 * 2.0,
        };
        let above = compute_popover_anchor(above_click, &displays, DEFAULT_POPOVER_WIDTH_PT, true);
        assert!((above.left_x - 857.0).abs() < 0.01);
        assert!((above.top_y - (-1410.0)).abs() < 0.01);

        assert!(display_bounds_from_appkit_screens(&[]).is_empty());
    }

    #[test]
    fn popover_toggle_gate_suppresses_blur_reclick_flicker_and_handles_all_dismissals() {
        let t0 = Instant::now();
        let mut gate = PopoverToggleGate::new(Duration::from_millis(250));

        assert_eq!(gate.on_tray_left_down(t0), PopoverAction::Open);
        assert!(gate.is_open());

        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(gate.on_focus_lost(t1), PopoverAction::Hide);
        assert!(!gate.is_open());
        assert_eq!(
            gate.on_tray_left_down(t1 + Duration::from_millis(40)),
            PopoverAction::None
        );
        assert_eq!(gate.phase(), PopoverPhase::Closed);

        assert_eq!(
            gate.on_tray_left_down(t1 + Duration::from_millis(80)),
            PopoverAction::Open
        );
        assert!(gate.is_open());

        let t2 = t1 + Duration::from_millis(500);
        assert_eq!(gate.on_tray_left_down(t2), PopoverAction::Hide);
        assert_eq!(
            gate.on_focus_lost(t2 + Duration::from_millis(5)),
            PopoverAction::None
        );

        assert_eq!(
            gate.on_tray_left_down(t2 + Duration::from_millis(20)),
            PopoverAction::Open
        );
        let t3 = t2 + Duration::from_millis(100);
        assert_eq!(gate.on_focus_lost(t3), PopoverAction::Hide);
        assert_eq!(
            gate.on_tray_left_down(t3 + Duration::from_millis(300)),
            PopoverAction::Open
        );

        assert_eq!(gate.on_explicit_dismiss(), PopoverAction::Hide);
        assert_eq!(
            gate.on_tray_left_down(t3 + Duration::from_millis(310)),
            PopoverAction::Open
        );

        assert_eq!(gate.on_tray_right_down(), PopoverAction::Hide);
        assert_eq!(gate.on_tray_right_down(), PopoverAction::None);
    }

    #[test]
    fn hiding_menu_bar_rates_keeps_the_active_paw_and_menu() {
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        let menu = TrayMenuSnapshot::from_app(&app);
        let visible = StatusBarPresentation::from_app(&app);
        assert!(matches!(visible, StatusBarPresentation::Active { .. }));
        app.settings.show_menu_bar_rates = false;
        assert_eq!(TrayMenuSnapshot::from_app(&app), menu);
        assert_eq!(
            StatusBarPresentation::from_app(&app),
            StatusBarPresentation::IconOnly
        );
        let icon = rasterize_status_bar_icon(&StatusBarPresentation::IconOnly);
        assert_eq!(icon, StatusBarBitmap::with_paw(ICON_ONLY_WIDTH_PX, 4, 1.0));
        assert!(icon.width < rasterize_status_bar_icon(&visible).width);
        app.system_proxy = SystemProxyState::Off;
        app.tun_status = TunStatus::Running;
        assert_eq!(
            StatusBarPresentation::from_app(&app),
            StatusBarPresentation::IconOnly
        );
        app.tun_status = TunStatus::Off;
        assert_eq!(
            StatusBarPresentation::from_app(&app),
            StatusBarPresentation::Inactive
        );
        assert_ne!(
            icon,
            rasterize_status_bar_icon(&StatusBarPresentation::Inactive)
        );
    }

    #[test]
    fn status_bar_presentation_and_retina_template_bitmap_match_active_and_inactive_specs() {
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        app.system_proxy = SystemProxyState::Ours { port: 7890 };
        app.current_up_bps = 845_824; // 826K
        app.current_down_bps = 13_002_342; // 12.4M

        let active_pres = StatusBarPresentation::from_app(&app);
        assert_eq!(
            active_pres,
            StatusBarPresentation::Active {
                up: "826K↑".into(),
                down: "12.4M↓".into(),
                idle: false,
            }
        );

        app.current_down_bps = 13_010_000;
        assert_eq!(StatusBarPresentation::from_app(&app), active_pres);

        let active_bmp = rasterize_status_bar_icon(&active_pres);
        assert_eq!(active_bmp.height, ICON_HEIGHT_PX);
        assert!(
            active_bmp.width > ICON_ONLY_WIDTH_PX,
            "active icon must be wider than M-only inactive icon"
        );
        assert_eq!(
            active_bmp.rgba.len(),
            (active_bmp.width * active_bmp.height * 4) as usize
        );

        app.system_proxy = SystemProxyState::Off;
        app.tun_status = TunStatus::Off;
        let inactive_pres = StatusBarPresentation::from_app(&app);
        assert_eq!(inactive_pres, StatusBarPresentation::Inactive);

        let inactive_bmp = rasterize_status_bar_icon(&inactive_pres);
        assert_eq!(inactive_bmp.width, ICON_ONLY_WIDTH_PX);
        assert_eq!(inactive_bmp.height, ICON_HEIGHT_PX);
        assert_eq!(
            inactive_bmp.rgba.len(),
            (inactive_bmp.width * inactive_bmp.height * 4) as usize
        );

        let max_active_alpha = active_bmp
            .rgba
            .iter()
            .skip(3)
            .step_by(4)
            .copied()
            .max()
            .unwrap_or(0);
        let max_inactive_alpha = inactive_bmp
            .rgba
            .iter()
            .skip(3)
            .step_by(4)
            .copied()
            .max()
            .unwrap_or(0);
        assert!(
            max_active_alpha >= 240,
            "active M should have full alpha (got {max_active_alpha})"
        );
        assert!(
            max_inactive_alpha > 100 && max_inactive_alpha < 160,
            "inactive M should be dimmed around 55% alpha (got {max_inactive_alpha})"
        );
        assert!(max_inactive_alpha < max_active_alpha);

        let mut rate_pixels = 0usize;
        for y in 0..active_bmp.height {
            for x in ACTIVE_LEFT_BLOCK_PX..active_bmp.width {
                let a = active_bmp.rgba[((y * active_bmp.width + x) * 4 + 3) as usize];
                if a > 32 {
                    rate_pixels += 1;
                }
            }
        }
        assert!(
            rate_pixels > 100,
            "active icon must draw visible speed glyphs (got {rate_pixels})"
        );
    }

    #[test]
    fn paw_status_bar_icon_renders_symmetric_solid_pads_and_stays_within_left_slot() {
        let inactive = rasterize_status_bar_icon(&StatusBarPresentation::Inactive);
        let alpha_at = |bmp: &StatusBarBitmap, x: u32, y: u32| -> u8 {
            bmp.rgba[((y * bmp.width + x) * 4 + 3) as usize]
        };

        // Inactive paw is drawn in box (4..40, 4..40) inside 44x44 and must be horizontally symmetric.
        for y in 0..inactive.height {
            for x in 0..inactive.width / 2 {
                let left = alpha_at(&inactive, x, y);
                let right = alpha_at(&inactive, inactive.width - 1 - x, y);
                assert!(
                    left.abs_diff(right) <= 2,
                    "paw icon asymmetry at ({x}, {y}): left={left}, right={right}"
                );
            }
        }

        // Solid main palm center (viewBox 12, 16 -> px 22, 28) and all four toe centers are filled.
        let expected_centers = [
            (12, 21), // outer-left toe
            (18, 15), // inner-left toe
            (26, 15), // inner-right toe
            (32, 21), // outer-right toe
            (22, 28), // main palm pad
        ];
        for (px, py) in expected_centers {
            let a = alpha_at(&inactive, px, py);
            assert!(
                a >= 120,
                "expected solid dimmed paw pad at ({px}, {py}), got alpha={a}"
            );
        }

        // Background corner and inter-pad gaps must stay transparent (rules out solid-box regressions).
        for (px, py) in [(0, 0), (22, 4), (22, 18)] {
            assert_eq!(
                alpha_at(&inactive, px, py),
                0,
                "expected transparent gap at ({px}, {py})"
            );
        }

        // Active paw is rendered at full opacity and stays strictly within the left 36px slot.
        let active_paw_only = rasterize_status_bar_icon(&StatusBarPresentation::Active {
            up: String::new(),
            down: String::new(),
            idle: false,
        });
        assert_eq!(
            alpha_at(&active_paw_only, 18, 28),
            255,
            "active paw palm pad must render at full opacity"
        );
        for y in 0..active_paw_only.height {
            for x in ACTIVE_LEFT_BLOCK_PX..active_paw_only.width {
                assert_eq!(
                    alpha_at(&active_paw_only, x, y),
                    0,
                    "active paw leaked into rate region at ({x}, {y})"
                );
            }
        }
    }

    #[test]
    fn tray_distinguishes_update_recovery_from_core_upgrade() {
        use meowoo_model::{UpdateRestore, UpgradeStage};
        let mut app = AppState::default();
        app.update_restore = UpdateRestore::WaitingForPort;
        let waiting = TrayMenuSnapshot::from_app(&app);
        assert_eq!(
            waiting.status_line.title,
            "⚠️ 端口 7890 已被占用 · 释放后自动重试"
        );
        assert!(!waiting.checks.proxy_enabled && !waiting.tun.enabled);
        assert!(
            waiting.checks.proxy_title().contains("恢复中") && waiting.tun.title.contains("恢复中")
        );
        app.update_restore = UpdateRestore::Idle;
        app.system_proxy = SystemProxyState::Ours { port: 7890 };
        app.tun_status = TunStatus::Running;
        app.core_status = CoreStatus::Upgrading {
            previous: meowoo_model::PreUpgradeCore::Alive(Default::default()),
            from_version: "0.30.0".into(),
            to_version: "0.31.0".into(),
            stage: UpgradeStage::Downloading,
        };
        app.app_update = AppUpdateStatus::ReadyToRestart {
            version: "0.10.0".into(),
            release_url: String::new(),
            notes: None,
        };
        let preparing = TrayMenuSnapshot::from_app(&app);
        assert!(app.is_taking_over_traffic());
        assert!(preparing.status_line.title.contains("下载新内核"));
        assert!(preparing.checks.system_proxy && preparing.tun.checked);
        assert!(!preparing.update.enabled);
        app.apply_event(meowoo_model::BackendEvent::CoreUpgradeStage(
            UpgradeStage::Authorizing,
        ));
        let authorizing = TrayMenuSnapshot::from_app(&app);
        assert!(authorizing.status_line.title.contains("等待管理员授权"));
        assert!(authorizing.checks.system_proxy && authorizing.tun.checked);
        assert!(!authorizing.update.enabled);
        app.core_status = CoreStatus::Running {
            version: "0.31.0".into(),
            pid: Some(42),
            started_at_unix: 0,
            under_helper: true,
        };
        let active = TrayMenuSnapshot::from_app(&app);
        assert!(active.checks.proxy_enabled && active.tun.enabled && active.update.enabled);
        assert!(active.checks.system_proxy && active.tun.checked);
    }

    #[test]
    fn tray_app_update_menu_item_tracks_all_update_states() {
        use meowoo_model::{AppUpdateFailureStage, ManualUpdateReason};

        let idle = TrayAppUpdateItem::from_status(&AppUpdateStatus::Idle);
        assert_eq!(idle.title, "检查应用更新…");
        assert!(idle.enabled);

        let checking = TrayAppUpdateItem::from_status(&AppUpdateStatus::Checking { manual: true });
        assert!(!checking.enabled);

        let ready = TrayAppUpdateItem::from_status(&AppUpdateStatus::ReadyToRestart {
            version: "0.3.0".into(),
            release_url: "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0".into(),
            notes: None,
        });
        assert_eq!(ready.title, "重启更新 Meowoo v0.3.0");
        assert!(ready.enabled);

        let manual = TrayAppUpdateItem::from_status(&AppUpdateStatus::ManualDownloadRequired {
            version: "0.3.0".into(),
            release_url: "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0".into(),
            reason: ManualUpdateReason::AppTranslocation,
            notes: None,
        });
        assert_eq!(manual.title, "下载新版本 v0.3.0…");
        assert!(manual.enabled);

        let failed = TrayAppUpdateItem::from_status(&AppUpdateStatus::Failed {
            stage: AppUpdateFailureStage::Verify,
            reason: "err".into(),
            retryable: true,
        });
        assert_eq!(failed.title, "检查应用更新…");
        assert!(failed.enabled);
    }

    #[test]
    fn tray_tun_item_and_status_bar_sync_all_tun_and_helper_states() {
        let off = TrayTunItem::from_status(&TunStatus::Off, HelperServiceState::NotInstalled);
        assert_eq!(off.title, "TUN 模式");
        assert!(!off.checked);
        assert!(off.enabled);

        let installing =
            TrayTunItem::from_status(&TunStatus::InstallingHelper, HelperServiceState::Installing);
        assert_eq!(installing.title, "正在安装特权助手…");
        assert!(!installing.checked);
        assert!(!installing.enabled);

        let uninstalling =
            TrayTunItem::from_status(&TunStatus::Off, HelperServiceState::Uninstalling);
        assert_eq!(uninstalling.title, "正在卸载特权助手…");
        assert!(!uninstalling.checked);
        assert!(!uninstalling.enabled);

        let running = TrayTunItem::from_status(&TunStatus::Running, HelperServiceState::Installed);
        assert_eq!(running.title, "TUN 模式");
        assert!(running.checked);
        assert!(running.enabled);

        let blocked = TrayTunItem::from_status(
            &TunStatus::BlockedByOther {
                reason: "utun busy".into(),
            },
            HelperServiceState::Installed,
        );
        assert_eq!(blocked.title, "TUN 模式（被占用）");
        assert!(!blocked.checked);
        assert!(blocked.enabled);

        let mismatch = TrayTunItem::from_status(
            &TunStatus::HelperVersionMismatch {
                installed: 1,
                expected: 2,
            },
            HelperServiceState::VersionMismatch {
                installed: 1,
                expected: 2,
            },
        );
        assert_eq!(mismatch.title, "TUN 模式（助手需修复）");
        assert!(!mismatch.checked);
        assert!(mismatch.enabled);

        // TUN running alone (with system proxy off) must activate the status-bar speed readout.
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        app.system_proxy = SystemProxyState::Off;
        app.tun_status = TunStatus::Running;
        app.current_up_bps = 2048;
        app.current_down_bps = 4096;
        assert!(matches!(
            StatusBarPresentation::from_app(&app),
            StatusBarPresentation::Active { .. }
        ));
        let checks = TrayMenuChecks::from_app(&app);
        assert!(!checks.system_proxy);
        assert!(checks.tun);
    }

    #[test]
    fn tray_status_line_and_proxy_groups_snapshot_reflect_state_and_diff_cleanly() {
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        app.mode = OutboundMode::Rule;
        app.system_proxy = SystemProxyState::Ours { port: 7890 };
        app.tun_status = TunStatus::Off;

        app.active_port = Some(meowoo_model::Port::DEFAULT_MIXED);
        let line = TrayStatusLine::from_app(&app);
        assert_eq!(line.title, "端口　7890");

        app.tun_status = TunStatus::Running;
        assert_eq!(TrayStatusLine::from_app(&app), line);
        app.tun_status = TunStatus::Off;
        app.system_proxy = SystemProxyState::Off;
        assert_eq!(
            TrayStatusLine::from_app(&app).title,
            "端口　7890 · 未接管流量"
        );

        let snap_rule = TrayProxyGroupsSnapshot::from_app(&app);
        assert!(!snap_rule.groups.is_empty());
        assert!(
            snap_rule.groups.iter().all(|g| g.name != "GLOBAL"),
            "Rule mode should not prepend GLOBAL"
        );
        // Same state produces identical snapshot so native menu rebuilds are skipped.
        assert_eq!(snap_rule, TrayProxyGroupsSnapshot::from_app(&app));

        app.mode = OutboundMode::Global;
        let snap_global = TrayProxyGroupsSnapshot::from_app(&app);
        if app.proxies.proxies.contains_key("GLOBAL") {
            assert_eq!(
                snap_global.groups.first().map(|g| g.name.as_str()),
                Some("GLOBAL")
            );
        }
    }

    #[test]
    fn status_bar_presentation_from_rates_deduplicates_unchanged_formatted_strings() {
        assert_eq!(
            StatusBarPresentation::from_rates(false, 99_999, 88_888),
            StatusBarPresentation::Inactive
        );
        // Distinct raw bps values that format identically produce equal deduplication keys
        // so status-bar bitmaps are never re-rasterized unnecessarily.
        let p1 = StatusBarPresentation::from_rates(true, 1_500_000, 2_500_000);
        let p2 = StatusBarPresentation::from_rates(true, 1_500_010, 2_500_020);
        assert_eq!(p1, p2);
        let p3 = StatusBarPresentation::from_rates(true, 3_200_000, 2_500_020);
        assert_ne!(p1, p3);
    }

    #[test]
    fn active_status_bar_bitmap_keeps_constant_width_across_compact_rates() {
        const EXPECTED_WIDTH_PX: u32 =
            ACTIVE_LEFT_BLOCK_PX + ACTIVE_RATE_WIDTH_PX + ACTIVE_RIGHT_PAD_PX;
        assert_eq!(EXPECTED_WIDTH_PX, 98);

        let samples: &[(u64, u64)] = &[
            (0, 0),
            (512, 512),
            (845_824, 845_824),           // 826K
            (13_002_342, 13_002_342),     // 12.4M
            (104_794_685, 845_824),       // 99.9M / 826K
            (134_217_728, 1_024),         // 128M / 1K
            (1_288_490_189, 104_794_685), // 1.2G / 99.9M
        ];

        for &(up_bps, down_bps) in samples {
            let pres = StatusBarPresentation::from_rates(true, up_bps, down_bps);
            let bmp = rasterize_status_bar_icon(&pres);
            assert_eq!(
                bmp.width, EXPECTED_WIDTH_PX,
                "width drifted for ({up_bps}, {down_bps}) -> {pres:?}"
            );
            assert_eq!(bmp.height, ICON_HEIGHT_PX);
        }
    }

    #[test]
    fn idle_status_bar_dims_rate_glyphs_while_keeping_paw_full_opacity_and_width() {
        let active = rasterize_status_bar_icon(&StatusBarPresentation::from_rates_with_idle(
            true, 0, 0, false,
        ));
        let idle = rasterize_status_bar_icon(&StatusBarPresentation::from_rates_with_idle(
            true, 0, 0, true,
        ));

        assert_eq!(active.width, 98);
        assert_eq!(idle.width, 98);

        let alpha_at = |bmp: &StatusBarBitmap, x: u32, y: u32| -> u8 {
            bmp.rgba[((y * bmp.width + x) * 4 + 3) as usize]
        };
        assert_eq!(alpha_at(&active, 18, 28), 255);
        assert_eq!(alpha_at(&idle, 18, 28), 255);

        let max_rate_alpha = |bmp: &StatusBarBitmap| -> u8 {
            let mut max_a = 0u8;
            for y in 0..bmp.height {
                for x in ACTIVE_LEFT_BLOCK_PX..bmp.width {
                    max_a = max_a.max(alpha_at(bmp, x, y));
                }
            }
            max_a
        };

        let active_rate_max = max_rate_alpha(&active);
        let idle_rate_max = max_rate_alpha(&idle);
        assert!(
            (225..=240).contains(&active_rate_max),
            "active rate alpha should be ~92% (got {active_rate_max})"
        );
        assert!(
            (105..=125).contains(&idle_rate_max),
            "idle rate alpha should be ~45% (got {idle_rate_max})"
        );
        assert!(idle_rate_max < active_rate_max);
    }

    #[test]
    fn rate_smoother_filters_noise_bridges_gaps_snaps_drops_and_dims_when_idle() {
        const KIB: u64 = 1_024;
        const MIB: u64 = 1_048_576;

        let mut smoother = StatusBarRateSmoother::default();

        // 1. Sub-1 KiB/s noise stays 0K and dims after IDLE_DIM_AFTER_TICKS (3) ticks.
        for (tick, (up, down)) in [(0, 0), (432, 0), (980, 512)].into_iter().enumerate() {
            let pres = smoother.on_traffic_tick(true, up, down);
            let want_idle = tick + 1 >= usize::from(StatusBarRateSmoother::IDLE_DIM_AFTER_TICKS);
            assert_eq!(
                pres,
                StatusBarPresentation::Active {
                    up: "0K↑".into(),
                    down: "0K↓".into(),
                    idle: want_idle,
                },
                "noise tick {tick}"
            );
        }

        // 2. New traffic burst immediately clears idle and rises fast.
        let burst = smoother.on_traffic_tick(true, 0, 320 * KIB);
        match burst {
            StatusBarPresentation::Active {
                ref up,
                ref down,
                idle,
            } => {
                assert_eq!(up, "0K↑");
                assert_ne!(down, "0K↓");
                assert!(!idle, "burst must immediately clear idle");
            }
            StatusBarPresentation::Inactive | StatusBarPresentation::IconOnly => {
                panic!("expected Active")
            }
        }

        // 3. 1-second gap during active transfer (320 KiB/s -> 0 -> 280 KiB/s) does NOT flash to 0K.
        let gap = smoother.on_traffic_tick(true, 0, 0);
        match gap {
            StatusBarPresentation::Active { ref down, idle, .. } => {
                assert_ne!(down, "0K↓", "1-second gap must not flash to 0K");
                assert!(!idle);
            }
            StatusBarPresentation::Inactive | StatusBarPresentation::IconOnly => {
                panic!("expected Active")
            }
        }
        let resumed = smoother.on_traffic_tick(true, 0, 280 * KIB);
        match resumed {
            StatusBarPresentation::Active { ref down, idle, .. } => {
                assert_ne!(down, "0K↓");
                assert!(!idle);
            }
            StatusBarPresentation::Inactive | StatusBarPresentation::IconOnly => {
                panic!("expected Active")
            }
        }

        // 4. Sustained drop from 10 MiB/s to 0 snaps cleanly to 0K within ZERO_SNAP_TICKS (3),
        //    then dims after IDLE_DIM_AFTER_TICKS consecutive 0K ticks.
        let _ = smoother.on_traffic_tick(true, 0, 10 * MIB);
        let z1 = smoother.on_traffic_tick(true, 0, 0);
        let z2 = smoother.on_traffic_tick(true, 0, 0);
        let z3 = smoother.on_traffic_tick(true, 0, 0);
        assert!(matches!(
            z1,
            StatusBarPresentation::Active { ref down, idle: false, .. } if down != "0K↓"
        ));
        assert!(matches!(
            z2,
            StatusBarPresentation::Active { ref down, idle: false, .. } if down != "0K↓"
        ));
        assert_eq!(
            z3,
            StatusBarPresentation::Active {
                up: "0K↑".into(),
                down: "0K↓".into(),
                idle: false,
            }
        );
        let z4 = smoother.on_traffic_tick(true, 0, 0);
        let z5 = smoother.on_traffic_tick(true, 0, 0);
        assert_eq!(
            z4,
            StatusBarPresentation::Active {
                up: "0K↑".into(),
                down: "0K↓".into(),
                idle: false,
            }
        );
        assert_eq!(
            z5,
            StatusBarPresentation::Active {
                up: "0K↑".into(),
                down: "0K↓".into(),
                idle: true,
            }
        );

        // 5. Non-traffic sync while active preserves smoothed state without advancing ticks.
        assert_eq!(smoother.sync_non_traffic(true, 99 * MIB, 99 * MIB), z5);

        // 6. taking_over = false resets smoother and returns Inactive; re-enabling does not leak stale rates.
        let _ = smoother.on_traffic_tick(true, 5 * MIB, 10 * MIB);
        assert_eq!(
            smoother.on_traffic_tick(false, 5 * MIB, 10 * MIB),
            StatusBarPresentation::Inactive
        );
        assert_eq!(
            smoother.current_presentation(false),
            StatusBarPresentation::Inactive
        );
        assert_eq!(
            smoother.sync_non_traffic(true, 0, 0),
            StatusBarPresentation::Active {
                up: "0K↑".into(),
                down: "0K↓".into(),
                idle: false,
            }
        );
    }

    #[test]
    fn cached_brand_paw_matches_fresh_rasterization_pixel_for_pixel() {
        // Independent left-half coverage from the 548a3715 renderer, mirrored about x = 18.
        const REFERENCE: [[u8; 14]; 24] = [
            [0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 4, 0, 0, 0],
            [0, 0, 0, 0, 0, 0, 0, 0, 10, 16, 16, 14, 3, 0],
            [0, 0, 0, 0, 0, 0, 0, 6, 16, 16, 16, 16, 13, 0],
            [0, 0, 0, 0, 0, 0, 0, 11, 16, 16, 16, 16, 16, 5],
            [0, 0, 0, 0, 0, 0, 0, 12, 16, 16, 16, 16, 16, 8],
            [0, 0, 0, 0, 0, 0, 0, 12, 16, 16, 16, 16, 16, 12],
            [0, 0, 2, 4, 0, 0, 0, 10, 16, 16, 16, 16, 16, 8],
            [0, 6, 16, 16, 14, 3, 0, 2, 16, 16, 16, 16, 16, 4],
            [2, 16, 16, 16, 16, 15, 2, 0, 6, 16, 16, 16, 10, 0],
            [5, 16, 16, 16, 16, 16, 10, 0, 0, 4, 8, 6, 0, 0],
            [6, 16, 16, 16, 16, 16, 14, 0, 0, 0, 0, 0, 0, 0],
            [3, 16, 16, 16, 16, 16, 16, 0, 0, 0, 0, 2, 7, 8],
            [0, 13, 16, 16, 16, 16, 14, 0, 0, 3, 12, 16, 16, 16],
            [0, 3, 15, 16, 16, 16, 8, 0, 6, 16, 16, 16, 16, 16],
            [0, 0, 3, 11, 12, 8, 0, 6, 16, 16, 16, 16, 16, 16],
            [0, 0, 0, 0, 0, 0, 2, 15, 16, 16, 16, 16, 16, 16],
            [0, 0, 0, 0, 0, 0, 10, 16, 16, 16, 16, 16, 16, 16],
            [0, 0, 0, 0, 0, 0, 15, 16, 16, 16, 16, 16, 16, 16],
            [0, 0, 0, 0, 0, 0, 16, 16, 16, 16, 16, 16, 16, 16],
            [0, 0, 0, 0, 0, 0, 16, 16, 16, 16, 16, 16, 16, 16],
            [0, 0, 0, 0, 0, 0, 14, 16, 16, 16, 16, 16, 16, 16],
            [0, 0, 0, 0, 0, 0, 7, 16, 16, 16, 16, 16, 16, 16],
            [0, 0, 0, 0, 0, 0, 0, 8, 16, 16, 16, 16, 14, 9],
            [0, 0, 0, 0, 0, 0, 0, 0, 1, 4, 4, 3, 0, 0],
        ];
        let draw_brand_paw = |canvas: &mut StatusBarBitmap, left: usize, opacity: f32| {
            for (y, row) in REFERENCE.into_iter().enumerate() {
                for (x, hits) in row.into_iter().chain(row.into_iter().rev()).enumerate() {
                    canvas.blend_pixel(left + x + 4, y + 10, paw_alpha(hits, opacity));
                }
            }
        };
        let cases = [
            StatusBarPresentation::Inactive,
            StatusBarPresentation::IconOnly,
            StatusBarPresentation::Active {
                up: "1.2M↑".into(),
                down: "18.4M↓".into(),
                idle: false,
            },
            StatusBarPresentation::Active {
                up: "0K↑".into(),
                down: "0K↓".into(),
                idle: true,
            },
        ];

        for pres in &cases {
            let cached = rasterize_status_bar_icon(pres);
            let fresh = match pres {
                StatusBarPresentation::IconOnly => {
                    let mut canvas = StatusBarBitmap::new(ICON_ONLY_WIDTH_PX, ICON_HEIGHT_PX);
                    draw_brand_paw(&mut canvas, 4, 1.0);
                    canvas
                }
                StatusBarPresentation::Inactive => {
                    let mut canvas = StatusBarBitmap::new(ICON_ONLY_WIDTH_PX, ICON_HEIGHT_PX);
                    draw_brand_paw(&mut canvas, 4, INACTIVE_ALPHA_SCALE);
                    canvas
                }
                StatusBarPresentation::Active { up, down, idle } => {
                    let up_w = measure_line(up);
                    let down_w = measure_line(down);
                    let rate_col_w = up_w.max(down_w).max(ACTIVE_RATE_WIDTH_PX);
                    let width = ACTIVE_LEFT_BLOCK_PX + rate_col_w + ACTIVE_RIGHT_PAD_PX;
                    let mut canvas = StatusBarBitmap::new(width, ICON_HEIGHT_PX);
                    draw_brand_paw(&mut canvas, 0, 1.0);
                    let text_alpha = if *idle {
                        IDLE_RATE_TEXT_ALPHA_SCALE
                    } else {
                        RATE_TEXT_ALPHA_SCALE
                    };
                    let right_edge = (width - ACTIVE_RIGHT_PAD_PX) as f32;
                    draw_rate_line(&mut canvas, up, right_edge - up_w as f32, 4.0, text_alpha);
                    draw_rate_line(
                        &mut canvas,
                        down,
                        right_edge - down_w as f32,
                        25.0,
                        text_alpha,
                    );
                    canvas
                }
            };
            assert_eq!(cached, fresh, "cached paw diverged for {pres:?}");
        }
    }

    #[test]
    fn proxy_menu_diff_classifies_noop_in_place_and_rebuild() {
        let empty = TrayProxyGroupsSnapshot::default();
        assert_eq!(empty.diff_action(&empty, false), ProxyMenuSyncAction::Noop);
        assert_eq!(empty.diff_action(&empty, true), ProxyMenuSyncAction::Noop);

        let base = TrayProxyGroupsSnapshot {
            subscription_id: Some("a".into()),
            groups: vec![TrayProxyGroupItem {
                name: "节点选择".into(),
                title: "节点选择 (香港 01)".into(),
                nodes: vec![
                    TrayProxyNodeItem {
                        name: "香港 01".into(),
                        label: "香港 01  (42 ms)".into(),
                        selected: true,
                    },
                    TrayProxyNodeItem {
                        name: "日本 02".into(),
                        label: "日本 02  (78 ms)".into(),
                        selected: false,
                    },
                ],
            }],
        };

        assert_eq!(
            empty.diff_action(&base, false),
            ProxyMenuSyncAction::Rebuild
        );
        assert_eq!(
            base.diff_action(&empty, false),
            ProxyMenuSyncAction::Rebuild
        );
        assert_eq!(base.diff_action(&base, false), ProxyMenuSyncAction::Noop);
        assert_eq!(
            base.diff_action(&base, true),
            ProxyMenuSyncAction::UpdateInPlace
        );

        let mut latency_updated = base.clone();
        latency_updated.groups[0].nodes[0].label = "香港 01  (35 ms)".into();
        latency_updated.groups[0].nodes[1].label = "日本 02  (61 ms)".into();
        assert_eq!(
            base.diff_action(&latency_updated, false),
            ProxyMenuSyncAction::UpdateInPlace
        );

        let mut selection_switched = base.clone();
        selection_switched.groups[0].title = "节点选择 (日本 02)".into();
        selection_switched.groups[0].nodes[0].selected = false;
        selection_switched.groups[0].nodes[1].selected = true;
        assert_eq!(
            base.diff_action(&selection_switched, false),
            ProxyMenuSyncAction::UpdateInPlace
        );

        let mut node_added = base.clone();
        node_added.groups[0].nodes.push(TrayProxyNodeItem {
            name: "新加坡 03".into(),
            label: "新加坡 03".into(),
            selected: false,
        });
        assert_eq!(
            base.diff_action(&node_added, false),
            ProxyMenuSyncAction::Rebuild
        );

        let mut node_reordered = base.clone();
        node_reordered.groups[0].nodes.swap(0, 1);
        assert_eq!(
            base.diff_action(&node_reordered, false),
            ProxyMenuSyncAction::Rebuild
        );

        let mut group_renamed = base.clone();
        group_renamed.groups[0].name = "Proxy".into();
        assert_eq!(
            base.diff_action(&group_renamed, false),
            ProxyMenuSyncAction::Rebuild
        );
    }
}
