//! Rune UI for Meowoo.
//!
//! This is the ONLY crate in the workspace allowed to depend on `rune`.

mod chart;
mod icons;
mod menubar;
#[cfg(test)]
mod page_regression_tests;
mod pages;
mod shell;
pub mod state;
mod theme;
mod widgets;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use meowoo_model::{
    AppState, AppUpdateFailureStage, AppUpdateStatus, ColorTheme, ConnectionFilter, CoreStatus,
    HelperServiceState, LogLevel, ManualUpdateReason, PAC_AUTO_CONFIG_ENDPOINT, Page, Port,
    ProxiesSnapshot, ProxyNode, RegionCode, RegionFilter, StatsTab, SystemProxyConflictKind,
    SystemProxyState, SystemProxyTakeoverPrompt, ThemePreference, TrafficWindow, TunStatus,
    UiCommand,
};
use meowoo_tray::{DisplayBounds, NativeTrayEvent, PopoverAction, PopoverToggleGate};
use rune::{
    AnyWindowSpec, App, AppHandle, AppSpec, Chrome, Key, KeyEvent, MacWindowOptions, RunOptions,
    Tx, Waker, WindowOptions, WindowSpec,
};

use crate::menubar::{FlyoutTarget, PopoverEvent, PopoverEventHandler, PopoverState};
use crate::state::{DesktopShell, SceneRateTick, WindowHost, hide_and_clear_popover};
use crate::theme::FLYOUT_WIDTH;

pub use state::{UiBridge, UiState, WindowControl};

const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Initial presentation mode for [`run_app`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LaunchMode {
    /// Opens the main desktop window with a Dock icon (standard interactive launch).
    #[default]
    Foreground,
    /// Starts silently in the macOS menu bar with no Dock icon and no main window (`--background`).
    Background,
}

type SceneSpec = (&'static str, fn(&mut UiState));

static SCENES: &[SceneSpec] = &[
    ("overview", |s| {
        load_scene(s, Page::Overview, ThemePreference::Dark, false)
    }),
    ("overview-light", |s| {
        load_scene(s, Page::Overview, ThemePreference::Light, false)
    }),
    ("overview-usage-estimate", |s| {
        load_overview_usage_scene(s, ThemePreference::Dark, "backup-local", false)
    }),
    ("overview-usage-estimate-light", |s| {
        load_overview_usage_scene(s, ThemePreference::Light, "backup-local", false)
    }),
    ("overview-usage-unset", |s| {
        load_overview_usage_scene(s, ThemePreference::Dark, "backup-local", true)
    }),
    ("overview-5m", |s| {
        load_overview_5m_scene(s, ThemePreference::Dark, ColorTheme::Catppuccin, false)
    }),
    ("overview-5m-aurora", |s| {
        load_overview_5m_scene(s, ThemePreference::Dark, ColorTheme::AuroraMist, false)
    }),
    ("overview-5m-live", |s| {
        load_overview_5m_scene(s, ThemePreference::Dark, ColorTheme::Catppuccin, true)
    }),
    ("overview-5m-aurora-live", |s| {
        load_overview_5m_scene(s, ThemePreference::Dark, ColorTheme::AuroraMist, true)
    }),
    ("overview-aurora", |s| {
        load_color_scene(
            s,
            Page::Overview,
            ThemePreference::Dark,
            ColorTheme::AuroraMist,
            false,
        )
    }),
    ("overview-aurora-light", |s| {
        load_color_scene(
            s,
            Page::Overview,
            ThemePreference::Light,
            ColorTheme::AuroraMist,
            false,
        )
    }),
    ("overview-cloud-iris", |s| {
        load_color_scene(
            s,
            Page::Overview,
            ThemePreference::Dark,
            ColorTheme::CloudIris,
            false,
        )
    }),
    ("overview-cloud-iris-light", |s| {
        load_color_scene(
            s,
            Page::Overview,
            ThemePreference::Light,
            ColorTheme::CloudIris,
            false,
        )
    }),
    ("overview-pastel-porcelain", |s| {
        load_color_scene(
            s,
            Page::Overview,
            ThemePreference::Dark,
            ColorTheme::PastelPorcelain,
            false,
        )
    }),
    ("overview-pastel-porcelain-light", |s| {
        load_color_scene(
            s,
            Page::Overview,
            ThemePreference::Light,
            ColorTheme::PastelPorcelain,
            false,
        )
    }),
    ("proxies", |s| {
        load_scene(s, Page::Proxies, ThemePreference::Dark, false)
    }),
    ("proxies-light", |s| {
        load_scene(s, Page::Proxies, ThemePreference::Light, false)
    }),
    ("proxies-empty", |s| {
        load_empty_proxies_scene(s, ThemePreference::Dark)
    }),
    ("proxies-empty-light", |s| {
        load_empty_proxies_scene(s, ThemePreference::Light)
    }),
    ("proxies-empty-error", |s| {
        load_empty_proxies_scene(s, ThemePreference::Light);
        s.empty_sub_url_edit.replace_text("sub.nebula.cloud/abc");
        s.app.empty_sub_error = Some("订阅链接需要以 http:// 或 https:// 开头".into());
    }),
    ("proxies-empty-busy", |s| {
        load_empty_proxies_scene(s, ThemePreference::Dark);
        s.empty_sub_url_edit
            .replace_text("https://sub.nebula.cloud/api/v1/client?token=demo");
        s.app.sub_importing = true;
    }),
    ("proxies-nomatch", |s| {
        load_nomatch_proxies_scene(s, ThemePreference::Dark)
    }),
    ("proxies-nomatch-light", |s| {
        load_nomatch_proxies_scene(s, ThemePreference::Light)
    }),
    ("connections", |s| {
        load_scene(s, Page::Connections, ThemePreference::Dark, false)
    }),
    ("connections-light", |s| {
        load_scene(s, Page::Connections, ThemePreference::Light, false)
    }),
    ("connections-empty", |s| {
        load_scene(s, Page::Connections, ThemePreference::Dark, false);
        s.app.connections.connections.clear();
    }),
    ("connections-nomatch", |s| {
        load_nomatch_connections_scene(s, ThemePreference::Dark)
    }),
    ("connections-nomatch-light", |s| {
        load_nomatch_connections_scene(s, ThemePreference::Light)
    }),
    ("drawer", |s| {
        load_scene(s, Page::Connections, ThemePreference::Dark, false);
        s.app.selected_conn_id = Some("c2".into());
    }),
    ("drawer-light", |s| {
        load_scene(s, Page::Connections, ThemePreference::Light, false);
        s.app.selected_conn_id = Some("c2".into());
    }),
    ("stats", |s| {
        load_scene(s, Page::Stats, ThemePreference::Dark, false)
    }),
    ("stats-light", |s| {
        load_scene(s, Page::Stats, ThemePreference::Light, false)
    }),
    ("stats-empty", |s| {
        load_scene(s, Page::Stats, ThemePreference::Dark, false);
        s.app.stats.split_by_range.clear();
        s.app.traffic_accounting = Default::default();
        s.app.connections.connections.clear();
    }),
    ("stats-usage-provider", |s| {
        load_stats_usage_scene(s, ThemePreference::Dark, "nebula", false, false)
    }),
    ("stats-usage-provider-light", |s| {
        load_stats_usage_scene(s, ThemePreference::Light, "nebula", false, false)
    }),
    ("stats-usage-estimate", |s| {
        load_stats_usage_scene(s, ThemePreference::Dark, "backup-local", false, false)
    }),
    ("stats-usage-estimate-light", |s| {
        load_stats_usage_scene(s, ThemePreference::Light, "backup-local", false, false)
    }),
    ("stats-usage-unset", |s| {
        load_stats_usage_scene(s, ThemePreference::Dark, "backup-local", true, false)
    }),
    ("stats-usage-modal", |s| {
        load_stats_usage_scene(s, ThemePreference::Dark, "backup-local", false, true)
    }),
    ("rules", |s| {
        load_scene(s, Page::Rules, ThemePreference::Dark, false)
    }),
    ("rules-light", |s| {
        load_scene(s, Page::Rules, ThemePreference::Light, false)
    }),
    ("rules-nomatch", |s| {
        load_nomatch_rules_scene(s, ThemePreference::Dark)
    }),
    ("dns", |s| {
        load_scene(s, Page::Dns, ThemePreference::Dark, false)
    }),
    ("dns-light", |s| {
        load_scene(s, Page::Dns, ThemePreference::Light, false)
    }),
    ("dns-caps", |s| {
        load_scene(s, Page::Dns, ThemePreference::Dark, true)
    }),
    ("logs", |s| {
        load_scene(s, Page::Logs, ThemePreference::Dark, false)
    }),
    ("logs-light", |s| {
        load_scene(s, Page::Logs, ThemePreference::Light, false)
    }),
    ("logs-nomatch", |s| {
        load_nomatch_logs_scene(s, ThemePreference::Dark)
    }),
    ("settings", |s| {
        load_scene(s, Page::Settings, ThemePreference::Dark, false)
    }),
    ("settings-light", |s| {
        load_scene(s, Page::Settings, ThemePreference::Light, false)
    }),
    ("settings-dns-override", |s| {
        load_scene(s, Page::Settings, ThemePreference::Dark, false);
        s.app.settings.dns_strategy = meowoo_model::DnsConfigStrategy::Override;
    }),
    ("settings-dns-override-light", |s| {
        load_scene(s, Page::Settings, ThemePreference::Light, false);
        s.app.settings.dns_strategy = meowoo_model::DnsConfigStrategy::Override;
    }),
    ("settings-other-app", |s| {
        load_sysproxy_conflict_scene(
            s,
            Page::Settings,
            ThemePreference::Dark,
            false,
            false,
            false,
        )
    }),
    ("settings-other-app-light", |s| {
        load_sysproxy_conflict_scene(
            s,
            Page::Settings,
            ThemePreference::Light,
            false,
            false,
            false,
        )
    }),
    ("settings-takeover", |s| {
        load_sysproxy_conflict_scene(s, Page::Settings, ThemePreference::Dark, false, true, false)
    }),
    ("settings-takeover-light", |s| {
        load_sysproxy_conflict_scene(
            s,
            Page::Settings,
            ThemePreference::Light,
            false,
            true,
            false,
        )
    }),
    ("settings-takeover-pac", |s| {
        load_sysproxy_conflict_scene(s, Page::Settings, ThemePreference::Dark, false, true, true)
    }),
    ("settings-update-checking", |s| {
        load_app_update_scene(
            s,
            Page::Settings,
            ThemePreference::Dark,
            false,
            AppUpdateStatus::Checking { manual: true },
        )
    }),
    ("settings-update-downloading", |s| {
        load_app_update_scene(
            s,
            Page::Settings,
            ThemePreference::Dark,
            false,
            AppUpdateStatus::Downloading {
                version: "0.3.0".into(),
                received_bytes: 8_400_000,
                total_bytes: 16_000_000,
            },
        )
    }),
    ("settings-update-ready", |s| {
        load_app_update_scene(
            s,
            Page::Settings,
            ThemePreference::Dark,
            false,
            AppUpdateStatus::ReadyToRestart {
                version: "0.3.0".into(),
                release_url: "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0".into(),
                notes: Some("新增 macOS 原生离线验签应用自更新与回滚保护".into()),
            },
        )
    }),
    ("settings-update-ready-light", |s| {
        load_app_update_scene(
            s,
            Page::Settings,
            ThemePreference::Light,
            false,
            AppUpdateStatus::ReadyToRestart {
                version: "0.3.0".into(),
                release_url: "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0".into(),
                notes: Some("新增 macOS 原生离线验签应用自更新与回滚保护".into()),
            },
        )
    }),
    ("settings-update-manual", |s| {
        load_app_update_scene(
            s,
            Page::Settings,
            ThemePreference::Dark,
            false,
            AppUpdateStatus::ManualDownloadRequired {
                version: "0.3.0".into(),
                release_url: "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0".into(),
                reason: ManualUpdateReason::AppTranslocation,
                notes: None,
            },
        )
    }),
    ("settings-update-failed", |s| {
        load_app_update_scene(
            s,
            Page::Settings,
            ThemePreference::Dark,
            false,
            AppUpdateStatus::Failed {
                stage: AppUpdateFailureStage::Verify,
                reason: "Ed25519 离线签名校验失败".into(),
                retryable: true,
            },
        )
    }),
    ("menubar", |s| {
        load_scene(s, Page::Overview, ThemePreference::Dark, false);
        s.menubar_only = true;
    }),
    ("menubar-light", |s| {
        load_scene(s, Page::Overview, ThemePreference::Light, false);
        s.menubar_only = true;
    }),
    ("menubar-usage-estimate", |s| {
        load_overview_usage_scene(s, ThemePreference::Dark, "backup-local", false);
        s.menubar_only = true;
    }),
    ("menubar-usage-estimate-light", |s| {
        load_overview_usage_scene(s, ThemePreference::Light, "backup-local", false);
        s.menubar_only = true;
    }),
    ("menubar-aurora", |s| {
        load_color_scene(
            s,
            Page::Overview,
            ThemePreference::Dark,
            ColorTheme::AuroraMist,
            true,
        )
    }),
    ("menubar-aurora-light", |s| {
        load_color_scene(
            s,
            Page::Overview,
            ThemePreference::Light,
            ColorTheme::AuroraMist,
            true,
        )
    }),
    ("menubar-cloud-iris", |s| {
        load_color_scene(
            s,
            Page::Overview,
            ThemePreference::Dark,
            ColorTheme::CloudIris,
            true,
        )
    }),
    ("menubar-cloud-iris-light", |s| {
        load_color_scene(
            s,
            Page::Overview,
            ThemePreference::Light,
            ColorTheme::CloudIris,
            true,
        )
    }),
    ("menubar-pastel-porcelain", |s| {
        load_color_scene(
            s,
            Page::Overview,
            ThemePreference::Dark,
            ColorTheme::PastelPorcelain,
            true,
        )
    }),
    ("menubar-pastel-porcelain-light", |s| {
        load_color_scene(
            s,
            Page::Overview,
            ThemePreference::Light,
            ColorTheme::PastelPorcelain,
            true,
        )
    }),
    ("menubar-off", |s| {
        load_scene(s, Page::Overview, ThemePreference::Dark, false);
        s.app.system_proxy = SystemProxyState::Off;
        s.menubar_only = true;
    }),
    ("menubar-off-light", |s| {
        load_scene(s, Page::Overview, ThemePreference::Light, false);
        s.app.system_proxy = SystemProxyState::Off;
        s.menubar_only = true;
    }),
    ("menubar-other-app", |s| {
        load_sysproxy_conflict_scene(s, Page::Overview, ThemePreference::Dark, true, false, false)
    }),
    ("menubar-other-app-light", |s| {
        load_sysproxy_conflict_scene(
            s,
            Page::Overview,
            ThemePreference::Light,
            true,
            false,
            false,
        )
    }),
    ("menubar-takeover", |s| {
        load_sysproxy_conflict_scene(s, Page::Overview, ThemePreference::Dark, true, true, false)
    }),
    ("menubar-takeover-light", |s| {
        load_sysproxy_conflict_scene(s, Page::Overview, ThemePreference::Light, true, true, false)
    }),
    ("menubar-update-ready", |s| {
        load_app_update_scene(
            s,
            Page::Overview,
            ThemePreference::Dark,
            true,
            AppUpdateStatus::ReadyToRestart {
                version: "0.3.0".into(),
                release_url: "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0".into(),
                notes: None,
            },
        )
    }),
    ("menubar-update-manual", |s| {
        load_app_update_scene(
            s,
            Page::Overview,
            ThemePreference::Dark,
            true,
            AppUpdateStatus::ManualDownloadRequired {
                version: "0.3.0".into(),
                release_url: "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0".into(),
                reason: ManualUpdateReason::ReadOnlyDirectory,
                notes: None,
            },
        )
    }),
    ("settings-tun-running", |s| {
        load_tun_scene(
            s,
            Page::Settings,
            ThemePreference::Dark,
            false,
            TunStatus::Running,
            HelperServiceState::Installed,
            true,
        )
    }),
    ("settings-tun-running-light", |s| {
        load_tun_scene(
            s,
            Page::Settings,
            ThemePreference::Light,
            false,
            TunStatus::Running,
            HelperServiceState::Installed,
            true,
        )
    }),
    ("settings-tun-installing", |s| {
        load_tun_scene(
            s,
            Page::Settings,
            ThemePreference::Dark,
            false,
            TunStatus::InstallingHelper,
            HelperServiceState::Installing,
            false,
        )
    }),
    ("settings-tun-blocked", |s| {
        load_tun_scene(
            s,
            Page::Settings,
            ThemePreference::Dark,
            false,
            TunStatus::BlockedByOther {
                reason: "检测到其他 VPN / TUN 虚拟网卡冲突（utun4 已被占用）".into(),
            },
            HelperServiceState::Installed,
            true,
        )
    }),
    ("settings-tun-mismatch", |s| {
        load_tun_scene(
            s,
            Page::Settings,
            ThemePreference::Dark,
            false,
            TunStatus::HelperVersionMismatch {
                installed: 1,
                expected: 2,
            },
            HelperServiceState::VersionMismatch {
                installed: 1,
                expected: 2,
            },
            false,
        )
    }),
    ("settings-tun-mismatch-light", |s| {
        load_tun_scene(
            s,
            Page::Settings,
            ThemePreference::Light,
            false,
            TunStatus::HelperVersionMismatch {
                installed: 1,
                expected: 2,
            },
            HelperServiceState::VersionMismatch {
                installed: 1,
                expected: 2,
            },
            false,
        )
    }),
    ("menubar-tun-running", |s| {
        load_tun_scene(
            s,
            Page::Overview,
            ThemePreference::Dark,
            true,
            TunStatus::Running,
            HelperServiceState::Installed,
            true,
        )
    }),
    ("menubar-tun-running-light", |s| {
        load_tun_scene(
            s,
            Page::Overview,
            ThemePreference::Light,
            true,
            TunStatus::Running,
            HelperServiceState::Installed,
            true,
        )
    }),
    ("menubar-tun-installing", |s| {
        load_tun_scene(
            s,
            Page::Overview,
            ThemePreference::Dark,
            true,
            TunStatus::InstallingHelper,
            HelperServiceState::Installing,
            false,
        )
    }),
    ("menubar-tun-blocked", |s| {
        load_tun_scene(
            s,
            Page::Overview,
            ThemePreference::Dark,
            true,
            TunStatus::BlockedByOther {
                reason: "检测到其他 VPN / TUN 虚拟网卡冲突（utun4 已被占用）".into(),
            },
            HelperServiceState::Installed,
            true,
        )
    }),
    ("menubar-tun-mismatch", |s| {
        load_tun_scene(
            s,
            Page::Overview,
            ThemePreference::Dark,
            true,
            TunStatus::HelperVersionMismatch {
                installed: 1,
                expected: 2,
            },
            HelperServiceState::VersionMismatch {
                installed: 1,
                expected: 2,
            },
            false,
        )
    }),
    ("rules-toolbar-stress", |s| {
        load_tun_scene(
            s,
            Page::Rules,
            ThemePreference::Dark,
            false,
            TunStatus::BlockedByOther {
                reason: "检测到其他 VPN / TUN 虚拟网卡冲突（utun4 已被占用）".into(),
            },
            HelperServiceState::Installed,
            true,
        );
        s.app.system_proxy = SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into(),
        };
    }),
    ("rules-toolbar-stress-busy", |s| {
        load_tun_scene(
            s,
            Page::Rules,
            ThemePreference::Light,
            false,
            TunStatus::InstallingHelper,
            HelperServiceState::Installing,
            false,
        );
        s.app.system_proxy = SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into(),
        };
    }),
];

fn load_tun_scene(
    s: &mut UiState,
    page: Page,
    theme: ThemePreference,
    menubar_only: bool,
    tun_status: TunStatus,
    helper_service: HelperServiceState,
    under_helper: bool,
) {
    load_scene(s, page, theme, false);
    s.menubar_only = menubar_only;
    s.app.system_proxy = SystemProxyState::Off;
    s.app.tun_status = tun_status;
    s.app.helper_service = helper_service;
    if let CoreStatus::Running {
        version,
        pid,
        started_at_unix,
        ..
    } = &s.app.core_status
    {
        s.app.core_status = CoreStatus::Running {
            version: version.clone(),
            pid: *pid,
            started_at_unix: *started_at_unix,
            under_helper,
        };
    }
}

fn load_app_update_scene(
    s: &mut UiState,
    page: Page,
    theme: ThemePreference,
    menubar_only: bool,
    status: AppUpdateStatus,
) {
    load_scene(s, page, theme, false);
    s.menubar_only = menubar_only;
    s.app.app_update = status;
}

fn load_scene(s: &mut UiState, page: Page, theme: ThemePreference, dns_caps: bool) {
    s.app = AppState::demo_fixture(theme, dns_caps);
    s.app.page = page;
    s.menubar_only = false;
    s.theme_popover_open = false;
    s.scene_rate_ticks.clear();
    s.stats_config_modal_open = false;
    s.stats_modal_error = None;
    s.stats_calibrate_error = None;
    s.stats_calibrate_edit.clear();
    s.port_error = None;
    s.sub_form_error = None;
    s.dns_query_edit.replace_text(&s.app.dns_query_draft);
    s.port_edit.replace_text(&s.app.port_draft);
}

fn load_overview_5m_scene(
    s: &mut UiState,
    theme: ThemePreference,
    color_theme: ColorTheme,
    with_live_rate_jumps: bool,
) {
    load_color_scene(s, Page::Overview, theme, color_theme, false);
    s.app.traffic_window = TrafficWindow::Minutes5;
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

fn load_overview_usage_scene(
    s: &mut UiState,
    theme: ThemePreference,
    sub_id: &str,
    clear_local_quota: bool,
) {
    load_scene(s, Page::Overview, theme, false);
    s.app.settings.active_subscription_id = Some(sub_id.into());
    s.app.stats.selected_subscription_id = Some(sub_id.into());
    if clear_local_quota {
        s.app.settings.usage_estimates.remove(sub_id);
    }
}

fn load_stats_usage_scene(
    s: &mut UiState,
    theme: ThemePreference,
    sub_id: &str,
    clear_local_quota: bool,
    open_modal: bool,
) {
    load_scene(s, Page::Stats, theme, false);
    s.app.stats.tab = StatsTab::Usage;
    s.app.stats.selected_subscription_id = Some(sub_id.into());
    if clear_local_quota {
        s.app.settings.usage_estimates.remove(sub_id);
    }
    if open_modal {
        s.open_stats_usage_modal();
    }
}

fn load_color_scene(
    s: &mut UiState,
    page: Page,
    theme: ThemePreference,
    color_theme: ColorTheme,
    menubar_only: bool,
) {
    load_scene(s, page, theme, false);
    s.app.settings.color_theme = color_theme;
    s.menubar_only = menubar_only;
}

fn load_sysproxy_conflict_scene(
    s: &mut UiState,
    page: Page,
    theme: ThemePreference,
    menubar_only: bool,
    with_prompt: bool,
    pac: bool,
) {
    load_scene(s, page, theme, false);
    s.menubar_only = menubar_only;
    if let Ok(port) = Port::try_new(17890) {
        s.app.active_port = Some(port);
        s.app.port_draft = port.to_string();
        s.port_edit.replace_text(&s.app.port_draft);
    }
    let (endpoint, kind) = if pac {
        (
            PAC_AUTO_CONFIG_ENDPOINT.to_string(),
            SystemProxyConflictKind::PacAutoConfig,
        )
    } else {
        (
            "127.0.0.1:7890".to_string(),
            SystemProxyConflictKind::ActiveLocalProxy,
        )
    };
    s.app.system_proxy = SystemProxyState::OtherApp {
        endpoint: endpoint.clone(),
    };
    if with_prompt {
        s.app.sysproxy_takeover = Some(SystemProxyTakeoverPrompt {
            endpoint,
            our_port: 17890,
            kind,
        });
    }
}

fn builtin_only_proxies() -> ProxiesSnapshot {
    let mut proxies = BTreeMap::new();
    for (name, kind) in [("DIRECT", "Direct"), ("REJECT", "Reject")] {
        proxies.insert(
            name.into(),
            ProxyNode {
                name: name.into(),
                proxy_type: kind.into(),
                alive: true,
                ..Default::default()
            },
        );
    }
    proxies.insert(
        "GLOBAL".into(),
        ProxyNode {
            name: "GLOBAL".into(),
            proxy_type: "Selector".into(),
            alive: true,
            all: Some(vec!["DIRECT".into(), "REJECT".into()]),
            now: Some("DIRECT".into()),
            ..Default::default()
        },
    );
    ProxiesSnapshot { proxies }
}

fn load_empty_proxies_scene(s: &mut UiState, theme: ThemePreference) {
    load_scene(s, Page::Proxies, theme, false);
    s.app.proxies = builtin_only_proxies();
    s.app.selected_group = None;
    s.app.settings.subscriptions.clear();
    s.app.settings.active_subscription_id = None;
    s.empty_sub_url_edit.clear();
    s.app.empty_sub_error = None;
    s.app.sub_importing = false;
}

fn load_nomatch_proxies_scene(s: &mut UiState, theme: ThemePreference) {
    load_scene(s, Page::Proxies, theme, false);
    s.app.selected_group = Some("自动选择".into());
    s.app.proxy_region = RegionFilter::Region(RegionCode::Us);
    s.app.proxy_search = "东京".into();
    s.proxy_search_edit.replace_text("东京");
}

fn load_nomatch_connections_scene(s: &mut UiState, theme: ThemePreference) {
    load_scene(s, Page::Connections, theme, false);
    s.app.conn_filter = ConnectionFilter::Direct;
    s.app.conn_search = "chatgpt".into();
    s.conn_search_edit.replace_text("chatgpt");
}

fn load_nomatch_rules_scene(s: &mut UiState, theme: ThemePreference) {
    load_scene(s, Page::Rules, theme, false);
    s.app.rule_policy_filter = Some("OpenAI".into());
    s.app.rule_search = "bilibili".into();
    s.rule_search_edit.replace_text("bilibili");
}

fn load_nomatch_logs_scene(s: &mut UiState, theme: ThemePreference) {
    load_scene(s, Page::Logs, theme, false);
    s.app.log_level_filter = Some(LogLevel::Error);
    s.app.log_search = "不存在的关键词".into();
    s.log_search_edit.replace_text("不存在的关键词");
}

/// Returns whether the process was launched in Rune headless tooling mode (`--snap`, `--tree`, etc.).
#[must_use]
pub fn is_headless_invocation() -> bool {
    rune::is_headless()
}

/// Enforces single-instance locking outside headless snapshot runs.
#[must_use]
pub fn acquire_single_instance(app_id: &str) -> bool {
    if rune::is_headless() {
        return true;
    }
    rune::single_instance(app_id)
}

/// Launches the thin single-window Rune desktop process (`meowoo-window`) with explicit Rune CLI
/// arguments (e.g. after stripping `--socket` / `--page`).
///
/// Unlike [`run_app`], this entrypoint:
/// - Does NOT install a duplicate macOS `NSStatusItem` (owned by resident `meowoo`);
/// - Does NOT set `.keep_running()`, so closing the window cleanly ends the event loop and lets
///   `meowoo-window` exit `0` to release 100% of GPU/Rune memory without stopping the background proxy;
/// - Routes `Cmd+Q` / Dock Quit to `UiCommand::Quit` over IPC (Option 2B) so quitting exits the
///   entire Meowoo application cleanly.
pub fn run_window_app_with_args(
    initial_state: AppState,
    mut bridge: Option<UiBridge>,
    control_rx: Option<std::sync::mpsc::Receiver<WindowControl>>,
    rune_args: Vec<String>,
) {
    let ready_slot = Arc::new(Mutex::new(bridge.as_mut().and_then(|b| b.on_ready.take())));
    let run_options = RunOptions { accessory: false };

    rune::run_windows_with_args(
        run_options,
        rune_args,
        move |_displays| -> Vec<AnyWindowSpec> {
            let main_spec = AppSpec {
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
            };

            let mut main_app = App::new(main_spec);
            let main_handle = main_app.handle();
            let host = WindowHost {
                main_handle: main_handle.clone(),
            };
            let ready_for_main = Arc::clone(&ready_slot);

            main_app = main_app
                .chrome(Chrome {
                    full_size_content: true,
                    traffic_lights: Some((16.0, 18.0)),
                    drag_regions: true,
                })
                .standard_menus()
                .on_close(on_window_close)
                .on_quit(on_window_quit)
                .on_ready(move |_| {
                    if let Ok(mut guard) = ready_for_main.lock()
                        && let Some(cb) = guard.take()
                    {
                        cb();
                    }
                    main_handle.wake();
                })
                .init(move || {
                    UiState::new(initial_state, bridge)
                        .with_initial_main_visible(true)
                        .with_window_host(host, control_rx)
                });

            vec![WindowSpec::from_app("main", main_app).boxed()]
        },
    );
}

/// Launches the native multi-window Rune desktop application (main window + menu bar popover)
/// or runs Rune's headless snapshot/script tooling.
pub fn run_app(initial_state: AppState, mut bridge: Option<UiBridge>, launch_mode: LaunchMode) {
    let ready_slot = Arc::new(Mutex::new(bridge.as_mut().and_then(|b| b.on_ready.take())));
    let services_started = Arc::new(AtomicBool::new(false));
    let run_options = RunOptions {
        accessory: launch_mode == LaunchMode::Background,
    };

    rune::run_windows_with(run_options, move |displays| -> Vec<AnyWindowSpec> {
        let display_bounds: Vec<DisplayBounds> = displays
            .iter()
            .map(|d| {
                let [x, y, width, height] = d.native_bounds();
                DisplayBounds {
                    x,
                    y,
                    width,
                    height,
                    scale: d.scale,
                    primary: d.primary,
                }
            })
            .collect();

        let toggle_gate = Arc::new(Mutex::new(PopoverToggleGate::default()));

        let main_spec = AppSpec {
            title: "Meowoo",
            size: (1280.0, 820.0),
            min_size: Some((960.0, 640.0)),
            init: || UiState::new(AppState::default(), None),
            view: shell::view,
            scenes: SCENES,
            fonts: &[],
            families: ("Inter", "ui-monospace"),
            setup: Some(on_setup),
            poll: Some(on_poll),
            on_key: Some(on_key),
        };
        let popover_spec = AppSpec {
            title: "Meowoo Menu",
            size: (FLYOUT_WIDTH, 708.0),
            min_size: Some((FLYOUT_WIDTH, 0.0)),
            init: || PopoverState::new(AppState::default(), None),
            view: menubar::popover_view,
            scenes: &[],
            fonts: &[],
            families: ("Inter", "ui-monospace"),
            setup: None,
            poll: None,
            on_key: Some(on_popover_key),
        };

        let mut main_app = App::new(main_spec);
        let main_handle = main_app.handle();

        let mut popover_app = App::new(popover_spec);
        let popover_handle = popover_app.handle();

        let popover_events = build_popover_event_handler(
            main_handle.clone(),
            popover_handle.clone(),
            Arc::clone(&toggle_gate),
        );

        let initial_tray_app = initial_state.clone();
        let start_services: Arc<dyn Fn() + Send + Sync> = {
            let started = Arc::clone(&services_started);
            let ready_slot = Arc::clone(&ready_slot);
            let main_handle = main_handle.clone();
            let popover_handle = popover_handle.clone();
            let toggle_gate = Arc::clone(&toggle_gate);
            Arc::new(move || {
                if started.swap(true, Ordering::AcqRel) {
                    return;
                }
                if !rune::is_headless() {
                    install_live_tray(
                        &initial_tray_app,
                        main_handle.clone(),
                        popover_handle.clone(),
                        Arc::clone(&toggle_gate),
                    );
                }
                if let Ok(mut guard) = ready_slot.lock()
                    && let Some(cb) = guard.take()
                {
                    cb();
                }
                main_handle.wake();
            })
        };

        let start_for_main = Arc::clone(&start_services);
        let initial_main_visible = launch_mode == LaunchMode::Foreground;

        if launch_mode == LaunchMode::Background {
            let start_for_bg = Arc::clone(&start_services);
            main_handle.update(move |s, _| {
                s.set_visibility(false, false);
                start_for_bg();
            });
        }

        let desktop_shell = DesktopShell {
            main_handle,
            popover_handle,
            toggle_gate,
            displays: display_bounds,
        };

        main_app = main_app
            .chrome(Chrome {
                full_size_content: true,
                traffic_lights: Some((16.0, 18.0)),
                drag_regions: true,
            })
            .standard_menus()
            .keep_running()
            .release_gpu_when_closed()
            .on_close(on_main_close)
            .on_quit(on_main_quit)
            .on_reopen(on_main_reopen)
            .on_ready(move |_| {
                start_for_main();
            })
            .init(move || {
                UiState::new(initial_state, bridge)
                    .with_initial_main_visible(initial_main_visible)
                    .with_desktop(desktop_shell)
            });

        if launch_mode == LaunchMode::Background {
            main_app = main_app.windowless();
        }

        let popover_options = WindowOptions {
            visible: false,
            borderless: true,
            transparent: true,
            resizable: false,
            min_size: Some((0.0, 0.0)),
            ..Default::default()
        }
        .macos(
            MacWindowOptions::default()
                .nonactivating_panel(true)
                .corner_radius(14.0)
                .shadow(true)
                .level(25),
        );
        popover_app = popover_app
            .configured_options(popover_options)
            .fit_content_height()
            .windowless()
            .keep_running()
            .release_gpu_when_closed()
            .on_focus(on_popover_focus)
            .init(move || PopoverState::new(AppState::empty_popover(), Some(popover_events)));

        // Keep `"main"` first so Rune headless tooling targets it by default.
        vec![
            WindowSpec::from_app("main", main_app).boxed(),
            WindowSpec::from_app("menubar-popover", popover_app).boxed(),
        ]
    });

    meowoo_tray::teardown();
}

fn build_popover_event_handler(
    main_handle: AppHandle<UiState>,
    popover_handle: AppHandle<PopoverState>,
    toggle_gate: Arc<Mutex<PopoverToggleGate>>,
) -> PopoverEventHandler {
    Arc::new(move |ev| match ev {
        PopoverEvent::Command(cmd) => {
            main_handle.update(move |s, _| {
                s.dispatch(cmd);
            });
        }
        PopoverEvent::DismissSysproxyTakeover => {
            main_handle.update(|s, _| {
                s.dismiss_sysproxy_takeover();
            });
        }
        PopoverEvent::OpenPage(page) => {
            main_handle.update(move |s, _| {
                s.show_main_window(Some(page));
            });
        }
        PopoverEvent::Dismiss => {
            if let Ok(mut guard) = toggle_gate.lock() {
                let _ = guard.on_explicit_dismiss();
            }
            hide_and_clear_popover(&popover_handle);
            main_handle.update(|s, _| {
                s.on_popover_hidden();
            });
        }
        PopoverEvent::FocusLost => {
            let action = toggle_gate
                .lock()
                .map(|mut g| g.on_focus_lost(Instant::now()))
                .unwrap_or(PopoverAction::Hide);
            if action == PopoverAction::Hide {
                hide_and_clear_popover(&popover_handle);
                main_handle.update(|s, _| {
                    s.on_popover_hidden();
                });
            }
        }
        PopoverEvent::Quit => {
            if let Ok(mut guard) = toggle_gate.lock() {
                let _ = guard.on_explicit_dismiss();
            }
            hide_and_clear_popover(&popover_handle);
            main_handle.quit();
        }
    })
}

fn install_live_tray(
    initial_app: &AppState,
    main_handle: AppHandle<UiState>,
    popover_handle: AppHandle<PopoverState>,
    toggle_gate: Arc<Mutex<PopoverToggleGate>>,
) {
    meowoo_tray::install(initial_app, move |ev| match ev {
        NativeTrayEvent::LeftClickDown(rect) => {
            main_handle.update(move |s, _| {
                s.handle_tray_left_click(rect);
            });
        }
        NativeTrayEvent::RightClickDown => {
            let action = toggle_gate
                .lock()
                .map(|mut g| g.on_tray_right_down())
                .unwrap_or(PopoverAction::None);
            if action == PopoverAction::Hide {
                hide_and_clear_popover(&popover_handle);
                main_handle.update(|s, _| {
                    s.on_popover_hidden();
                });
            }
        }
        NativeTrayEvent::ToggleSystemProxy => {
            main_handle.update(|s, _| {
                s.dispatch_from_tray_menu(UiCommand::ToggleSystemProxy);
            });
        }
        NativeTrayEvent::ToggleTun => {
            main_handle.update(|s, _| {
                if !s.app.tun_status.is_busy() && !s.app.helper_service.is_busy() {
                    s.dispatch_from_tray_menu(UiCommand::ToggleTun);
                } else {
                    s.sync_external_surfaces(true);
                }
            });
        }
        NativeTrayEvent::SetMode(mode) => {
            main_handle.update(move |s, _| {
                s.dispatch_from_tray_menu(UiCommand::SetMode(mode));
            });
        }
        NativeTrayEvent::SelectProxy { group, node } => {
            main_handle.update(move |s, _| {
                s.dispatch_from_tray_menu(UiCommand::SelectProxy { group, node });
            });
        }
        NativeTrayEvent::AppUpdateAction => {
            main_handle.update(|s, _| {
                s.handle_tray_app_update_action();
            });
        }
        NativeTrayEvent::OpenMain => {
            main_handle.update(|s, _| {
                s.show_main_window(Some(Page::Overview));
            });
        }
        NativeTrayEvent::Quit => {
            main_handle.quit();
        }
    });
}

fn on_setup(s: &mut UiState, waker: Waker) {
    if let Some(bridge) = &mut s.bridge
        && let Some(cb) = bridge.on_waker_ready.take()
    {
        cb(Box::new(move || waker()));
    }
}

fn on_window_setup(s: &mut UiState, waker: Waker) {
    on_setup(s, waker);
    // Notify the resident backend that the main window is now visible so it upgrades
    // from `Hibernate` to `StreamProfile::Full` immediately on window attach.
    if s.bridge.is_some() {
        s.report_visibility();
    }
}

fn on_poll(s: &mut UiState, clock: f64, tx: &mut Tx) -> bool {
    s.flush_pending_visibility();
    let (control_changed, control_quit) = s.drain_window_control();
    if control_quit {
        tx.quit();
        return true;
    }
    let backend_changed = s.drain_backend_events();
    if s.pending_quit_for_update {
        s.pending_quit_for_update = false;
        if s.window_mode {
            s.exiting_window_only = true;
        } else {
            meowoo_tray::teardown();
            s.dismiss_popover();
        }
        tx.quit();
        return true;
    }
    let mut changed = backend_changed || control_changed;
    if s.apply_scene_rate_ticks(clock, tx) {
        changed = true;
    }
    if s.is_main_window_visible() && s.sync_live_uptime() {
        changed = true;
    }
    if backend_changed {
        s.sync_external_surfaces(false);
    }
    if s.maybe_auto_dismiss_toast() {
        changed = true;
    }
    if s.should_schedule_poll_timer() {
        tx.wake_after(POLL_INTERVAL);
    }
    changed
}

fn on_window_close(s: &mut UiState, _tx: &mut Tx) {
    s.theme_popover_open = false;
    s.stats_config_modal_open = false;
    if !rune::quitting() {
        s.exiting_window_only = true;
    }
}

fn on_window_quit(s: &mut UiState, _tx: &mut Tx) {
    if !s.exiting_window_only {
        s.dispatch_app_quit_once();
        if let Some(bridge) = &s.bridge
            && let Some(cb) = &bridge.on_quit
        {
            cb();
        }
    }
}

fn on_main_close(s: &mut UiState, tx: &mut Tx) {
    s.theme_popover_open = false;
    s.stats_config_modal_open = false;
    if !rune::quitting() {
        s.on_main_window_closed();
        if s.should_schedule_poll_timer() {
            tx.wake_after(POLL_INTERVAL);
        }
    }
}

fn on_main_reopen(s: &mut UiState, has_visible_windows: bool, _tx: &mut Tx) -> bool {
    if !has_visible_windows || !s.is_main_window_visible() {
        s.show_main_window(None);
        return true;
    }
    false
}

fn on_main_quit(s: &mut UiState, _tx: &mut Tx) {
    meowoo_tray::teardown();
    s.dispatch(UiCommand::Quit);
    if let Some(bridge) = &s.bridge
        && let Some(cb) = &bridge.on_quit
    {
        cb();
    }
}

fn on_popover_focus(s: &mut PopoverState, focused: bool, _tx: &mut Tx) {
    if !focused {
        s.emit(PopoverEvent::FocusLost);
    }
}

fn on_popover_key(s: &mut PopoverState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    match ev.key {
        Key::Escape => {
            s.emit(PopoverEvent::Dismiss);
            true
        }
        Key::Command('o') => {
            s.emit(PopoverEvent::OpenPage(Page::Overview));
            true
        }
        Key::Command(',') => {
            s.emit(PopoverEvent::OpenPage(Page::Settings));
            true
        }
        Key::Command('q') => {
            s.request_quit(tx);
            true
        }
        _ => false,
    }
}

fn on_key(s: &mut UiState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    match ev.key {
        Key::Command('1') => {
            s.go(Page::Overview);
            return true;
        }
        Key::Command('2') => {
            s.go(Page::Proxies);
            return true;
        }
        Key::Command('3') => {
            s.go(Page::Connections);
            return true;
        }
        Key::Command('4') => {
            s.go(Page::Stats);
            return true;
        }
        Key::Command('5') => {
            s.go(Page::Rules);
            return true;
        }
        Key::Command('6') => {
            s.go(Page::Dns);
            return true;
        }
        Key::Command('7') => {
            s.go(Page::Logs);
            return true;
        }
        Key::Command(',') | Key::Command('8') => {
            s.go(Page::Settings);
            return true;
        }
        Key::Command('f') => {
            let target = match s.app.page {
                Page::Proxies if s.app.proxies.leaf_node_count() > 0 => Some("px-search"),
                Page::Proxies => None,
                Page::Connections => Some("cx-search"),
                Page::Rules => Some("rule-search"),
                Page::Dns => Some("dns-search"),
                Page::Logs => Some("log-search"),
                Page::Overview | Page::Stats | Page::Settings => None,
            };
            if let Some(key) = target {
                s.theme_popover_open = false;
                tx.focus(key, true);
                return true;
            }
        }
        Key::Command('o') => {
            s.go(Page::Overview);
            return true;
        }
        Key::Command('q') => {
            s.dispatch_app_quit_once();
            tx.quit();
            return true;
        }
        _ => {}
    }
    if matches!(ev.key, Key::Escape) {
        if s.stats_config_modal_open {
            s.close_stats_usage_modal();
            return true;
        }
        if s.theme_popover_open {
            s.theme_popover_open = false;
            return true;
        }
        if s.app.sysproxy_takeover.is_some() {
            s.dismiss_sysproxy_takeover();
            return true;
        }
        if s.app.selected_conn_id.is_some() {
            s.app.selected_conn_id = None;
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn headless_runtime_renders_all_pages_and_switches_navigation() {
        let state = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
        let mut rt = Runtime::new(state, shell::view, (1280.0, 820.0), Env::new(true, 2.0));
        rt.frame(0.0);

        // Navigate across all 7 pages via sidebar clicks
        for page in Page::ALL {
            let key = format!("nav-{page:?}");
            let (x, y) = rt.find(&key).expect("nav button present");
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(0.05);
            assert_eq!(rt.state.app.page, page);
        }

        // Toggle theme from toolbar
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
        app.selected_group = None;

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

        // 1. Submitting empty input triggers inline error.
        let (ax, ay) = rt.find("pe-add-btn").expect("add button present");
        rt.pointer_down(ax, ay);
        rt.pointer_up(ax, ay);
        rt.frame(0.05);
        assert_eq!(
            rt.state.app.empty_sub_error.as_deref(),
            Some("先粘贴一个订阅链接")
        );
        assert!(cmd_rx.try_recv().is_err());

        // 2. Non-http(s) URL triggers format error.
        rt.update(|s, _| {
            s.empty_sub_url_edit.replace_text("sub.nebula.cloud/abc");
        });
        rt.frame(0.10);
        let (ax, ay) = rt.find("pe-add-btn").expect("add button present");
        rt.pointer_down(ax, ay);
        rt.pointer_up(ax, ay);
        rt.frame(0.15);
        assert_eq!(
            rt.state.app.empty_sub_error.as_deref(),
            Some("订阅链接需要以 http:// 或 https:// 开头")
        );

        // 3. Clipboard paste populates URL and clears inline error.
        clip.set_text("https://sub.nebula.cloud/api/v1/client?token=demo");
        let (px, py) = rt.find("pe-paste").expect("paste button present");
        rt.pointer_down(px, py);
        rt.pointer_up(px, py);
        rt.frame(0.20);
        rt.frame(0.25);
        assert_eq!(
            rt.state.empty_sub_url_edit.text,
            "https://sub.nebula.cloud/api/v1/client?token=demo"
        );
        assert!(rt.state.app.empty_sub_error.is_none());

        // 4. Valid submit enters busy state and dispatches AddRemoteSubscription.
        let (ax, ay) = rt.find("pe-add-btn").expect("add button present");
        rt.pointer_down(ax, ay);
        rt.pointer_up(ax, ay);
        rt.frame(0.30);
        assert!(rt.state.app.sub_importing);
        assert_eq!(
            cmd_rx.try_recv().expect("AddRemoteSubscription dispatched"),
            UiCommand::AddRemoteSubscription {
                name: "sub.nebula.cloud".into(),
                url: "https://sub.nebula.cloud/api/v1/client?token=demo".into(),
            }
        );

        // 5. Failed import clears busy state and surfaces inline error; then local file import works.
        ev_tx
            .send(BackendEvent::SubscriptionImportFinished {
                ok: false,
                error: Some("拉取订阅失败".into()),
            })
            .expect("send failure");
        rt.update(|s, _| {
            s.drain_backend_events();
        });
        rt.frame(0.35);
        assert!(!rt.state.app.sub_importing);
        assert_eq!(
            rt.state.app.empty_sub_error.as_deref(),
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
        assert!(rt.state.app.sub_importing);
        assert_eq!(
            cmd_rx.try_recv().expect("AddLocalProfile dispatched"),
            UiCommand::AddLocalProfile {
                name: "office".into(),
                path: "/tmp/office.yaml".into(),
            }
        );

        // 6. Successful import with real proxies transitions to populated Proxies page.
        let populated = AppState::demo_fixture(ThemePreference::Dark, false).proxies;
        ev_tx
            .send(BackendEvent::Proxies(populated))
            .expect("send proxies");
        ev_tx
            .send(BackendEvent::SubscriptionImportFinished {
                ok: true,
                error: None,
            })
            .expect("send finish");
        rt.update(|s, _| {
            s.drain_backend_events();
        });
        rt.frame(0.50);
        assert!(!rt.state.app.sub_importing);
        assert!(rt.state.empty_sub_url_edit.text.is_empty());
        assert!(rt.find("px-empty").is_none());
        assert!(rt.find("px-search").is_some());
    }

    #[test]
    fn proxies_nomatch_state_clears_region_and_search_filters() {
        let mut state = UiState::new(AppState::demo_fixture(ThemePreference::Dark, false), None);
        load_nomatch_proxies_scene(&mut state, ThemePreference::Dark);

        let mut rt = Runtime::new(state, shell::view, (1280.0, 820.0), Env::new(true, 2.0));
        rt.frame(0.0);

        assert!(rt.find("px-nodes-empty").is_some(), "no-match box rendered");
        let (cx, cy) = rt.find("px-clear-filter").expect("clear filter button");
        rt.pointer_down(cx, cy);
        rt.pointer_up(cx, cy);
        rt.frame(0.05);

        assert_eq!(rt.state.app.proxy_region, RegionFilter::All);
        assert!(rt.state.app.proxy_search.is_empty());
        assert!(rt.state.proxy_search_edit.text.is_empty());
        assert!(rt.find("px-nodes-empty").is_none(), "nodes restored");
    }

    #[test]
    fn visibility_report_retries_in_on_poll_after_full_channel_then_sleeps() {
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
        ui.on_main_window_closed();
        assert!(ui.has_pending_visibility_report());
        assert!(ui.should_schedule_poll_timer());

        let mut tx = Tx::default();
        let _ = on_poll(&mut ui, 0.25, &mut tx);
        assert!(ui.has_pending_visibility_report());
        assert!(ui.should_schedule_poll_timer());

        assert_eq!(
            cmd_rx.try_recv().expect("drain queued command"),
            UiCommand::ReloadConfig
        );

        let mut tx = Tx::default();
        let _ = on_poll(&mut ui, 0.50, &mut tx);
        assert_eq!(
            cmd_rx.try_recv().ok(),
            Some(UiCommand::SetUiVisibility {
                main_visible: false,
                popover_visible: false,
            })
        );
        assert!(!ui.has_pending_visibility_report());
        assert!(!ui.should_schedule_poll_timer());

        cmd_tx
            .try_send(UiCommand::ReloadConfig)
            .expect("fill command channel for reopen");
        ui.set_visibility(true, false);
        assert!(ui.has_pending_visibility_report());
        assert_eq!(
            cmd_rx.try_recv().expect("drain queued command"),
            UiCommand::ReloadConfig
        );
        let mut tx = Tx::default();
        let _ = on_poll(&mut ui, 0.75, &mut tx);
        assert_eq!(
            cmd_rx.try_recv().ok(),
            Some(UiCommand::SetUiVisibility {
                main_visible: true,
                popover_visible: false,
            })
        );
        assert!(!ui.has_pending_visibility_report());

        cmd_tx
            .try_send(UiCommand::ReloadConfig)
            .expect("fill command channel for aborted close");
        ui.on_main_window_closed();
        assert!(ui.has_pending_visibility_report());
        ui.set_visibility(true, false);
        assert!(!ui.has_pending_visibility_report());
        assert_eq!(
            cmd_rx.try_recv().expect("drain queued command"),
            UiCommand::ReloadConfig
        );
        let mut tx = Tx::default();
        let _ = on_poll(&mut ui, 1.0, &mut tx);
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
        ui.window_mode = true;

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
        ui.window_mode = true;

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
        ui.window_mode = true;
        ui.window_control_rx = Some(ctrl_rx);

        ctrl_tx
            .send(WindowControl::FocusMain {
                page: Some(Page::Settings),
            })
            .expect("send focus");
        let mut tx = Tx::default();
        assert!(on_poll(&mut ui, 0.1, &mut tx));
        assert_eq!(ui.app.page, Page::Settings);

        ctrl_tx
            .send(WindowControl::ShutdownWindow)
            .expect("send shutdown");
        let mut tx = Tx::default();
        assert!(on_poll(&mut ui, 0.2, &mut tx));
        assert!(ui.exiting_window_only);
        on_window_quit(&mut ui, &mut tx);
        assert!(cmd_rx.try_recv().is_err());
    }
}
