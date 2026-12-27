//! Behavior-level Rune headless regression tests covering every page and menubar surface
//! (Connections + drawer, Rules, DNS, Logs, Settings, and Menubar flyout) so future PRs
//! cannot silently break existing user flows.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod appearance;
mod chain;
mod connections;
mod dns;
mod layout;
mod logs;
mod menubar;
mod motion;
mod overview_status;
mod overview_traffic;
mod privacy;
mod proxies;
mod rules;
mod scenes;
mod settings;
mod source_guards;
mod stats;
mod subscription_import;
mod subscriptions;
mod system_proxy;
mod toasts;
mod tun;
mod updates;
mod usage_calibration;
mod usage_display;

use std::path::{Path, PathBuf};
use std::sync::mpsc;

use meowoo_model::{
    AppState, AppUpdateFailureStage, AppUpdateStatus, BackendEvent, ConnectionEntry,
    ConnectionFilter, ConnectionMetadata, ConnectionsSnapshot, CoreStatus, CoreUpdateInfo,
    DelayHistoryEntry, DnsMode, HelperServiceState, LogLevel, ManualUpdateReason, OutboundMode,
    PAC_AUTO_CONFIG_ENDPOINT, Page, Port, ProcessMemorySnapshot, ProxiesSnapshot, ProxyNode,
    StatsRange, StatsRankDimension, StatsTab, SubscriptionKind, SubscriptionMeta,
    SystemProxyConflictKind, SystemProxyState, SystemProxyTakeoverPrompt, ThemePreference,
    ToastLevel, ToastNotice, TunStatus, UiCommand, UpdateChannel, UpgradeStage, UsageAlertLevel,
    UsageSourceState,
};
use rune::{Color, Cx, El, Env, Key, KeyEvent, Mods, Runtime, motion_gate, text};

use crate::theme::{Palette, SIDEBAR_WIDTH, TOOLBAR_HEIGHT};
use crate::{UiBridge, UiState, on_key, shell};

fn make_runtime(page: Page) -> (Runtime<UiState>, mpsc::Receiver<UiCommand>) {
    let (rt, commands, _) = make_event_runtime(page);
    (rt, commands)
}

fn make_event_runtime(
    page: Page,
) -> (
    Runtime<UiState>,
    mpsc::Receiver<UiCommand>,
    mpsc::SyncSender<BackendEvent>,
) {
    make_sized_event_runtime(page, (1280.0, 820.0))
}

fn make_sized_event_runtime(
    page: Page,
    size: (f32, f32),
) -> (
    Runtime<UiState>,
    mpsc::Receiver<UiCommand>,
    mpsc::SyncSender<BackendEvent>,
) {
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = page;
    let mut ui = UiState::new(app, Some(bridge));
    ui.proxy = crate::state::ProxyState::demo(&ui.app);
    let mut rt = Runtime::new(ui, shell::view, size, Env::new(true, 2.0));
    rt.frame(0.0);
    (rt, cmd_rx, ev_tx)
}

fn click_key(rt: &mut Runtime<UiState>, key: &str, t: f64) {
    let (x, y) = rt
        .find(key)
        .unwrap_or_else(|| panic!("expected control key '{key}' to be rendered"));
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(t);
}

fn make_menubar_preview_runtime(
    app: AppState,
    size: (f32, f32),
    dark: bool,
) -> (Runtime<UiState>, mpsc::Receiver<UiCommand>) {
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let mut state = UiState::new(app, Some(bridge));
    state.menubar_only = true;
    let mut rt = Runtime::new(state, shell::view, size, Env::new(dark, 2.0));
    rt.frame(0.0);
    (rt, cmd_rx)
}

fn texts_under_key(rt: &Runtime<UiState>, key: &str) -> Vec<String> {
    let exact_suffix = format!("/{key}");
    let nested_segment = format!("/{key}/");
    rt.elements()
        .into_iter()
        .filter(|el| !el.exiting)
        .filter(|el| el.path.ends_with(&exact_suffix) || el.path.contains(&nested_segment))
        .filter_map(|el| el.text)
        .collect()
}

fn switch_checked<S: 'static>(rt: &Runtime<S>, key: &str) -> bool {
    let suffix = format!("/{key}");
    let elements = rt.elements();
    let (idx, sw) = elements
        .iter()
        .enumerate()
        .find(|(_, el)| el.path.ends_with(&suffix))
        .unwrap_or_else(|| panic!("expected switch element '{key}' in rendered tree"));
    assert_eq!(sw.role, "switch", "element '{key}' must have role 'switch'");
    let knob = elements
        .iter()
        .find(|el| el.parent == Some(idx))
        .unwrap_or_else(|| panic!("expected knob child under switch '{key}'"));
    let rel_x = knob.target[0] - sw.target[0];
    let on_x = sw.target[2] - knob.target[2] - 2.0;
    if (rel_x - on_x).abs() < 0.5 {
        true
    } else if (rel_x - 2.0).abs() < 0.5 {
        false
    } else {
        panic!("unexpected knob target offset for '{key}': rel_x={rel_x} (off=2.0, on={on_x})");
    }
}

fn rect_intersection_area(a: [f32; 4], b: [f32; 4]) -> f32 {
    let x0 = a[0].max(b[0]);
    let y0 = a[1].max(b[1]);
    let x1 = (a[0] + a[2]).min(b[0] + b[2]);
    let y1 = (a[1] + a[3]).min(b[1] + b[3]);
    (x1 - x0).max(0.0) * (y1 - y0).max(0.0)
}

fn replace_focused_input_via_keyboard(rt: &mut Runtime<UiState>, value: &str, t0: f64) {
    rt.key(KeyEvent {
        key: Key::Command('a'),
        mods: Mods::default(),
    });
    rt.frame(t0);
    rt.key(KeyEvent {
        key: Key::Text(value.into()),
        mods: Mods::default(),
    });
    rt.frame(t0 + 0.01);
}

fn assert_card_bounds_invariant(
    rt: &Runtime<UiState>,
    card_key: &str,
    label: &str,
) -> ([f32; 4], [f32; 4]) {
    let elements = rt.elements();
    let outer_idx = elements
        .iter()
        .position(|e| !e.exiting && e.key.as_deref() == Some(card_key))
        .unwrap_or_else(|| panic!("{label}: missing card outer key '{card_key}'"));
    let [ox, oy, ow, oh] = elements[outer_idx].rect;
    assert!(
        ow > 2.0 && oh > 2.0,
        "{label}: card '{card_key}' outer collapsed to [{ox}, {oy}, {ow}, {oh}]"
    );

    let direct_children: Vec<usize> = elements
        .iter()
        .enumerate()
        .filter(|(_, e)| !e.exiting && e.parent == Some(outer_idx))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(
        direct_children.len(),
        1,
        "{label}: card '{card_key}' must have exactly 1 inner clip container, got {}",
        direct_children.len()
    );
    let inner_idx = direct_children[0];
    let [ix, iy, iw, ih] = elements[inner_idx].rect;

    assert!(
        (ix - (ox + 1.0)).abs() <= 0.5 && (iy - (oy + 1.0)).abs() <= 0.5,
        "{label}: card '{card_key}' inner origin [{ix}, {iy}] must sit 1pt inside outer [{ox}, {oy}]"
    );
    assert!(
        (iw - (ow - 2.0)).abs() <= 0.5 && (ih - (oh - 2.0)).abs() <= 0.5,
        "{label}: card '{card_key}' inner size [{iw}, {ih}] must match outer [{ow}, {oh}] minus 1pt border on all sides"
    );

    let inner_children: Vec<&rune::ElementInfo> = elements
        .iter()
        .filter(|e| !e.exiting && e.parent == Some(inner_idx))
        .collect();
    assert!(
        !inner_children.is_empty(),
        "{label}: card '{card_key}' inner container should contain rendered children"
    );

    let mut max_child_bottom = iy;
    for child in &inner_children {
        let [cx, cy, cw, ch] = child.rect;
        assert!(
            cx >= ix - 0.5 && cy >= iy - 0.5,
            "{label}: card '{card_key}' child {:?} origin [{cx}, {cy}] overflows inner top-left [{ix}, {iy}]",
            child.path
        );
        assert!(
            cx + cw <= ix + iw + 0.5 && cy + ch <= iy + ih + 0.5,
            "{label}: card '{card_key}' child {:?} bounds [{cx}, {cy}, {cw}, {ch}] overflow inner [{ix}, {iy}, {iw}, {ih}] (outer [{ox}, {oy}, {ow}, {oh}])",
            child.path
        );
        max_child_bottom = max_child_bottom.max(cy + ch);
    }

    assert!(
        oh >= (max_child_bottom - iy) + 2.0 - 0.5,
        "{label}: card '{card_key}' outer height ({oh}) collapsed below inner content extent ({})",
        max_child_bottom - iy
    );

    ([ox, oy, ow, oh], [ix, iy, iw, ih])
}

fn confirm_usage_save(
    ui: &mut UiState,
    commands: &mpsc::Receiver<UiCommand>,
    events: &mpsc::SyncSender<BackendEvent>,
    target: &str,
    clear: bool,
) {
    let UiCommand::SaveUsagePreferences {
        request_id,
        subscription_id,
        preferences,
    } = commands.try_recv().unwrap()
    else {
        panic!("usage preferences")
    };
    assert!(commands.try_recv().is_err());
    assert_eq!(subscription_id, target);
    assert_eq!(preferences.is_none(), clear);
    let mut settings = ui.app.settings.clone();
    let cfg = settings.usage_estimate_mut(Some(target));
    if let Some(prefs) = preferences {
        prefs
            .apply_to(cfg, ui.app.traffic_accounting.as_of_unix)
            .unwrap();
    } else {
        cfg.quota_bytes = None;
        cfg.calibration = None;
        settings.prune_default_usage_estimate(Some(target));
    }
    events
        .send(BackendEvent::Settings(Box::new(settings)))
        .unwrap();
    events
        .send(BackendEvent::UsagePreferencesSaved {
            request_id,
            subscription_id,
            result: Ok(()),
        })
        .unwrap();
    assert!(ui.drain_backend_events());
}

fn confirm_usage_calibration(rt: &mut Runtime<UiState>, id: &str, gb: u64, time: f64) {
    rt.update(|s, _| {
        let now = s.app.traffic_accounting.as_of_unix.max(1_796_390_400);
        let mut ledger = meowoo_model::TrafficLedger::default();
        ledger.calibrate_subscription(id, gb << 30, now);
        let summary = ledger.summarize_with_settings(now, &s.app.settings);
        s.app
            .apply_event(BackendEvent::TrafficAccounting(Box::new(summary)));
    });
    rt.frame(time);
}
