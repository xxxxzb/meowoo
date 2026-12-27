use super::*;

#[cfg(unix)]
#[tokio::test]
async fn cold_start_tun_recovery_uses_two_phase_hot_switch_and_retries_transient_tun_apply_failed()
{
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let saved_port = pick_free_port();

    let helper_srv = RestartMockHelper::start(tmp.path()).await;
    helper_srv
        .fail_tun_apply_remaining
        .store(2, Ordering::Release);

    let os_proxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    let settings = AppSettings {
        mixed_port: saved_port,
        last_session_sysproxy_enabled: Some(true),
        last_session_tun_enabled: Some(true),
        last_session_outbound_mode: Some(OutboundMode::Direct),
        ..AppSettings::default()
    };
    save_settings(&dirs, &settings).unwrap();

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&os_proxy),
            helper: helper_srv.bridge(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut active_port = None;
    let mut proxy_state = SystemProxyState::Off;
    let mut tun_state = TunStatus::Off;
    let mut ui_mode = None;
    let mut running = false;
    let mut toasts = Vec::new();
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::ActivePort(p) => active_port = Some(p),
                BackendEvent::SystemProxy(st) => proxy_state = st,
                BackendEvent::Tun(t) => tun_state = t,
                BackendEvent::Config(cfg) => ui_mode = Some(OutboundMode::parse_lenient(&cfg.mode)),
                BackendEvent::CoreStatus(CoreStatus::Running { .. }) => running = true,
                BackendEvent::Toast(t) => toasts.push(t),
                _ => {}
            }
        }
        if running
            && active_port == Some(saved_port)
            && matches!(proxy_state, SystemProxyState::Ours { port } if port == saved_port.get())
            && tun_state == TunStatus::Running
            && ui_mode == Some(OutboundMode::Direct)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(active_port, Some(saved_port));
    assert_eq!(tun_state, TunStatus::Running);
    assert_eq!(
        proxy_state,
        SystemProxyState::Ours {
            port: saved_port.get()
        }
    );
    assert_eq!(ui_mode, Some(OutboundMode::Direct));
    assert_eq!(helper_srv.state.lock().await.mode, "direct");
    assert_eq!(
        *helper_srv.applied_calls.lock().unwrap(),
        vec![
            (saved_port.get(), "direct".to_string(), false),
            (saved_port.get(), "direct".to_string(), true),
            (saved_port.get(), "direct".to_string(), true),
            (saved_port.get(), "direct".to_string(), true),
        ],
        "cold start must run two-phase TUN off -> hot-switch TUN on with backoff retries"
    );
    assert!(
        !toasts
            .iter()
            .any(|t| t.title.contains("已被占用") || t.title.contains("恢复 TUN 模式失败")),
        "recovered cold start must emit zero conflict or TUN failure toasts: {toasts:?}"
    );

    cmd_tx.send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(10), actor)
        .await
        .expect("actor shutdown timeout")
        .expect("actor panic");
    helper_srv.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_settings_defaults_to_rule_startup_inherits_state_and_preserves_sysproxy_on_transient_failure()
 {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let saved_port = pick_free_port();

    std::fs::write(
        &dirs.settings_json,
        format!(r#"{{"theme":"dark","mixed_port":{}}}"#, saved_port.get()),
    )
    .expect("write legacy settings.json");
    let legacy_loaded = crate::load_settings_with_env(&dirs, false, None);
    assert_eq!(legacy_loaded.last_session_outbound_mode, None);
    assert_eq!(legacy_loaded.effective_outbound_mode(), OutboundMode::Rule);
    assert_eq!(legacy_loaded.last_session_tun_enabled, None);
    assert_eq!(legacy_loaded.last_session_sysproxy_enabled, None);

    let helper_srv = RestartMockHelper::start(tmp.path()).await;
    helper_srv
        .seed_running_core(saved_port, OutboundMode::Rule, true)
        .await;
    let os_proxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    os_proxy
        .force_takeover(saved_port.get())
        .expect("seed inherited OS proxy");

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let actor = tokio::spawn(run_backend_with_deps(
        BackendDeps {
            dirs: dirs.clone(),
            settings: legacy_loaded,
            allow_auto_app_update: false,
            sysproxy: Arc::clone(&os_proxy),
            helper: helper_srv.bridge(),
            keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
        cmd_rx,
        ev_tx,
        Arc::new(Mutex::new(None)),
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut active_port = None;
    let mut ui_mode = None;
    let mut running = false;
    while tokio::time::Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                BackendEvent::ActivePort(p) => active_port = Some(p),
                BackendEvent::Config(cfg) => ui_mode = Some(OutboundMode::parse_lenient(&cfg.mode)),
                BackendEvent::CoreStatus(CoreStatus::Running { .. }) => running = true,
                _ => {}
            }
        }
        if running && active_port == Some(saved_port) && ui_mode == Some(OutboundMode::Rule) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(active_port, Some(saved_port));
    assert_eq!(ui_mode, Some(OutboundMode::Rule));
    assert_eq!(helper_srv.state.lock().await.mode, "rule");

    let persisted_after_inherit = crate::load_settings_with_env(&dirs, false, None);
    assert_eq!(
        persisted_after_inherit.last_session_tun_enabled,
        Some(true),
        "startup-inherited active TUN must be persisted to settings.json"
    );
    assert_eq!(
        persisted_after_inherit.last_session_sysproxy_enabled,
        Some(true),
        "startup-inherited active system proxy must be persisted to settings.json"
    );

    cmd_tx.send(UiCommand::Quit).expect("quit");
    tokio::time::timeout(Duration::from_secs(10), actor)
        .await
        .expect("actor shutdown timeout")
        .expect("actor panic");
    helper_srv.shutdown().await;

    let fail_dirs = AppDirs::from_root(tmp.path().join("sysproxy-fail"));
    fail_dirs.ensure_layout().expect("layout");
    let mut fail_settings = AppSettings {
        mixed_port: saved_port,
        last_session_sysproxy_enabled: Some(true),
        ..AppSettings::default()
    };
    save_settings(&fail_dirs, &fail_settings).unwrap();

    struct TransientFailProxy {
        inner: meowoo_platform::InMemorySystemProxy,
        fail_writes: Arc<std::sync::atomic::AtomicBool>,
    }
    impl SystemProxyBackend for TransientFailProxy {
        fn current(&self) -> Result<OsProxySnapshot, SystemProxyError> {
            self.inner.current()
        }
        fn set(&self, host: &str, port: u16, bypass: &[&str]) -> Result<(), SystemProxyError> {
            if self.fail_writes.load(Ordering::Acquire) {
                return Err(SystemProxyError::Command(
                    "transient networksetup failure".into(),
                ));
            }
            self.inner.set(host, port, bypass)
        }
        fn clear(&self, port: u16) -> Result<(), SystemProxyError> {
            if self.fail_writes.load(Ordering::Acquire) {
                return Err(SystemProxyError::Command(
                    "transient networksetup failure".into(),
                ));
            }
            self.inner.clear(port)
        }
        fn is_loopback_endpoint_alive(&self, host: &str, port: u16) -> bool {
            self.inner.is_loopback_endpoint_alive(host, port)
        }
    }

    let fail_writes = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let failing_svc = Arc::new(SystemProxyService::new(TransientFailProxy {
        inner: meowoo_platform::InMemorySystemProxy::new(),
        fail_writes: Arc::clone(&fail_writes),
    }));
    let mut coord = SysproxyCoordinator::new(failing_svc, SystemProxyState::Off);
    coord.restore_when_ready = true;
    let (emit, _ev) = test_emitter();
    let mut machine = CoreMachine::new();
    let _ = step_supervision_running(&mut machine, "0.30.5".into(), Some(1), false);
    coord
        .reconcile_core(&machine.status, saved_port.get(), &emit)
        .await;
    let done = coord
        .done_rx
        .recv()
        .await
        .expect("startup auto-restore completion");
    coord.finish_task(done, &mut fail_settings, &fail_dirs, &emit);

    assert_eq!(
        fail_settings.last_session_sysproxy_enabled,
        Some(true),
        "transient startup sysproxy restore failure must not clear in-memory expectation"
    );
    assert_eq!(
        crate::load_settings_with_env(&fail_dirs, false, None).last_session_sysproxy_enabled,
        Some(true),
        "transient startup sysproxy restore failure must not overwrite settings.json with false"
    );
    assert!(
        coord.desired_enabled_for_persistence(),
        "ApplyAndRestart persistence must still preserve true after transient startup failure"
    );

    fail_writes.store(false, Ordering::Release);
    let intended = coord.toggle_for_core(true, saved_port.get(), &emit);
    persist_session_proxy_expectation_value(&mut fail_settings, intended, &fail_dirs, &emit);
    let done2 = coord.done_rx.recv().await.expect("explicit toggle done");
    coord.finish_task(done2, &mut fail_settings, &fail_dirs, &emit);
    assert_eq!(
        crate::load_settings_with_env(&fail_dirs, false, None).last_session_sysproxy_enabled,
        Some(true)
    );
    let intended_off = coord.toggle_for_core(true, saved_port.get(), &emit);
    assert!(!intended_off);
    persist_session_proxy_expectation_value(&mut fail_settings, intended_off, &fail_dirs, &emit);
    let done3 = coord.done_rx.recv().await.expect("explicit disable done");
    coord.finish_task(done3, &mut fail_settings, &fail_dirs, &emit);
    assert_eq!(
        crate::load_settings_with_env(&fail_dirs, false, None).last_session_sysproxy_enabled,
        Some(false)
    );
    assert!(!coord.desired_enabled_for_persistence());
}
