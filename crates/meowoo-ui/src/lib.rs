//! Rune UI for Meowoo.
//!
//! This is the ONLY crate in the workspace allowed to depend on `rune`.

mod chart;
mod exit_stability;
mod icons;
mod layout;
mod menubar;
#[cfg(test)]
mod page_regression_tests;
mod pages;
mod shell;
pub mod state;
mod theme;
mod widgets;

use std::time::Duration;

use meowoo_model::{
    AppState, AppUpdateFailureStage, AppUpdateStatus, BackendEvent, ConnectionFilter, CoreStatus,
    HelperServiceState, LogLevel, ManualUpdateReason, PAC_AUTO_CONFIG_ENDPOINT, Page, Port,
    ProxiesSnapshot, ProxyNode, RegionCode, RegionFilter, StatsTab, SystemProxyConflictKind,
    SystemProxyState, SystemProxyTakeoverPrompt, ThemePreference, ToastLevel, ToastNotice,
    TrafficWindow, TunStatus, UpgradeStage, WindowMaterial,
};
use rune::{App, AppSpec, Chrome, Key, KeyEvent, RunOptions, Tx, Waker, WindowOptions, WindowSpec};

use crate::state::SceneRateTick;

pub use state::{UiBridge, UiState, WindowControl};

const POLL_INTERVAL: Duration = Duration::from_millis(250);
const WAVE_POLL_INTERVAL: Duration = Duration::from_millis(16);

const SHORT_SCAN: usize = 16;

fn pair_match(&pair: &[u8; 2]) -> impl Fn(&[u8; 2]) -> bool {
    // Only fold positions where the query is an ASCII letter. '[' and '{' must stay distinct.
    let mask = u16::from_ne_bytes(pair.map(|b| if b.is_ascii_alphabetic() { 0x20 } else { 0 }));
    let target = u16::from_ne_bytes(pair) | mask;
    move |&window| u16::from_ne_bytes(window) | mask == target
}

pub(crate) fn search_for(query: &str) -> impl Fn(&str) -> bool + '_ {
    let needle = query.as_bytes();
    let pair = needle.as_array().map(pair_match);
    move |value| {
        let h = value.as_bytes();
        if let Some(hit) = &pair
            && h.len() <= SHORT_SCAN
        {
            return h.array_windows().any(hit);
        }
        needle.is_empty()
            || h.len() >= needle.len()
                && (h[..needle.len()].eq_ignore_ascii_case(needle) || search_tail(h, needle))
    }
}

#[inline(never)]
fn search_tail(h: &[u8], needle: &[u8]) -> bool {
    let h = &h[1..];
    if h.len() < needle.len() {
        return false;
    }
    if h.len() < SHORT_SCAN
        && let Some((prefix, tail)) = needle.split_last_chunk()
    {
        let hit = pair_match(tail);
        return h[prefix.len()..]
            .array_windows()
            .enumerate()
            .any(|(i, pair)| hit(pair) && h[i..i + prefix.len()].eq_ignore_ascii_case(prefix));
    }
    let first = needle[0];
    let last = h.len() - needle.len();

    // Skip a repeated prefix or alternating pair before checking complete matches.
    let mut anchor = 0;
    if needle.len() >= 16 {
        let other = |b: &u8| !b.eq_ignore_ascii_case(&first);
        let Some(i) = needle.iter().rposition(other) else {
            return h.split(|c| other(c)).any(|run| run.len() >= needle.len());
        };
        anchor = needle[..=i]
            .iter()
            .rposition(|b| other(b) && !b.eq_ignore_ascii_case(&needle[1]))
            .unwrap_or(i);
    }
    let key = needle[anchor];
    let rest = &h[anchor..=anchor + last];
    let compare = |i: usize| h[i..i + needle.len()].eq_ignore_ascii_case(needle);
    if key.is_ascii_alphabetic() {
        memchr::memchr2_iter(key.to_ascii_lowercase(), key.to_ascii_uppercase(), rest).any(compare)
    } else {
        memchr::memchr_iter(key, rest).any(compare)
    }
}

type SceneSpec = (&'static str, fn(&mut UiState));

// Bind the same state parameter and setup expression for both Rune callbacks in a theme pair.
macro_rules! scenes {
    (|$s:ident| [$(
        $surface:ident($(
            ($name:literal, [$theme:ident $(, $light:ident)?], $setup:expr)
        ),* $(,)?)
    ),* $(,)?]) => {
        &[$($(
            ($name, |$s| {
                prepare_scene($s, $surface.into(), ThemePreference::$theme);
                $setup
            }),
            $((concat!($name, "-light"), |$s| {
                prepare_scene($s, $surface.into(), ThemePreference::$light);
                $setup
            }),)?
        )*)*]
    };
}

static SCENES: &[SceneSpec] = {
    use Page::*;
    use SceneSurface::{DnsCaps, Menu};
    use SystemProxyConflictKind::{ActiveLocalProxy, PacAutoConfig};
    use TunStatus::{InstallingHelper, Running};
    use UsageScene::*;
    use WindowMaterial::{Glass, Solid};
    use meowoo_model::UpdateRestore::{Restoring, WaitingForPort};
    use meowoo_model::UpgradeStage::{Authorizing, Downloading, Validating};
    const LOCAL_PROMPT: Option<SystemProxyConflictKind> = Some(ActiveLocalProxy);
    const PAC_PROMPT: Option<SystemProxyConflictKind> = Some(PacAutoConfig);
    scenes!(|s| [
        Overview(
            ("overview", [Dark, Light], ()),
            ("overview-update-restoring", [Dark], restore(s, Restoring)),
            (
                "overview-update-waiting",
                [Light],
                restore(s, WaitingForPort)
            ),
            ("overview-chain", [Dark, Light], chain(s)),
            ("overview-exit-flow", [Dark], exit_stability(s, false)),
            ("overview-exit-failures", [Light], exit_stability(s, true)),
            (
                "toast-port-fallback-light",
                [Light],
                info(
                    s,
                    "端口 7890 已被占用",
                    Some("已被其他程序占用，Meowoo 本次改用临时端口 17890。")
                )
            ),
            (
                "toast-long-title-light",
                [Light],
                info(
                    s,
                    "本地监听端口 7890 已被其他程序占用，Meowoo 本次临时使用端口 17890",
                    None
                )
            ),
            ("toast-detail", [Dark, Light], toast_detail(s, Solid)),
            ("toast-detail-glass", [Dark], toast_detail(s, Glass)),
            ("toast-detail-light-glass", [Light], toast_detail(s, Glass)),
            ("overview-usage-estimate", [Dark, Light], usage(s, Estimate)),
            ("overview-usage-unset", [Dark], usage(s, Unset)),
            ("overview-usage-degraded", [Dark, Light], degraded(s)),
            ("overview-5m", [Dark], five_minutes(s, false)),
            ("overview-5m-live", [Dark], five_minutes(s, true)),
        ),
        Proxies(
            ("proxies", [Dark, Light], ()),
            ("proxies-empty", [Dark, Light], empty_proxies(s)),
            ("proxies-empty-error", [Light], import_preview(s, false)),
            ("proxies-empty-busy", [Dark], import_preview(s, true)),
            ("proxies-nomatch", [Dark, Light], {
                s.proxy.region = RegionFilter::Region(RegionCode::Us);
                s.proxy.search.replace_text("东京");
            }),
        ),
        Connections(
            ("connections", [Dark, Light], ()),
            ("connections-empty", [Dark], clear_connections(s)),
            ("connections-nomatch", [Dark, Light], {
                s.connections.filter = ConnectionFilter::Direct;
                s.connections.search.replace_text("chatgpt");
            }),
            (
                "drawer",
                [Dark, Light],
                s.connections.selected_id = Some("c2".into())
            ),
        ),
        Stats(
            ("stats", [Dark, Light], ()),
            ("stats-empty", [Dark], {
                s.app.stats.split_by_range.clear();
                s.app.traffic_accounting = Default::default();
                clear_connections(s);
            }),
            ("stats-usage-provider", [Dark, Light], usage(s, Provider)),
            ("stats-usage-estimate", [Dark, Light], usage(s, Estimate)),
            ("stats-usage-unset", [Dark], usage(s, Unset)),
            ("stats-usage-modal", [Dark], usage(s, Modal)),
            ("stats-usage-degraded", [Dark, Light], degraded(s)),
            ("stats-usage-calibrated", [Dark, Light], calibrated(s)),
        ),
        Rules(
            ("rules", [Dark, Light], ()),
            ("rules-nomatch", [Dark], {
                s.rules.policy = Some("OpenAI".into());
                s.rules.search.replace_text("bilibili");
            }),
            ("rules-system-hosts", [Dark, Light], system_hosts_rules(s)),
        ),
        Dns(("dns", [Dark, Light], ()),),
        DnsCaps(("dns-caps", [Dark], ()),),
        Logs(
            ("logs", [Dark, Light], ()),
            ("logs-nomatch", [Dark], {
                s.logs.level = Some(LogLevel::Error);
                s.logs.search.replace_text("不存在的关键词");
            }),
        ),
        Settings(
            ("settings", [Dark, Light], ()),
            ("settings-dns-override", [Dark, Light], {
                s.app.settings.dns_strategy = meowoo_model::DnsConfigStrategy::Override;
            }),
            (
                "settings-sysproxy-bypass",
                [Dark, Light],
                s.open_sysproxy_bypass_edit()
            ),
            ("settings-other-app", [Dark, Light], conflict(s, None)),
            (
                "settings-takeover",
                [Dark, Light],
                conflict(s, LOCAL_PROMPT)
            ),
            ("settings-takeover-pac", [Dark], conflict(s, PAC_PROMPT)),
            ("settings-update-checking", [Dark], {
                s.app.app_update = AppUpdateStatus::Checking { manual: true };
            }),
            ("settings-update-downloading", [Dark], {
                s.app.app_update = AppUpdateStatus::Downloading {
                    version: "0.3.0".into(),
                    received_bytes: 8_400_000,
                    total_bytes: 16_000_000,
                };
            }),
            ("settings-update-resumed", [Dark], {
                s.app.tun_status = Running;
                s.app.focus_app_update = true;
                s.app.app_update_confirmed = true;
            }),
            ("settings-update-ready", [Dark, Light], ready(s)),
            ("settings-update-manual", [Dark], manual(s)),
            ("settings-update-failed", [Dark], {
                s.app.app_update = AppUpdateStatus::Failed {
                    stage: AppUpdateFailureStage::Verify,
                    reason: "Ed25519 离线签名校验失败".into(),
                    retryable: true,
                };
            }),
            ("settings-core-checking", [Light], {
                s.app.app_update = UP_TO_DATE;
                s.app.core_update_checking = true;
            }),
            (
                "settings-core-alpha-uptodate",
                [Dark, Light],
                alpha_uptodate(s)
            ),
            (
                "settings-core-upgrade-downloading",
                [Dark],
                upgrade(s, Downloading, Some(24_500_000))
            ),
            (
                "settings-core-upgrade-unknown-size",
                [Light],
                upgrade(s, Downloading, Some(0))
            ),
            (
                "settings-core-upgrade-verifying",
                [Dark],
                upgrade(s, Validating, None)
            ),
            (
                "settings-core-authorizing",
                [Light],
                upgrade(s, Authorizing, None)
            ),
            ("settings-core-rollback", [Dark], {
                s.app
                    .apply_event(BackendEvent::CoreStatus(CoreStatus::RollingBack {
                        to_version: "0.30.0".into(),
                        reason: "新内核健康检查超时".into(),
                    }));
                s.app.core_upgrade_progress = None;
            }),
        ),
        Menu(
            ("menubar", [Dark, Light], ()),
            ("menubar-usage-estimate", [Dark, Light], usage(s, Estimate)),
            (
                "menubar-off",
                [Dark, Light],
                s.app.system_proxy = SystemProxyState::Off
            ),
            ("menubar-other-app", [Dark, Light], conflict(s, None)),
            ("menubar-takeover", [Dark, Light], conflict(s, LOCAL_PROMPT)),
            ("menubar-update-ready", [Dark], ready(s)),
            ("menubar-update-manual", [Dark], manual(s)),
        ),
        Settings(
            ("settings-tun-running", [Dark, Light], tun(s, Running)),
            ("settings-tun-installing", [Dark], tun(s, InstallingHelper)),
            ("settings-tun-blocked", [Dark], tun(s, blocked_tun())),
            ("settings-tun-mismatch", [Dark, Light], tun(s, MISMATCH)),
        ),
        Menu(
            ("menubar-tun-running", [Dark, Light], tun(s, Running)),
            ("menubar-tun-installing", [Dark], tun(s, InstallingHelper)),
            ("menubar-tun-blocked", [Dark], tun(s, blocked_tun())),
            ("menubar-tun-mismatch", [Dark], tun(s, MISMATCH)),
        ),
        Rules(
            ("rules-toolbar-stress", [Dark], tun(s, blocked_tun())),
            (
                "rules-toolbar-stress-busy",
                [Light],
                tun(s, InstallingHelper)
            ),
        ),
    ])
};

enum SceneSurface {
    Window(Page),
    Menu,
    DnsCaps,
}

impl From<Page> for SceneSurface {
    fn from(page: Page) -> Self {
        Self::Window(page)
    }
}

fn restore(s: &mut UiState, status: meowoo_model::UpdateRestore) {
    let theme = s.app.settings.theme;
    s.app = AppState::default();
    s.app.settings.theme = theme;
    s.app.update_restore = status;
}

const MISMATCH: TunStatus = TunStatus::HelperVersionMismatch {
    installed: 1,
    expected: 2,
};

fn blocked_tun() -> TunStatus {
    TunStatus::BlockedByOther {
        reason: "检测到其他 VPN / TUN 虚拟网卡冲突（utun4 已被占用）".into(),
    }
}

fn tun(s: &mut UiState, status: TunStatus) {
    let app = &mut s.app;
    app.system_proxy = if app.page == Page::Rules {
        SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into(),
        }
    } else {
        SystemProxyState::Off
    };
    app.helper_service = HelperServiceState::Installed;
    app.apply_event(BackendEvent::Tun(status));
    if let CoreStatus::Running { under_helper, .. } = &mut app.core_status {
        *under_helper = app.helper_service == HelperServiceState::Installed;
    }
}

fn upgrade(s: &mut UiState, stage: UpgradeStage, total: Option<u64>) {
    let status = CoreStatus::Upgrading {
        previous: meowoo_model::PreUpgradeCore::Alive(Default::default()),
        from_version: "0.30.0".into(),
        to_version: "0.31.0".into(),
        stage,
    };
    s.app.apply_event(BackendEvent::CoreStatus(status));
    s.app.core_upgrade_progress = total.map(|bytes| (8_400_000, bytes));
}

const RELEASE_URL: &str = "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0";

fn ready(s: &mut UiState) {
    s.app.app_update = AppUpdateStatus::ReadyToRestart {
        version: "0.3.0".into(),
        release_url: RELEASE_URL.into(),
        notes: (!s.menubar_only).then(|| "新增 macOS 原生离线验签应用自更新与回滚保护".into()),
    };
}

fn manual(s: &mut UiState) {
    s.app.app_update = AppUpdateStatus::ManualDownloadRequired {
        version: "0.3.0".into(),
        release_url: RELEASE_URL.into(),
        reason: if s.menubar_only {
            ManualUpdateReason::ReadOnlyDirectory
        } else {
            ManualUpdateReason::AppTranslocation
        },
        notes: None,
    };
}

const UP_TO_DATE: AppUpdateStatus = AppUpdateStatus::UpToDate {
    checked_at_unix: 1_776_000_000,
};

fn alpha_uptodate(s: &mut UiState) {
    s.app.app_update = UP_TO_DATE;
    s.app.settings.update_channel = meowoo_model::UpdateChannel::Alpha;
    s.app.core_status = CoreStatus::Running {
        version: "0.31.3-alpha+d0ab7e4".into(),
        pid: Some(4242),
        started_at_unix: 1_776_000_000,
        under_helper: true,
    };
    s.app.core_compatibility = meowoo_model::CompatibilityStatus::UnverifiedHigher;
    s.app.core_update = Some(meowoo_model::CoreUpdateInfo {
        latest_version: "0.31.3-alpha+d0ab7e4".into(),
        channel: meowoo_model::UpdateChannel::Alpha,
        compatibility: meowoo_model::CompatibilityStatus::UnverifiedHigher,
        is_newer: false,
    });
}

fn prepare_scene(s: &mut UiState, surface: SceneSurface, theme: ThemePreference) {
    s.app = AppState::demo_fixture(theme, matches!(surface, SceneSurface::DnsCaps));
    s.menubar_only = matches!(surface, SceneSurface::Menu);
    s.app.page = match surface {
        SceneSurface::Window(page) => page,
        SceneSurface::Menu => Page::Overview,
        SceneSurface::DnsCaps => Page::Dns,
    };
    s.scene_rate_ticks.clear();
    s.stats_config_modal_open = false;
    s.stats_modal_error = None;
    s.stats_calibrate_error = None;
    s.stats_calibrate_edit.clear();
    s.port_error = None;
    s.invalidate_subscription_preview();
    s.subscriptions = Default::default();
    s.proxy = state::ProxyState::demo(&s.app);
    s.connections = Default::default();
    s.logs = Default::default();
    s.rules = Default::default();
    s.dns = Default::default();
    s.traffic_window = TrafficWindow::Wave;
    s.toast_details_open = false;
    s.port_edit
        .replace_text(s.app.active_mixed_port().to_string());
    s.bump_overview_rev();
}

fn selector(name: &str, current: &str, other: &str) -> ProxyNode {
    ProxyNode {
        name: name.into(),
        proxy_type: "Selector".into(),
        all: Some(vec![current.into(), other.into()]),
        now: Some(current.into()),
        ..Default::default()
    }
}

fn chain(s: &mut UiState) {
    let nodes = &mut s.app.proxies.proxies;
    let relay = selector("亚洲中转", "香港 01", "东京 03");
    nodes.insert(relay.name.clone(), relay);
    if let Some(exit) = nodes.get_mut("洛杉矶 01") {
        exit.proxy_type = "Socks5".into();
    }
    s.app
        .proxy_dialers
        .insert("洛杉矶 01".into(), "亚洲中转".into());
}

fn info(s: &mut UiState, title: &str, detail: Option<&str>) {
    let summary = detail.map(String::from);
    s.app.toast = Some(ToastNotice::new(ToastLevel::Info, title, summary, None));
}

fn toast_detail(s: &mut UiState, material: WindowMaterial) {
    s.app.settings.window_material = material;
    s.app.toast = Some(ToastNotice::new(
        ToastLevel::Error,
        "下载订阅失败",
        Some("无法连接到订阅服务器，目标地址拒绝连接，请检查链接或服务状态。".into()),
        Some(
            "target: https://sub.nebula.example\nkind: ConnectionRefused\nerror: tcp connect error: Connection refused (os error 61)"
                .into(),
        ),
    ));
}

fn exit_stability(s: &mut UiState, failures: bool) {
    use meowoo_model::{LogEntry, StatisticsSnapshot};

    let node = s.app.resolved_exit().name;
    for download in [100, 300] {
        let mut stats = StatisticsSnapshot::default();
        stats.proxies.entry(node.clone()).or_default().download = download;
        s.exit_stability
            .observe(&s.app, &BackendEvent::Statistics(stats), 10);
    }
    if failures {
        let entries = (1..=3)
            .map(|id| LogEntry {
                id,
                level: LogLevel::Warning,
                message: format!(
                    "Tun example.org:443 dial error using Proxies → {node}: timed out"
                ),
                ..Default::default()
            })
            .collect();
        s.exit_stability
            .observe(&s.app, &BackendEvent::LogsBatch(entries), 15);
    }
}

fn five_minutes(s: &mut UiState, with_live_rate_jumps: bool) {
    s.traffic_window = TrafficWindow::Minutes5;
    if with_live_rate_jumps {
        // Finite deterministic schedule spanning B/s, KB/s, and MB/s (1- to 5-char numbers)
        // followed by quiet settle time so `--trace` motion-lint verifies zero idle redraws.
        s.scene_rate_ticks = [
            (0.15, 42, 18),
            (0.35, 966_656, 65_536),
            (0.55, 13_002_342, 840_704),
            (0.75, 8, 512),
            (0.95, 134_637_158, 10_328_474),
            (1.15, 655_360, 49_152),
            (1.35, 3_586_130, 319_488),
        ]
        .into_iter()
        .map(|(at_secs, down_bps, up_bps)| SceneRateTick {
            at_secs,
            down_bps,
            up_bps,
        })
        .collect();
    }
}

enum UsageScene {
    Provider,
    Estimate,
    Unset,
    Modal,
}

fn usage(s: &mut UiState, scene: UsageScene) {
    let id = match scene {
        UsageScene::Provider => "nebula",
        _ => "backup-local",
    };
    s.app.stats.selected_subscription_id = Some(id.into());
    if s.app.page == Page::Stats {
        s.app.stats.tab = StatsTab::Usage;
    } else {
        s.app.settings.active_subscription_id = Some(id.into());
    }
    match scene {
        UsageScene::Unset => {
            s.app.settings.remove_usage_estimate(id);
        }
        UsageScene::Modal => s.open_stats_usage_modal(),
        _ => {}
    }
}

const GIB: u64 = 1_073_741_824;
const MIB: u64 = 1_048_576;

fn record_download(ledger: &mut meowoo_model::TrafficLedger, when: u64, proxy_down: u64) {
    let bytes = meowoo_model::TrafficSplitBytes {
        proxy_down,
        ..Default::default()
    };
    ledger.record_delta(when, bytes, Some("nebula"));
}

fn usage_snapshot(s: &mut UiState, quota: u64, anchor: Option<(u64, u64)>) {
    s.app.stats.selected_subscription_id = Some("nebula".into());
    s.app.settings.active_subscription_id = Some("nebula".into());
    s.app.stats.tab = StatsTab::Usage;
    s.app.stats.usage_telemetry_by_sub.clear();
    let settings = &mut s.app.settings;
    let provider = settings
        .subscriptions
        .iter_mut()
        .find(|sub| sub.id == "nebula");
    if let Some(sub) = provider {
        sub.total_bytes = Some(quota);
        (sub.used_bytes, sub.userinfo_synced_at_unix) = anchor.unzip();
        if anchor.is_none() {
            sub.expire_date = None;
        }
        let code = if anchor.is_some() { 404 } else { 403 };
        sub.usage_sync_error = Some(format!("订阅链接返回 HTTP {code}"));
    }
    let cfg = settings.usage_estimate_mut(Some("nebula"));
    cfg.reset_day = 1;
    cfg.quota_bytes = Some(quota);
    if anchor.is_none() {
        cfg.calibration = None;
    }
}

fn degraded(s: &mut UiState) {
    use meowoo_model::TrafficLedger;
    let synced_at = 1_796_304_000u64; // 2026-12-03T12:00:00Z
    let now_unix = 1_796_390_400u64; // 2026-12-04T12:00:00Z
    let baseline = 88 * GIB;
    let delta = 2_560 * MIB; // +2.5 GiB local weighted proxy delta since anchor
    usage_snapshot(s, 200 * GIB, Some((baseline, synced_at)));
    let mut ledger = TrafficLedger::default();
    record_download(&mut ledger, synced_at - 3600, 12 * GIB - delta);
    ledger.anchor_provider_subscription("nebula", baseline, 1, synced_at);
    record_download(&mut ledger, now_unix, delta);
    s.app.traffic_accounting = ledger.summarize_with_settings(now_unix, &s.app.settings);
}

fn calibrated(s: &mut UiState) {
    use meowoo_model::{ConnectionEntry, ConnectionsSnapshot, TrafficLedger};
    const KIB: u64 = 1024;
    let now_unix = 1_797_508_800u64;
    let calibrated_at = now_unix - 120;
    let quota = 150 * GIB;
    let baseline = (78.8 * GIB as f64).round() as u64;
    let post_delta = 988 * KIB;
    let local_cycle_bytes = (6.98 * GIB as f64).round() as u64;

    usage_snapshot(s, quota, None);
    let mut ledger = TrafficLedger::default();
    for (when, bytes) in [
        (now_unix - 2 * 86_400, 2 * GIB),
        (now_unix - 86_400, 3 * GIB),
        (calibrated_at - 60, local_cycle_bytes - 5 * GIB - post_delta),
    ] {
        record_download(&mut ledger, when, bytes);
    }
    ledger.calibrate_subscription("nebula", baseline, calibrated_at);
    record_download(&mut ledger, now_unix, post_delta);
    s.app.traffic_accounting = ledger.summarize_with_settings(now_unix, &s.app.settings);

    let nodes = &mut s.app.proxies.proxies;
    if let Some(mut tokyo) = nodes.get("东京 03").cloned() {
        tokyo.name = "东京 03 · 1.5x".into();
        nodes.insert(tokyo.name.clone(), tokyo);
    }
    let connection = |id: &str, node: &str, upload, download| ConnectionEntry {
        id: id.into(),
        upload,
        download,
        chains: vec![node.into(), "节点选择".into()],
        ..ConnectionEntry::default()
    };
    s.app.connections = ConnectionsSnapshot {
        upload_total: 22 * MIB,
        download_total: 160 * MIB,
        connections: vec![
            connection("active-1", "东京 03 · 1.5x", 12 * MIB, 110 * MIB),
            connection("active-2", "洛杉矶 01", 10 * MIB, 50 * MIB),
        ],
        ..Default::default()
    };
}

fn conflict(s: &mut UiState, prompt: Option<SystemProxyConflictKind>) {
    if let Ok(port) = Port::try_new(17890) {
        s.app.active_port = Some(port);
        s.port_edit
            .replace_text(s.app.active_mixed_port().to_string());
    }
    let endpoint = if prompt == Some(SystemProxyConflictKind::PacAutoConfig) {
        PAC_AUTO_CONFIG_ENDPOINT
    } else {
        "127.0.0.1:7890"
    };
    s.app.system_proxy = SystemProxyState::OtherApp {
        endpoint: endpoint.into(),
    };
    s.app.sysproxy_takeover = prompt.map(|kind| SystemProxyTakeoverPrompt {
        endpoint: endpoint.into(),
        our_port: 17890,
        kind,
    });
}

fn clear_connections(s: &mut UiState) {
    s.app.connections.connections.clear();
}

fn builtin_only_proxies() -> ProxiesSnapshot {
    let mut snapshot = ProxiesSnapshot::default();
    let mut add = |mut node: ProxyNode| {
        node.alive = true;
        snapshot.proxies.insert(node.name.clone(), node);
    };
    for (name, kind) in [("DIRECT", "Direct"), ("REJECT", "Reject")] {
        add(ProxyNode {
            name: name.into(),
            proxy_type: kind.into(),
            ..Default::default()
        });
    }
    add(selector("GLOBAL", "DIRECT", "REJECT"));
    snapshot
}

fn import_preview(s: &mut UiState, busy: bool) {
    empty_proxies(s);
    let form = &mut s.subscriptions;
    if busy {
        form.source_edit
            .replace_text("https://sub.nebula.cloud/api/v1/client?token=demo");
        form.importing = true;
    } else {
        form.source_edit.replace_text("sub.nebula.cloud/abc");
        form.import_error = Some("订阅链接需要以 http:// 或 https:// 开头".into());
    }
}

fn empty_proxies(s: &mut UiState) {
    s.app.proxies = builtin_only_proxies();
    s.proxy.selected_group = None;
    s.app.settings.subscriptions.clear();
    s.app.settings.active_subscription_id = None;
}

fn system_hosts_rules(s: &mut UiState) {
    let rules = &mut s.app.rules.rules;
    let hosts = ["api.dev.local", "db.dev.local"].map(|payload| meowoo_model::RuleEntry {
        rule_type: "Domain".into(),
        payload: payload.into(),
        proxy: "DIRECT".into(),
        ..Default::default()
    });
    rules.splice(..0, hosts);
    for (index, rule) in rules.iter_mut().enumerate() {
        rule.index = index;
    }
    s.app.system_hosts_rule_count = 2;
}

#[cfg(test)]
fn apply_scene(ui: &mut UiState, name: &str) {
    let Some((_, load)) = SCENES.iter().find(|(key, _)| *key == name) else {
        panic!("missing scene {name}")
    };
    load(ui);
}

/// Launches the thin single-window Rune desktop process (`meowoo-window`) with explicit Rune CLI
/// arguments (e.g. after stripping `--socket` / `--page`).
///
/// This entrypoint:
/// - Never installs a macOS `NSStatusItem` (owned by the resident `meowoo` daemon via `meowoo-tray`);
/// - Never keeps a hidden window alive (no `.keep_running()`), so closing the window cleanly ends
///   the event loop and lets `meowoo-window` exit `0` to release 100% of GPU/Rune memory without
///   stopping the background proxy;
/// - Routes `Cmd+Q` / Dock Quit to `UiCommand::Quit` over `ui.sock` so quitting exits the entire
///   Meowoo application cleanly.
pub fn run_window_app_with_args(
    initial_state: AppState,
    mut bridge: Option<UiBridge>,
    control_rx: Option<std::sync::mpsc::Receiver<WindowControl>>,
    rune_args: Vec<String>,
) {
    let mut on_ready = bridge.as_mut().and_then(|b| b.on_ready.take());

    rune::run_windows_with_args(RunOptions::default(), rune_args, move |_| {
        let app = App::new(AppSpec {
            title: "Meowoo",
            size: (1280.0, 820.0),
            min_size: Some((960.0, 640.0)),
            init: || UiState::new(AppState::default(), None),
            view: shell::view,
            scenes: SCENES,
            fonts: &[],
            families: ("Inter", "ui-monospace"),
            setup: Some(on_window_setup),
            poll: Some(on_poll),
            on_key: Some(on_key),
        });
        let handle = app.handle();
        let wake = handle.clone();
        let app = app
            .chrome(Chrome {
                full_size_content: true,
                traffic_lights: Some((16.0, 18.0)),
                drag_regions: true,
            })
            .standard_menus()
            .on_close(on_window_close)
            .on_quit(on_window_quit)
            .on_ready(move |_| {
                if let Some(cb) = on_ready.take() {
                    cb();
                }
                wake.wake();
            })
            .init(move || UiState::new(initial_state, bridge).with_window_host(handle, control_rx));
        [WindowSpec::from_app("main", app).options(WindowOptions {
            transparent: true,
            ..Default::default()
        })]
    });
}

fn on_window_setup(s: &mut UiState, waker: Waker) {
    let Some(bridge) = &mut s.bridge else { return };
    if let Some(cb) = bridge.on_waker_ready.take() {
        cb(Box::new(move || waker()));
    }
    s.report_main_visible();
}

fn on_poll(s: &mut UiState, clock: f64, tx: &mut Tx) -> bool {
    s.flush_pending_visibility();
    let (control_changed, control_quit) = s.drain_window_control();
    let backend_changed = !control_quit && s.drain_backend_events();
    if control_quit || s.backend_disconnected {
        tx.quit();
        return true;
    }
    if std::mem::take(&mut s.pending_quit_for_update) {
        s.exiting_window_only = true;
        tx.quit();
        return true;
    }
    let mut changed = backend_changed || control_changed;
    if std::mem::take(&mut s.app.focus_app_update) && s.app.page == Page::Settings {
        tx.scroll_center_in_instant("content-scroll", pages::settings::APP_UPDATE_ROW_KEY);
        changed = true;
    }
    if std::mem::take(&mut s.proxy.focus_group) && s.app.page == Page::Proxies {
        tx.scroll_to_instant("content-scroll", 0.0, 0.0);
        changed = true;
    }
    changed |= s.apply_scene_rate_ticks(clock, tx);
    changed |= s.sync_live_uptime();
    changed |= s.maybe_auto_dismiss_toast();
    if s.should_animate_traffic_wave() {
        changed |= s.advance_traffic_wave(clock);
        tx.wake_after(WAVE_POLL_INTERVAL);
    } else if s.should_schedule_poll_timer() {
        s.traffic_wave_last_clock = None;
        tx.wake_after(POLL_INTERVAL);
    }
    changed
}

fn on_window_close(s: &mut UiState, _tx: &mut Tx) {
    s.stats_config_modal_open = false;
    if !rune::quitting() {
        s.exiting_window_only = true;
    }
}

fn on_window_quit(s: &mut UiState, _tx: &mut Tx) {
    if !s.exiting_window_only {
        s.dispatch_app_quit_once();
        if let Some(cb) = s.bridge.as_ref().and_then(|b| b.on_quit.as_ref()) {
            cb();
        }
    }
}

fn on_drop_files(st: &mut UiState, files: &[std::path::PathBuf], tx: &mut Tx) {
    if st.saving_subscription()
        || st.subscriptions.delete_id.is_some()
        || st.stats_config_modal_open
        || st.app.sysproxy_takeover.is_some()
        || st.subscriptions.edit_saving
    {
        return;
    }
    let [file] = files else {
        st.show_toast(ToastLevel::Warning, "请每次拖入一份订阅配置。", None);
        return;
    };
    if st.app.page != Page::Proxies || crate::state::has_leaf_nodes(&st.app) {
        if st.subscriptions.editing_id.is_some() {
            st.show_toast(ToastLevel::Info, "请先保存或取消正在编辑的订阅。", None);
            return;
        }
        st.go(Page::Settings);
        st.subscriptions.add_open = true;
        st.subscriptions.more_id = None;
        tx.scroll_center_in_instant("content-scroll", "sub-add-form");
    }
    pages::subscription_import::import_file(st, file);
}

fn quit_app(s: &mut UiState, tx: &mut Tx) {
    s.dispatch_app_quit_once();
    tx.quit();
}

fn on_key(s: &mut UiState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if s.app.settings.privacy_mode {
        return false;
    }
    match ev.key {
        Key::Command(digit @ '1'..='8') => s.go(Page::ALL[digit as usize - '1' as usize]),
        Key::Command('o') => s.go(Page::Overview),
        Key::Command(',') => s.go(Page::Settings),
        Key::Command('q') => quit_app(s, tx),
        Key::Command('f') => {
            use widgets::SearchField;
            let field = match s.app.page {
                Page::Proxies if s.chain_editor.is_some() => SearchField::CHAINS,
                Page::Proxies if crate::state::has_leaf_nodes(&s.app) => SearchField::PROXIES,
                Page::Connections => SearchField::CONNECTIONS,
                Page::Rules => SearchField::RULES,
                Page::Dns => SearchField::DNS,
                Page::Logs => SearchField::LOGS,
                Page::Overview | Page::Proxies | Page::Stats | Page::Settings => return false,
            };
            tx.focus(field.key, true);
        }
        Key::Escape => return dismiss_topmost(s),
        _ => return false,
    }
    true
}

fn dismiss_topmost(s: &mut UiState) -> bool {
    if s.subscriptions.delete_id.take().is_some()
        || s.subscriptions.more_id.take().is_some()
        || s.chain_editor.take().is_some()
    {
        return true;
    }
    if s.stats_config_modal_open {
        s.close_stats_usage_modal();
    } else if s.app.sysproxy_takeover.is_some() {
        s.dismiss_sysproxy_takeover();
    } else if s.connections.confirm.take().is_some() {
        return true;
    } else if s.app.page == Page::Settings && s.subscriptions.editing_id.is_some() {
        s.subscriptions.close_edit();
    } else if (s.app.page == Page::Settings && s.subscriptions.add_open)
        || (s.app.page == Page::Proxies
            && !crate::state::has_leaf_nodes(&s.app)
            && !s.subscriptions.source_edit.text.is_empty())
    {
        s.cancel_subscription_import();
    } else {
        return (matches!(s.app.page, Page::Settings | Page::Proxies)
            && s.subscriptions.imported_id.take().is_some())
            || s.connections.selected_id.take().is_some();
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use meowoo_model::UiCommand;
    use rune::{Env, Runtime};

    #[test]
    fn prepared_search_matches_ascii_folding_across_blocks_and_repeated_prefixes() {
        let prefix = "a".repeat(127);
        let queries = [
            "",
            "A",
            "é",
            "ÉcOlE",
            "💠A",
            "a東B",
            "中",
            "123",
            "Z[a",
            "z{a",
            &prefix,
            &format!("{prefix}B"),
            &format!("{prefix}X{prefix}"),
            &("ab".repeat(32) + "x" + &"AB".repeat(31)),
            &("AB".repeat(32)),
            &("a".repeat(15) + "B"),
            &("港".repeat(20) + "tCp"),
        ];
        for query in queries {
            let found = search_for(query);
            for offset in 0..=34 {
                let padding = "a".repeat(offset);
                for value in [
                    padding.clone(),
                    format!("{padding}École-💠a東bZ[A123"),
                    format!("{padding}{prefix}x{prefix}b"),
                    format!("中{padding}{prefix}a"),
                    format!("{padding}{}X{}", "Ab".repeat(32), "ab".repeat(32)),
                    format!("{padding}{}TCp", "港".repeat(20)),
                    format!("{}{}", "a".repeat(126) + "-", "A".repeat(127)),
                ] {
                    assert_eq!(
                        found(&value),
                        value
                            .to_ascii_lowercase()
                            .contains(&query.to_ascii_lowercase()),
                        "{query:?} in {value:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn short_search_folds_only_letters_in_each_byte_of_the_pair() {
        for needle in 0u8..=127 {
            for b in 0u8..=127 {
                let same = needle.eq_ignore_ascii_case(&b);
                let [q, candidate] = [needle, b].map(char::from);
                assert_eq!(search_for(&format!("A{q}"))(&format!("a{candidate}")), same);
                assert_eq!(search_for(&format!("{q}Z"))(&format!("{candidate}z")), same);
                assert_eq!(
                    search_for(&format!("港{q}A"))(&format!("-港{candidate}a")),
                    same
                );
            }
        }
        for length in 0..=20 {
            let label = format!("{}É窗-Hk", ".".repeat(length));
            for query in ["hK", "Hk-", "é", "É", "窗-hK", "É窗-", "窗-", "窗-Kh"] {
                assert_eq!(
                    search_for(query)(&label),
                    label
                        .to_ascii_lowercase()
                        .contains(&query.to_ascii_lowercase()),
                    "{label} / {query}"
                );
            }
        }
    }

    #[test]
    fn search_tail_includes_the_last_candidate_after_a_failed_prefix() {
        for n in 1..=128 {
            for needle in [
                "a".repeat(n),
                "Ab".repeat(n),
                "港x".repeat(n),
                format!("{}Z", "B".repeat(n)),
            ] {
                let hit = search_for(&needle);
                let folded = needle.to_ascii_lowercase();
                for text in [
                    needle.to_ascii_uppercase(),
                    format!("-{}", needle.to_ascii_lowercase()),
                    format!("{}-", needle.chars().skip(1).collect::<String>()),
                    format!("{}z", "B".repeat(n.saturating_sub(1))),
                ] {
                    assert_eq!(
                        hit(&text),
                        text.to_ascii_lowercase().contains(&folded),
                        "{text}/{needle}"
                    );
                }
            }
        }
    }

    #[test]
    fn table_search_folds_only_ascii_and_handles_utf8_boundaries() {
        for haystack in [
            "",
            "aaAbA",
            "香港节点-Chat.Example",
            "École É",
            "127.0.0.1:8080",
        ] {
            for needle in [
                "",
                "A",
                "AAB",
                "香港",
                "点-cH",
                ".EXAMPLE",
                "é",
                "Éco",
                "0.1:",
                "超长查询没有命中",
            ] {
                assert_eq!(
                    search_for(needle)(haystack),
                    haystack
                        .to_ascii_lowercase()
                        .contains(&needle.to_ascii_lowercase()),
                    "{haystack} / {needle}"
                );
            }
        }
    }

    #[test]
    fn headless_runtime_renders_all_pages_and_switches_navigation() {
        let state = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
        let mut rt = Runtime::new(state, shell::view, (1280.0, 820.0), Env::new(true, 2.0));
        rt.frame(0.0);

        for page in Page::ALL {
            let key = format!("nav-{page:?}");
            let (x, y) = rt.find(&key).expect("nav button present");
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(0.05);
            assert_eq!(rt.state.app.page, page);
        }

        let (tx, ty) = rt.find("tb-theme").expect("theme button present");
        rt.pointer_down(tx, ty);
        rt.pointer_up(tx, ty);
        rt.frame(0.05);
        assert_eq!(rt.state.app.settings.theme, ThemePreference::Light);
    }

    #[test]
    fn proxies_empty_state_validates_submits_pastes_and_imports_file() {
        use std::path::PathBuf;
        use std::sync::mpsc;

        use meowoo_model::BackendEvent;
        use rune::{FileDialogKind, clipboard};

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(16);
        let bridge = UiBridge {
            command_tx: cmd_tx,
            event_rx: ev_rx,
            on_waker_ready: None,
            on_ready: None,
            on_quit: None,
        };
        let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
        app.page = Page::Proxies;
        app.proxies = builtin_only_proxies();

        let mut rt = Runtime::new(
            UiState::new(app, Some(bridge)),
            shell::view,
            (1280.0, 820.0),
            Env::new(true, 2.0),
        );
        let clip = clipboard::memory();
        rt.use_clipboard(&clip);
        rt.frame(0.0);

        assert!(rt.find("px-empty").is_some(), "empty state should render");
        assert!(rt.find("px-search").is_none(), "normal proxies UI hidden");

        let (ax, ay) = rt.find("pe-add-btn").expect("add button present");
        rt.pointer_down(ax, ay);
        rt.pointer_up(ax, ay);
        rt.frame(0.05);
        assert_eq!(
            rt.state.subscriptions.import_error.as_deref(),
            Some("请粘贴订阅链接、节点分享链接、YAML 内容或输入文件路径")
        );
        assert!(cmd_rx.try_recv().is_err());

        rt.update(|s, _| {
            s.subscriptions
                .source_edit
                .replace_text("sub.nebula.cloud/abc");
        });
        rt.frame(0.10);
        let (ax, ay) = rt.find("pe-add-btn").expect("add button present");
        rt.pointer_down(ax, ay);
        rt.pointer_up(ax, ay);
        rt.frame(0.15);
        assert_eq!(
            rt.state.subscriptions.import_error.as_deref(),
            Some("订阅链接需要以 http:// 或 https:// 开头")
        );

        clip.set_text("https://sub.nebula.cloud/api/v1/client?token=demo");
        let (px, py) = rt.find("pe-paste").expect("paste button present");
        rt.pointer_down(px, py);
        rt.pointer_up(px, py);
        rt.frame(0.20);
        rt.frame(0.25);
        assert_eq!(
            rt.state.subscriptions.source_edit.text,
            "https://sub.nebula.cloud/api/v1/client?token=demo"
        );
        assert!(rt.state.subscriptions.import_error.is_none());

        let (ax, ay) = rt.find("pe-add-btn").expect("add button present");
        rt.pointer_down(ax, ay);
        rt.pointer_up(ax, ay);
        rt.frame(0.30);
        assert!(rt.state.subscriptions.importing);
        let UiCommand::PreviewSubscription { request_id, source } =
            cmd_rx.try_recv().expect("preview")
        else {
            panic!("expected preview");
        };
        assert_eq!(source, "https://sub.nebula.cloud/api/v1/client?token=demo");
        assert!(rt.state.subscriptions.source_edit.is_secure());
        assert!(!rt.state.subscriptions.source_edit.is_revealed());

        ev_tx
            .send(BackendEvent::SubscriptionPreview {
                request_id,
                result: Err("拉取订阅失败".into()),
            })
            .expect("send failure");
        rt.update(|s, _| {
            s.drain_backend_events();
        });
        rt.frame(0.35);
        assert!(!rt.state.subscriptions.importing);
        assert_eq!(
            rt.state.subscriptions.import_error.as_deref(),
            Some("拉取订阅失败")
        );

        let (ix, iy) = rt.find("pe-import-file").expect("import file button");
        rt.pointer_down(ix, iy);
        rt.pointer_up(ix, iy);
        rt.frame(0.40);
        let (kind, _) = rt.file_dialog().expect("file dialog opened");
        assert_eq!(kind, FileDialogKind::Open);
        rt.resolve_file_dialog(Some(PathBuf::from("/tmp/office.yaml")))
            .expect("resolve dialog");
        rt.frame(0.45);
        assert!(rt.state.subscriptions.importing);
        let UiCommand::PreviewSubscription { request_id, source } =
            cmd_rx.try_recv().expect("preview")
        else {
            panic!("expected local file preview");
        };
        assert_eq!(source, "/tmp/office.yaml");
        ev_tx
            .send(BackendEvent::SubscriptionPreview {
                request_id,
                result: Ok(meowoo_model::SubscriptionPreview {
                    kind: meowoo_model::SubscriptionSourceInputKind::LocalPath,
                    source_label: "office.yaml".into(),
                    suggested_name: "office".into(),
                    node_count: 2,
                }),
            })
            .unwrap();
        rt.update(|s, _| {
            s.drain_backend_events();
        });
        rt.frame(0.46);
        assert!(rt.find("sub-preview").is_some());
        assert!(cmd_rx.try_recv().is_err());
        let (x, y) = rt.find("sub-import-activate").expect("confirm");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.48);
        assert_eq!(
            cmd_rx.try_recv().unwrap(),
            UiCommand::ConfirmSubscription {
                request_id,
                activate: true,
                name: String::new(),
            }
        );
        assert_eq!(rt.state.subscriptions.source_edit.text, "/tmp/office.yaml");

        let populated = AppState::demo_fixture(ThemePreference::Dark, false).proxies;
        ev_tx.send(BackendEvent::Proxies(populated)).unwrap();
        ev_tx
            .send(BackendEvent::SubscriptionImportResult {
                request_id,
                result: Ok("nebula".into()),
            })
            .unwrap();
        rt.update(|s, _| {
            s.drain_backend_events();
        });
        rt.frame(0.50);
        assert!(!rt.state.subscriptions.importing);
        assert!(rt.state.subscriptions.source_edit.text.is_empty());
        assert!(rt.find("px-empty").is_none());
        assert!(rt.find("px-search").is_some());
        assert!(rt.find("sub-pick-node").is_some());
        assert!(rt.find("sub-success").is_some());
    }

    #[test]
    fn proxies_nomatch_state_clears_region_and_search_filters() {
        let mut state = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
        apply_scene(&mut state, "proxies-nomatch");

        let mut rt = Runtime::new(state, shell::view, (1280.0, 820.0), Env::new(true, 2.0));
        rt.frame(0.0);

        assert!(rt.find("px-nodes-empty").is_some(), "no-match box rendered");
        let (cx, cy) = rt.find("px-clear-filter").expect("clear filter button");
        rt.pointer_down(cx, cy);
        rt.pointer_up(cx, cy);
        rt.frame(0.05);

        assert_eq!(rt.state.proxy.region, RegionFilter::All);
        assert!(rt.state.proxy.search.text.is_empty());
        assert!(rt.find("px-nodes-empty").is_none(), "nodes restored");
    }

    #[test]
    fn update_focus_is_consumed_once_and_page_reporting_retries_the_latest_page() {
        let (command_tx, rx) = std::sync::mpsc::sync_channel(1);
        let (_tx, event_rx) = std::sync::mpsc::sync_channel(8);
        let mut app = AppState::default();
        app.page = Page::Settings;
        app.focus_app_update = true;
        let mut ui = UiState::new(
            app,
            Some(UiBridge {
                command_tx,
                event_rx,
                on_waker_ready: None,
                on_ready: None,
                on_quit: None,
            }),
        );
        let (_control_tx, control_rx) = std::sync::mpsc::channel();
        ui.window_control_rx = Some(control_rx);
        assert!(on_poll(&mut ui, 0.1, &mut Tx::default()));
        assert!(!ui.app.focus_app_update);
        ui.go(Page::Rules);
        ui.go(Page::Dns);
        ui.go(Page::Logs);
        assert_eq!(rx.try_recv().unwrap(), UiCommand::WindowPage(Page::Rules));
        let _ = on_poll(&mut ui, 0.2, &mut Tx::default());
        assert_eq!(rx.try_recv().unwrap(), UiCommand::WindowPage(Page::Logs));
        let _ = on_poll(&mut ui, 0.3, &mut Tx::default());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn visibility_report_retries_in_on_poll_after_full_channel() {
        use meowoo_model::BackendEvent;
        use std::sync::mpsc;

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

        cmd_tx
            .try_send(UiCommand::ReloadConfig)
            .expect("fill command channel");
        ui.report_main_visible();
        assert!(ui.has_pending_visibility_report());
        assert!(ui.should_schedule_poll_timer());

        let mut tx = Tx::default();
        let _ = on_poll(&mut ui, 0.25, &mut tx);
        assert!(ui.has_pending_visibility_report());

        assert_eq!(
            cmd_rx.try_recv().expect("drain queued command"),
            UiCommand::ReloadConfig
        );

        let mut tx = Tx::default();
        let _ = on_poll(&mut ui, 0.50, &mut tx);
        assert_eq!(
            cmd_rx.try_recv().ok(),
            Some(UiCommand::SetUiVisibility {
                main_visible: true,
                popover_visible: false,
            })
        );
        assert!(!ui.has_pending_visibility_report());

        // Subsequent poll must not duplicate `SetUiVisibility`.
        let mut tx = Tx::default();
        let _ = on_poll(&mut ui, 0.75, &mut tx);
        assert!(cmd_rx.try_recv().is_err());
    }

    #[test]
    fn window_mode_close_does_not_quit_daemon_while_cmd_q_sends_quit_once() {
        use meowoo_model::BackendEvent;
        use std::sync::mpsc;

        // 1. Closing the window (red X / Cmd+W) marks `exiting_window_only` and NEVER sends `UiCommand::Quit`.
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(8);
        let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(8);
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

        let mut tx = Tx::default();
        on_window_close(&mut ui, &mut tx);
        assert!(ui.exiting_window_only);
        on_window_quit(&mut ui, &mut tx);
        assert!(
            cmd_rx.try_recv().is_err(),
            "closing meowoo-window must not emit UiCommand::Quit"
        );

        // 2. Cmd+Q in `meowoo-window` (Option 2B) emits exactly one `UiCommand::Quit` even when `on_window_quit` follows.
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(8);
        let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(8);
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

        let mut tx = Tx::default();
        let ev = KeyEvent {
            key: Key::Command('q'),
            mods: rune::Mods::default(),
        };
        assert!(on_key(&mut ui, &ev, &mut tx));
        assert_eq!(cmd_rx.try_recv().ok(), Some(UiCommand::Quit));
        on_window_quit(&mut ui, &mut tx);
        assert!(
            cmd_rx.try_recv().is_err(),
            "subsequent on_window_quit must not duplicate UiCommand::Quit"
        );

        // 3. Daemon `WindowControl::ShutdownWindow` sets `exiting_window_only` and emits no `UiCommand::Quit`,
        // while `FocusMain { page }` switches page cleanly.
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(8);
        let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(8);
        let (ctrl_tx, ctrl_rx) = mpsc::sync_channel::<WindowControl>(8);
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
        ui.window_control_rx = Some(ctrl_rx);

        ctrl_tx
            .send(WindowControl::FocusMain {
                page: Some(Page::Settings),
            })
            .expect("send focus");
        let mut tx = Tx::default();
        assert!(on_poll(&mut ui, 0.1, &mut tx));
        assert_eq!(ui.app.page, Page::Settings);
        assert_eq!(
            cmd_rx.try_recv().unwrap(),
            UiCommand::WindowPage(Page::Settings)
        );

        ctrl_tx
            .send(WindowControl::ShutdownWindow)
            .expect("send shutdown");
        let mut tx = Tx::default();
        assert!(on_poll(&mut ui, 0.2, &mut tx));
        assert!(ui.exiting_window_only);
        on_window_quit(&mut ui, &mut tx);
        assert!(cmd_rx.try_recv().is_err());

        // 4. Backend `RequestAppQuitForUpdate` sets `exiting_window_only` and exits window without `UiCommand::Quit`.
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
        ev_tx
            .send(BackendEvent::RequestAppQuitForUpdate)
            .expect("send update quit");
        let mut tx = Tx::default();
        assert!(on_poll(&mut ui, 0.3, &mut tx));
        assert!(ui.exiting_window_only);
        on_window_quit(&mut ui, &mut tx);
        assert!(cmd_rx.try_recv().is_err());
    }

    fn scene(name: &str) -> UiState {
        let mut ui = UiState::new(AppState::default(), None);
        apply_scene(&mut ui, name);
        ui
    }

    #[test]
    fn scene_pairs_keep_the_same_page_and_surface_with_opposite_themes() {
        let mut pairs = 0;
        for pair in SCENES.windows(2) {
            let [(name, _), (next, _)] = pair else {
                unreachable!()
            };
            if next.strip_suffix("-light") != Some(*name) {
                continue;
            }
            let dark = scene(name);
            let light = scene(next);
            assert_eq!(dark.app.settings.theme, ThemePreference::Dark, "{name}");
            assert_eq!(light.app.settings.theme, ThemePreference::Light, "{next}");
            assert_eq!(dark.app.page, light.app.page, "{name}");
            assert_eq!(dark.menubar_only, light.menubar_only, "{name}");
            pairs += 1;
        }
        assert!(pairs >= 35);
        assert!(SCENES.len() >= 111);
    }

    #[test]
    fn scene_keys_are_unique_and_tun_surfaces_agree() {
        let mut keys = std::collections::HashSet::new();
        for (name, _) in SCENES {
            assert!(keys.insert(name), "{name}");
        }
        for (suffix, helper, under) in [
            ("running", HelperServiceState::Installed, true),
            ("running-light", HelperServiceState::Installed, true),
            ("installing", HelperServiceState::Installing, false),
            ("blocked", HelperServiceState::Installed, true),
            (
                "mismatch",
                HelperServiceState::VersionMismatch {
                    installed: 1,
                    expected: 2,
                },
                false,
            ),
        ] {
            let settings = scene(&format!("settings-tun-{suffix}"));
            let menu = scene(&format!("menubar-tun-{suffix}"));
            assert!(!settings.menubar_only && menu.menubar_only);
            assert_eq!(settings.app.page, Page::Settings);
            assert_eq!(menu.app.page, Page::Overview);
            assert_eq!(settings.app.tun_status, menu.app.tun_status);
            for ui in [settings, menu] {
                assert_eq!(ui.app.helper_service, helper);
                assert_eq!(ui.app.system_proxy, SystemProxyState::Off);
                assert_eq!(
                    ui.app.settings.theme == ThemePreference::Light,
                    suffix.ends_with("-light")
                );
                assert!(
                    matches!(ui.app.core_status,CoreStatus::Running{under_helper,..} if under_helper==under)
                );
            }
        }
    }

    #[test]
    fn update_scenes_keep_surface_specific_actions_and_unknown_size() {
        for (prefix, reason) in [
            ("settings", ManualUpdateReason::AppTranslocation),
            ("menubar", ManualUpdateReason::ReadOnlyDirectory),
        ] {
            assert!(
                matches!(scene(&format!("{prefix}-update-manual")).app.app_update,
                AppUpdateStatus::ManualDownloadRequired{reason:actual,..} if actual==reason)
            );
            assert!(
                matches!(scene(&format!("{prefix}-update-ready")).app.app_update,
                AppUpdateStatus::ReadyToRestart{notes,..} if notes.is_some()==(prefix=="settings"))
            );
        }
        for (suffix, progress) in [
            ("downloading", Some((8_400_000, 24_500_000))),
            ("unknown-size", Some((8_400_000, 0))),
            ("verifying", None),
        ] {
            assert_eq!(
                scene(&format!("settings-core-upgrade-{suffix}"))
                    .app
                    .core_upgrade_progress,
                progress
            );
        }
    }

    #[test]
    fn toolbar_and_flyout_switch_the_same_modes_with_their_original_keys() {
        use meowoo_model::OutboundMode::{Direct, Global, Rule};
        for (name, keys, size) in [
            (
                "overview",
                ["tb-global", "tb-direct", "tb-rule"],
                (1280.0, 820.0),
            ),
            (
                "menubar",
                ["mb-mode-global", "mb-mode-direct", "mb-mode-rule"],
                (340.0, 800.0),
            ),
        ] {
            let mut rt = Runtime::new(scene(name), shell::view, size, Env::new(true, 2.0));
            rt.frame(0.0);
            for (i, (key, expected)) in keys.into_iter().zip([Global, Direct, Rule]).enumerate() {
                let Some((x, y)) = rt.find(key) else {
                    panic!("missing {key}")
                };
                rt.pointer_down(x, y);
                rt.pointer_up(x, y);
                rt.frame((i + 1) as f64 * 0.1);
                assert_eq!(rt.state.app.mode, expected, "{key}");
            }
        }
    }
}
