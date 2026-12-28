use super::*;

/// Reusable isolated helper fixture: real `meow` core supervised through the real helper
/// protocol over a temp Unix socket, plus a peer-authenticated API proxy. Used by the
/// session-fidelity restart regressions so each scenario does not re-declare 200 lines.
#[cfg(unix)]
struct SessionHelperFixture {
    socket: PathBuf,
    installed: Arc<std::sync::atomic::AtomicBool>,
    cancel: CancellationToken,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

#[cfg(unix)]
impl SessionHelperFixture {
    async fn start(tmp: &std::path::Path, meow_bin: PathBuf) -> Self {
        use meowoo_helper_proto::{
            HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
            encode_response,
        };
        use std::sync::atomic::AtomicBool;
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        let helper_dirs = AppDirs::from_root(tmp.join("helper-root"));
        helper_dirs.ensure_layout().expect("helper layout");
        let helper_secret = ensure_secret_file(&helper_dirs).expect("helper secret");
        let socket = tmp.join("helper.sock");
        let api_sock = tmp.join("helper-api.sock");
        let installed = Arc::new(AtomicBool::new(true));
        let tun_enabled = Arc::new(AtomicBool::new(false));
        let core: Arc<tokio::sync::Mutex<Option<ManagedCore>>> =
            Arc::new(tokio::sync::Mutex::new(None));
        let cancel = CancellationToken::new();

        let mut tasks = vec![spawn_mock_helper_api_proxy(
            api_sock.clone(),
            helper_dirs.control_sock.clone(),
            helper_secret,
            cancel.clone(),
        )];

        let listener = tokio::net::UnixListener::bind(&socket).expect("bind session helper sock");
        let srv_installed = Arc::clone(&installed);
        let srv_tun = Arc::clone(&tun_enabled);
        let srv_core = Arc::clone(&core);
        let srv_dirs = helper_dirs;
        let srv_api = api_sock;
        let srv_cancel = cancel.clone();
        tasks.push(tokio::spawn(async move {
            let status =
                |running: bool, pid: Option<u32>, tun: bool, api: &std::path::Path| HelperStatus {
                    protocol_version: PROTOCOL_VERSION,
                    core_running: running,
                    core_version: Some("0.30.0".into()),
                    core_pid: pid,
                    tun_enabled: tun,
                    restart_count: 0,
                    gave_up: false,
                    control_socket_path: Some(api.display().to_string()),
                };
            loop {
                tokio::select! {
                    _ = srv_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        if !srv_installed.load(Ordering::Acquire) {
                            continue;
                        }
                        let tun_flag = Arc::clone(&srv_tun);
                        let core = Arc::clone(&srv_core);
                        let dirs = srv_dirs.clone();
                        let api = srv_api.clone();
                        let meow_bin = meow_bin.clone();
                        tokio::spawn(async move {
                            let (r, mut w) = stream.into_split();
                            let mut reader = BufReader::new(r);
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let resp = match decode_request(line.as_bytes()) {
                                Ok(HelperRequest::Ping | HelperRequest::Status) => {
                                    let mut guard = core.lock().await;
                                    let running = match guard.as_mut() {
                                        Some(c) => matches!(c.try_wait(), Ok(None)),
                                        None => false,
                                    };
                                    if !running {
                                        *guard = None;
                                        tun_flag.store(false, Ordering::Release);
                                    }
                                    HelperResponse::Ok {
                                        status: status(
                                            running,
                                            guard.as_ref().and_then(ManagedCore::pid),
                                            tun_flag.load(Ordering::Acquire) && running,
                                            &api,
                                        ),
                                    }
                                }
                                Ok(HelperRequest::ApplyCore {
                                    config_yaml,
                                    tun_enabled,
                                }) => {
                                    // Strip `tun:` so the unprivileged real `meow` starts cleanly.
                                    let mut parsed: serde_json::Value =
                                        serde_saphyr::from_str(&config_yaml).unwrap();
                                    if let Some(obj) = parsed.as_object_mut() {
                                        obj.remove("tun");
                                    }
                                    let safe_yaml = serde_saphyr::to_string(&parsed).unwrap();
                                    let mut guard = core.lock().await;
                                    let running = match guard.as_mut() {
                                        Some(c) => matches!(c.try_wait(), Ok(None)),
                                        None => false,
                                    };
                                    if running {
                                        let secret = std::fs::read_to_string(&dirs.secret_file)
                                            .unwrap_or_default()
                                            .trim()
                                            .to_string();
                                        let c = CoreClient::new(
                                            ControlEndpoint::Unix(dirs.control_sock.clone()),
                                            Some(secret),
                                        );
                                        let _ = c.reload_config_yaml(&safe_yaml).await;
                                    } else {
                                        atomic_write_private(
                                            &dirs.config_yaml,
                                            safe_yaml.as_bytes(),
                                        )
                                        .unwrap();
                                        let child =
                                            ManagedCore::spawn(&meow_bin, &dirs).unwrap();
                                        let deadline = std::time::Instant::now()
                                            + Duration::from_secs(5);
                                        while !dirs.control_sock.exists()
                                            && std::time::Instant::now() < deadline
                                        {
                                            tokio::time::sleep(Duration::from_millis(25)).await;
                                        }
                                        *guard = Some(child);
                                    }
                                    tun_flag.store(tun_enabled, Ordering::Release);
                                    HelperResponse::Ok {
                                        status: status(
                                            true,
                                            guard.as_ref().and_then(ManagedCore::pid),
                                            tun_enabled,
                                            &api,
                                        ),
                                    }
                                }
                                Ok(HelperRequest::StopCore) => {
                                    if let Some(mut c) = core.lock().await.take() {
                                        c.stop_gracefully().await;
                                    }
                                    tun_flag.store(false, Ordering::Release);
                                    HelperResponse::Ok {
                                        status: status(false, None, false, &api),
                                    }
                                }
                                _ => HelperResponse::Error {
                                    code: "bad_request".into(),
                                    message: "unsupported".into(),
                                },
                            };
                            let encoded = encode_response(&resp).unwrap();
                            let _ = w.write_all(&encoded).await;
                            let _ = w.flush().await;
                        });
                    }
                }
            }
            if let Some(mut c) = srv_core.lock().await.take() {
                c.stop_gracefully().await;
            }
        }));

        Self {
            socket,
            installed,
            cancel,
            tasks,
        }
    }

    fn bridge(&self) -> HelperBridge<SessionMockInstaller> {
        HelperBridge::new(
            HelperEndpointPolicy::IsolatedOverride(self.socket.clone()),
            Arc::new(SessionMockInstaller {
                installed: Arc::clone(&self.installed),
            }),
            true,
        )
    }

    async fn shutdown(self) {
        self.cancel.cancel();
        for t in self.tasks {
            let _ = tokio::time::timeout(Duration::from_secs(8), t).await;
        }
    }
}

/// Session fidelity across the three real restart paths: cold open, app restart, and
/// app-update restart. Each scenario must come back on the SAME saved mixed port with the
/// SAME desired TUN and system-proxy state as the previous session.
#[cfg(unix)]
#[tokio::test]
async fn live_backend_session_port_tun_and_sysproxy_survive_open_restart_and_update_restart() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let Ok(real_meow) = CoreStore::new(dirs.clone(), None).resolve_binary() else {
        eprintln!("skipping session fidelity test: no meow binary installed");
        return;
    };
    let real_meow = std::fs::canonicalize(&real_meow).unwrap_or(real_meow);
    let fixture = SessionHelperFixture::start(tmp.path(), real_meow).await;
    let saved_port = pick_free_port();

    // Shared in-memory OS proxy so the state survives "restarts" like the real OS does.
    let os_proxy = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));

    /// Runs one backend session until `probe` is satisfied, then quits it cleanly.
    async fn run_session(
        dirs: &AppDirs,
        settings: AppSettings,
        os_proxy: Arc<SystemProxyService<meowoo_platform::InMemorySystemProxy>>,
        helper: HelperBridge<SessionMockInstaller>,
        enable_tun_and_proxy: bool,
    ) -> (Port, SystemProxyState, bool, OutboundMode, Vec<ToastNotice>) {
        let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(32);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let actor = tokio::spawn(run_backend_with_deps(
            BackendDeps {
                dirs: dirs.clone(),
                settings,
                allow_auto_app_update: false,
                sysproxy: os_proxy,
                helper,
                keychain: Arc::new(PlatformKeychain),
                intervals: BackendIntervals::PRODUCTION,
                on_before_app_update_handoff: None,
                shutdown: CancellationToken::new(),
            },
            cmd_rx,
            ev_tx,
            Arc::new(Mutex::new(None)),
        ));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut port = None;
        let mut proxy = SystemProxyState::Off;
        let mut tun_active = false;
        let mut running = false;
        let mut observed_mode = OutboundMode::Rule;
        let mut toasts = Vec::new();
        let mut toggled = !enable_tun_and_proxy;
        while tokio::time::Instant::now() < deadline {
            while let Ok(ev) = ev_rx.try_recv() {
                match ev {
                    BackendEvent::ActivePort(p) => port = Some(p),
                    BackendEvent::SystemProxy(st) => proxy = st,
                    BackendEvent::Tun(TunStatus::Running) => tun_active = true,
                    BackendEvent::Tun(TunStatus::Off) => tun_active = false,
                    BackendEvent::CoreStatus(CoreStatus::Running { .. }) => running = true,
                    BackendEvent::Config(cfg) => {
                        observed_mode = OutboundMode::parse_lenient(&cfg.mode);
                    }
                    BackendEvent::Toast(t) => toasts.push(t),
                    _ => {}
                }
            }
            if !toggled && running {
                cmd_tx.try_send(UiCommand::ToggleTun).expect("tun on");
                cmd_tx
                    .try_send(UiCommand::ToggleSystemProxy)
                    .expect("proxy on");
                cmd_tx
                    .try_send(UiCommand::SetMode(OutboundMode::Global))
                    .expect("mode global");
                toggled = true;
            }
            let settled = port.is_some()
                && if enable_tun_and_proxy {
                    toggled
                        && tun_active
                        && proxy.is_ours()
                        && observed_mode == OutboundMode::Global
                } else {
                    running
                        && tun_active
                        && proxy.is_ours()
                        && observed_mode == OutboundMode::Global
                };
            if settled {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let port = port.expect("ActivePort must be emitted");
        assert!(
            tun_active,
            "session must end with the desired TUN state active"
        );
        assert!(
            proxy.is_ours(),
            "session must end with the system proxy owned by us"
        );
        assert_eq!(
            observed_mode,
            OutboundMode::Global,
            "session must observe Global outbound mode"
        );

        cmd_tx.try_send(UiCommand::Quit).expect("quit");
        tokio::time::timeout(Duration::from_secs(20), actor)
            .await
            .expect("session shutdown timeout")
            .expect("session panic");
        (port, proxy, tun_active, observed_mode, toasts)
    }

    fn reload(dirs: &AppDirs) -> AppSettings {
        serde_json::from_str(
            &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json"),
        )
        .expect("parse settings.json")
    }

    let initial = AppSettings {
        mixed_port: saved_port,
        ..AppSettings::default()
    };
    save_settings(&dirs, &initial).unwrap();
    let (port1, proxy1, tun1, mode1, toasts1) = run_session(
        &dirs,
        reload(&dirs),
        Arc::clone(&os_proxy),
        fixture.bridge(),
        true,
    )
    .await;
    assert_eq!(port1, saved_port, "cold open must use the saved port");
    assert!(tun1 && proxy1.is_ours() && mode1 == OutboundMode::Global);
    assert!(
        !toasts1.iter().any(|t| t.title.contains("已被占用")),
        "cold open must not emit port-occupied toast: {toasts1:?}"
    );
    let after1 = reload(&dirs);
    assert_eq!(after1.last_session_tun_enabled, Some(true));
    assert_eq!(after1.last_session_sysproxy_enabled, Some(true));
    assert_eq!(
        after1.last_session_outbound_mode,
        Some(OutboundMode::Global)
    );
    assert_eq!(
        after1.mixed_port, saved_port,
        "saved port must never be rewritten"
    );

    assert!(
        is_loopback_port_free(saved_port.get()),
        "teardown must release the saved port before the next session starts"
    );
    let (port2, proxy2, tun2, mode2, toasts2) = run_session(
        &dirs,
        reload(&dirs),
        Arc::clone(&os_proxy),
        fixture.bridge(),
        false,
    )
    .await;
    assert_eq!(port2, saved_port, "app restart must keep the saved port");
    assert!(tun2, "app restart must restore the desired TUN state");
    assert!(
        proxy2.is_ours(),
        "app restart must restore the desired system proxy state"
    );
    assert_eq!(
        mode2,
        OutboundMode::Global,
        "app restart must restore Global mode"
    );
    assert!(
        !toasts2.iter().any(|t| t.title.contains("已被占用")),
        "app restart must not emit port-occupied toast: {toasts2:?}"
    );

    let (port3, proxy3, tun3, mode3, toasts3) = run_session(
        &dirs,
        reload(&dirs),
        Arc::clone(&os_proxy),
        fixture.bridge(),
        false,
    )
    .await;
    assert_eq!(port3, saved_port, "update restart must keep the saved port");
    assert!(tun3, "update restart must restore TUN");
    assert!(proxy3.is_ours(), "update restart must restore system proxy");
    assert_eq!(
        mode3,
        OutboundMode::Global,
        "update restart must restore Global mode"
    );
    assert!(
        !toasts3.iter().any(|t| t.title.contains("已被占用")),
        "update restart must not emit port-occupied toast: {toasts3:?}"
    );

    fixture.shutdown().await;
}
