use super::*;

#[test]
fn settings_app_update_renders_all_states_dispatches_commands_and_fits_dark_light_sizes() {
    let release_url = "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0";

    for (theme, size, label) in [
        (ThemePreference::Dark, (1280.0, 820.0), "dark-1280x820"),
        (ThemePreference::Light, (960.0, 640.0), "light-960x640"),
    ] {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
        let bridge = UiBridge {
            command_tx: cmd_tx,
            event_rx: ev_rx,
            on_waker_ready: None,
            on_ready: None,
            on_quit: None,
        };
        let mut app = AppState::demo_fixture(theme, false);
        app.page = Page::Settings;
        let mut rt = Runtime::new(
            UiState::new(app, Some(bridge)),
            shell::view,
            size,
            Env::new(true, 2.0),
        );
        rt.frame(0.0);

        rt.wheel(size.0 * 0.6, size.1 * 0.5, -720.0);
        rt.frame(0.05);

        assert!(
            rt.find("app-update-row").is_some(),
            "{label}: app-update-row missing"
        );
        assert!(
            rt.find("sb-app-update-pill").is_none(),
            "{label}: sidebar pill must stay hidden when Idle"
        );
        let ([rx, _ry, rw, _rh], _) = rt
            .presented("app-update-row")
            .expect("app-update-row presented");
        let ([bx, _by, bw, _bh], _) = rt
            .presented("app-check-update")
            .expect("app-check-update presented");
        assert!(
            bx + bw <= rx + rw + 0.5,
            "{label}: app-check-update overflows app-update-row"
        );

        click_key(&mut rt, "app-check-update", 0.10);
        assert_eq!(
            cmd_rx.try_recv().expect("CheckAppUpdate dispatched"),
            UiCommand::CheckAppUpdate
        );

        click_key(&mut rt, "set-auto-app-update", 0.15);
        assert_eq!(
            cmd_rx.try_recv().expect("SetAutoCheckAppUpdate dispatched"),
            UiCommand::SetAutoCheckAppUpdate(false)
        );
        assert!(!rt.state.app.settings.auto_check_app_update);

        rt.update(|s, _| s.app.app_update = AppUpdateStatus::Checking { manual: true });
        rt.frame(0.20);
        assert!(rt.find("app-update-busy").is_some());
        assert!(rt.find("sb-app-update-pill").is_none());

        rt.update(|s, _| {
            s.app.app_update = AppUpdateStatus::Downloading {
                version: "0.3.0".into(),
                received_bytes: 8_000_000,
                total_bytes: 16_000_000,
            };
        });
        rt.frame(0.25);
        assert!(rt.find("app-update-busy").is_some());
        assert!(rt.find("app-update-progress").is_some());

        rt.update(|s, _| {
            s.app.app_update = AppUpdateStatus::Verifying {
                version: "0.3.0".into(),
            };
        });
        rt.frame(0.30);
        assert!(rt.find("app-update-busy").is_some());

        rt.update(|s, _| {
            s.app.app_update = AppUpdateStatus::ReadyToRestart {
                version: "0.3.0".into(),
                release_url: release_url.into(),
                notes: Some("改进稳定性".into()),
            };
        });
        rt.frame(0.35);
        let ([rx, _ry, rw, _rh], _) = rt
            .presented("app-update-row")
            .expect("app-update-row ready");
        let ([bx, _by, bw, _bh], _) = rt
            .presented("app-restart-update")
            .expect("app-restart-update presented");
        assert!(
            bx + bw <= rx + rw + 0.5,
            "{label}: app-restart-update overflows app-update-row"
        );
        assert!(rt.find("sb-app-update-pill").is_some());
        click_key(&mut rt, "app-restart-update", 0.40);
        assert_eq!(
            cmd_rx
                .try_recv()
                .expect("RestartToApplyAppUpdate dispatched"),
            UiCommand::RestartToApplyAppUpdate
        );

        assert!(cmd_rx.try_recv().is_err());
        let running = rt.state.app.core_status.clone();
        rt.update(|s, _| {
            s.app.core_status = CoreStatus::Upgrading {
                previous: meowoo_model::PreUpgradeCore::Alive(Default::default()),
                from_version: "0.30.0".into(),
                to_version: "0.31.0".into(),
                stage: UpgradeStage::Downloading,
            };
        });
        rt.frame(0.42);
        assert!(rt.find("app-restart-update").is_none());
        assert!(rt.find("app-update-busy").is_some());
        rt.update(|s, _| s.app.core_status = running);

        rt.update(|s, _| {
            s.app.app_update = AppUpdateStatus::ManualDownloadRequired {
                version: "0.3.0".into(),
                release_url: release_url.into(),
                reason: ManualUpdateReason::AppTranslocation,
                notes: None,
            };
        });
        rt.frame(0.45);
        assert!(rt.find("sb-app-update-pill").is_some());
        click_key(&mut rt, "app-manual-download", 0.50);
        assert_eq!(
            cmd_rx.try_recv().expect("OpenAppReleasePage dispatched"),
            UiCommand::OpenAppReleasePage(release_url.into())
        );

        rt.update(|s, _| {
            s.app.app_update = AppUpdateStatus::Failed {
                stage: AppUpdateFailureStage::Verify,
                reason: "签名校验失败".into(),
                retryable: true,
            };
        });
        rt.frame(0.55);
        assert!(rt.find("sb-app-update-pill").is_none());
        click_key(&mut rt, "app-retry-update", 0.60);
        assert_eq!(
            cmd_rx.try_recv().expect("CheckAppUpdate retry dispatched"),
            UiCommand::CheckAppUpdate
        );
    }
}

#[test]
fn changing_core_channel_hides_old_upgrade_and_ignores_late_results() {
    let (mut rt, commands) = make_runtime(Page::Settings);
    let stable = CoreUpdateInfo {
        latest_version: "0.31.0".into(),
        channel: UpdateChannel::Stable,
        compatibility: meowoo_model::CompatibilityStatus::Supported,
        is_newer: true,
    };
    rt.update(|state, _| {
        state
            .app
            .apply_event(BackendEvent::CoreUpdateChecked(stable.clone()))
    });
    rt.wheel(640.0, 400.0, -1000.0);
    rt.frame(0.1);
    rt.frame(1.2);
    assert!(rt.find("core-upgrade").is_some());
    click_key(&mut rt, "ch-alpha", 1.3);
    assert_eq!(
        commands.try_recv().unwrap(),
        UiCommand::SetUpdateChannel(UpdateChannel::Alpha)
    );
    assert!(rt.state.app.core_update.is_none());
    rt.update(|state, _| {
        state
            .app
            .apply_event(BackendEvent::CoreUpdateChecking(true));
        state
            .app
            .apply_event(BackendEvent::CoreUpdateChecked(stable.clone()));
    });
    rt.frame(1.5);
    assert!(rt.find("core-check-busy").is_some());
    assert!(rt.find("core-upgrade").is_none());
    rt.update(|state, _| {
        state
            .app
            .apply_event(BackendEvent::Settings(Box::default()))
    });
    rt.frame(1.7);
    assert!(rt.find("core-check-update").is_some());
    assert!(rt.find("core-upgrade").is_none());
}

#[test]
fn settings_core_upgrade_row_matches_app_update_layout_and_keeps_check_visible() {
    let newer = CoreUpdateInfo {
        latest_version: "0.31.0".into(),
        channel: UpdateChannel::Stable,
        compatibility: meowoo_model::CompatibilityStatus::Supported,
        is_newer: true,
    };

    // `full` runs the whole state matrix once (theme-independent stages) on the default size;
    // the second configuration only re-checks the layout-critical states at the minimum size so
    // this test does not add enough parallel render load to skew wall-clock timing assertions
    // in the rest of the suite.
    for (theme, size, label, full) in [
        (
            ThemePreference::Dark,
            (1280.0, 820.0),
            "dark-1280x820",
            true,
        ),
        (
            ThemePreference::Light,
            (960.0, 640.0),
            "light-960x640",
            false,
        ),
    ] {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (_ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(32);
        let bridge = UiBridge {
            command_tx: cmd_tx,
            event_rx: ev_rx,
            on_waker_ready: None,
            on_ready: None,
            on_quit: None,
        };
        let mut app = AppState::demo_fixture(theme, false);
        app.page = Page::Settings;
        let mut rt = Runtime::new(
            UiState::new(app, Some(bridge)),
            shell::view,
            size,
            Env::new(theme == ThemePreference::Dark, 2.0),
        );
        rt.frame(0.0);
        rt.wheel(size.0 * 0.6, size.1 * 0.5, -720.0);
        rt.frame(0.05);

        assert!(
            rt.find("set-core-card").is_none(),
            "{label}: separate set-core-card should be merged into set-app-update-card"
        );
        let ([cx, cy, cw, ch], _) = rt
            .presented("set-app-update-card")
            .expect("merged card presented");
        for row_key in ["app-update-row", "core-update-row"] {
            let ([rx, ry, rw, rh], _) = rt
                .presented(row_key)
                .unwrap_or_else(|| panic!("{label}: {row_key} presented"));
            assert!(
                cx - 0.5 <= rx && rx + rw <= cx + cw + 0.5,
                "{label}: {row_key} x-bounds outside merged card"
            );
            assert!(
                cy - 0.5 <= ry && ry + rh <= cy + ch + 0.5,
                "{label}: {row_key} y-bounds outside merged card"
            );
        }
        assert!(
            rt.find("core-check-update").is_some(),
            "{label}: check button"
        );
        assert!(rt.find("core-upgrade").is_none(), "{label}: no upgrade yet");
        assert!(rt.find("core-upgrade-progress").is_none());

        rt.update(|s, _| s.app.core_update_checking = true);
        rt.frame(0.08);
        assert!(
            rt.find("core-upgrade-progress").is_some(),
            "{label}: checking progress bar"
        );
        assert!(
            rt.find("core-upgrade-shimmer").is_some(),
            "{label}: checking shimmer"
        );
        assert!(
            rt.find("core-check-busy").is_some(),
            "{label}: checking busy tag"
        );
        assert!(
            rt.find("core-check-update").is_none(),
            "{label}: check button replaced while checking"
        );
        assert!(
            texts_under_key(&rt, "core-update-row")
                .iter()
                .any(|t| t.contains("正在检查 meow-rs 新版本")),
            "{label}: checking subtitle"
        );

        rt.update(|s, _| {
            s.app.core_update_checking = false;
            s.app.core_update = Some(CoreUpdateInfo {
                latest_version: "0.30.0".into(),
                channel: UpdateChannel::Stable,
                compatibility: meowoo_model::CompatibilityStatus::Supported,
                is_newer: false,
            });
        });
        rt.frame(0.09);
        assert!(
            rt.find("core-upgrade-progress").is_none(),
            "{label}: checking progress cleared"
        );
        assert!(
            texts_under_key(&rt, "core-update-row")
                .iter()
                .any(|t| t.contains("当前已是最新正式版")),
            "{label}: up-to-date subtitle"
        );

        rt.update(|s, _| s.app.core_update = Some(newer.clone()));
        // Settle the row's slide-in transition first, so the bounds below describe the resting
        // layout rather than an intermediate animation frame.
        rt.frame(0.10);
        rt.frame(1.20);
        for key in ["core-check-update", "core-upgrade"] {
            let ([bx, by, bw, bh], _) = rt
                .presented(key)
                .unwrap_or_else(|| panic!("{label}: {key} presented"));
            let ([rx, ry, rw, rh], _) = rt.presented("core-update-row").expect("row");
            // `presented` reports the row's content box; on a settled frame every control must
            // fit inside it, so a real horizontal overflow fails instead of hiding in a tolerance.
            assert!(
                bx + bw <= rx + rw + 0.5,
                "{label}: {key} overflows row: btn=({bx},{by},{bw},{bh}) row=({rx},{ry},{rw},{rh})"
            );
            assert!(
                ry <= by && by + bh <= ry + rh + 0.5,
                "{label}: {key} outside row"
            );
        }
        if full {
            click_key(&mut rt, "core-check-update", 0.10);
            assert_eq!(
                cmd_rx.try_recv().expect("CheckCoreUpdate dispatched"),
                UiCommand::CheckCoreUpdate
            );
            click_key(&mut rt, "core-upgrade", 0.10);
            assert_eq!(
                cmd_rx.try_recv().expect("StartCoreUpgrade dispatched"),
                UiCommand::StartCoreUpgrade {
                    version: "0.31.0".into(),
                    channel: UpdateChannel::Stable,
                }
            );
        }

        rt.update(|s, _| {
            s.app.core_status = CoreStatus::Upgrading {
                previous: meowoo_model::PreUpgradeCore::Alive(Default::default()),
                from_version: "0.30.0".into(),
                to_version: "0.31.0".into(),
                stage: UpgradeStage::Downloading,
            };
            s.app.core_upgrade_progress = Some((8_400_000, 24_500_000));
        });
        rt.frame(0.20);
        assert!(
            rt.find("core-upgrade-progress").is_some(),
            "{label}: progress"
        );
        assert!(
            rt.find("core-upgrade-shimmer").is_none(),
            "{label}: determinate"
        );
        assert!(rt.find("core-upgrade-busy").is_some(), "{label}: busy tag");
        assert!(
            rt.find("core-upgrade").is_none(),
            "{label}: no upgrade while busy"
        );

        rt.update(|s, _| s.app.core_upgrade_progress = Some((8_400_000, 0)));
        rt.frame(0.25);
        assert!(
            rt.find("core-upgrade-shimmer").is_some(),
            "{label}: shimmer"
        );

        if full {
            for stage in [
                UpgradeStage::Verifying,
                UpgradeStage::Extracting,
                UpgradeStage::Validating,
                UpgradeStage::Authorizing,
                UpgradeStage::Restarting,
                UpgradeStage::HealthChecking,
            ] {
                rt.update(|s, _| {
                    if let CoreStatus::Upgrading { stage: st, .. } = &mut s.app.core_status {
                        *st = stage;
                    }
                    s.app.core_upgrade_progress = None;
                });
                rt.frame(0.10);
                assert!(
                    rt.find("core-upgrade-progress").is_some(),
                    "{label}: progress in {stage:?}"
                );
            }
        }
        rt.update(|s, _| {
            s.app.core_status = CoreStatus::Running {
                version: "0.31.0".into(),
                pid: Some(7),
                started_at_unix: 1,
                under_helper: false,
            };
            s.app.core_update = None;
        });
        rt.frame(0.10);
        assert!(
            rt.find("core-upgrade-progress").is_none(),
            "{label}: settled"
        );
        assert!(
            rt.find("core-check-update").is_some(),
            "{label}: check back"
        );

        if full {
            rt.update(|s, _| {
                s.app.core_status = CoreStatus::RollingBack {
                    to_version: "0.30.0".into(),
                    reason: "timeout".into(),
                };
            });
            rt.frame(0.10);
            assert!(
                rt.find("core-upgrade-progress").is_some(),
                "{label}: rollback"
            );
        }
    }
}

#[test]
fn returning_to_settings_after_update_centers_once_without_stealing_later_scrolls() {
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Settings;
    app.focus_app_update = true;
    app.app_update_confirmed = true;
    let mut rt = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    rt.update(|s, tx| {
        crate::on_poll(s, 0.01, tx);
    });
    rt.frame(1.0 / 60.0);
    let ([_, y, _, h], _) = rt.presented("app-update-row").unwrap();
    assert!(y >= TOOLBAR_HEIGHT && y + h <= 640.0, "update row at y={y}");
    assert!(
        texts_under_key(&rt, "app-update-row")
            .iter()
            .any(|s| s == "应用已更新")
    );
    rt.update(|s, _| {
        s.app
            .apply_event(BackendEvent::AppUpdateStatus(AppUpdateStatus::Checking {
                manual: true,
            }))
    });
    rt.frame(1.01);
    assert!(!rt.state.app.app_update_confirmed);
    rt.wheel(640.0, 400.0, 1200.0);
    for i in 61..=120 {
        let t = f64::from(i) / 60.0;
        rt.update(|s, tx| {
            crate::on_poll(s, t, tx);
        });
        rt.frame(t);
    }
    let ([_, y, _, _], _) = rt.presented("app-update-row").unwrap();
    assert!(y > 640.0, "unexpected focus after scrolling away at y={y}");
}

#[test]
fn sidebar_app_update_pill_fits_960x640_and_navigates_to_settings() {
    let (cmd_tx, _cmd_rx) = mpsc::sync_channel::<UiCommand>(16);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(16);
    let bridge = UiBridge {
        command_tx: cmd_tx,
        event_rx: ev_rx,
        on_waker_ready: None,
        on_ready: None,
        on_quit: None,
    };
    let mut app = AppState::demo_fixture(ThemePreference::Dark, false);
    app.page = Page::Overview;
    app.app_update = AppUpdateStatus::ReadyToRestart {
        version: "0.3.0".into(),
        release_url: "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0".into(),
        notes: None,
    };
    let mut rt = Runtime::new(
        UiState::new(app, Some(bridge)),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);

    let ([px, py, pw, ph], _) = rt
        .presented("sb-app-update-pill")
        .expect("sb-app-update-pill rendered");
    assert!(
        px >= 0.0 && px + pw <= 224.0 && py + ph <= 640.0,
        "sb-app-update-pill out of sidebar bounds at 960x640: [{px}, {py}, {pw}, {ph}]"
    );

    assert!(
        texts_under_key(&rt, "sidebar-panel")
            .iter()
            .all(|t| !t.contains("meow-rs")),
        "sidebar must not show the core version"
    );

    click_key(&mut rt, "sb-app-update-pill", 0.05);
    assert_eq!(rt.state.app.page, Page::Settings);
    for i in 1..=60 {
        rt.frame(0.05 + f64::from(i) / 60.0);
    }
    let ([_, ry, _, rh], _) = rt
        .presented("app-update-row")
        .expect("app-update-row presented");
    let viewport_center_y = (TOOLBAR_HEIGHT + 640.0) * 0.5;
    let row_center_y = ry + rh * 0.5;
    assert!(
        ry >= TOOLBAR_HEIGHT - 1.0 && ry + rh <= 641.0,
        "pill must scroll Settings to app-update-row, got y={ry} h={rh}"
    );
    assert!(
        (row_center_y - viewport_center_y).abs() <= 40.0,
        "pill must center app-update-row (center={row_center_y}) near viewport center ({viewport_center_y}), not row 3 of the merged card"
    );
    assert!(
        rt.presented("app-restart-update").is_some(),
        "app-restart-update action button must be visible after pill scroll"
    );

    ev_tx
        .send(BackendEvent::RequestAppQuitForUpdate)
        .expect("send quit for update");
    rt.state.drain_backend_events();
    assert!(rt.state.pending_quit_for_update);
}

#[test]
fn settings_core_up_to_date_matches_app_update_green_and_formats_non_semver_tags() {
    use crate::SCENES;
    use meowoo_model::CompatibilityStatus;

    for (scene_name, dark) in [
        ("settings-core-alpha-uptodate", true),
        ("settings-core-alpha-uptodate-light", false),
    ] {
        let pal = Palette::for_mode(dark);
        let init = SCENES
            .iter()
            .find(|(name, _)| *name == scene_name)
            .map(|(_, f)| *f)
            .unwrap_or_else(|| panic!("missing scene {scene_name}"));
        for size in [(960.0, 640.0), (1280.0, 820.0)] {
            let mut rt = Runtime::new(
                UiState::new(AppState::default(), None),
                shell::view,
                size,
                Env::new(dark, 2.0),
            );
            rt.update(|s, _| init(s));
            rt.frame(0.0);
            rt.wheel(size.0 * 0.6, size.1 * 0.5, -720.0);
            rt.frame(0.05);

            let ([rx, ry, rw, rh], _) = rt
                .presented("core-update-row")
                .unwrap_or_else(|| panic!("{scene_name} {size:?}: core-update-row missing"));
            let texts = texts_under_key(&rt, "core-update-row");
            assert!(
                texts.iter().any(|t| t == "v0.31.3-alpha+d0ab7e4"),
                "{scene_name} {size:?}: expected version badge, got {texts:?}"
            );
            assert!(
                texts.iter().any(|t| t == "未验证版本"),
                "{scene_name} {size:?}: expected 未验证版本 pill, got {texts:?}"
            );
            assert!(
                texts.iter().any(|t| t == "当前已是最新 Alpha 版"),
                "{scene_name} {size:?}: expected Alpha up-to-date copy, got {texts:?}"
            );

            let sub_el = rt
                .elements()
                .into_iter()
                .find(|el| el.text.as_deref() == Some("当前已是最新 Alpha 版"))
                .expect("alpha up-to-date subtitle");
            assert_eq!(sub_el.text_color, Some(pal.good_ink));

            let pill_el = rt
                .elements()
                .into_iter()
                .find(|el| el.text.as_deref() == Some("未验证版本"))
                .expect("unverified pill");
            assert_eq!(pill_el.text_color, Some(pal.warn_ink));

            for el in rt.elements() {
                if let Some(txt) = el.text.as_deref()
                    && matches!(
                        txt,
                        "meow-rs"
                            | "v0.31.3-alpha+d0ab7e4"
                            | "未验证版本"
                            | "当前已是最新 Alpha 版"
                    )
                {
                    assert!(
                        el.rect[0] >= rx - 0.5 && el.rect[0] + el.rect[2] <= rx + rw + 0.5,
                        "{scene_name} {size:?}: '{txt}' overflows row: el={:?} row=({rx},{ry},{rw},{rh})",
                        el.rect
                    );
                }
            }
        }
    }

    let (mut rt, _) = make_runtime(Page::Settings);
    rt.update(|s, _| {
        s.app.select_update_channel(UpdateChannel::Alpha);
        s.app
            .apply_event(BackendEvent::CoreStatus(CoreStatus::Upgrading {
                previous: meowoo_model::PreUpgradeCore::Alive(Default::default()),
                from_version: "0.30.0".into(),
                to_version: "Prerelease-Alpha".into(),
                stage: UpgradeStage::Downloading,
            }));
    });
    rt.wheel(640.0, 400.0, -720.0);
    rt.frame(0.05);
    let dl_texts = texts_under_key(&rt, "core-update-row");
    assert!(
        dl_texts
            .iter()
            .any(|t| t.contains("Prerelease-Alpha") && !t.contains("vPrerelease-Alpha")),
        "downloading non-SemVer tag must omit bogus v prefix: {dl_texts:?}"
    );

    rt.update(|s, _| {
        s.app
            .apply_event(BackendEvent::CoreUpdateChecked(CoreUpdateInfo {
                latest_version: "0.31.3-alpha+d0ab7e4".into(),
                channel: UpdateChannel::Alpha,
                compatibility: CompatibilityStatus::UnverifiedHigher,
                is_newer: false,
            }));
        s.app
            .apply_event(BackendEvent::CoreStatus(CoreStatus::Running {
                version: "0.31.3-alpha+d0ab7e4".into(),
                pid: Some(777),
                started_at_unix: 100,
                under_helper: true,
            }));
    });
    rt.frame(0.10);
    let done_texts = texts_under_key(&rt, "core-update-row");
    assert!(done_texts.iter().any(|t| t == "v0.31.3-alpha+d0ab7e4"));
    assert!(done_texts.iter().any(|t| t == "当前已是最新 Alpha 版"));
    assert!(done_texts.iter().any(|t| t == "未验证版本"));

    rt.update(|s, _| {
        s.app.core_update = Some(CoreUpdateInfo {
            latest_version: "Prerelease-Alpha".into(),
            channel: UpdateChannel::Alpha,
            compatibility: CompatibilityStatus::UnverifiedHigher,
            is_newer: true,
        });
    });
    rt.frame(0.15);
    let offer_texts = texts_under_key(&rt, "core-update-row");
    assert!(
        offer_texts.iter().any(|t| t == "发现 Prerelease-Alpha"),
        "non-SemVer pill must not prepend v: {offer_texts:?}"
    );
    assert!(
        offer_texts.iter().all(|t| !t.contains("vPrerelease-Alpha")),
        "must never render vPrerelease-Alpha: {offer_texts:?}"
    );
    assert!(
        offer_texts.iter().all(|t| t != "未验证版本"),
        "未验证版本 pill yields to 发现 pill when newer version is offered: {offer_texts:?}"
    );

    rt.update(|s, _| {
        s.app.core_update = None;
    });
    rt.frame(0.20);
    rt.frame(1.20);
    let idle_texts = texts_under_key(&rt, "core-update-row");
    assert!(
        idle_texts
            .iter()
            .any(|t| t.contains("升级内核时连接会短暂中断"))
    );
    assert!(idle_texts.iter().any(|t| t == "未验证版本"));
    let idle_sub = rt
        .elements()
        .into_iter()
        .find(|el| {
            el.text
                .as_deref()
                .is_some_and(|s| s.contains("升级内核时连接会短暂中断"))
        })
        .expect("idle subtitle");
    assert_eq!(idle_sub.text_color, Some(Palette::dark().ink3));

    rt.update(|s, _| {
        s.app.core_status = CoreStatus::RollingBack {
            to_version: "Prerelease-Alpha".into(),
            reason: "健康检查超时".into(),
        };
    });
    rt.frame(1.30);
    let rb_texts = texts_under_key(&rt, "core-update-row");
    assert!(
        rb_texts
            .iter()
            .any(|t| t.contains("回滚至 Prerelease-Alpha") && !t.contains("vPrerelease-Alpha")),
        "rollback text must omit bogus v prefix on non-SemVer tags: {rb_texts:?}"
    );
}

#[test]
fn app_update_shows_recovery_until_both_switches_have_a_confirmed_state() {
    use meowoo_model::UpdateRestore;
    let mut app = AppState::default();
    app.update_restore = UpdateRestore::Restoring;
    let mut rt = Runtime::new(
        UiState::new(app, None),
        shell::view,
        (960.0, 640.0),
        Env::new(true, 2.0),
    );
    rt.frame(0.0);
    assert!(rt.find("tb-update-restore").is_some());
    assert!(rt.find("tb-tun").is_none() && rt.find("tb-sysproxy").is_none());
    rt.update(|s, _| {
        s.app
            .apply_event(BackendEvent::UpdateRestore(UpdateRestore::Reconnecting))
    });
    rt.frame(0.05);
    assert!(
        texts_under_key(&rt, "tb-update-restore")
            .iter()
            .any(|text| text.contains("正在重连内核 · 端口 7890"))
    );
    rt.update(|s, _| {
        s.app
            .apply_event(BackendEvent::UpdateRestore(UpdateRestore::WaitingForPort))
    });
    rt.frame(0.1);
    assert!(
        texts_under_key(&rt, "tb-update-restore")
            .iter()
            .any(|text| text.contains("等待端口 7890 释放"))
    );
    rt.update(|s, _| {
        s.app.apply_event(BackendEvent::Tun(TunStatus::Running));
        s.app
            .apply_event(BackendEvent::SystemProxy(SystemProxyState::Ours {
                port: 7890,
            }));
        s.app
            .apply_event(BackendEvent::UpdateRestore(UpdateRestore::Idle));
    });
    rt.frame(0.3);
    rt.frame(1.0);
    assert!(rt.find("tb-update-restore").is_none());
    assert!(switch_checked(&rt, "tb-sysproxy") && switch_checked(&rt, "tb-tun"));
}

#[test]
fn download_totals_control_app_and_core_labels_and_progress_independently() {
    let (mut rt, _rx) = make_runtime(Page::Settings);
    for (time, app_total, core_total) in [(0.1, 0, 4096), (0.6, 4096, 0)] {
        rt.update(|s, _| {
            s.app.app_update = AppUpdateStatus::Downloading {
                version: "2.4".into(),
                received_bytes: 512,
                total_bytes: app_total,
            };
            s.app.core_status = CoreStatus::Upgrading {
                previous: meowoo_model::PreUpgradeCore::Alive(Default::default()),
                from_version: "0.30.0".into(),
                to_version: "0.31.0".into(),
                stage: UpgradeStage::Downloading,
            };
            s.app.core_upgrade_progress = Some((1024, core_total));
        });
        rt.frame(time);
        for (row, shimmer, prefix, received, total) in [
            (
                "app-update-row",
                "app-update-shimmer",
                "正在后台下载 v2.4",
                512,
                app_total,
            ),
            (
                "core-update-row",
                "core-upgrade-shimmer",
                "正在下载新内核 v0.31.0",
                1024,
                core_total,
            ),
        ] {
            use meowoo_model::format::format_bytes;
            let size = if total == 0 {
                "未知大小".to_string()
            } else {
                format_bytes(total)
            };
            assert!(
                texts_under_key(&rt, row)
                    .contains(&format!("{prefix}（{} / {size}）", format_bytes(received)))
            );
            assert_eq!(rt.find(shimmer).is_some(), total == 0, "{row}");
        }
    }
}
