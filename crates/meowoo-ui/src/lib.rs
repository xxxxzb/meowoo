//! Rune UI for Meowoo.
//!
//! This is the ONLY crate in the workspace allowed to depend on `rune`.

mod chart;
mod exit_stability;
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
use std::sync::{Arc, Mutex};
use std::time::Duration;

use meowoo_model::{
    AppState, AppUpdateFailureStage, AppUpdateStatus, ConnectionFilter, CoreStatus,
    HelperServiceState, LogLevel, ManualUpdateReason, PAC_AUTO_CONFIG_ENDPOINT, Page, Port,
    ProxiesSnapshot, ProxyNode, RegionCode, RegionFilter, StatsTab, SystemProxyConflictKind,
    SystemProxyState, SystemProxyTakeoverPrompt, ThemePreference, TrafficWindow, TunStatus,
    UpgradeStage, WindowMaterial,
};
use rune::{
    AnyWindowSpec, App, AppSpec, Chrome, Key, KeyEvent, RunOptions, Tx, Waker, WindowOptions,
    WindowSpec,
};

use crate::state::{SceneRateTick, WindowHost};

pub use state::{UiBridge, UiState, WindowControl};

const POLL_INTERVAL: Duration = Duration::from_millis(250);
const WAVE_POLL_INTERVAL: Duration = Duration::from_millis(16);

type SceneSpec = (&'static str, fn(&mut UiState));

static SCENES: &[SceneSpec] = &[
    ("overview", |s| {
        load_scene(s, Page::Overview, ThemePreference::Dark, false)
    }),
    ("overview-light", |s| {
        load_scene(s, Page::Overview, ThemePreference::Light, false)
    }),
    ("overview-update-restoring", |s| {
        load_scene(s, Page::Overview, ThemePreference::Dark, false);
        s.app = AppState::default();
        s.app.settings.theme = ThemePreference::Dark;
        s.app.update_restore = meowoo_model::UpdateRestore::Restoring;
    }),
    ("overview-update-waiting", |s| {
        load_scene(s, Page::Overview, ThemePreference::Light, false);
        s.app = AppState::default();
        s.app.settings.theme = ThemePreference::Light;
        s.app.update_restore = meowoo_model::UpdateRestore::WaitingForPort;
    }),
    ("overview-chain", |s| {
        load_chain_scene(s, ThemePreference::Dark)
    }),
    ("overview-chain-light", |s| {
        load_chain_scene(s, ThemePreference::Light)
    }),
    ("overview-exit-flow", |s| {
        load_exit_stability_scene(s, ThemePreference::Dark, false)
    }),
    ("overview-exit-failures", |s| {
        load_exit_stability_scene(s, ThemePreference::Light, true)
    }),
    ("toast-port-fallback-light", |s| {
        load_scene(s, Page::Overview, ThemePreference::Light, false);
        s.app.toast = Some(meowoo_model::ToastNotice::new(
            meowoo_model::ToastLevel::Info,
            "端口 7890 已被占用",
            Some("已被其他程序占用，Meowoo 本次改用临时端口 17890。".into()),
            None,
        ));
    }),
    ("toast-long-title-light", |s| {
        load_scene(s, Page::Overview, ThemePreference::Light, false);
        s.app.toast = Some(meowoo_model::ToastNotice::new(
            meowoo_model::ToastLevel::Info,
            "本地监听端口 7890 已被其他程序占用，Meowoo 本次临时使用端口 17890",
            None,
            None,
        ));
    }),
    ("toast-detail", |s| {
        load_toast_detail_scene(s, ThemePreference::Dark, WindowMaterial::Solid)
    }),
    ("toast-detail-light", |s| {
        load_toast_detail_scene(s, ThemePreference::Light, WindowMaterial::Solid)
    }),
    ("toast-detail-glass", |s| {
        load_toast_detail_scene(s, ThemePreference::Dark, WindowMaterial::Glass)
    }),
    ("toast-detail-light-glass", |s| {
        load_toast_detail_scene(s, ThemePreference::Light, WindowMaterial::Glass)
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
    ("overview-usage-degraded", |s| {
        load_degraded_usage_scene(s, Page::Overview, ThemePreference::Dark)
    }),
    ("overview-usage-degraded-light", |s| {
        load_degraded_usage_scene(s, Page::Overview, ThemePreference::Light)
    }),
    ("overview-5m", |s| {
        load_overview_5m_scene(s, ThemePreference::Dark, false)
    }),
    ("overview-5m-live", |s| {
        load_overview_5m_scene(s, ThemePreference::Dark, true)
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
        s.sub_source_edit.replace_text("sub.nebula.cloud/abc");
        s.app.empty_sub_error = Some("订阅链接需要以 http:// 或 https:// 开头".into());
    }),
    ("proxies-empty-busy", |s| {
        load_empty_proxies_scene(s, ThemePreference::Dark);
        s.sub_source_edit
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
    ("stats-usage-degraded", |s| {
        load_degraded_usage_scene(s, Page::Stats, ThemePreference::Dark)
    }),
    ("stats-usage-degraded-light", |s| {
        load_degraded_usage_scene(s, Page::Stats, ThemePreference::Light)
    }),
    ("stats-usage-calibrated", |s| {
        load_calibrated_usage_scene(s, ThemePreference::Dark)
    }),
    ("stats-usage-calibrated-light", |s| {
        load_calibrated_usage_scene(s, ThemePreference::Light)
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
    ("rules-system-hosts", |s| {
        load_system_hosts_rules_scene(s, ThemePreference::Dark)
    }),
    ("rules-system-hosts-light", |s| {
        load_system_hosts_rules_scene(s, ThemePreference::Light)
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
    ("settings-sysproxy-bypass", |s| {
        load_scene(s, Page::Settings, ThemePreference::Dark, false);
        s.open_sysproxy_bypass_edit();
    }),
    ("settings-sysproxy-bypass-light", |s| {
        load_scene(s, Page::Settings, ThemePreference::Light, false);
        s.open_sysproxy_bypass_edit();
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
    ("settings-update-resumed", |s| {
        load_scene(s, Page::Settings, ThemePreference::Dark, false);
        s.app.tun_status = TunStatus::Running;
        s.app.focus_app_update = true;
        s.app.app_update_confirmed = true;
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
    ("settings-core-checking", |s| {
        load_scene(s, Page::Settings, ThemePreference::Light, false);
        s.app.app_update = AppUpdateStatus::UpToDate {
            checked_at_unix: 1_776_000_000,
        };
        s.app.core_update_checking = true;
    }),
    ("settings-core-alpha-uptodate", |s| {
        load_core_alpha_uptodate_scene(s, ThemePreference::Dark);
    }),
    ("settings-core-alpha-uptodate-light", |s| {
        load_core_alpha_uptodate_scene(s, ThemePreference::Light);
    }),
    ("settings-core-upgrade-downloading", |s| {
        load_core_upgrade_scene(
            s,
            ThemePreference::Dark,
            CoreStatus::Upgrading {
                previous: meowoo_model::PreUpgradeCore::Alive(Default::default()),
                from_version: "0.30.0".into(),
                to_version: "0.31.0".into(),
                stage: UpgradeStage::Downloading,
            },
            Some((8_400_000, 24_500_000)),
        )
    }),
    ("settings-core-upgrade-unknown-size", |s| {
        load_core_upgrade_scene(
            s,
            ThemePreference::Light,
            CoreStatus::Upgrading {
                previous: meowoo_model::PreUpgradeCore::Alive(Default::default()),
                from_version: "0.30.0".into(),
                to_version: "0.31.0".into(),
                stage: UpgradeStage::Downloading,
            },
            Some((8_400_000, 0)),
        )
    }),
    ("settings-core-upgrade-verifying", |s| {
        load_core_upgrade_scene(
            s,
            ThemePreference::Dark,
            CoreStatus::Upgrading {
                previous: meowoo_model::PreUpgradeCore::Alive(Default::default()),
                from_version: "0.30.0".into(),
                to_version: "0.31.0".into(),
                stage: UpgradeStage::Validating,
            },
            None,
        )
    }),
    ("settings-core-authorizing", |s| {
        load_core_upgrade_scene(
            s,
            ThemePreference::Light,
            CoreStatus::Upgrading {
                previous: meowoo_model::PreUpgradeCore::Alive(Default::default()),
                from_version: "0.30.0".into(),
                to_version: "0.31.0".into(),
                stage: UpgradeStage::Authorizing,
            },
            None,
        )
    }),
    ("settings-core-rollback", |s| {
        load_core_upgrade_scene(
            s,
            ThemePreference::Dark,
            CoreStatus::RollingBack {
                to_version: "0.30.0".into(),
                reason: "新内核健康检查超时".into(),
            },
            None,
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

fn load_core_upgrade_scene(
    s: &mut UiState,
    theme: ThemePreference,
    status: CoreStatus,
    progress: Option<(u64, u64)>,
) {
    load_scene(s, Page::Settings, theme, false);
    s.app
        .apply_event(meowoo_model::BackendEvent::CoreStatus(status));
    s.app.core_upgrade_progress = progress;
}

fn load_core_alpha_uptodate_scene(s: &mut UiState, theme: ThemePreference) {
    load_scene(s, Page::Settings, theme, false);
    s.app.app_update = AppUpdateStatus::UpToDate {
        checked_at_unix: 1_776_000_000,
    };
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
    s.scene_rate_ticks.clear();
    s.stats_config_modal_open = false;
    s.stats_modal_error = None;
    s.stats_calibrate_error = None;
    s.stats_calibrate_edit.clear();
    s.port_error = None;
    s.cancel_subscription_import();
    s.dns_query_edit.replace_text(&s.app.dns_query_draft);
    s.port_edit.replace_text(&s.app.port_draft);
    s.bump_overview_rev();
}

fn load_chain_scene(s: &mut UiState, theme: ThemePreference) {
    load_scene(s, Page::Overview, theme, false);
    let nodes = &mut s.app.proxies.proxies;
    nodes.insert(
        "亚洲中转".into(),
        ProxyNode {
            name: "亚洲中转".into(),
            proxy_type: "Selector".into(),
            all: Some(vec!["香港 01".into(), "东京 03".into()]),
            now: Some("香港 01".into()),
            ..Default::default()
        },
    );
    if let Some(exit) = nodes.get_mut("洛杉矶 01") {
        exit.proxy_type = "Socks5".into();
    }
    s.app
        .proxy_dialers
        .insert("洛杉矶 01".into(), "亚洲中转".into());
}

fn load_toast_detail_scene(s: &mut UiState, theme: ThemePreference, material: WindowMaterial) {
    load_scene(s, Page::Overview, theme, false);
    s.app.settings.window_material = material;
    s.app.toast = Some(meowoo_model::ToastNotice::new(
        meowoo_model::ToastLevel::Error,
        "下载订阅失败",
        Some("无法连接到订阅服务器，目标地址拒绝连接，请检查链接或服务状态。".into()),
        Some(
            "target: https://sub.nebula.example\nkind: ConnectionRefused\nerror: tcp connect error: Connection refused (os error 61)"
                .into(),
        ),
    ));
    s.app.toast_details_open = false;
}

fn load_exit_stability_scene(s: &mut UiState, theme: ThemePreference, failures: bool) {
    use meowoo_model::{BackendEvent, LogEntry, StatisticsSnapshot};

    load_scene(s, Page::Overview, theme, false);
    let node = s.app.resolved_exit().name;
    let mut stats = StatisticsSnapshot::default();
    for download in [100, 300] {
        stats.proxies.entry(node.clone()).or_default().download = download;
        s.exit_stability
            .observe(&s.app, &BackendEvent::Statistics(stats.clone()), 10);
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

fn load_overview_5m_scene(s: &mut UiState, theme: ThemePreference, with_live_rate_jumps: bool) {
    load_scene(s, Page::Overview, theme, false);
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

fn load_degraded_usage_scene(s: &mut UiState, page: Page, theme: ThemePreference) {
    use meowoo_model::{TrafficLedger, TrafficSplitBytes};

    const GIB: u64 = 1_073_741_824;
    const MIB: u64 = 1_048_576;

    load_scene(s, page, theme, false);
    s.app.settings.active_subscription_id = Some("nebula".into());
    s.app.stats.tab = StatsTab::Usage;
    s.app.stats.selected_subscription_id = Some("nebula".into());

    let synced_at = 1_796_304_000u64; // 2026-12-03T12:00:00Z
    let now_unix = 1_796_390_400u64; // 2026-12-04T12:00:00Z
    let baseline = 88 * GIB;
    let delta = 2_560 * MIB; // +2.5 GiB local weighted proxy delta since anchor
    let quota = 200 * GIB;

    if let Some(sub) = s
        .app
        .settings
        .subscriptions
        .iter_mut()
        .find(|sub| sub.id == "nebula")
    {
        sub.used_bytes = Some(baseline);
        sub.total_bytes = Some(quota);
        sub.userinfo_synced_at_unix = Some(synced_at);
        sub.usage_sync_error = Some("订阅链接返回 HTTP 404".into());
    }
    s.app.stats.usage_telemetry_by_sub.clear();
    let cfg = s.app.settings.usage_estimate_mut(Some("nebula"));
    cfg.reset_day = 1;
    cfg.quota_bytes = Some(quota);
    let mut ledger = TrafficLedger::default();
    ledger.record_delta(
        synced_at - 3600,
        TrafficSplitBytes {
            proxy_down: 12 * GIB - delta,
            ..Default::default()
        },
        Some("nebula"),
    );
    ledger.anchor_provider_subscription("nebula", baseline, 1, synced_at);
    ledger.record_delta(
        now_unix,
        TrafficSplitBytes {
            proxy_down: delta,
            ..Default::default()
        },
        Some("nebula"),
    );
    s.app.traffic_accounting = ledger.summarize_with_settings(now_unix, &s.app.settings);
}

fn load_calibrated_usage_scene(s: &mut UiState, theme: ThemePreference) {
    use meowoo_model::{ConnectionEntry, ConnectionsSnapshot, TrafficLedger, TrafficSplitBytes};

    const GIB: u64 = 1_073_741_824;
    const MIB: u64 = 1_048_576;
    const KIB: u64 = 1_024;

    load_scene(s, Page::Stats, theme, false);
    s.app.settings.active_subscription_id = Some("nebula".into());
    s.app.stats.tab = StatsTab::Usage;
    s.app.stats.selected_subscription_id = Some("nebula".into());
    s.app.stats.usage_telemetry_by_sub.clear();

    let now_unix = 1_797_508_800u64;
    let calibrated_at = now_unix - 120;
    let quota = 150 * GIB;
    let baseline = (78.8 * GIB as f64).round() as u64;
    let post_delta = 988 * KIB;
    let local_cycle_bytes = (6.98 * GIB as f64).round() as u64;

    if let Some(sub) = s
        .app
        .settings
        .subscriptions
        .iter_mut()
        .find(|sub| sub.id == "nebula")
    {
        sub.used_bytes = None;
        sub.total_bytes = Some(quota);
        sub.expire_date = None;
        sub.userinfo_synced_at_unix = None;
        sub.usage_sync_error = Some("订阅链接返回 HTTP 403".into());
    }
    let cfg = s.app.settings.usage_estimate_mut(Some("nebula"));
    cfg.quota_bytes = Some(quota);
    cfg.reset_day = 1;
    cfg.calibration = None;

    let mut ledger = TrafficLedger::default();
    for (when, bytes) in [
        (now_unix - 2 * 86_400, 2 * GIB),
        (now_unix - 86_400, 3 * GIB),
        (calibrated_at - 60, local_cycle_bytes - 5 * GIB - post_delta),
    ] {
        ledger.record_delta(
            when,
            TrafficSplitBytes {
                proxy_down: bytes,
                ..Default::default()
            },
            Some("nebula"),
        );
    }
    ledger.calibrate_subscription("nebula", baseline, calibrated_at);
    ledger.record_delta(
        now_unix,
        TrafficSplitBytes {
            proxy_down: post_delta,
            ..Default::default()
        },
        Some("nebula"),
    );
    s.app.traffic_accounting = ledger.summarize_with_settings(now_unix, &s.app.settings);

    if let Some(tokyo) = s.app.proxies.proxies.get("东京 03").cloned() {
        let mut tokyo_mult = tokyo;
        tokyo_mult.name = "东京 03 · 1.5x".into();
        s.app
            .proxies
            .proxies
            .insert("东京 03 · 1.5x".into(), tokyo_mult);
    }
    s.app.connections = ConnectionsSnapshot {
        upload_total: 22 * MIB,
        download_total: 160 * MIB,
        memory: 0,
        connections: vec![
            ConnectionEntry {
                id: "active-1".into(),
                upload: 12 * MIB,
                download: 110 * MIB,
                chains: vec!["东京 03 · 1.5x".into(), "节点选择".into()],
                ..ConnectionEntry::default()
            },
            ConnectionEntry {
                id: "active-2".into(),
                upload: 10 * MIB,
                download: 50 * MIB,
                chains: vec!["洛杉矶 01".into(), "节点选择".into()],
                ..ConnectionEntry::default()
            },
        ],
    };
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
    s.sub_source_edit.clear();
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

fn load_system_hosts_rules_scene(s: &mut UiState, theme: ThemePreference) {
    load_scene(s, Page::Rules, theme, false);
    let prefix = vec![
        meowoo_model::RuleEntry {
            index: 0,
            rule_type: "Domain".into(),
            payload: "api.dev.local".into(),
            proxy: "DIRECT".into(),
            size: 0,
            extra: meowoo_model::RuleExtra::default(),
        },
        meowoo_model::RuleEntry {
            index: 1,
            rule_type: "Domain".into(),
            payload: "db.dev.local".into(),
            proxy: "DIRECT".into(),
            size: 0,
            extra: meowoo_model::RuleExtra::default(),
        },
    ];
    let mut rules = prefix;
    for mut rule in std::mem::take(&mut s.app.rules.rules) {
        rule.index = rules.len();
        rules.push(rule);
    }
    s.app.rules.rules = rules;
    s.app.system_hosts_rule_count = 2;
}

fn load_nomatch_logs_scene(s: &mut UiState, theme: ThemePreference) {
    load_scene(s, Page::Logs, theme, false);
    s.app.log_level_filter = Some(LogLevel::Error);
    s.app.log_search = "不存在的关键词".into();
    s.log_search_edit.replace_text("不存在的关键词");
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
                    UiState::new(initial_state, bridge).with_window_host(host, control_rx)
                });

            vec![
                WindowSpec::from_app("main", main_app)
                    .options(WindowOptions {
                        transparent: true,
                        ..Default::default()
                    })
                    .boxed(),
            ]
        },
    );
}

fn on_window_setup(s: &mut UiState, waker: Waker) {
    if let Some(bridge) = &mut s.bridge
        && let Some(cb) = bridge.on_waker_ready.take()
    {
        cb(Box::new(move || waker()));
    }
    // Notify the resident backend that the main window is now visible so it upgrades
    // from `Hibernate` to `StreamProfile::Full` immediately on window attach.
    if s.bridge.is_some() {
        s.report_main_visible();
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
    if s.backend_disconnected {
        tx.quit();
        return true;
    }
    if s.pending_quit_for_update {
        s.pending_quit_for_update = false;
        s.exiting_window_only = true;
        tx.quit();
        return true;
    }
    let mut changed = backend_changed || control_changed;
    if std::mem::take(&mut s.app.focus_app_update) && s.app.page == Page::Settings {
        tx.scroll_center_in_instant("content-scroll", pages::settings::APP_UPDATE_ROW_KEY);
        changed = true;
    }
    if std::mem::take(&mut s.focus_proxy_group) && s.app.page == Page::Proxies {
        tx.scroll_to_instant("content-scroll", 0.0, 0.0);
        changed = true;
    }
    if s.apply_scene_rate_ticks(clock, tx) {
        changed = true;
    }
    if s.sync_live_uptime() {
        changed = true;
    }
    if s.maybe_auto_dismiss_toast() {
        changed = true;
    }
    if s.should_animate_traffic_wave() {
        if s.advance_traffic_wave(clock) {
            changed = true;
        }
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
        if let Some(bridge) = &s.bridge
            && let Some(cb) = &bridge.on_quit
        {
            cb();
        }
    }
}

fn on_drop_files(st: &mut UiState, files: &[std::path::PathBuf], tx: &mut Tx) {
    if st.saving_subscription()
        || st.sub_delete_id.is_some()
        || st.stats_config_modal_open
        || st.app.sysproxy_takeover.is_some()
        || st.sub_edit_saving
    {
        return;
    }
    let [file] = files else {
        st.show_toast(
            meowoo_model::ToastLevel::Warning,
            "请每次拖入一份订阅配置。",
            None,
        );
        return;
    };
    if st.app.page != Page::Proxies || st.app.proxies.leaf_node_count() > 0 {
        if st.editing_sub_id.is_some() {
            st.show_toast(
                meowoo_model::ToastLevel::Info,
                "请先保存或取消正在编辑的订阅。",
                None,
            );
            return;
        }
        st.go(Page::Settings);
        st.app.add_sub_open = true;
        st.sub_more_id = None;
        tx.scroll_center_in_instant("content-scroll", "sub-add-form");
    }
    pages::subscription_import::import_file(st, file);
}

fn on_key(s: &mut UiState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if s.app.settings.privacy_mode {
        return false;
    }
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
                Page::Proxies if s.chain_editor.is_some() => Some("chain-search"),
                Page::Proxies if s.app.proxies.leaf_node_count() > 0 => Some("px-search"),
                Page::Proxies => None,
                Page::Connections => Some("cx-search"),
                Page::Rules => Some("rule-search"),
                Page::Dns => Some("dns-search"),
                Page::Logs => Some("log-search"),
                Page::Overview | Page::Stats | Page::Settings => None,
            };
            if let Some(key) = target {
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
        if s.sub_delete_id.take().is_some() || s.sub_more_id.take().is_some() {
            return true;
        }
        if s.chain_editor.take().is_some() {
            return true;
        }
        if s.stats_config_modal_open {
            s.close_stats_usage_modal();
            return true;
        }
        if s.app.sysproxy_takeover.is_some() {
            s.dismiss_sysproxy_takeover();
            return true;
        }
        if s.confirm_connections.take().is_some() {
            return true;
        }
        if s.app.page == Page::Settings && s.editing_sub_id.is_some() {
            s.close_subscription_edit();
            return true;
        }
        if (s.app.page == Page::Settings && s.app.add_sub_open)
            || (s.app.page == Page::Proxies
                && s.app.proxies.leaf_node_count() == 0
                && !s.sub_source_edit.text.is_empty())
        {
            s.cancel_subscription_import();
            return true;
        }
        if matches!(s.app.page, Page::Settings | Page::Proxies)
            && s.imported_sub_id.take().is_some()
        {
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
    use meowoo_model::UiCommand;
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
            Some("请粘贴订阅链接、节点分享链接、YAML 内容或输入文件路径")
        );
        assert!(cmd_rx.try_recv().is_err());

        // 2. Non-http(s) URL triggers format error.
        rt.update(|s, _| {
            s.sub_source_edit.replace_text("sub.nebula.cloud/abc");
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
            rt.state.sub_source_edit.text,
            "https://sub.nebula.cloud/api/v1/client?token=demo"
        );
        assert!(rt.state.app.empty_sub_error.is_none());

        // 4. The first submit only requests a preview.
        let (ax, ay) = rt.find("pe-add-btn").expect("add button present");
        rt.pointer_down(ax, ay);
        rt.pointer_up(ax, ay);
        rt.frame(0.30);
        assert!(rt.state.app.sub_importing);
        let UiCommand::PreviewSubscription { request_id, source } =
            cmd_rx.try_recv().expect("preview")
        else {
            panic!("expected preview");
        };
        assert_eq!(source, "https://sub.nebula.cloud/api/v1/client?token=demo");
        assert!(rt.state.sub_source_edit.is_secure());
        assert!(!rt.state.sub_source_edit.is_revealed());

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
        assert_eq!(rt.state.sub_source_edit.text, "/tmp/office.yaml");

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
        assert!(!rt.state.app.sub_importing);
        assert!(rt.state.sub_source_edit.text.is_empty());
        assert!(rt.find("px-empty").is_none());
        assert!(rt.find("px-search").is_some());
        assert!(rt.find("sub-pick-node").is_some());
        assert!(rt.find("sub-success").is_some());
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
}
