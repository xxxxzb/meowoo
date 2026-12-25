//! Pure, platform-agnostic menu bar logic: multi-display popover anchor placement,
//! blur/re-click suppression state machine, status-bar presentation diffing, and
//! 2x Retina template RGBA rasterization.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use meowoo_model::format::format_rate_compact;
use meowoo_model::{
    AppState, AppUpdateStatus, CoreStatus, HelperServiceState, OutboundMode, ProxyNode,
    SystemProxyState, TunStatus,
};

use crate::bridge::TrayInputs;
use crate::quick_actions::{TrayQuickActions, menu_name};

/// Default logical width (in points) of the Meowoo menu bar flyout popover.
pub const DEFAULT_POPOVER_WIDTH_PT: f32 = 340.0;

/// Default blur-suppression window preventing click-on-status-item flicker when AppKit
/// resigns popover key focus immediately before delivering `TrayIconEvent::Click`.
pub const BLUR_SUPPRESS_WINDOW: Duration = Duration::from_millis(250);

/// Backing scale factor for dynamically rasterized macOS template status-bar icons.
pub const STATUS_ICON_SCALE: f64 = 2.0;

const ICON_HEIGHT_PX: u32 = 44;
const INACTIVE_WIDTH_PX: u32 = 44;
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

#[derive(Clone, Copy, Debug)]
struct LogicalRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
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
    let popover_w = f64::from(popover_width_pt);
    let est_h = if taking_over {
        ACTIVE_ESTIMATED_HEIGHT_PT
    } else {
        INACTIVE_ESTIMATED_HEIGHT_PT
    };

    let (logical, matched_display) = resolve_tray_logical_rect(raw, displays);

    let raw_x = logical.x + logical.width * 0.5 - popover_w * 0.5;
    let raw_y = logical.y + logical.height + ANCHOR_GAP_PT;

    if let Some(d) = matched_display {
        let min_x = d.x + SCREEN_MARGIN_PT;
        let max_x = (d.x + d.width - popover_w - SCREEN_MARGIN_PT).max(min_x);
        let left_x = raw_x.clamp(min_x, max_x);

        let min_y = d.y + logical.height.max(24.0) + 2.0;
        let max_y = (d.y + d.height - est_h - SCREEN_MARGIN_PT).max(min_y);
        let top_y = raw_y.clamp(min_y, max_y);

        AnchorPoint {
            left_x: left_x as f32,
            top_y: top_y as f32,
        }
    } else {
        AnchorPoint {
            left_x: raw_x as f32,
            top_y: raw_y as f32,
        }
    }
}

fn resolve_tray_logical_rect(
    raw: RawTrayRect,
    displays: &[DisplayBounds],
) -> (LogicalRect, Option<DisplayBounds>) {
    let mut best: Option<(f64, LogicalRect, DisplayBounds)> = None;

    for &d in displays {
        if d.scale <= 0.0 || d.width <= 0.0 || d.height <= 0.0 {
            continue;
        }
        let rect = LogicalRect {
            x: raw.x / d.scale,
            y: raw.y / d.scale,
            width: raw.width / d.scale,
            height: raw.height / d.scale,
        };
        let cx = rect.x + rect.width * 0.5;
        let in_x = cx >= d.x - 4.0 && cx <= d.x + d.width + 4.0;
        let near_top = (rect.y - d.y).abs() <= 20.0;
        let plausible_bar_h = (20.0..=50.0).contains(&rect.height);

        if in_x && near_top && plausible_bar_h {
            // Standard macOS menu bar heights are 24pt (classic) and 37pt (notch).
            let bar_dist = (rect.height - 24.0).abs().min((rect.height - 37.0).abs());
            let top_dist = (rect.y - d.y).abs();
            let score = bar_dist * 4.0 + top_dist;
            if best.is_none_or(|(best_score, _, _)| score < best_score) {
                best = Some((score, rect, d));
            }
        }
    }

    if let Some((_, rect, display)) = best {
        return (rect, Some(display));
    }

    // Fallback when displays list is empty or monitor topology changed.
    let inferred_scale = if raw.height >= RETINA_BAR_HEIGHT_THRESHOLD_PX {
        2.0
    } else {
        1.0
    };
    let rect = LogicalRect {
        x: raw.x / inferred_scale,
        y: raw.y / inferred_scale,
        width: raw.width / inferred_scale,
        height: raw.height / inferred_scale,
    };
    let cx = rect.x + rect.width * 0.5;
    let cy = rect.y + rect.height * 0.5;
    let fallback_display = displays.iter().copied().find(|d| {
        d.width > 0.0
            && d.height > 0.0
            && cx >= d.x
            && cx <= d.x + d.width
            && cy >= d.y
            && cy <= d.y + d.height
    });

    (rect, fallback_display)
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
        match self.phase {
            PopoverPhase::Open => {
                self.phase = PopoverPhase::Closed;
                PopoverAction::Hide
            }
            PopoverPhase::BlurSuppressed { at }
                if now.saturating_duration_since(at) < self.suppress_window =>
            {
                self.phase = PopoverPhase::Closed;
                PopoverAction::None
            }
            PopoverPhase::BlurSuppressed { .. } | PopoverPhase::Closed => {
                self.phase = PopoverPhase::Open;
                PopoverAction::Open
            }
        }
    }

    /// Handles a tray secondary-button press (`MouseButtonState::Down`), closing an open popover
    /// before AppKit tracks the native context menu.
    #[must_use]
    pub fn on_tray_right_down(&mut self) -> PopoverAction {
        let was_open = self.is_open();
        self.phase = PopoverPhase::Closed;
        if was_open {
            PopoverAction::Hide
        } else {
            PopoverAction::None
        }
    }

    /// Handles `on_focus(false)` on the popover window.
    #[must_use]
    pub fn on_focus_lost(&mut self, now: Instant) -> PopoverAction {
        if self.is_open() {
            self.phase = PopoverPhase::BlurSuppressed { at: now };
            PopoverAction::Hide
        } else {
            PopoverAction::None
        }
    }

    /// Handles an explicit user dismissal (`Escape`, `Cmd+O`, `Cmd+,`, or navigation button).
    #[must_use]
    pub fn on_explicit_dismiss(&mut self) -> PopoverAction {
        let was_open = self.is_open();
        self.phase = PopoverPhase::Closed;
        if was_open {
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
                up: format!("{}↑", format_rate_compact(up_bps)),
                down: format!("{}↓", format_rate_compact(down_bps)),
                idle,
            }
        } else {
            Self::Inactive
        }
    }

    #[must_use]
    pub fn from_app(app: &AppState) -> Self {
        Self::from_rates(
            app.is_taking_over_traffic(),
            app.current_up_bps,
            app.current_down_bps,
        )
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct RateChannel {
    ema: f64,
    zero_streak: u8,
}

impl RateChannel {
    fn update(&mut self, raw_bps: u64) -> u64 {
        if raw_bps < StatusBarRateSmoother::NOISE_FLOOR_BPS {
            self.zero_streak = self.zero_streak.saturating_add(1);
            if self.zero_streak >= StatusBarRateSmoother::ZERO_SNAP_TICKS {
                self.ema = 0.0;
            } else {
                self.ema *= 1.0 - StatusBarRateSmoother::FALL_ALPHA;
                if self.ema < StatusBarRateSmoother::NOISE_FLOOR_BPS as f64 {
                    self.ema = 0.0;
                }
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
        self.bps()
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
        Self {
            up: RateChannel {
                ema: 0.0,
                zero_streak: 0,
            },
            down: RateChannel {
                ema: 0.0,
                zero_streak: 0,
            },
            idle_streak: 0,
            active: false,
        }
    }

    /// Resets both directional channels and idle tracking to zero.
    pub fn reset(&mut self) {
        self.up = RateChannel::default();
        self.down = RateChannel::default();
        self.idle_streak = 0;
        self.active = false;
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
        let smoothed_up = self.up.update(up_bps);
        let smoothed_down = self.down.update(down_bps);
        if smoothed_up < Self::NOISE_FLOOR_BPS && smoothed_down < Self::NOISE_FLOOR_BPS {
            self.idle_streak = self.idle_streak.saturating_add(1);
        } else {
            self.idle_streak = 0;
        }
        StatusBarPresentation::from_rates_with_idle(
            true,
            smoothed_up,
            smoothed_down,
            self.idle_streak >= Self::IDLE_DIM_AFTER_TICKS,
        )
    }

    /// Formats the current smoothed state without advancing ticks or mutating internal state.
    #[must_use]
    pub fn current_presentation(&self, taking_over: bool) -> StatusBarPresentation {
        if !taking_over {
            return StatusBarPresentation::Inactive;
        }
        StatusBarPresentation::from_rates_with_idle(
            true,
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
        if !taking_over {
            self.reset();
            StatusBarPresentation::Inactive
        } else if !self.active {
            self.reset();
            self.on_traffic_tick(true, up_bps, down_bps)
        } else {
            self.current_presentation(true)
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
        Self::with_inputs(app, &TrayInputs::from_app(app))
    }

    pub(crate) fn with_inputs(app: &AppState, inputs: &TrayInputs<'_>) -> Self {
        let mut tun = TrayTunItem::from_status(&app.tun_status, app.helper_service);
        if app.update_restore.is_active() {
            tun.enabled = false;
            tun.title = "TUN 模式（恢复中）".into();
        }
        let update = if (app.core_update_in_progress() || app.update_restore.is_active())
            && matches!(app.app_update, AppUpdateStatus::ReadyToRestart { .. })
        {
            TrayAppUpdateItem {
                title: if app.update_restore.is_active() {
                    "代理恢复后可重启应用".into()
                } else {
                    "内核更新完成后可重启应用".into()
                },
                enabled: false,
            }
        } else {
            TrayAppUpdateItem::from_status(&app.app_update)
        };
        Self {
            status_line: TrayStatusLine::from_app(app),
            quick: TrayQuickActions::from_app(app, inputs),
            checks: TrayMenuChecks::from_app(app),
            tun,
            mode: app.mode,
            groups: TrayProxyGroupsSnapshot::with_privacy(app, inputs.privacy),
            update,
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
        if helper == HelperServiceState::Uninstalling {
            return Self {
                title: "正在卸载特权助手…".into(),
                checked: false,
                enabled: false,
            };
        }
        match status {
            TunStatus::Off => Self {
                title: "TUN 模式".into(),
                checked: false,
                enabled: true,
            },
            TunStatus::InstallingHelper => Self {
                title: "正在安装特权助手…".into(),
                checked: false,
                enabled: false,
            },
            TunStatus::Running => Self {
                title: "TUN 模式".into(),
                checked: true,
                enabled: true,
            },
            TunStatus::BlockedByOther { .. } => Self {
                title: "TUN 模式（被占用）".into(),
                checked: false,
                enabled: true,
            },
            TunStatus::HelperVersionMismatch { .. } => Self {
                title: "TUN 模式（助手需修复）".into(),
                checked: false,
                enabled: true,
            },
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
        match status {
            AppUpdateStatus::ReadyToRestart { version, .. } => Self {
                title: format!("重启更新 Meowoo v{version}"),
                enabled: true,
            },
            AppUpdateStatus::ManualDownloadRequired { version, .. } => Self {
                title: format!("下载新版本 v{version}…"),
                enabled: true,
            },
            AppUpdateStatus::Checking { .. } => Self {
                title: "正在检查应用更新…".into(),
                enabled: false,
            },
            AppUpdateStatus::Downloading { version, .. } => Self {
                title: format!("正在下载 Meowoo v{version}…"),
                enabled: false,
            },
            AppUpdateStatus::Verifying { version } => Self {
                title: format!("正在校验 Meowoo v{version}…"),
                enabled: false,
            },
            AppUpdateStatus::Installing { version } => Self {
                title: format!("正在安装 Meowoo v{version}…"),
                enabled: false,
            },
            AppUpdateStatus::Idle
            | AppUpdateStatus::UpToDate { .. }
            | AppUpdateStatus::Failed { .. } => Self {
                title: "检查应用更新…".into(),
                enabled: true,
            },
        }
    }
}

/// Read-only status summary line displayed at the top of the native macOS tray menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayStatusLine {
    pub title: String,
}

impl TrayStatusLine {
    #[must_use]
    pub fn from_app(app: &AppState) -> Self {
        if let Some(title) = app.update_restore_message() {
            return Self { title };
        }
        let mode_label = match app.mode {
            OutboundMode::Rule => "规则模式",
            OutboundMode::Global => "全局模式",
            OutboundMode::Direct => "直连模式",
        };
        let takeover_label = match (app.system_proxy.is_ours(), app.tun_status.is_active()) {
            (true, true) => "系统代理 + TUN",
            (true, false) => "系统代理",
            (false, true) => "TUN 模式",
            (false, false) => match &app.system_proxy {
                SystemProxyState::OtherApp { .. } => "系统代理被占用",
                _ => "未接管流量",
            },
        };
        let title = match &app.core_status {
            CoreStatus::Running { .. } => {
                let port = app
                    .active_port
                    .map_or_else(|| "端口待确认".into(), |p| format!(":{p}"));
                format!("内核运行中 · {mode_label} · {takeover_label} · {port}")
            }
            CoreStatus::Starting { .. } => "内核启动中…".to_string(),
            CoreStatus::Stopped => format!("内核已停止 · {mode_label}"),
            CoreStatus::Backoff { .. } => "内核异常，等待重试…".to_string(),
            CoreStatus::GaveUp { .. } => "内核启动失败".to_string(),
            CoreStatus::Upgrading { stage, .. }
                if stage.is_pre_swap() && !app.core_is_serving() =>
            {
                format!("原内核已退出 · {}", stage.label())
            }
            CoreStatus::Upgrading { stage, .. } => match app.active_port {
                Some(port) => format!("{} · 端口 {port}", stage.label()),
                None => stage.label().into(),
            },
            CoreStatus::RollingBack { .. } => "正在回滚代理内核…".to_string(),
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
            && self.groups.len() == other.groups.len()
            && self.groups.iter().zip(&other.groups).all(|(a, b)| {
                a.name == b.name
                    && a.nodes.len() == b.nodes.len()
                    && a.nodes
                        .iter()
                        .zip(&b.nodes)
                        .all(|(na, nb)| na.name == nb.name)
            })
    }

    #[must_use]
    pub fn diff_action(&self, next: &Self, force_checks: bool) -> ProxyMenuSyncAction {
        if self.groups.is_empty() && next.groups.is_empty() {
            return ProxyMenuSyncAction::Noop;
        }
        if !self.has_same_structure(next) {
            return ProxyMenuSyncAction::Rebuild;
        }
        if force_checks || self != next {
            ProxyMenuSyncAction::UpdateInPlace
        } else {
            ProxyMenuSyncAction::Noop
        }
    }

    #[must_use]
    pub fn from_app(app: &AppState) -> Self {
        Self::with_privacy(app, TrayInputs::from_app(app).privacy)
    }

    fn with_privacy(app: &AppState, privacy: bool) -> Self {
        let mut ordered: Vec<&ProxyNode> = Vec::new();
        if app.mode == OutboundMode::Global
            && let Some(global) = app.proxies.proxies.get("GLOBAL")
            && global.is_selectable()
        {
            ordered.push(global);
        }
        for group in app.ordered_groups() {
            if group.is_selectable() {
                ordered.push(group);
            }
        }

        let groups = ordered
            .into_iter()
            .enumerate()
            .filter_map(|(index, group)| {
                let candidates = group.all.as_ref()?;
                if candidates.is_empty() {
                    return None;
                }
                let title = if privacy {
                    format!("策略组 {}", index + 1)
                } else if let Some(now) = group.now.as_deref().filter(|s| !s.is_empty()) {
                    format!("{} ({})", menu_name(&group.name), menu_name(now))
                } else {
                    menu_name(&group.name)
                };
                let nodes = candidates
                    .iter()
                    .enumerate()
                    .map(|(index, node_name)| {
                        let selected = group.now.as_deref() == Some(node_name.as_str());
                        let delay_ms = app
                            .proxies
                            .proxies
                            .get(node_name)
                            .and_then(ProxyNode::latest_delay_ms);
                        let display = if privacy {
                            format!("选项 {}", index + 1)
                        } else {
                            menu_name(node_name)
                        };
                        let label = match delay_ms {
                            Some(ms) => format!("{display}  ({ms} ms)"),
                            None => display,
                        };
                        TrayProxyNodeItem {
                            name: node_name.clone(),
                            label,
                            selected,
                        }
                    })
                    .collect();
                Some(TrayProxyGroupItem {
                    name: group.name.clone(),
                    title,
                    nodes,
                })
            })
            .collect();

        Self {
            subscription_id: app.settings.active_subscription_id.clone(),
            groups,
        }
    }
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
    match presentation {
        StatusBarPresentation::Inactive => {
            let mut canvas = AlphaCanvas::new(INACTIVE_WIDTH_PX, ICON_HEIGHT_PX);
            composite_cached_brand_paw(&mut canvas, 4, 4, INACTIVE_ALPHA_SCALE);
            canvas.into_template_bitmap()
        }
        StatusBarPresentation::Active { up, down, idle } => {
            let up_w = measure_line(up);
            let down_w = measure_line(down);
            let rate_col_w = up_w.max(down_w).max(ACTIVE_RATE_WIDTH_PX);
            let width = ACTIVE_LEFT_BLOCK_PX + rate_col_w + ACTIVE_RIGHT_PAD_PX;

            let mut canvas = AlphaCanvas::new(width, ICON_HEIGHT_PX);
            composite_cached_brand_paw(&mut canvas, 0, 4, 1.0);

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

            canvas.into_template_bitmap()
        }
    }
}

struct AlphaCanvas {
    width: u32,
    height: u32,
    alpha: Vec<f32>,
}

impl AlphaCanvas {
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            alpha: vec![0.0; (width * height) as usize],
        }
    }

    fn blend_pixel(&mut self, x: i32, y: i32, coverage: f32) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let c = coverage.clamp(0.0, 1.0);
        if c <= 0.0 {
            return;
        }
        let idx = (y as u32 * self.width + x as u32) as usize;
        // Max-coverage union avoids dark double-blending at stroke joins.
        if c > self.alpha[idx] {
            self.alpha[idx] = c;
        }
    }

    fn draw_segment(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, radius: f32, opacity: f32) {
        let min_x = (x0.min(x1) - radius - 1.5).floor() as i32;
        let max_x = (x0.max(x1) + radius + 1.5).ceil() as i32;
        let min_y = (y0.min(y1) - radius - 1.5).floor() as i32;
        let max_y = (y0.max(y1) + radius + 1.5).ceil() as i32;

        let dx = x1 - x0;
        let dy = y1 - y0;
        let len_sq = dx * dx + dy * dy;

        for py in min_y..=max_y {
            for px in min_x..=max_x {
                let cx = px as f32 + 0.5;
                let cy = py as f32 + 0.5;
                let dist = if len_sq <= 1e-6 {
                    (cx - x0).hypot(cy - y0)
                } else {
                    let t = (((cx - x0) * dx + (cy - y0) * dy) / len_sq).clamp(0.0, 1.0);
                    (cx - (x0 + t * dx)).hypot(cy - (y0 + t * dy))
                };
                let cov = (0.6 - (dist - radius)).clamp(0.0, 1.0) * opacity;
                self.blend_pixel(px, py, cov);
            }
        }
    }

    fn draw_circle(&mut self, cx0: f32, cy0: f32, radius: f32, opacity: f32) {
        let min_x = (cx0 - radius - 1.5).floor() as i32;
        let max_x = (cx0 + radius + 1.5).ceil() as i32;
        let min_y = (cy0 - radius - 1.5).floor() as i32;
        let max_y = (cy0 + radius + 1.5).ceil() as i32;

        for py in min_y..=max_y {
            for px in min_x..=max_x {
                let dist = (px as f32 + 0.5 - cx0).hypot(py as f32 + 0.5 - cy0);
                let cov = (0.6 - (dist - radius)).clamp(0.0, 1.0) * opacity;
                self.blend_pixel(px, py, cov);
            }
        }
    }

    fn fill_rotated_ellipse(
        &mut self,
        center: (f32, f32),
        radii: (f32, f32),
        angle_deg: f32,
        opacity: f32,
    ) {
        const SS: usize = 4;
        const INV_SS_SQ: f32 = 1.0 / ((SS * SS) as f32);

        let (cx, cy) = center;
        let (rx, ry) = radii;
        if rx <= 0.0 || ry <= 0.0 {
            return;
        }
        let max_r = rx.max(ry);
        let rad = (-angle_deg).to_radians();
        let (sin_a, cos_a) = rad.sin_cos();

        let min_x = (cx - max_r - 1.5).floor() as i32;
        let max_x = (cx + max_r + 1.5).ceil() as i32;
        let min_y = (cy - max_r - 1.5).floor() as i32;
        let max_y = (cy + max_r + 1.5).ceil() as i32;

        for py in min_y..=max_y {
            for px in min_x..=max_x {
                let mut hits = 0u32;
                for sy in 0..SS {
                    let y = py as f32 + (sy as f32 + 0.5) / SS as f32 - cy;
                    for sx in 0..SS {
                        let x = px as f32 + (sx as f32 + 0.5) / SS as f32 - cx;
                        let lx = (x * cos_a - y * sin_a) / rx;
                        let ly = (x * sin_a + y * cos_a) / ry;
                        if lx * lx + ly * ly <= 1.0 {
                            hits += 1;
                        }
                    }
                }
                if hits > 0 {
                    self.blend_pixel(px, py, hits as f32 * INV_SS_SQ * opacity);
                }
            }
        }
    }

    fn fill_closed_polygon(&mut self, poly: &[(f32, f32)], opacity: f32) {
        const SS: usize = 4;
        const INV_SS_SQ: f32 = 1.0 / ((SS * SS) as f32);

        if poly.len() < 3 {
            return;
        }
        let mut min_fx = f32::INFINITY;
        let mut max_fx = f32::NEG_INFINITY;
        let mut min_fy = f32::INFINITY;
        let mut max_fy = f32::NEG_INFINITY;
        for &(x, y) in poly {
            min_fx = min_fx.min(x);
            max_fx = max_fx.max(x);
            min_fy = min_fy.min(y);
            max_fy = max_fy.max(y);
        }

        let min_x = (min_fx - 1.0).floor() as i32;
        let max_x = (max_fx + 1.0).ceil() as i32;
        let min_y = (min_fy - 1.0).floor() as i32;
        let max_y = (max_fy + 1.0).ceil() as i32;

        for py in min_y..=max_y {
            for px in min_x..=max_x {
                let mut hits = 0u32;
                for sy in 0..SS {
                    let y = py as f32 + (sy as f32 + 0.5) / SS as f32;
                    for sx in 0..SS {
                        let x = px as f32 + (sx as f32 + 0.5) / SS as f32;
                        if point_in_polygon(x, y, poly) {
                            hits += 1;
                        }
                    }
                }
                if hits > 0 {
                    self.blend_pixel(px, py, hits as f32 * INV_SS_SQ * opacity);
                }
            }
        }
    }

    fn draw_arc(
        &mut self,
        center: (f32, f32),
        radii: (f32, f32),
        angles_deg: (f32, f32),
        radius: f32,
        opacity: f32,
    ) {
        const STEPS: usize = 12;
        let (cx, cy) = center;
        let (rx, ry) = radii;
        let (start_deg, end_deg) = angles_deg;
        let mut prev: Option<(f32, f32)> = None;
        for i in 0..=STEPS {
            let t = i as f32 / STEPS as f32;
            let rad = (start_deg + (end_deg - start_deg) * t).to_radians();
            let pt = (cx + rx * rad.cos(), cy + ry * rad.sin());
            if let Some(p) = prev {
                self.draw_segment(p.0, p.1, pt.0, pt.1, radius, opacity);
            }
            prev = Some(pt);
        }
    }

    fn into_template_bitmap(self) -> StatusBarBitmap {
        let mut rgba = Vec::with_capacity((self.width * self.height * 4) as usize);
        for a in self.alpha {
            let alpha_u8 = (a.clamp(0.0, 1.0) * 255.0).round() as u8;
            rgba.extend_from_slice(&[0, 0, 0, alpha_u8]);
        }
        StatusBarBitmap {
            width: self.width,
            height: self.height,
            rgba,
        }
    }
}

fn point_in_polygon(x: f32, y: f32, poly: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let (xi, yi) = poly[i];
        let (xj, yj) = poly[j];
        let crosses = (yi > y) != (yj > y);
        if crosses && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn eval_cubic(
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
    t: f32,
) -> (f32, f32) {
    let u = 1.0 - t;
    let tt = t * t;
    let uu = u * u;
    let uuu = uu * u;
    let ttt = tt * t;
    let x = uuu * p0.0 + 3.0 * uu * t * p1.0 + 3.0 * u * tt * p2.0 + ttt * p3.0;
    let y = uuu * p0.1 + 3.0 * uu * t * p1.1 + 3.0 * u * tt * p2.1 + ttt * p3.1;
    (x, y)
}

const BRAND_PAW_BOX_PX: u32 = 36;

struct BrandPawMask {
    size: u32,
    alpha: Vec<f32>,
}

static CACHED_BRAND_PAW_36: OnceLock<BrandPawMask> = OnceLock::new();

fn cached_brand_paw_36() -> &'static BrandPawMask {
    CACHED_BRAND_PAW_36.get_or_init(|| {
        let mut canvas = AlphaCanvas::new(BRAND_PAW_BOX_PX, BRAND_PAW_BOX_PX);
        draw_brand_paw(&mut canvas, 0.0, 0.0, BRAND_PAW_BOX_PX as f32, 1.0);
        BrandPawMask {
            size: BRAND_PAW_BOX_PX,
            alpha: canvas.alpha,
        }
    })
}

fn composite_cached_brand_paw(
    canvas: &mut AlphaCanvas,
    origin_x: u32,
    origin_y: u32,
    opacity: f32,
) {
    let mask = cached_brand_paw_36();
    for y in 0..mask.size {
        let row_off = (y * mask.size) as usize;
        let dst_y = (origin_y + y) as i32;
        for x in 0..mask.size {
            let cov = mask.alpha[row_off + x as usize];
            if cov > 0.0 {
                canvas.blend_pixel((origin_x + x) as i32, dst_y, cov * opacity);
            }
        }
    }
}

/// Draws the Meowoo rounded cat paw template icon in a 24×24 viewBox.
fn draw_brand_paw(
    canvas: &mut AlphaCanvas,
    origin_x: f32,
    origin_y: f32,
    box_px: f32,
    opacity: f32,
) {
    let scale = box_px / 24.0;
    let pt = |x: f32, y: f32| (origin_x + x * scale, origin_y + y * scale);

    // Four rounded toe pads arranged in a symmetric arc.
    const TOES: [(f32, f32, f32, f32, f32); 4] = [
        (5.2, 11.2, 2.05, 2.75, -18.0),
        (9.6, 7.4, 2.15, 2.95, -7.0),
        (14.4, 7.4, 2.15, 2.95, 7.0),
        (18.8, 11.2, 2.05, 2.75, 18.0),
    ];
    for (cx, cy, rx, ry, angle) in TOES {
        canvas.fill_rotated_ellipse(pt(cx, cy), (rx * scale, ry * scale), angle, opacity);
    }

    // Plump bean-shaped main palm pad defined as a closed cubic Bézier chain.
    type Point = (f32, f32);
    const PALM_SEGMENTS: [(Point, Point, Point); 6] = [
        ((14.7, 11.6), (17.5, 14.0), (17.4, 16.8)),
        ((17.3, 18.9), (15.6, 19.9), (13.8, 19.5)),
        ((12.9, 19.3), (12.4, 19.0), (12.0, 19.0)),
        ((11.6, 19.0), (11.1, 19.3), (10.2, 19.5)),
        ((8.4, 19.9), (6.7, 18.9), (6.6, 16.8)),
        ((6.5, 14.0), (9.3, 11.6), (12.0, 11.6)),
    ];
    const STEPS_PER_CURVE: usize = 16;

    let mut poly = Vec::with_capacity(PALM_SEGMENTS.len() * STEPS_PER_CURVE);
    let mut curr = pt(12.0, 11.6);
    for &(c1, c2, end) in &PALM_SEGMENTS {
        let p1 = pt(c1.0, c1.1);
        let p2 = pt(c2.0, c2.1);
        let p3 = pt(end.0, end.1);
        for step in 0..STEPS_PER_CURVE {
            let t = step as f32 / STEPS_PER_CURVE as f32;
            poly.push(eval_cubic(curr, p1, p2, p3, t));
        }
        curr = p3;
    }
    canvas.fill_closed_polygon(&poly, opacity);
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

fn draw_rate_line(canvas: &mut AlphaCanvas, text: &str, start_x: f32, top_y: f32, opacity: f32) {
    let mut x = start_x;
    for ch in text.chars() {
        draw_glyph(canvas, ch, x, top_y, opacity);
        x += glyph_advance(ch) as f32;
    }
}

/// Renders a crisp 2x-Retina rounded-stroke glyph in a ~`10×15 px` cell (`5×7.5 pt`).
fn draw_glyph(canvas: &mut AlphaCanvas, ch: char, ox: f32, oy: f32, op: f32) {
    let r = 1.05_f32;
    let seg = |c: &mut AlphaCanvas, x0: f32, y0: f32, x1: f32, y1: f32| {
        c.draw_segment(ox + x0, oy + y0, ox + x1, oy + y1, r, op);
    };
    let arc = |c: &mut AlphaCanvas, cx: f32, cy: f32, rx: f32, ry: f32, a0: f32, a1: f32| {
        c.draw_arc((ox + cx, oy + cy), (rx, ry), (a0, a1), r, op);
    };

    match ch {
        '0' => {
            arc(canvas, 5.0, 4.5, 3.3, 3.3, 180.0, 360.0);
            arc(canvas, 5.0, 10.5, 3.3, 3.3, 0.0, 180.0);
            seg(canvas, 1.7, 4.5, 1.7, 10.5);
            seg(canvas, 8.3, 4.5, 8.3, 10.5);
        }
        '1' => {
            seg(canvas, 5.5, 1.3, 5.5, 13.7);
            seg(canvas, 2.7, 3.6, 5.5, 1.3);
            seg(canvas, 2.6, 13.7, 8.2, 13.7);
        }
        '2' => {
            arc(canvas, 5.0, 4.4, 3.2, 3.1, 195.0, 385.0);
            seg(canvas, 7.9, 5.7, 1.8, 13.7);
            seg(canvas, 1.8, 13.7, 8.4, 13.7);
        }
        '3' => {
            arc(canvas, 4.9, 4.3, 3.2, 3.0, 200.0, 450.0);
            arc(canvas, 4.9, 10.5, 3.4, 3.3, 270.0, 520.0);
        }
        '4' => {
            seg(canvas, 6.8, 1.3, 1.5, 9.8);
            seg(canvas, 1.5, 9.8, 8.8, 9.8);
            seg(canvas, 6.8, 1.3, 6.8, 13.7);
        }
        '5' => {
            seg(canvas, 8.0, 1.4, 2.3, 1.4);
            seg(canvas, 2.3, 1.4, 2.0, 6.9);
            arc(canvas, 4.9, 10.2, 3.4, 3.6, 235.0, 515.0);
        }
        '6' => {
            arc(canvas, 5.2, 4.6, 3.3, 3.3, 180.0, 330.0);
            seg(canvas, 1.9, 4.6, 1.9, 10.3);
            arc(canvas, 5.1, 10.3, 3.2, 3.5, 0.0, 360.0);
        }
        '7' => {
            seg(canvas, 1.7, 1.4, 8.4, 1.4);
            seg(canvas, 8.4, 1.4, 3.8, 13.7);
        }
        '8' => {
            arc(canvas, 5.0, 4.3, 3.0, 3.0, 0.0, 360.0);
            arc(canvas, 5.0, 10.5, 3.4, 3.3, 0.0, 360.0);
        }
        '9' => {
            arc(canvas, 4.9, 4.7, 3.2, 3.4, 0.0, 360.0);
            seg(canvas, 8.1, 4.7, 8.1, 10.4);
            arc(canvas, 4.8, 10.4, 3.3, 3.3, 0.0, 150.0);
        }
        '.' => {
            canvas.draw_circle(ox + 3.0, oy + 13.2, 1.35, op);
        }
        'B' => {
            seg(canvas, 2.0, 1.4, 2.0, 13.7);
            seg(canvas, 2.0, 1.4, 5.8, 1.4);
            arc(canvas, 5.8, 4.4, 2.8, 3.0, 270.0, 450.0);
            seg(canvas, 2.0, 7.4, 6.1, 7.4);
            arc(canvas, 6.1, 10.55, 3.1, 3.15, 270.0, 450.0);
            seg(canvas, 2.0, 13.7, 6.1, 13.7);
        }
        'K' => {
            seg(canvas, 2.0, 1.4, 2.0, 13.7);
            seg(canvas, 8.8, 1.4, 2.2, 8.0);
            seg(canvas, 4.3, 6.0, 9.0, 13.7);
        }
        'M' => {
            seg(canvas, 1.8, 13.7, 1.8, 1.4);
            seg(canvas, 1.8, 1.4, 6.0, 9.2);
            seg(canvas, 6.0, 9.2, 10.2, 1.4);
            seg(canvas, 10.2, 1.4, 10.2, 13.7);
        }
        'G' => {
            arc(canvas, 5.5, 7.55, 3.8, 6.2, 20.0, 330.0);
            seg(canvas, 5.8, 7.8, 9.1, 7.8);
            seg(canvas, 9.1, 7.8, 9.1, 13.2);
        }
        '↑' => {
            seg(canvas, 5.2, 1.8, 5.2, 13.5);
            seg(canvas, 2.1, 5.0, 5.2, 1.8);
            seg(canvas, 8.3, 5.0, 5.2, 1.8);
        }
        '↓' => {
            seg(canvas, 5.2, 1.5, 5.2, 13.2);
            seg(canvas, 2.1, 10.0, 5.2, 13.2);
            seg(canvas, 8.3, 10.0, 5.2, 13.2);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meowoo_model::{SystemProxyState, ThemePreference, TunStatus};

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

        // Custom popover width centers and clamps cleanly without coupling to UI theme constants.
        let wide_anchor = compute_popover_anchor(raw, &displays, 420.0, true);
        assert!((wide_anchor.left_x - (900.0 + 27.0 - 210.0)).abs() < 0.01);

        // Status item near the right screen edge clamps cleanly with 8pt margin.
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

        // Same rounded rate produces identical presentation key (dedupe hit).
        app.current_down_bps = 13_010_000;
        assert_eq!(StatusBarPresentation::from_app(&app), active_pres);

        let active_bmp = rasterize_status_bar_icon(&active_pres);
        assert_eq!(active_bmp.height, ICON_HEIGHT_PX);
        assert!(
            active_bmp.width > INACTIVE_WIDTH_PX,
            "active icon must be wider than M-only inactive icon"
        );
        assert_eq!(
            active_bmp.rgba.len(),
            (active_bmp.width * active_bmp.height * 4) as usize
        );

        // Inactive (no system proxy, no TUN): dimmed M only, narrower, lower max alpha.
        app.system_proxy = SystemProxyState::Off;
        app.tun_status = TunStatus::Off;
        let inactive_pres = StatusBarPresentation::from_app(&app);
        assert_eq!(inactive_pres, StatusBarPresentation::Inactive);

        let inactive_bmp = rasterize_status_bar_icon(&inactive_pres);
        assert_eq!(inactive_bmp.width, INACTIVE_WIDTH_PX);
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

        // Verify the right-hand speed region in active bitmap actually contains drawn pixels.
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
        assert_eq!(waiting.status_line.title, "等待端口 7890 释放");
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
        assert!(active.status_line.title.contains("系统代理 + TUN"));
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

        let line = TrayStatusLine::from_app(&app);
        assert!(line.title.contains("内核运行中"));
        assert!(line.title.contains("规则模式"));
        assert!(line.title.contains("系统代理"));

        app.tun_status = TunStatus::Running;
        let both = TrayStatusLine::from_app(&app);
        assert!(both.title.contains("系统代理 + TUN"));
        assert_ne!(line, both);

        let snap_rule = TrayProxyGroupsSnapshot::from_app(&app);
        assert!(!snap_rule.groups.is_empty());
        assert!(
            snap_rule.groups.iter().all(|g| g.name != "GLOBAL"),
            "Rule mode should not prepend GLOBAL"
        );
        // Same state produces identical snapshot so native menu rebuilds are skipped.
        assert_eq!(snap_rule, TrayProxyGroupsSnapshot::from_app(&app));

        // Switching to Global prepends GLOBAL if present.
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
        // Paw palm center remains full opacity (255) in both active and idle states.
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
            StatusBarPresentation::Inactive => panic!("expected Active"),
        }

        // 3. 1-second gap during active transfer (320 KiB/s -> 0 -> 280 KiB/s) does NOT flash to 0K.
        let gap = smoother.on_traffic_tick(true, 0, 0);
        match gap {
            StatusBarPresentation::Active { ref down, idle, .. } => {
                assert_ne!(down, "0K↓", "1-second gap must not flash to 0K");
                assert!(!idle);
            }
            StatusBarPresentation::Inactive => panic!("expected Active"),
        }
        let resumed = smoother.on_traffic_tick(true, 0, 280 * KIB);
        match resumed {
            StatusBarPresentation::Active { ref down, idle, .. } => {
                assert_ne!(down, "0K↓");
                assert!(!idle);
            }
            StatusBarPresentation::Inactive => panic!("expected Active"),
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
        // Two more zero ticks complete 3 consecutive 0K ticks -> dimmed.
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
        let cases = [
            StatusBarPresentation::Inactive,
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
                StatusBarPresentation::Inactive => {
                    let mut canvas = AlphaCanvas::new(INACTIVE_WIDTH_PX, ICON_HEIGHT_PX);
                    draw_brand_paw(&mut canvas, 4.0, 4.0, 36.0, INACTIVE_ALPHA_SCALE);
                    canvas.into_template_bitmap()
                }
                StatusBarPresentation::Active { up, down, idle } => {
                    let up_w = measure_line(up);
                    let down_w = measure_line(down);
                    let rate_col_w = up_w.max(down_w).max(ACTIVE_RATE_WIDTH_PX);
                    let width = ACTIVE_LEFT_BLOCK_PX + rate_col_w + ACTIVE_RIGHT_PAD_PX;
                    let mut canvas = AlphaCanvas::new(width, ICON_HEIGHT_PX);
                    draw_brand_paw(&mut canvas, 0.0, 4.0, 36.0, 1.0);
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
                    canvas.into_template_bitmap()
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
