use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) async fn reap_exited_user_core<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    active_port: Port,
    mode: OutboundMode,
    machine: &mut CoreMachine,
    managed_core: &mut Option<ManagedCore>,
    pending_under_helper: &mut bool,
    helper: &mut HelperBridge<H>,
    client: &mut Option<CoreClient>,
    streams: &mut StreamSupervisor,
    accounting: &mut TrafficAccountingRuntime,
    backoff_deadline: &mut Option<tokio::time::Instant>,
    internal_tx: &async_mpsc::Sender<CoreEvent>,
    emit: &Arc<Emitter>,
) -> bool {
    let Some(core) = managed_core.as_mut() else {
        return false;
    };
    let Ok(Some(exit)) = core.try_wait() else {
        return false;
    };
    *managed_core = None;
    let _ = accounting.flush_if_dirty(unix_now());
    accounting.reset_core_cursor();
    let fx = machine.step(CoreEvent::ProcessExited {
        code: exit.code(),
        reason: format!("核心进程意外退出 ({exit})"),
    });
    emit.send(BackendEvent::CoreStatus(machine.status.clone()));
    let eff = effective_settings(settings, active_port);
    execute_effects(
        fx,
        dirs,
        store,
        &eff,
        mode,
        emit,
        managed_core,
        pending_under_helper,
        helper,
        client,
        streams,
        accounting,
        backoff_deadline,
        internal_tx,
    )
    .await;
    true
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn teardown_core_and_proxy<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
>(
    sysproxy_coord: &mut SysproxyCoordinator<B>,
    settings: &AppSettings,
    active_port: Port,
    mode: OutboundMode,
    machine: &mut CoreMachine,
    managed_core: &mut Option<ManagedCore>,
    helper: &mut HelperBridge<H>,
    client: Option<&CoreClient>,
    streams: &mut StreamSupervisor,
    accounting: &mut TrafficAccountingRuntime,
    delay_cancel: &mut Option<CancellationToken>,
) {
    info!("shutting down Meowoo backend");
    accounting
        .finalize_before_core_stop(client, mode, settings, unix_now())
        .await;
    if let Some(cancel) = delay_cancel.take() {
        cancel.cancel();
    }
    sysproxy_coord.drain_for_shutdown().await;
    match disable_sysproxy_if_ours(sysproxy_coord.service(), active_port.get()).await {
        Ok(state) => sysproxy_coord.note_observed_state(state),
        Err(err) => warn!(error = %err, "failed to restore system proxy on shutdown"),
    }
    streams.disconnect();
    if let Some(mut core) = managed_core.take() {
        core.stop_gracefully().await;
    }
    if (machine.status.is_under_helper() || helper.core_pid.is_some())
        && let Some(hc) = helper.client()
    {
        // Confirm the helper actually stopped its core before the process exits: an ignored
        // stop error leaves the old core holding the saved mixed port, and the relaunched
        // instance then falls back to a temporary port (losing TUN/system-proxy continuity).
        let mut stop_ok = matches!(
            hc.clone().with_timeout(Duration::from_secs(8)).stop_core().await,
            Ok(st) if !st.core_running
        );
        if !stop_ok {
            warn!("helper stop_core unconfirmed during teardown; retrying once");
            stop_ok = matches!(
                hc.with_timeout(Duration::from_secs(8)).stop_core().await,
                Ok(st) if !st.core_running
            );
        }
        if !stop_ok {
            warn!("helper core stop still unconfirmed; waiting for saved port release");
            let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
            while tokio::time::Instant::now() < deadline {
                if is_loopback_port_free(active_port.get()) {
                    stop_ok = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }
        if !stop_ok {
            warn!(
                port = active_port.get(),
                "helper core may still hold the saved port after teardown"
            );
        }
        helper.core_pid = None;
        helper.tun_status = TunStatus::Off;
    }
    let _ = machine.step(CoreEvent::StopRequested);
}

pub(super) fn active_core_pid<H: HelperServiceInstaller + 'static>(
    managed_core: Option<&ManagedCore>,
    helper: &HelperBridge<H>,
) -> Option<u32> {
    managed_core.and_then(ManagedCore::pid).or(helper.core_pid)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_effects<H: HelperServiceInstaller + 'static>(
    effects: Vec<CoreEffect>,
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    mode: OutboundMode,
    emit: &Arc<Emitter>,
    managed_core: &mut Option<ManagedCore>,
    pending_under_helper: &mut bool,
    helper: &mut HelperBridge<H>,
    client: &mut Option<CoreClient>,
    streams: &mut StreamSupervisor,
    accounting: &mut TrafficAccountingRuntime,
    backoff_deadline: &mut Option<tokio::time::Instant>,
    internal_tx: &async_mpsc::Sender<CoreEvent>,
) {
    for effect in effects {
        match effect {
            CoreEffect::ReapStalePid => {
                if !helper.should_supervise_under_helper() {
                    reap_stale_pid(dirs);
                }
            }
            CoreEffect::SpawnCore => {
                match prepare_and_spawn_core(
                    dirs,
                    store,
                    settings,
                    mode,
                    managed_core,
                    helper,
                    client,
                    emit,
                )
                .await
                {
                    Ok(under_helper) => {
                        *pending_under_helper = under_helper;
                    }
                    Err(err) => {
                        *pending_under_helper = false;
                        *client = None;
                        let _ = internal_tx
                            .send(CoreEvent::HealthCheckFailed { reason: err })
                            .await;
                    }
                }
            }
            CoreEffect::StartHealthCheck => {
                if let Some(c) = client.clone() {
                    let port = settings.mixed_port.get();
                    let under_helper = *pending_under_helper;
                    let pid = active_core_pid(managed_core.as_ref(), helper);
                    let tx = internal_tx.clone();
                    tokio::spawn(async move {
                        match health_check(&c, port, Duration::from_secs(5)).await {
                            Ok(version) => {
                                let started = SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .map(|d| d.as_secs())
                                    .unwrap_or(0);
                                let _ = tx
                                    .send(CoreEvent::HealthCheckPassed {
                                        version,
                                        pid,
                                        started_at_unix: started,
                                        under_helper,
                                    })
                                    .await;
                            }
                            Err(e) => {
                                let _ = tx
                                    .send(CoreEvent::HealthCheckFailed {
                                        reason: e.to_string(),
                                    })
                                    .await;
                            }
                        }
                    });
                }
            }
            CoreEffect::ScheduleBackoff { wait_secs, .. } => {
                *backoff_deadline =
                    Some(tokio::time::Instant::now() + Duration::from_secs(wait_secs));
            }
            CoreEffect::StopCore => {
                accounting
                    .finalize_before_core_stop(client.as_ref(), mode, settings, unix_now())
                    .await;
                if let Some(mut core) = managed_core.take() {
                    core.stop_gracefully().await;
                }
                if helper.core_pid.is_some()
                    && let Some(hc) = helper.client()
                {
                    let _ = hc.with_timeout(Duration::from_secs(8)).stop_core().await;
                    helper.core_pid = None;
                    if helper.tun_status.is_active() {
                        helper.tun_status = TunStatus::Off;
                        emit.send(BackendEvent::Tun(TunStatus::Off));
                    }
                }
            }
            CoreEffect::DisconnectStreams => {
                streams.disconnect();
            }
            CoreEffect::ConnectStreams => {
                if let Some(c) = client.clone() {
                    replay_active_disabled_rules(&c, dirs, settings).await;
                    streams.reconnect(Some(&c), true, settings.log_level, emit);
                    streams.full_bootstrap_done.store(false, Ordering::Release);
                    let full_bootstrap = streams.is_main_visible();
                    let emit_c = Arc::clone(emit);
                    let mixed_port = settings.mixed_port.get();
                    if full_bootstrap {
                        let cancel = streams.begin_bootstrap();
                        let done = Arc::clone(&streams.full_bootstrap_done);
                        tokio::spawn(async move {
                            bootstrap_main_visible_state(
                                &c, mixed_port, &emit_c, true, cancel, done,
                            )
                            .await;
                        });
                    } else {
                        streams.cancel_bootstrap();
                        tokio::spawn(async move {
                            if let Ok(cfg) = c.configs().await {
                                emit_c.send(BackendEvent::Config(cfg));
                            }
                            if let Ok(proxies) = c.proxies().await {
                                emit_c.send(BackendEvent::Proxies(proxies));
                            }
                        });
                    }
                }
            }
            CoreEffect::RunUpgrade { .. } => {
                let _ = internal_tx
                    .send(CoreEvent::UpgradeAborted {
                        reason: "缺少已校验的升级包，请重新检查更新".into(),
                    })
                    .await;
            }
            CoreEffect::SpawnPreviousCore => {
                if helper.should_supervise_under_helper() {
                    if let Some(hc) = helper.client()
                        && let Err(err) = hc.rollback_core().await
                    {
                        let _ = internal_tx
                            .send(CoreEvent::RollbackFailed {
                                reason: err.to_string(),
                            })
                            .await;
                        continue;
                    }
                } else if let Some(mut candidate) = managed_core.take() {
                    candidate.stop_gracefully().await;
                }
                match prepare_and_spawn_core(
                    dirs,
                    store,
                    settings,
                    mode,
                    managed_core,
                    helper,
                    client,
                    emit,
                )
                .await
                {
                    Ok(under_helper) => {
                        *pending_under_helper = under_helper;
                        if let Some(c) = client.as_ref() {
                            match health_check(c, settings.mixed_port.get(), Duration::from_secs(5))
                                .await
                            {
                                Ok(ver) => {
                                    let pid = active_core_pid(managed_core.as_ref(), helper);
                                    let _ = internal_tx
                                        .send(CoreEvent::RollbackSucceeded {
                                            version: ver,
                                            pid,
                                            started_at_unix: unix_now(),
                                            under_helper,
                                        })
                                        .await;
                                }
                                Err(e) => {
                                    let _ = internal_tx
                                        .send(CoreEvent::RollbackFailed {
                                            reason: e.to_string(),
                                        })
                                        .await;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        let _ = internal_tx
                            .send(CoreEvent::RollbackFailed { reason: e })
                            .await;
                    }
                }
            }
            CoreEffect::NotifyError { title, detail } => {
                emit.toast_formatted_error(
                    title,
                    format_text_error(
                        "代理内核运行或升级异常，请展开详情查看原始诊断信息。",
                        &detail,
                    ),
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare_and_spawn_core<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    mode: OutboundMode,
    managed_core: &mut Option<ManagedCore>,
    helper: &mut HelperBridge<H>,
    client: &mut Option<CoreClient>,
    emit: &Arc<Emitter>,
) -> Result<bool, String> {
    dirs.ensure_layout().map_err(|e| e.to_string())?;
    let secret = ensure_secret_file(dirs).map_err(|e| e.to_string())?;
    let active_sub_yaml = load_active_profile_yaml(dirs, settings)?;

    if helper.should_supervise_under_helper()
        && let Some(hc) = helper.client()
    {
        // Stop any stray user-mode process before handing off to helper.
        if let Some(mut old) = managed_core.take() {
            old.stop_gracefully().await;
        }
        let tun_req = helper.tun_desired;
        let yaml = build_runtime_config(settings, mode, tun_req, active_sub_yaml.as_deref())
            .map_err(|e| e.to_string())?;
        match hc.apply_core(yaml.clone(), tun_req).await {
            Ok(status) => {
                let _ = atomic_write_private(&dirs.config_yaml, yaml.as_bytes());
                helper.core_pid = status.core_pid;
                helper.consecutive_probe_failures = 0;
                let next_tun = if status.tun_enabled {
                    TunStatus::Running
                } else {
                    TunStatus::Off
                };
                if helper.tun_status != next_tun {
                    helper.tun_status = next_tun.clone();
                    emit.send(BackendEvent::Tun(next_tun));
                }
                *client = Some(make_helper_core_client(&status)?);
                return Ok(true);
            }
            Err(HelperClientError::VersionMismatch {
                installed,
                expected,
            }) => {
                helper.service_state = HelperServiceState::VersionMismatch {
                    installed,
                    expected,
                };
                helper.tun_desired = false;
                helper.tun_status = TunStatus::HelperVersionMismatch {
                    installed,
                    expected,
                };
                helper.core_pid = None;
                emit.send(BackendEvent::HelperService(helper.service_state));
                emit.send(BackendEvent::Tun(helper.tun_status.clone()));
                // Fall through to user-mode ManagedCore so proxy remains available.
            }
            Err(HelperClientError::Remote { code, message })
                if tun_req && (code == "tun_blocked" || code == "tun_apply_failed") =>
            {
                helper.tun_desired = false;
                helper.tun_status = if code == "tun_blocked" {
                    TunStatus::BlockedByOther {
                        reason: message.clone(),
                    }
                } else {
                    TunStatus::Off
                };
                emit.send(BackendEvent::Tun(helper.tun_status.clone()));
                emit.toast_formatted_error(
                    "恢复 TUN 模式失败",
                    format_text_error("无法恢复 TUN 模式，已回退为普通代理模式。", &message),
                );
                let fallback_yaml =
                    build_runtime_config(settings, mode, false, active_sub_yaml.as_deref())
                        .map_err(|e| e.to_string())?;
                let st = hc
                    .apply_core(fallback_yaml.clone(), false)
                    .await
                    .map_err(|e| e.to_string())?;
                let _ = atomic_write_private(&dirs.config_yaml, fallback_yaml.as_bytes());
                helper.core_pid = st.core_pid;
                *client = Some(make_helper_core_client(&st)?);
                return Ok(true);
            }
            Err(err) if err.is_unavailable() && helper.is_permanently_absent_on_host() => {
                warn!(error = %err, "helper removed externally; falling back to user-mode core");
                helper.service_state = HelperServiceState::NotInstalled;
                helper.tun_desired = false;
                helper.tun_status = TunStatus::Off;
                helper.core_pid = None;
                emit.send(BackendEvent::HelperService(helper.service_state));
                emit.send(BackendEvent::Tun(TunStatus::Off));
                // Fall through to user-mode ManagedCore so connectivity recovers automatically.
            }
            Err(err) => {
                return Err(err.to_string());
            }
        }
    }

    spawn_user_mode_core(
        dirs,
        store,
        settings,
        mode,
        active_sub_yaml.as_deref(),
        secret,
        managed_core,
        client,
    )
    .await?;
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn spawn_user_mode_core(
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    mode: OutboundMode,
    active_sub_yaml: Option<&str>,
    secret: String,
    managed_core: &mut Option<ManagedCore>,
    client: &mut Option<CoreClient>,
) -> Result<(), String> {
    let binary = store.resolve_binary().map_err(|e| e.to_string())?;
    let yaml =
        build_runtime_config(settings, mode, false, active_sub_yaml).map_err(|e| e.to_string())?;
    atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).map_err(|e| e.to_string())?;

    validate_config(&binary, &dirs.home_dir, &dirs.config_yaml)
        .await
        .map_err(|e| e.to_string())?;

    let core = ManagedCore::spawn(&binary, dirs).map_err(|e| e.to_string())?;
    *managed_core = Some(core);
    *client = Some(make_core_client(dirs, secret));
    Ok(())
}

pub(super) fn make_core_client(dirs: &AppDirs, secret: String) -> CoreClient {
    #[cfg(unix)]
    let endpoint = ControlEndpoint::Unix(dirs.control_sock.clone());
    #[cfg(not(unix))]
    let endpoint = ControlEndpoint::Tcp(std::net::SocketAddr::from(([127, 0, 0, 1], 19090)));
    CoreClient::new(endpoint, Some(secret))
}

pub(super) fn make_helper_core_client(
    status: &meowoo_helper_proto::HelperStatus,
) -> Result<CoreClient, String> {
    let sock = status
        .control_socket_path
        .as_deref()
        .ok_or_else(|| "特权助手未返回受控 API 套接字路径".to_string())?;
    #[cfg(unix)]
    let endpoint = ControlEndpoint::Unix(PathBuf::from(sock));
    #[cfg(not(unix))]
    let endpoint = ControlEndpoint::Tcp(std::net::SocketAddr::from(([127, 0, 0, 1], 19090)));
    // Helper's `<root>/run/api.sock` authenticates via kernel peer UID and injects the root-only
    // bearer secret internally before forwarding allowlisted requests to `meow`.
    Ok(CoreClient::new(endpoint, None))
}

pub(super) fn step_supervision_running(
    machine: &mut CoreMachine,
    version: String,
    pid: Option<u32>,
    under_helper: bool,
) -> Vec<CoreEffect> {
    let started_at_unix = unix_now();
    if machine.status.is_running() {
        machine.step(CoreEvent::SupervisionTransferred {
            version,
            pid,
            started_at_unix,
            under_helper,
        })
    } else {
        match machine.status {
            CoreStatus::Stopped => {
                let _ = machine.step(CoreEvent::StartRequested);
            }
            CoreStatus::Backoff { .. } => {
                let _ = machine.step(CoreEvent::BackoffElapsed);
            }
            CoreStatus::GaveUp { .. } => {
                let _ = machine.step(CoreEvent::RetryRequested);
            }
            _ => {}
        }
        machine.step(CoreEvent::HealthCheckPassed {
            version,
            pid,
            started_at_unix,
            under_helper,
        })
    }
}

pub(super) async fn validate_and_commit_yaml(
    dirs: &AppDirs,
    binary: &Path,
    yaml: &str,
) -> Result<(), String> {
    let candidate = dirs.root.join("config.candidate.yaml");
    atomic_write_private(&candidate, yaml.as_bytes()).map_err(|err| err.to_string())?;
    let check = validate_config(binary, &dirs.home_dir, &candidate).await;
    let _ = std::fs::remove_file(candidate);
    check.map_err(|err| err.to_string())?;
    atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).map_err(|err| err.to_string())
}

async fn start_checked(
    binary: &Path,
    dirs: &AppDirs,
    control: &CoreClient,
    port: Port,
) -> Result<(ManagedCore, String), String> {
    let mut core = ManagedCore::spawn(binary, dirs).map_err(|err| err.to_string())?;
    match health_check(control, port.get(), Duration::from_secs(5)).await {
        Ok(version) => Ok((core, version)),
        Err(err) => {
            core.stop_gracefully().await;
            Err(err.to_string())
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn restore_helper_session<H: HelperServiceInstaller + 'static>(
    status: meowoo_helper_proto::HelperStatus,
    yaml: &str,
    dirs: &AppDirs,
    settings: &AppSettings,
    helper: &mut HelperBridge<H>,
    client: &mut Option<CoreClient>,
    machine: &mut CoreMachine,
    streams: &mut StreamSupervisor,
    emit: &Arc<Emitter>,
) -> Result<(), String> {
    if !status.core_running {
        return Err("特权助手未能恢复旧内核".into());
    }
    let control = make_helper_core_client(&status)?;
    if let Err(err) = atomic_write_private(&dirs.config_yaml, yaml.as_bytes()) {
        emit.toast_formatted_error(
            "已恢复内核，但保存配置失败",
            format_io_error("保存运行配置", &err),
        );
    }
    helper.core_pid = status.core_pid;
    let version = status.core_version.unwrap_or_else(|| {
        machine
            .status
            .running_version()
            .unwrap_or_default()
            .to_owned()
    });
    step_supervision_running(machine, version, status.core_pid, true);
    emit.send(BackendEvent::CoreStatus(machine.status.clone()));
    replay_active_disabled_rules(&control, dirs, settings).await;
    streams.reconnect(Some(&control), true, settings.log_level, emit);
    *client = Some(control);
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PortChangeOutcome {
    pub(super) tun_degraded: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn restart_core_on_port<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    mode: OutboundMode,
    new_port: Port,
    old_port: Port,
    machine: &mut CoreMachine,
    managed_core: &mut Option<ManagedCore>,
    helper: &mut HelperBridge<H>,
    client: &mut Option<CoreClient>,
    streams: &mut StreamSupervisor,
    accounting: &mut TrafficAccountingRuntime,
    emit: &Arc<Emitter>,
) -> Result<PortChangeOutcome, String> {
    let active_sub_yaml = load_active_profile_yaml(dirs, settings)?;
    let eff_new = effective_settings(settings, new_port);
    let tun_req = machine.status.is_under_helper() && helper.tun_desired;
    let new_yaml = build_runtime_config(&eff_new, mode, tun_req, active_sub_yaml.as_deref())
        .map_err(|e| e.to_string())?;
    let old_settings = effective_settings(settings, old_port);
    let rollback_yaml =
        build_runtime_config(&old_settings, mode, false, active_sub_yaml.as_deref())
            .map_err(|err| err.to_string())?;

    if machine.status.is_under_helper() {
        let hc = helper.client().ok_or("特权助手客户端不可用")?;
        let tun_configs = if tun_req {
            Some((
                build_runtime_config(&eff_new, mode, false, active_sub_yaml.as_deref())
                    .map_err(|err| err.to_string())?,
                build_runtime_config(&old_settings, mode, true, active_sub_yaml.as_deref())
                    .map_err(|err| err.to_string())?,
            ))
        } else {
            None
        };
        accounting
            .finalize_before_core_stop(client.as_ref(), mode, settings, unix_now())
            .await;
        streams.disconnect();
        if let Some((new_tun_off_yaml, rollback_tun_yaml)) = tun_configs {
            // Step 1: Hot-disable TUN on old_port so macOS utun/DNS/routes tear down cleanly
            // before the helper restarts `meow` on `new_port`.
            match hc.apply_core(rollback_yaml.clone(), false).await {
                Ok(_) => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err(err) => {
                    warn!(
                        old_port = old_port.get(),
                        error = %err,
                        "pre-disabling TUN before port rebind failed; continuing with port restart"
                    );
                }
            }

            // Step 2: Rebind to new_port with TUN off to avoid a SIGTERM-to-spawn utun race.
            let status = match hc.apply_core(new_tun_off_yaml.clone(), false).await {
                Ok(status) => status,
                Err(err) => {
                    *client = None;
                    hc.apply_core(rollback_yaml.clone(), false)
                        .await
                        .map_err(|failure| format!("{err}；恢复原端口失败：{failure}"))?;
                    let restored;
                    let mut yaml = rollback_yaml;
                    match hc.apply_core(rollback_tun_yaml.clone(), true).await {
                        Ok(status) => {
                            restored = status;
                            yaml = rollback_tun_yaml;
                        }
                        Err(tun_err) => {
                            warn!(error = %tun_err, "failed to restore TUN on rollback");
                            restored = hc
                                .apply_core(yaml.clone(), false)
                                .await
                                .map_err(|failure| format!("{err}；恢复原端口失败：{failure}"))?;
                            helper.tun_desired = false;
                            helper.tun_status = TunStatus::Off;
                            emit.send(BackendEvent::Tun(TunStatus::Off));
                        }
                    }
                    restore_helper_session(
                        restored, &yaml, dirs, settings, helper, client, machine, streams, emit,
                    )
                    .await?;
                    return Err(err.to_string());
                }
            };

            let _ = atomic_write_private(&dirs.config_yaml, new_tun_off_yaml.as_bytes());
            helper.core_pid = status.core_pid;
            if let Ok(new_client) = make_helper_core_client(&status) {
                *client = Some(new_client);
            }
            let ver = status.core_version.unwrap_or_else(|| "0.30.0".to_string());
            let _ = step_supervision_running(machine, ver, status.core_pid, true);
            emit.send(BackendEvent::CoreStatus(machine.status.clone()));

            // Step 3: Same-PID hot-reload TUN back on at new_port (1 brief retry on tun_apply_failed).
            let tun_restore_res = match hc.apply_core(new_yaml.clone(), true).await {
                Err(HelperClientError::Remote { ref code, .. }) if code == "tun_apply_failed" => {
                    warn!(
                        new_port = new_port.get(),
                        "TUN hot-reload after port rebind failed with tun_apply_failed; retrying once"
                    );
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    hc.apply_core(new_yaml.clone(), true).await
                }
                other => other,
            };

            let tun_degraded = match tun_restore_res {
                Ok(tun_st) => {
                    let _ = atomic_write_private(&dirs.config_yaml, new_yaml.as_bytes());
                    helper.core_pid = tun_st.core_pid;
                    if let Ok(new_client) = make_helper_core_client(&tun_st) {
                        *client = Some(new_client);
                    }
                    if helper.tun_status != TunStatus::Running {
                        helper.tun_status = TunStatus::Running;
                        emit.send(BackendEvent::Tun(TunStatus::Running));
                    }
                    false
                }
                Err(tun_err) => {
                    warn!(
                        new_port = new_port.get(),
                        error = %tun_err,
                        "keeping new port after TUN restore failed; degrading TUN to off"
                    );
                    helper.tun_desired = false;
                    let (next_status, detail) = match &tun_err {
                        HelperClientError::Remote { code, message } if code == "tun_blocked" => (
                            TunStatus::BlockedByOther {
                                reason: message.clone(),
                            },
                            message.clone(),
                        ),
                        _ => (TunStatus::Off, tun_err.to_string()),
                    };
                    helper.tun_status = next_status.clone();
                    emit.send(BackendEvent::Tun(next_status));
                    emit.toast_formatted_error(
                        "代理端口已切换，但恢复 TUN 模式失败",
                        format_text_error(
                            &format!(
                                "本地监听端口已切换为 {}，但恢复 TUN 模式失败，已暂时关闭 TUN。",
                                new_port.get()
                            ),
                            &detail,
                        ),
                    );
                    true
                }
            };

            if let Some(c) = client.as_ref() {
                replay_active_disabled_rules(c, dirs, settings).await;
                streams.reconnect(
                    Some(c),
                    machine.status.is_running(),
                    settings.log_level,
                    emit,
                );
            }
            return Ok(PortChangeOutcome { tun_degraded });
        }

        match hc.apply_core(new_yaml.clone(), false).await {
            Ok(status) => {
                let _ = atomic_write_private(&dirs.config_yaml, new_yaml.as_bytes());
                helper.core_pid = status.core_pid;
                if let Ok(new_client) = make_helper_core_client(&status) {
                    *client = Some(new_client);
                }
                if let Some(c) = client.as_ref() {
                    replay_active_disabled_rules(c, dirs, settings).await;
                    let ver = status.core_version.unwrap_or_else(|| "0.30.0".to_string());
                    let _ = step_supervision_running(machine, ver, status.core_pid, true);
                    emit.send(BackendEvent::CoreStatus(machine.status.clone()));
                    streams.reconnect(
                        Some(c),
                        machine.status.is_running(),
                        settings.log_level,
                        emit,
                    );
                }
                return Ok(PortChangeOutcome {
                    tun_degraded: false,
                });
            }
            Err(err) => {
                *client = None;
                let restored = hc
                    .apply_core(rollback_yaml.clone(), false)
                    .await
                    .map_err(|failure| format!("{err}；恢复原端口失败：{failure}"))?;
                restore_helper_session(
                    restored,
                    &rollback_yaml,
                    dirs,
                    settings,
                    helper,
                    client,
                    machine,
                    streams,
                    emit,
                )
                .await?;
                return Err(err.to_string());
            }
        }
    }

    let binary = store.resolve_binary().map_err(|e| e.to_string())?;
    let control = client.as_ref().ok_or("内核控制接口不可用")?;
    validate_and_commit_yaml(dirs, &binary, &new_yaml).await?;
    accounting
        .finalize_before_core_stop(Some(control), mode, settings, unix_now())
        .await;
    streams.disconnect();
    if let Some(mut old_core) = managed_core.take() {
        old_core.stop_gracefully().await;
    }
    let (core, live_ver, failure) = match start_checked(&binary, dirs, control, new_port).await {
        Ok((core, version)) => (core, version, None),
        Err(err) => {
            let restored = async {
                atomic_write_private(&dirs.config_yaml, rollback_yaml.as_bytes())
                    .map_err(|error| error.to_string())?;
                start_checked(&binary, dirs, control, old_port).await
            }
            .await;
            match restored {
                Ok((core, version)) => (core, version, Some(err)),
                Err(reason) => {
                    *client = None;
                    return Err(format!("{err}；恢复原端口失败：{reason}"));
                }
            }
        }
    };
    *managed_core = Some(core);
    let pid = managed_core.as_ref().and_then(ManagedCore::pid);
    let _ = machine.step(CoreEvent::SupervisionTransferred {
        version: live_ver,
        pid,
        started_at_unix: unix_now(),
        under_helper: false,
    });
    emit.send(BackendEvent::CoreStatus(machine.status.clone()));
    if let Some(c) = client.as_ref() {
        replay_active_disabled_rules(c, dirs, settings).await;
        streams.reconnect(
            Some(c),
            machine.status.is_running(),
            settings.log_level,
            emit,
        );
    }
    if let Some(err) = failure {
        return Err(format!("{err}；已恢复原端口 {old_port}"));
    }
    Ok(PortChangeOutcome {
        tun_degraded: false,
    })
}
