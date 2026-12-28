use super::*;

#[tokio::test]
async fn failing_dns_strategy_rollback_converges_with_concurrent_settings_mutations() {
    use meowoo_model::{AppState, DnsConfigStrategy, LogLevel, StatsUsageConfig, ThemePreference};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().to_path_buf());
    dirs.ensure_layout().expect("layout");

    // Pre-seed a corrupt active profile so SetDnsStrategy reliably fails validation and
    // triggers a BackendEvent::Settings rollback regardless of whether `meow` is installed.
    let sub_id = "sub-corrupt".to_string();
    std::fs::write(dirs.profile_path(&sub_id), "not: [valid: yaml").expect("write corrupt profile");

    let initial_settings = AppSettings {
        mixed_port: pick_free_port(),
        theme: ThemePreference::Dark,
        dns_strategy: DnsConfigStrategy::Subscription,
        auto_check_app_update: true,
        update_channel: UpdateChannel::Stable,
        log_level: LogLevel::Info,
        subscriptions: vec![SubscriptionMeta {
            id: sub_id.clone(),
            ..Default::default()
        }],
        active_subscription_id: Some(sub_id.clone()),
        ..AppSettings::default()
    };
    save_settings(&dirs, &initial_settings).unwrap();

    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(64);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let waker: SharedWaker = Arc::new(Mutex::new(None));

    let actor_dirs = dirs.clone();
    let actor_hosts = actor_dirs.root.join("isolated-etc-hosts");
    let actor_settings = initial_settings.clone();
    let actor = tokio::spawn(async move {
        run_backend_with_launch(
            BackendLaunch {
                tray_usage: None,
                after_app_update: false,
                dirs: actor_dirs,
                settings: actor_settings,
                allow_auto_app_update: false,
                helper_policy: HelperEndpointPolicy::DisabledForIsolation {
                    reason: "rollback convergence test",
                },
                sysproxy_policy: SystemProxyPolicy::DisabledForIsolation {
                    reason: "rollback convergence test",
                },
                system_hosts_path: actor_hosts,
                on_before_app_update_handoff: None,
                shutdown: CancellationToken::new(),
            },
            cmd_rx,
            ev_tx,
            waker,
        )
        .await;
    });

    let mut ui_app = AppState::default();
    ui_app.settings = initial_settings.clone();

    // Phase 1 (immediate burst): failing SetDnsStrategy queued right ahead of
    // theme, material, usage preferences, SetAutoCheckAppUpdate(false),
    // SetUpdateChannel(Alpha), and SetLogLevel(Debug).
    let mut next_saved = ui_app.settings.clone();
    next_saved.theme = ThemePreference::Light;
    next_saved.window_material = meowoo_model::WindowMaterial::Glass;
    *next_saved.usage_estimate_mut(Some(&sub_id)) = StatsUsageConfig {
        quota_bytes: Some(500 * 1024 * 1024 * 1024),
        reset_day: 5,
        ..StatsUsageConfig::default()
    };

    ui_app.settings.dns_strategy = DnsConfigStrategy::Override;
    ui_app.settings.theme = next_saved.theme;
    ui_app.settings.window_material = next_saved.window_material;
    *ui_app.settings.usage_estimate_mut(Some(&sub_id)) =
        next_saved.usage_estimate_for(Some(&sub_id));
    ui_app.settings.auto_check_app_update = false;
    ui_app.settings.update_channel = UpdateChannel::Alpha;
    ui_app.settings.log_level = LogLevel::Debug;

    cmd_tx
        .try_send(UiCommand::SetDnsStrategy(DnsConfigStrategy::Override))
        .expect("send failing SetDnsStrategy");
    cmd_tx
        .try_send(UiCommand::SetTheme(next_saved.theme))
        .unwrap();
    cmd_tx
        .try_send(UiCommand::SetWindowMaterial(next_saved.window_material))
        .unwrap();
    cmd_tx
        .try_send(usage_save(
            &sub_id,
            &next_saved.usage_estimate_for(Some(&sub_id)),
        ))
        .unwrap();
    cmd_tx
        .try_send(UiCommand::SetAutoCheckAppUpdate(false))
        .expect("send SetAutoCheckAppUpdate");
    cmd_tx
        .try_send(UiCommand::SetUpdateChannel(UpdateChannel::Alpha))
        .expect("send SetUpdateChannel");
    cmd_tx
        .try_send(UiCommand::SetLogLevel(LogLevel::Debug))
        .expect("send SetLogLevel");

    let dl1 = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut saw_rollback_toast = false;
    let mut settings_sync_count = 0usize;
    while tokio::time::Instant::now() < dl1 {
        for ev in drain_events(&ev_rx) {
            if matches!(
                &ev,
                BackendEvent::Toast(t)
                    if t.level == ToastLevel::Error && t.title.contains("应用配置失败")
            ) {
                saw_rollback_toast = true;
            }
            if matches!(&ev, BackendEvent::Settings(_)) {
                settings_sync_count += 1;
            }
            ui_app.apply_event(ev);
        }
        if saw_rollback_toast
            && settings_sync_count >= 5
            && ui_app.settings.log_level == LogLevel::Debug
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(saw_rollback_toast, "expected SetDnsStrategy rollback toast");

    let disk_phase1: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json phase 1"),
    )
    .expect("parse settings.json phase 1");
    assert_eq!(ui_app.settings, disk_phase1);
    assert_eq!(
        ui_app.settings.dns_strategy,
        DnsConfigStrategy::Subscription
    );
    assert_eq!(ui_app.settings.theme, ThemePreference::Light);
    assert_eq!(
        ui_app.settings.window_material,
        meowoo_model::WindowMaterial::Glass
    );
    assert!(
        ui_app
            .settings
            .usage_estimates()
            .eq(next_saved.usage_estimates())
    );
    assert!(!ui_app.settings.auto_check_app_update);
    assert_eq!(ui_app.settings.update_channel, UpdateChannel::Alpha);
    assert_eq!(ui_app.settings.log_level, LogLevel::Debug);

    // Phase 2 (staggered): send failing SetDnsStrategy, observe its rollback event first
    // while theme + material + SetAutoCheckAppUpdate + SetUpdateChannel follow right behind.
    let mut next_saved_2 = ui_app.settings.clone();
    next_saved_2.theme = ThemePreference::System;
    next_saved_2.window_material = meowoo_model::WindowMaterial::Solid;

    let mut phase2_rollback_toast = false;
    let mut phase2_settings_syncs = 0usize;

    ui_app.settings.dns_strategy = DnsConfigStrategy::Override;
    cmd_tx
        .try_send(UiCommand::SetDnsStrategy(DnsConfigStrategy::Override))
        .expect("send staggered failing SetDnsStrategy");
    tokio::time::sleep(Duration::from_millis(25)).await;
    for ev in drain_events(&ev_rx) {
        if matches!(
            &ev,
            BackendEvent::Toast(t)
                if t.level == ToastLevel::Error && t.title.contains("应用配置失败")
        ) {
            phase2_rollback_toast = true;
        }
        if matches!(&ev, BackendEvent::Settings(_)) {
            phase2_settings_syncs += 1;
        }
        ui_app.apply_event(ev);
    }

    ui_app.settings.theme = next_saved_2.theme;
    ui_app.settings.window_material = next_saved_2.window_material;
    ui_app.settings.auto_check_app_update = true;
    ui_app.settings.update_channel = UpdateChannel::Stable;
    cmd_tx
        .try_send(UiCommand::SetTheme(next_saved_2.theme))
        .unwrap();
    cmd_tx
        .try_send(UiCommand::SetWindowMaterial(next_saved_2.window_material))
        .unwrap();
    cmd_tx
        .try_send(UiCommand::SetAutoCheckAppUpdate(true))
        .expect("send staggered SetAutoCheckAppUpdate");
    cmd_tx
        .try_send(UiCommand::SetUpdateChannel(UpdateChannel::Stable))
        .expect("send staggered SetUpdateChannel");

    let dl2 = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < dl2 {
        for ev in drain_events(&ev_rx) {
            if matches!(
                &ev,
                BackendEvent::Toast(t)
                    if t.level == ToastLevel::Error && t.title.contains("应用配置失败")
            ) {
                phase2_rollback_toast = true;
            }
            if matches!(&ev, BackendEvent::Settings(_)) {
                phase2_settings_syncs += 1;
            }
            ui_app.apply_event(ev);
        }
        if phase2_rollback_toast && phase2_settings_syncs >= 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        phase2_rollback_toast && phase2_settings_syncs >= 5,
        "expected phase 2 rollback toast and 5 BackendEvent::Settings syncs, got toast={phase2_rollback_toast}, syncs={phase2_settings_syncs}"
    );

    let disk_phase2: AppSettings = serde_json::from_str(
        &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json phase 2"),
    )
    .expect("parse settings.json phase 2");
    assert_eq!(ui_app.settings, disk_phase2);
    assert_eq!(
        ui_app.settings.dns_strategy,
        DnsConfigStrategy::Subscription
    );
    assert_eq!(ui_app.settings.theme, ThemePreference::System);
    assert_eq!(
        ui_app.settings.window_material,
        meowoo_model::WindowMaterial::Solid
    );
    assert!(ui_app.settings.auto_check_app_update);
    assert_eq!(ui_app.settings.update_channel, UpdateChannel::Stable);

    cmd_tx.try_send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(6), actor)
        .await
        .expect("shutdown timeout")
        .expect("actor panic");
}
