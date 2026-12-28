use super::*;

#[test]
fn validate_core_binary_version_handles_build_metadata_across_channels() {
    use meowoo_model::{CoreVersion, UpdateChannel};

    let stable_with_build: CoreVersion = "0.31.2+e82adf4".parse().unwrap();
    let stable_other_build: CoreVersion = "0.31.2+deadbee".parse().unwrap();
    let alpha_with_build: CoreVersion = "0.31.2-alpha+e82adf4".parse().unwrap();
    let below_min: CoreVersion = "0.29.9+e82adf4".parse().unwrap();

    assert!(
        core_update::validate_core_binary_version(
            UpdateChannel::Stable,
            "0.31.2",
            &stable_with_build
        )
        .is_ok()
    );
    assert!(
        core_update::validate_core_binary_version(
            UpdateChannel::Stable,
            "0.31.2+e82adf4",
            &stable_with_build
        )
        .is_ok()
    );
    assert!(
        core_update::validate_core_binary_version(
            UpdateChannel::Stable,
            "0.31.2+e82adf4",
            &stable_other_build
        )
        .is_err()
    );
    assert!(
        core_update::validate_core_binary_version(
            UpdateChannel::Stable,
            "0.31.2",
            &alpha_with_build
        )
        .is_err()
    );
    assert!(
        core_update::validate_core_binary_version(
            UpdateChannel::Alpha,
            "Prerelease-Alpha",
            &alpha_with_build
        )
        .is_ok()
    );
    assert!(
        core_update::validate_core_binary_version(
            UpdateChannel::Alpha,
            "0.31.2-alpha+e82adf4",
            &alpha_with_build
        )
        .is_ok()
    );
    assert!(
        core_update::validate_core_binary_version(
            UpdateChannel::Alpha,
            "0.31.2-alpha+f93bcf5",
            &alpha_with_build
        )
        .is_err()
    );
    assert!(
        core_update::validate_core_binary_version(
            UpdateChannel::Alpha,
            "Prerelease-Alpha",
            &below_min
        )
        .is_err()
    );
    assert!(
        core_update::validate_core_binary_version(UpdateChannel::Stable, "0.29.9", &below_min)
            .is_err()
    );
}

#[cfg(unix)]
fn tar_gz_binary(tmp_root: &Path, tag: &str, script: &[u8]) -> (Vec<u8>, String) {
    use std::os::unix::fs::PermissionsExt as _;

    let stage = tmp_root.join(format!("pkg-{tag}"));
    std::fs::create_dir_all(&stage).unwrap();
    let bin = stage.join("meow");
    std::fs::write(&bin, script).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let archive_path = tmp_root.join(format!("pkg-{tag}.tar.gz"));
    let status = std::process::Command::new("/usr/bin/tar")
        .args(["-czf"])
        .arg(&archive_path)
        .arg("-C")
        .arg(&stage)
        .arg("meow")
        .status()
        .expect("run /usr/bin/tar");
    assert!(status.success(), "tar -czf failed: {status}");
    let bytes = std::fs::read(&archive_path).unwrap();
    let sha = meowoo_core_manager::compute_sha256_hex(&bytes);
    (bytes, sha)
}

#[cfg(unix)]
#[tokio::test]
async fn core_upgrade_flow_supports_consecutive_semver_build_metadata_upgrades() {
    use meowoo_model::{CompatibilityStatus, CoreVersion, UpdateChannel};
    use std::os::unix::fs::PermissionsExt as _;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let store = CoreStore::new(dirs.clone(), None);

    let mixed_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake mixed port");
    let mixed_port = Port::try_new(mixed_listener.local_addr().unwrap().port()).unwrap();

    let ctrl_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake control listener");
    let ctrl_addr = ctrl_listener.local_addr().expect("ctrl addr");
    let reported_version = Arc::new(Mutex::new("0.31.2-alpha+e82adf4".to_string()));
    let srv_ver = Arc::clone(&reported_version);
    let srv_port = mixed_port.get();
    let ctrl_server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = ctrl_listener.accept().await else {
                break;
            };
            let ver = srv_ver.lock().unwrap().clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.starts_with("GET /version") {
                    format!(r#"{{"version":"{ver}"}}"#)
                } else if first_line.starts_with("GET /configs") {
                    format!(
                        r#"{{"mixed-port":{srv_port},"allow-lan":false,"mode":"rule","log-level":"info"}}"#
                    )
                } else {
                    "{}".to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let (emit, _ev_rx) = test_emitter();
    let (internal_tx, mut internal_rx) = async_mpsc::channel(8);
    let settings = AppSettings {
        mixed_port,
        update_channel: UpdateChannel::Alpha,
        ..AppSettings::default()
    };
    let mut machine = CoreMachine::new();
    let _ = step_supervision_running(&mut machine, "0.30.0".into(), Some(100), false);
    let mut rt = BackendRuntime {
        dirs: dirs.clone(),
        store: store.clone(),
        sysproxy_coord: SysproxyCoordinator::new(
            Arc::new(SystemProxyService::new(
                meowoo_platform::InMemorySystemProxy::new(),
            )),
            SystemProxyState::Off,
        ),
        system_hosts_path: dirs.root.join("system-hosts.isolated"),
        system_hosts: SystemHostsSnapshot::default(),
        system_hosts_fingerprint: None,
        keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
        settings,
        active_port: mixed_port,
        mode: OutboundMode::Rule,
        machine,
        managed_core: None,
        pending_core: Default::default(),
        helper: isolated_helper(),
        client: Some(CoreClient::new(ControlEndpoint::Tcp(ctrl_addr), None)),
        streams: StreamSupervisor::new(),
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        queries: QueryJobs::default(),
        shutdown: CancellationToken::new(),
        emit,
    };

    for (ver_str, prev_expected) in [
        ("0.31.2-alpha+e82adf4", None),
        ("0.31.2-alpha+f93bcf5", Some("0.31.2-alpha+e82adf4")),
    ] {
        *reported_version.lock().unwrap() = ver_str.to_string();
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"-v\" ]; then echo 'Meow Meta {ver_str}'; exit 0; fi\nif [ \"$1\" = \"-t\" ]; then exit 0; fi\nexec /bin/sleep 30\n"
        );
        let (archive, sha) = tar_gz_binary(tmp.path(), ver_str, script.as_bytes());
        let staged_bin = store
            .stage_verified_archive(ver_str, "meow.tar.gz", &archive, &sha)
            .expect("stage +build archive");
        let parsed = meowoo_core_manager::validate_version(&staged_bin)
            .await
            .expect("validate_version -v on +build");
        assert_eq!(parsed.to_string(), ver_str);
        assert_eq!(
            parsed.compatibility(),
            CompatibilityStatus::UnverifiedHigher
        );
        core_update::validate_core_binary_version(UpdateChannel::Alpha, ver_str, &parsed)
            .expect("validate_core_binary_version");

        let _ = rt.machine.step(CoreEvent::UpgradeRequested {
            target_version: ver_str.to_string(),
        });
        rt.run_upgrade_flow(core_update::PreparedCore {
            release: CoreRelease {
                channel: UpdateChannel::Alpha,
                version: ver_str.to_string(),
                actual_version: parsed.clone(),
                sha: sha.clone(),
            },
            binary: staged_bin.clone(),
        })
        .await;

        let ev = internal_rx.recv().await.expect("upgrade result event");
        match ev {
            CoreEvent::UpgradeSucceeded(version, _) => {
                assert_eq!(version, ver_str);
                let api_parsed = CoreVersion::parse_api_version(&version)
                    .expect("parse /version response with +build");
                assert_eq!(api_parsed, parsed);
                let _ = rt.machine.step(CoreEvent::UpgradeSucceeded(
                    version,
                    CoreSession {
                        pid: rt.managed_core.as_ref().and_then(ManagedCore::pid),
                        started_at_unix: unix_now(),
                        under_helper: false,
                    },
                ));
            }
            other => panic!("expected UpgradeSucceeded for {ver_str}, got {other:?}"),
        }

        let ptr = store.read_pointer().unwrap().expect("pointer committed");
        assert_eq!(ptr.version, ver_str);
        assert_eq!(ptr.previous.as_deref(), prev_expected);
        assert_eq!(
            std::fs::metadata(&staged_bin).unwrap().permissions().mode() & 0o111,
            0o111
        );
    }

    if let Some(mut core) = rt.managed_core.take() {
        core.stop_gracefully().await;
    }
    ctrl_server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn core_upgrade_and_cold_start_reconcile_alpha_version_and_sync_up_to_date_status() {
    use meowoo_helper_proto::{
        HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
        encode_response,
    };
    use meowoo_model::{CompatibilityStatus, CoreUpdateInfo};
    use std::os::unix::fs::PermissionsExt as _;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dirs = AppDirs::from_root(tmp.path().join("app"));
    dirs.ensure_layout().expect("layout");
    let store = CoreStore::new(dirs.clone(), None);

    let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind dummy mixed port");
    let mixed_port = Port::try_new(proxy_listener.local_addr().unwrap().port()).unwrap();

    // Mimic meow-rs Alpha where GET /version omits `-alpha+d0ab7e4`.
    let ctrl_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock control server");
    let ctrl_addr = ctrl_listener.local_addr().unwrap();
    let srv_port = mixed_port.get();
    let ctrl_server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = ctrl_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.starts_with("GET /version") {
                    r#"{"version":"v0.31.3","meta":true}"#.to_string()
                } else if first_line.starts_with("GET /configs") {
                    format!(
                        r#"{{"mixed-port":{srv_port},"allow-lan":false,"mode":"rule","log-level":"info"}}"#
                    )
                } else {
                    "{}".to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let alpha_full = "0.31.3-alpha+d0ab7e4";
    let alpha_parsed: CoreVersion = alpha_full.parse().unwrap();
    let alpha_script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"-v\" ]; then echo 'Meow Meta {alpha_full}'; exit 0; fi\nif [ \"$1\" = \"-t\" ]; then exit 0; fi\nexec /bin/sleep 30\n"
    );
    let (archive, alpha_sha) =
        tar_gz_binary(tmp.path(), "Prerelease-Alpha", alpha_script.as_bytes());
    let staged_bin = store
        .stage_verified_archive("Prerelease-Alpha", "meow.tar.gz", &archive, &alpha_sha)
        .expect("stage rolling alpha");

    let (emit, ev_rx) = test_emitter();
    let (internal_tx, mut internal_rx) = async_mpsc::channel(8);
    let settings = AppSettings {
        mixed_port,
        update_channel: UpdateChannel::Alpha,
        ..AppSettings::default()
    };
    let mut machine = CoreMachine::new();
    let _ = step_supervision_running(&mut machine, "0.30.0".into(), Some(100), false);
    let _ = machine.step(CoreEvent::UpgradeRequested {
        target_version: "Prerelease-Alpha".into(),
    });
    let mut rt = BackendRuntime {
        dirs: dirs.clone(),
        store: store.clone(),
        sysproxy_coord: SysproxyCoordinator::new(
            Arc::new(SystemProxyService::new(
                meowoo_platform::InMemorySystemProxy::new(),
            )),
            SystemProxyState::Off,
        ),
        system_hosts_path: dirs.root.join("system-hosts.isolated"),
        system_hosts: SystemHostsSnapshot::default(),
        system_hosts_fingerprint: None,
        keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
        settings: settings.clone(),
        active_port: mixed_port,
        mode: OutboundMode::Rule,
        machine,
        managed_core: None,
        pending_core: Default::default(),
        helper: isolated_helper(),
        client: Some(CoreClient::new(ControlEndpoint::Tcp(ctrl_addr), None)),
        streams: StreamSupervisor::new(),
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx,
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        queries: QueryJobs::default(),
        shutdown: CancellationToken::new(),
        emit,
    };

    let mut app = meowoo_model::AppState::default();
    app.apply_event(BackendEvent::Settings(Box::new(settings.clone())));
    app.apply_event(BackendEvent::CoreStatus(rt.machine.status.clone()));
    let _ = drain_events(&ev_rx);

    rt.internal_tx
        .send(CoreEvent::UpgradeStageChanged(UpgradeStage::Validating))
        .await
        .expect("enqueue queued pre-swap stage before upgrade flow");

    rt.run_upgrade_flow(core_update::PreparedCore {
        release: CoreRelease {
            channel: UpdateChannel::Alpha,
            version: "Prerelease-Alpha".into(),
            actual_version: alpha_parsed.clone(),
            sha: alpha_sha.clone(),
        },
        binary: staged_bin.clone(),
    })
    .await;

    let mut saw_validating = false;
    let mut saw_succeeded = false;
    while let Ok(ev) = internal_rx.try_recv() {
        match &ev {
            CoreEvent::UpgradeStageChanged(UpgradeStage::Validating) => saw_validating = true,
            CoreEvent::UpgradeSucceeded(
                version,
                CoreSession {
                    under_helper: false,
                    ..
                },
            ) if version == alpha_full => saw_succeeded = true,
            _ => {}
        }
        rt.handle_core_event(ev).await;
    }
    assert!(saw_validating, "expected queued Validating stage event");
    assert!(saw_succeeded, "expected reconciled UpgradeSucceeded event");

    let ui_events = drain_events(&ev_rx);
    let mut saw_success_toast = false;
    let mut last_stage = UpgradeStage::Downloading;
    for ev in ui_events {
        if let BackendEvent::CoreUpgradeStage(stage)
        | BackendEvent::CoreStatus(CoreStatus::Upgrading { stage, .. }) = &ev
        {
            assert!(
                *stage >= last_stage,
                "late progress after {last_stage:?}: {stage:?}"
            );
            last_stage = *stage;
        }
        if let BackendEvent::Toast(t) = &ev
            && t.level == ToastLevel::Success
            && t.title.contains(alpha_full)
        {
            saw_success_toast = true;
        }
        app.apply_event(ev);
    }
    assert!(
        saw_success_toast,
        "success toast must include reconciled version"
    );
    assert_eq!(app.core_version_display(), alpha_full);
    assert_eq!(
        app.core_update,
        Some(CoreUpdateInfo {
            latest_version: alpha_full.to_string(),
            channel: UpdateChannel::Alpha,
            compatibility: CompatibilityStatus::UnverifiedHigher,
            is_newer: false,
        }),
        "queued UpgradeStageChanged(Validating) must not wipe post-upgrade CoreUpdateChecked in AppState"
    );

    assert_eq!(
        core_update::resolve_active_core_sha256(
            &store,
            alpha_full,
            true,
            CoreStore::env_override_binary().as_deref()
        )
        .await,
        Some(alpha_sha.clone())
    );
    assert_eq!(
        core_update::resolve_active_core_sha256(
            &store,
            alpha_full,
            false,
            Some(Path::new("/override/meow"))
        )
        .await,
        None
    );
    assert_eq!(
        core_update::resolve_active_core_sha256(&store, alpha_full, false, None).await,
        Some(alpha_sha.clone())
    );
    assert_eq!(
        core_update::resolve_active_core_sha256(
            &store,
            alpha_full,
            true,
            Some(Path::new("/override/meow"))
        )
        .await,
        Some(alpha_sha.clone())
    );
    assert_eq!(
        core_update::resolve_active_core_sha256(
            &store,
            "0.31.3",
            true,
            CoreStore::env_override_binary().as_deref()
        )
        .await,
        None
    );
    assert_eq!(
        core_update::resolve_active_core_sha256(
            &store,
            "0.31.3-alpha+fffffff",
            true,
            CoreStore::env_override_binary().as_deref()
        )
        .await,
        None
    );

    assert_eq!(
        supervisor::reconcile_helper_status_version(&store, Some("v0.31.3"), "0.30.0").await,
        alpha_full
    );
    assert_eq!(
        supervisor::reconcile_helper_status_version(&store, Some("v0.30.0"), "0.30.0").await,
        "v0.30.0"
    );

    let spawn_meta = rt
        .prepare_and_spawn_core()
        .await
        .expect("user-mode prepare_and_spawn_core");
    assert_eq!(
        spawn_meta,
        supervisor::SpawnedCoreMeta {
            under_helper: false,
            binary_version: Some(alpha_parsed.clone()),
        }
    );
    rt.pending_core = spawn_meta;
    rt.client = Some(CoreClient::new(ControlEndpoint::Tcp(ctrl_addr), None));
    rt.execute_effects(vec![CoreEffect::StartHealthCheck]).await;
    let hc_ev = tokio::time::timeout(Duration::from_secs(3), internal_rx.recv())
        .await
        .expect("health check timeout")
        .expect("health check event");
    assert!(
        matches!(
            &hc_ev,
            CoreEvent::HealthCheckPassed(version, _) if version == alpha_full
        ),
        "cold start health check must reconcile to {alpha_full}, got {hc_ev:?}"
    );

    let helper_sock = tmp.path().join("alpha-sync-helper.sock");
    let helper_listener = tokio::net::UnixListener::bind(&helper_sock).expect("bind mock helper");
    let helper_api_sock = tmp.path().join("alpha-sync-api.sock");
    let helper_api_listener =
        tokio::net::UnixListener::bind(&helper_api_sock).expect("bind mock helper api sock");
    let helper_api_server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = helper_api_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let body = if buf[..n].starts_with(b"GET /configs") {
                    format!(r#"{{"mixed-port":{srv_port},"mode":"rule","log-level":"info"}}"#)
                } else {
                    r#"{"version":"v0.31.3","meta":true}"#.to_owned()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    let helper_server = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = helper_listener.accept().await else {
                break;
            };
            let api_str = helper_api_sock.to_string_lossy().into_owned();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let resp = match decode_request(line.as_bytes()) {
                        Ok(
                            HelperRequest::Ping
                            | HelperRequest::Status
                            | HelperRequest::RollbackCore,
                        ) => HelperResponse::Ok {
                            status: HelperStatus {
                                protocol_version: PROTOCOL_VERSION,
                                core_running: true,
                                core_version: Some("v0.31.3".into()),
                                core_pid: Some(5151),
                                tun_enabled: false,
                                restart_count: 0,
                                gave_up: false,
                                control_socket_path: Some(api_str.clone()),
                            },
                        },
                        Ok(HelperRequest::ApplyCore { tun_enabled, .. }) => HelperResponse::Ok {
                            status: HelperStatus {
                                protocol_version: PROTOCOL_VERSION,
                                core_running: true,
                                core_version: Some(alpha_full.into()),
                                core_pid: Some(5151),
                                tun_enabled,
                                restart_count: 0,
                                gave_up: false,
                                control_socket_path: Some(api_str.clone()),
                            },
                        },
                        _ => HelperResponse::Error {
                            code: "unsupported".into(),
                            message: "unsupported".into(),
                        },
                    };
                    let bytes = encode_response(&resp).unwrap();
                    let _ = w.write_all(&bytes).await;
                    line.clear();
                }
            });
        }
    });

    struct NoopHelperInstaller;
    impl HelperServiceInstaller for NoopHelperInstaller {
        fn install(
            &self,
            _req: &meowoo_platform::helper::HelperInstallRequest,
        ) -> Result<(), HelperInstallError> {
            Ok(())
        }
        fn uninstall(&self, _log_file: Option<&Path>) -> Result<(), HelperInstallError> {
            Ok(())
        }
    }

    let helper_bin = tmp.path().join("meowoo-helper");
    std::fs::write(&helper_bin, b"stub").unwrap();
    std::fs::set_permissions(&helper_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut helper_rt = BackendRuntime {
        dirs: dirs.clone(),
        store: store.clone(),
        sysproxy_coord: SysproxyCoordinator::new(
            Arc::new(SystemProxyService::new(
                meowoo_platform::InMemorySystemProxy::new(),
            )),
            SystemProxyState::Off,
        ),
        system_hosts_path: dirs.root.join("system-hosts.isolated"),
        system_hosts: SystemHostsSnapshot::default(),
        system_hosts_fingerprint: None,
        keychain: Arc::new(meowoo_platform::InMemoryCredentialStore::default()),
        settings: settings.clone(),
        active_port: mixed_port,
        mode: OutboundMode::Rule,
        machine: CoreMachine::new(),
        managed_core: None,
        pending_core: Default::default(),
        helper: {
            let mut h = HelperBridge::new(
                HelperEndpointPolicy::IsolatedOverride(helper_sock.clone()),
                Arc::new(NoopHelperInstaller),
                true,
            );
            h.service_state = HelperServiceState::Installed;
            h.helper_binary_override = Some(helper_bin);
            h
        },
        client: Some(CoreClient::new(ControlEndpoint::Tcp(ctrl_addr), None)),
        streams: StreamSupervisor::new(),
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx: rt.internal_tx.clone(),
        app_updater: AppUpdateRuntime::new(&dirs, false, false, &rt.emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        queries: QueryJobs::default(),
        shutdown: CancellationToken::new(),
        emit: Arc::clone(&rt.emit),
    };
    let _ = step_supervision_running(&mut helper_rt.machine, "0.30.0".into(), Some(100), true);
    let _ = helper_rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "Prerelease-Alpha".into(),
    });
    let mut helper_app = meowoo_model::AppState::default();
    helper_app.apply_event(BackendEvent::Settings(Box::new(settings.clone())));
    helper_app.apply_event(BackendEvent::CoreStatus(helper_rt.machine.status.clone()));
    let _ = drain_events(&ev_rx);

    helper_rt
        .internal_tx
        .send(CoreEvent::UpgradeStageChanged(UpgradeStage::Validating))
        .await
        .expect("enqueue queued pre-swap stage before helper sync");

    helper_rt
        .run_upgrade_flow(PreparedCore {
            release: CoreRelease {
                channel: UpdateChannel::Alpha,
                version: "Prerelease-Alpha".into(),
                actual_version: alpha_parsed.clone(),
                sha: alpha_sha.clone(),
            },
            binary: staged_bin.clone(),
        })
        .await;

    let mut saw_helper_validating = false;
    let mut saw_helper_succeeded = false;
    while let Ok(ev) = internal_rx.try_recv() {
        match &ev {
            CoreEvent::UpgradeStageChanged(UpgradeStage::Validating) => {
                saw_helper_validating = true
            }
            CoreEvent::UpgradeSucceeded(
                version,
                CoreSession {
                    pid: Some(5151),
                    under_helper: true,
                    ..
                },
            ) if version == alpha_full => saw_helper_succeeded = true,
            _ => {}
        }
        helper_rt.handle_core_event(ev).await;
    }
    assert!(
        saw_helper_validating,
        "expected queued Validating stage event for helper upgrade"
    );
    assert!(
        saw_helper_succeeded,
        "helper-mode upgrade must reconcile stripped v0.31.3 to {alpha_full}"
    );
    for ev in drain_events(&ev_rx) {
        helper_app.apply_event(ev);
    }
    assert_eq!(helper_app.core_version_display(), alpha_full);
    assert_eq!(
        helper_app.core_update,
        Some(CoreUpdateInfo {
            latest_version: alpha_full.to_string(),
            channel: UpdateChannel::Alpha,
            compatibility: CompatibilityStatus::UnverifiedHigher,
            is_newer: false,
        }),
        "queued UpgradeStageChanged(Validating) must not wipe helper post-upgrade CoreUpdateChecked in AppState"
    );

    helper_rt
        .execute_effects(vec![CoreEffect::SpawnPreviousCore])
        .await;
    let rb_ev = tokio::time::timeout(Duration::from_secs(3), internal_rx.recv())
        .await
        .expect("rollback timeout")
        .expect("rollback event");
    assert!(
        matches!(
            &rb_ev,
            CoreEvent::RollbackSucceeded(version, CoreSession {  under_helper: true, .. }) if version == alpha_full
        ),
        "rollback must reconcile stripped v0.31.3 to {alpha_full}, got {rb_ev:?}"
    );

    let _ = rt.machine.step(CoreEvent::UpgradeRequested {
        target_version: "Prerelease-Alpha".into(),
    });
    rt.core_updates.pending_upgrade_channel = Some(UpdateChannel::Alpha);
    rt.settings.update_channel = UpdateChannel::Stable;
    let _ = drain_events(&ev_rx);
    rt.handle_core_event(CoreEvent::UpgradeSucceeded(
        alpha_full.into(),
        CoreSession {
            pid: Some(6161),
            started_at_unix: unix_now(),
            under_helper: false,
        },
    ))
    .await;
    let switched_events = drain_events(&ev_rx);
    assert!(
        !switched_events
            .iter()
            .any(|e| matches!(e, BackendEvent::CoreUpdateChecked(_))),
        "switching update channel before UpgradeSucceeded must not emit stale Alpha CoreUpdateChecked: {switched_events:?}"
    );
    assert_eq!(rt.core_updates.pending_upgrade_channel, None);

    rt.core_updates.pending_upgrade_channel = Some(UpdateChannel::Stable);
    rt.handle_command(UiCommand::SetUpdateChannel(UpdateChannel::Alpha))
        .await;
    assert_eq!(rt.core_updates.pending_upgrade_channel, None);

    rt.shutdown.cancel();
    helper_rt.shutdown.cancel();
    if let Some(mut core) = rt.managed_core.take() {
        core.stop_gracefully().await;
    }
    helper_api_server.abort();
    helper_server.abort();
    ctrl_server.abort();
}
