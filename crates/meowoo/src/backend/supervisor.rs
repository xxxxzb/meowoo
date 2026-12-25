use super::*;

const TUN_RECOVERY_RETRY_BACKOFFS: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(1000),
];

/// Applies a TUN-enabled helper config, retrying bounded times on transient `tun_apply_failed`
/// (e.g. macOS `SIGTERM -> utun` teardown races right after an app restart or core stop).
pub(super) async fn apply_core_tun_with_backoff(
    hc: &HelperClient,
    yaml: &str,
    shutdown: &CancellationToken,
) -> Result<meowoo_helper_proto::HelperStatus, HelperClientError> {
    let mut attempt = 0usize;
    loop {
        match hc.apply_core(yaml.to_owned(), true).await {
            Err(HelperClientError::Remote { code, message }) if code == "tun_apply_failed" => {
                let Some(&delay) = TUN_RECOVERY_RETRY_BACKOFFS.get(attempt) else {
                    return Err(HelperClientError::Remote { code, message });
                };
                attempt += 1;
                warn!(
                    attempt,
                    delay_ms = delay.as_millis(),
                    error = %message,
                    "TUN apply failed with transient tun_apply_failed; retrying after backoff"
                );
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => {
                        return Err(HelperClientError::Remote {
                            code: "shutting_down".into(),
                            message: "cancelled during TUN recovery backoff".into(),
                        });
                    }
                    _ = tokio::time::sleep(delay) => {}
                }
            }
            other => return other,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PortChangeOutcome {
    pub(super) tun_degraded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SpawnedCoreMeta {
    pub(super) under_helper: bool,
    pub(super) binary_version: Option<CoreVersion>,
}

async fn probe_committed_store_version(store: &CoreStore) -> Option<CoreVersion> {
    let ptr = store.read_pointer().ok().flatten()?;
    let bin = store
        .resolve_binary_for_version(&ptr.version)
        .ok()
        .flatten()?;
    validate_version(&bin).await.ok()
}

pub(super) async fn resolve_helper_binary_version(
    store: &CoreStore,
    reported_version: Option<&str>,
) -> Option<CoreVersion> {
    if let Some(ver) = reported_version.and_then(CoreVersion::parse_api_version) {
        if ver.pre.is_none() && ver.build.is_none() {
            if let Some(committed) = probe_committed_store_version(store).await
                && (committed.major, committed.minor, committed.patch)
                    == (ver.major, ver.minor, ver.patch)
            {
                return Some(committed);
            }
        } else if ver.build.is_none()
            && let Some(committed) = probe_committed_store_version(store).await
            && (committed.major, committed.minor, committed.patch)
                == (ver.major, ver.minor, ver.patch)
            && committed.pre == ver.pre
            && committed.build.is_some()
        {
            return Some(committed);
        }
        return Some(ver);
    }
    probe_committed_store_version(store).await
}

pub(super) async fn reconcile_helper_status_version(
    store: &CoreStore,
    reported_version: Option<&str>,
    fallback: &str,
) -> String {
    let raw = reported_version.unwrap_or(fallback);
    let binary_version = resolve_helper_binary_version(store, reported_version).await;
    CoreVersion::reconcile_live_version(raw, binary_version.as_ref())
}

pub(super) enum RuleRestore {
    ReplayDisabled,
    Adopt,
}

impl<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> BackendRuntime<B, H, K>
{
    pub(super) async fn reap_exited_user_core(&mut self) -> bool {
        let Some(core) = self.managed_core.as_mut() else {
            return false;
        };
        let Ok(Some(exit)) = core.try_wait() else {
            return false;
        };
        self.managed_core = None;
        let _ = self.accounting.flush_if_dirty(unix_now());
        self.accounting.reset_core_cursor();
        let fx = self.machine.step(CoreEvent::ProcessExited {
            code: exit.code(),
            reason: format!("核心进程意外退出 ({exit})"),
        });
        self.emit
            .send(BackendEvent::CoreStatus(self.machine.status.clone()));
        self.execute_effects(fx).await;
        true
    }

    pub(super) async fn cancel_session_tasks(&mut self) {
        if let Some(active) = self.delay_test.take() {
            active.cancel();
        }
        if let Some(cancel) = self.rule_provider_refresh.take() {
            cancel.cancel();
        }
        self.sysproxy_coord.drain_for_shutdown().await;
    }

    pub(super) async fn teardown_core_and_proxy(&mut self) {
        info!("shutting down Meowoo backend");
        self.accounting
            .finalize_before_core_stop(self.client.as_ref(), self.mode, &self.settings, unix_now())
            .await;
        self.cancel_session_tasks().await;
        match disable_sysproxy_if_ours(self.sysproxy_coord.service(), self.active_port.get()).await
        {
            Ok(state) => self.sysproxy_coord.note_observed_state(state),
            Err(err) => warn!(error = %err, "failed to restore system proxy on shutdown"),
        }
        self.streams.disconnect();
        if let Some(mut core) = self.managed_core.take() {
            core.stop_gracefully().await;
        }
        if let Err(err) = self.rollback_pending_helper_core().await {
            warn!(error = %err, "failed to roll back unverified helper core on shutdown");
        }
        let should_stop_helper_core = core_is_under_helper(&self.machine)
            || self.pending_under_helper
            || self.helper.core_pid.is_some()
            || self.helper.should_supervise_under_helper();
        if should_stop_helper_core && let Some(hc) = self.helper.client() {
            // If TUN is currently active, hot-disable TUN before SIGTERM so macOS tears down
            // utun/DNS/routes cleanly and the relaunched instance avoids a utun race.
            if (self.helper.tun_status.is_active() || self.helper.tun_desired)
                && self.helper.core_pid.is_some()
                && let Ok(active_sub_yaml) = load_active_profile_yaml(&self.dirs, &self.settings)
                && let Ok(tun_off_yaml) = build_runtime_config_with_system_hosts(
                    &effective_settings(&self.settings, self.active_port),
                    self.mode,
                    false,
                    active_sub_yaml.as_deref(),
                    &self.system_hosts,
                )
            {
                match hc
                    .clone()
                    .with_timeout(Duration::from_secs(4))
                    .apply_core(tun_off_yaml, false)
                    .await
                {
                    Ok(_) => {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                    }
                    Err(err) => {
                        warn!(
                            error = %err,
                            "pre-disabling TUN before helper teardown failed; proceeding with stop_core"
                        );
                    }
                }
            }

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
                    hc.clone().with_timeout(Duration::from_secs(8)).stop_core().await,
                    Ok(st) if !st.core_running
                );
            }
            if !stop_ok {
                warn!("helper core stop still unconfirmed; waiting for saved port release");
                let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
                while tokio::time::Instant::now() < deadline {
                    if is_loopback_port_free(self.active_port.get()) {
                        stop_ok = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            }
            if !stop_ok {
                warn!(
                    port = self.active_port.get(),
                    "helper core may still hold the saved port after teardown"
                );
            }
            self.helper.core_pid = None;
            self.helper.tun_status = TunStatus::Off;
            self.pending_under_helper = false;
            self.pending_core_version = None;
        }
        let _ = self.machine.step(CoreEvent::StopRequested);
    }

    pub(super) async fn execute_effects(&mut self, effects: Vec<CoreEffect>) {
        self.execute_effects_with_rules(effects, RuleRestore::ReplayDisabled)
            .await;
    }

    pub(super) async fn execute_effects_with_rules(
        &mut self,
        effects: Vec<CoreEffect>,
        restore: RuleRestore,
    ) {
        let eff = effective_settings(&self.settings, self.active_port);
        for effect in effects {
            match effect {
                CoreEffect::ReapStalePid => {
                    if !self.helper.should_supervise_under_helper() {
                        reap_stale_pid(&self.dirs).await;
                    }
                }
                CoreEffect::SpawnCore => match self.prepare_and_spawn_core(&eff).await {
                    Ok(meta) => {
                        self.pending_under_helper = meta.under_helper;
                        self.pending_core_version = meta.binary_version;
                    }
                    Err(err) => {
                        self.pending_under_helper = false;
                        self.pending_core_version = None;
                        self.client = None;
                        let _ = self
                            .internal_tx
                            .send(CoreEvent::HealthCheckFailed { reason: err })
                            .await;
                    }
                },
                CoreEffect::StartHealthCheck => {
                    if let Some(c) = self.client.clone() {
                        let port = eff.mixed_port.get();
                        let under_helper = self.pending_under_helper;
                        let pending_version = self.pending_core_version.clone();
                        let pid = active_core_pid(self.managed_core.as_ref(), &self.helper);
                        let tx = self.internal_tx.clone();
                        let shutdown = self.shutdown.clone();
                        tokio::spawn(async move {
                            let res = tokio::select! {
                                biased;
                                _ = shutdown.cancelled() => return,
                                res = health_check(&c, port, Duration::from_secs(5)) => res,
                            };
                            match res {
                                Ok(api_version) => {
                                    let version = CoreVersion::reconcile_live_version(
                                        &api_version,
                                        pending_version.as_ref(),
                                    );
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
                    self.backoff_deadline =
                        Some(tokio::time::Instant::now() + Duration::from_secs(wait_secs));
                }
                CoreEffect::StopCore => {
                    self.accounting
                        .finalize_before_core_stop(
                            self.client.as_ref(),
                            self.mode,
                            &eff,
                            unix_now(),
                        )
                        .await;
                    if let Some(mut core) = self.managed_core.take() {
                        core.stop_gracefully().await;
                    }
                    if (self.helper.core_pid.is_some()
                        || core_is_under_helper(&self.machine)
                        || self.pending_under_helper)
                        && let Some(hc) = self.helper.client()
                    {
                        let _ = hc.with_timeout(Duration::from_secs(8)).stop_core().await;
                        self.helper.core_pid = None;
                        self.pending_under_helper = false;
                        self.pending_core_version = None;
                        if self.helper.tun_status.is_active() {
                            self.helper.tun_status = TunStatus::Off;
                            self.emit.send(BackendEvent::Tun(TunStatus::Off));
                        }
                    }
                }
                CoreEffect::DisconnectStreams => {
                    ActiveDelayTest::cancel_chain(&mut self.delay_test, &self.emit);
                    self.streams.disconnect();
                }
                CoreEffect::ConnectStreams => {
                    let dialers = std::fs::read_to_string(&self.dirs.config_yaml)
                        .map(|yaml| meowoo_core_manager::config_gen::runtime_dialers(&yaml))
                        .unwrap_or_default();
                    self.emit.send(BackendEvent::ProxyDialers(dialers));
                    if let Some(c) = self.client.clone() {
                        match restore {
                            RuleRestore::ReplayDisabled => {
                                replay_active_disabled_rules(
                                    &c,
                                    &self.dirs,
                                    &eff,
                                    &self.system_hosts,
                                    &self.emit,
                                )
                                .await;
                            }
                            RuleRestore::Adopt => {
                                if let Err(reason) = self.sync_adopted_rules(&c, &eff).await {
                                    self.emit.toast_formatted_error(
                                        "未能同步接管的规则，请重新加载配置",
                                        format_text_error(
                                            "请核对当前规则后再编辑。",
                                            &sanitize_validation_error(&reason, &self.dirs),
                                        ),
                                    );
                                }
                            }
                        }
                        self.streams
                            .reconnect(Some(&c), true, eff.log_level, &self.emit);
                        self.streams
                            .full_bootstrap_done
                            .store(false, Ordering::Release);
                        let full_bootstrap = self.streams.is_main_visible();
                        let emit_c = Arc::clone(&self.emit);
                        if full_bootstrap {
                            let cancel = self.streams.begin_bootstrap();
                            let done = Arc::clone(&self.streams.full_bootstrap_done);
                            tokio::spawn(async move {
                                bootstrap_main_visible_state(&c, &emit_c, true, cancel, done).await;
                            });
                        } else {
                            let shutdown = self.streams.begin_bootstrap();
                            tokio::spawn(async move {
                                tokio::select! {
                                    biased;
                                    _ = shutdown.cancelled() => return,
                                    res = c.configs() => {
                                        if let Ok(cfg) = res {
                                            emit_c.send(BackendEvent::Config(cfg));
                                        }
                                    }
                                }
                                tokio::select! {
                                    biased;
                                    _ = shutdown.cancelled() => {}
                                    (rules,res) = async {tokio::join!(c.rules(),c.proxies())} => {
                                        emit_c.send(BackendEvent::Rules(rules.unwrap_or_default()));
                                        if let Ok(proxies) = res {
                                            emit_c.send(BackendEvent::Proxies(proxies));
                                        }
                                    }
                                }
                            });
                        }
                    }
                }
                CoreEffect::RunUpgrade { .. } => {
                    let _ = self
                        .internal_tx
                        .send(CoreEvent::UpgradeAborted {
                            reason: "缺少已校验的升级包，请重新检查更新".into(),
                        })
                        .await;
                }
                CoreEffect::SpawnPreviousCore => {
                    let previous_helper_pid = self.helper.core_pid;
                    if let Some(mut candidate) = self.managed_core.take() {
                        candidate.stop_gracefully().await;
                    }
                    match self.prepare_and_spawn_core(&eff).await {
                        Ok(meta) => {
                            if previous_helper_pid.is_some()
                                && (!meta.under_helper
                                    || previous_helper_pid != self.helper.core_pid)
                            {
                                self.accounting.reset_core_cursor();
                            }
                            self.pending_under_helper = meta.under_helper;
                            self.pending_core_version = meta.binary_version.clone();
                            if let Some(c) = self.client.as_ref() {
                                match health_check(c, eff.mixed_port.get(), Duration::from_secs(5))
                                    .await
                                {
                                    Ok(api_ver) => {
                                        let ver = CoreVersion::reconcile_live_version(
                                            &api_ver,
                                            meta.binary_version.as_ref(),
                                        );
                                        let pid = active_core_pid(
                                            self.managed_core.as_ref(),
                                            &self.helper,
                                        );
                                        let _ = self
                                            .internal_tx
                                            .send(CoreEvent::RollbackSucceeded {
                                                version: ver,
                                                pid,
                                                started_at_unix: unix_now(),
                                                under_helper: meta.under_helper,
                                            })
                                            .await;
                                    }
                                    Err(e) => {
                                        let _ = self
                                            .internal_tx
                                            .send(CoreEvent::RollbackFailed {
                                                reason: e.to_string(),
                                            })
                                            .await;
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            let _ = self
                                .internal_tx
                                .send(CoreEvent::RollbackFailed { reason: e })
                                .await;
                        }
                    }
                }
                CoreEffect::NotifyError { title, detail } => {
                    self.emit.toast_formatted_error(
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

    pub(super) async fn prepare_and_spawn_core(
        &mut self,
        eff: &AppSettings,
    ) -> Result<SpawnedCoreMeta, String> {
        self.rollback_pending_helper_core().await?;
        self.dirs.ensure_layout().map_err(|e| e.to_string())?;
        let secret = ensure_secret_file(&self.dirs).map_err(|e| e.to_string())?;
        let active_sub_yaml = load_active_profile_yaml(&self.dirs, eff)?;

        if self.helper.should_supervise_under_helper()
            && let Some(hc) = self.helper.client()
        {
            // Stop any stray user-mode process before handing off to helper.
            if let Some(mut old) = self.managed_core.take() {
                old.stop_gracefully().await;
            }
            let tun_req = self.helper.tun_desired;
            let yaml_tun_off = build_runtime_config_with_system_hosts(
                eff,
                self.mode,
                false,
                active_sub_yaml.as_deref(),
                &self.system_hosts,
            )
            .map_err(|e| e.to_string())?;
            let yaml_tun_on = if tun_req {
                Some(
                    build_runtime_config_with_system_hosts(
                        eff,
                        self.mode,
                        true,
                        active_sub_yaml.as_deref(),
                        &self.system_hosts,
                    )
                    .map_err(|e| e.to_string())?,
                )
            } else {
                None
            };

            // Two-phase cold start when restoring TUN on an idle helper: bring up the base core
            // with TUN off first, then hot-switch TUN on with backoff retries so a transient macOS
            // `SIGTERM -> utun` teardown race after restart does not drop TUN.
            let mut base_ready_status = None;
            let apply_res = if let Some(tun_yaml) = yaml_tun_on.as_deref() {
                if self.helper.core_pid.is_none() {
                    match hc.apply_core(yaml_tun_off.clone(), false).await {
                        Ok(base_status) => {
                            let _ = atomic_write_private(
                                &self.dirs.config_yaml,
                                yaml_tun_off.as_bytes(),
                            );
                            self.helper.core_pid = base_status.core_pid;
                            self.helper.consecutive_probe_failures = 0;
                            base_ready_status = Some(base_status);
                            apply_core_tun_with_backoff(&hc, tun_yaml, &self.shutdown).await
                        }
                        Err(err) => Err(err),
                    }
                } else {
                    apply_core_tun_with_backoff(&hc, tun_yaml, &self.shutdown).await
                }
            } else {
                hc.apply_core(yaml_tun_off.clone(), false).await
            };

            match apply_res {
                Ok(status) => {
                    let applied_yaml = yaml_tun_on.as_deref().unwrap_or(&yaml_tun_off);
                    let _ = atomic_write_private(&self.dirs.config_yaml, applied_yaml.as_bytes());
                    self.helper.core_pid = status.core_pid;
                    self.helper.consecutive_probe_failures = 0;
                    let next_tun = if status.tun_enabled {
                        TunStatus::Running
                    } else {
                        TunStatus::Off
                    };
                    if self.helper.tun_status != next_tun {
                        self.helper.tun_status = next_tun.clone();
                        self.emit.send(BackendEvent::Tun(next_tun));
                    }
                    self.client = Some(make_helper_core_client(&status)?);
                    let binary_version =
                        resolve_helper_binary_version(&self.store, status.core_version.as_deref())
                            .await;
                    return Ok(SpawnedCoreMeta {
                        under_helper: true,
                        binary_version,
                    });
                }
                Err(HelperClientError::VersionMismatch {
                    installed,
                    expected,
                }) => {
                    self.helper.service_state = HelperServiceState::VersionMismatch {
                        installed,
                        expected,
                    };
                    self.helper.tun_desired = false;
                    self.helper.tun_status = TunStatus::HelperVersionMismatch {
                        installed,
                        expected,
                    };
                    self.helper.core_pid = None;
                    self.emit
                        .send(BackendEvent::HelperService(self.helper.service_state));
                    self.emit
                        .send(BackendEvent::Tun(self.helper.tun_status.clone()));
                    // Fall through to user-mode ManagedCore so proxy remains available.
                }
                Err(HelperClientError::Remote { code, message })
                    if tun_req && (code == "tun_blocked" || code == "tun_apply_failed") =>
                {
                    self.helper.tun_desired = false;
                    self.helper.tun_status = if code == "tun_blocked" {
                        TunStatus::BlockedByOther {
                            reason: message.clone(),
                        }
                    } else {
                        TunStatus::Off
                    };
                    self.emit
                        .send(BackendEvent::Tun(self.helper.tun_status.clone()));
                    self.emit.toast_formatted_error(
                        "恢复 TUN 模式失败",
                        format_text_error("无法恢复 TUN 模式，已回退为普通代理模式。", &message),
                    );
                    let st = if let Some(base_st) = base_ready_status {
                        base_st
                    } else {
                        hc.apply_core(yaml_tun_off.clone(), false)
                            .await
                            .map_err(|e| e.to_string())?
                    };
                    let _ = atomic_write_private(&self.dirs.config_yaml, yaml_tun_off.as_bytes());
                    self.helper.core_pid = st.core_pid;
                    self.client = Some(make_helper_core_client(&st)?);
                    let binary_version =
                        resolve_helper_binary_version(&self.store, st.core_version.as_deref())
                            .await;
                    return Ok(SpawnedCoreMeta {
                        under_helper: true,
                        binary_version,
                    });
                }
                Err(err) if err.is_unavailable() && self.helper.is_permanently_absent_on_host() => {
                    warn!(error = %err, "helper removed externally; falling back to user-mode core");
                    self.helper.service_state = HelperServiceState::NotInstalled;
                    self.helper.tun_desired = false;
                    self.helper.tun_status = TunStatus::Off;
                    self.helper.core_pid = None;
                    self.emit
                        .send(BackendEvent::HelperService(self.helper.service_state));
                    self.emit.send(BackendEvent::Tun(TunStatus::Off));
                    // Fall through to user-mode ManagedCore so connectivity recovers automatically.
                }
                Err(err) => {
                    return Err(err.to_string());
                }
            }
        }

        let binary_version = self
            .spawn_user_mode_core(eff, active_sub_yaml.as_deref(), secret)
            .await?;
        Ok(SpawnedCoreMeta {
            under_helper: false,
            binary_version,
        })
    }

    pub(super) async fn spawn_user_mode_core(
        &mut self,
        eff: &AppSettings,
        active_sub_yaml: Option<&str>,
        secret: String,
    ) -> Result<Option<CoreVersion>, String> {
        let binary = self.store.resolve_binary().map_err(|e| e.to_string())?;
        let yaml = build_runtime_config_with_system_hosts(
            eff,
            self.mode,
            false,
            active_sub_yaml,
            &self.system_hosts,
        )
        .map_err(|e| e.to_string())?;
        atomic_write_private(&self.dirs.config_yaml, yaml.as_bytes()).map_err(|e| e.to_string())?;

        validate_config(&binary, &self.dirs.home_dir, &self.dirs.config_yaml)
            .await
            .map_err(|e| e.to_string())?;
        let binary_version = validate_version(&binary).await.ok();

        let core = ManagedCore::spawn(&binary, &self.dirs).map_err(|e| e.to_string())?;
        self.managed_core = Some(core);
        self.client = Some(make_core_client(&self.dirs, secret));
        Ok(binary_version)
    }

    async fn restore_helper_session(
        &mut self,
        status: meowoo_helper_proto::HelperStatus,
        yaml: &str,
    ) -> Result<(), String> {
        if !status.core_running {
            return Err("特权助手未能恢复旧内核".into());
        }
        let control = make_helper_core_client(&status)?;
        if let Err(err) = atomic_write_private(&self.dirs.config_yaml, yaml.as_bytes()) {
            self.emit.toast_formatted_error(
                "已恢复内核，但保存配置失败",
                format_io_error("保存运行配置", &err),
            );
        }
        self.helper.core_pid = status.core_pid;
        let fallback = self
            .machine
            .status
            .running_version()
            .unwrap_or_default()
            .to_owned();
        let version =
            reconcile_helper_status_version(&self.store, status.core_version.as_deref(), &fallback)
                .await;
        step_supervision_running(&mut self.machine, version, status.core_pid, true);
        self.emit
            .send(BackendEvent::CoreStatus(self.machine.status.clone()));
        replay_active_disabled_rules(
            &control,
            &self.dirs,
            &self.settings,
            &self.system_hosts,
            &self.emit,
        )
        .await;
        self.streams
            .reconnect(Some(&control), true, self.settings.log_level, &self.emit);
        self.client = Some(control);
        Ok(())
    }

    pub(super) async fn restart_core_on_port(
        &mut self,
        new_port: Port,
        old_port: Port,
    ) -> Result<PortChangeOutcome, String> {
        let active_sub_yaml = load_active_profile_yaml(&self.dirs, &self.settings)?;
        let eff_new = effective_settings(&self.settings, new_port);
        let under_helper = core_is_under_helper(&self.machine);
        let tun_req = under_helper && self.helper.tun_desired;
        let new_yaml = build_runtime_config_with_system_hosts(
            &eff_new,
            self.mode,
            tun_req,
            active_sub_yaml.as_deref(),
            &self.system_hosts,
        )
        .map_err(|e| e.to_string())?;
        let old_settings = effective_settings(&self.settings, old_port);
        let rollback_yaml = build_runtime_config_with_system_hosts(
            &old_settings,
            self.mode,
            false,
            active_sub_yaml.as_deref(),
            &self.system_hosts,
        )
        .map_err(|err| err.to_string())?;

        if under_helper {
            let hc = self.helper.client().ok_or("特权助手客户端不可用")?;
            let tun_configs = if tun_req {
                Some((
                    build_runtime_config_with_system_hosts(
                        &eff_new,
                        self.mode,
                        false,
                        active_sub_yaml.as_deref(),
                        &self.system_hosts,
                    )
                    .map_err(|err| err.to_string())?,
                    build_runtime_config_with_system_hosts(
                        &old_settings,
                        self.mode,
                        true,
                        active_sub_yaml.as_deref(),
                        &self.system_hosts,
                    )
                    .map_err(|err| err.to_string())?,
                ))
            } else {
                None
            };
            self.accounting
                .finalize_before_core_stop(
                    self.client.as_ref(),
                    self.mode,
                    &self.settings,
                    unix_now(),
                )
                .await;
            self.streams.disconnect();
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
                        self.client = None;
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
                                restored = hc.apply_core(yaml.clone(), false).await.map_err(
                                    |failure| format!("{err}；恢复原端口失败：{failure}"),
                                )?;
                                self.helper.tun_desired = false;
                                self.helper.tun_status = TunStatus::Off;
                                self.emit.send(BackendEvent::Tun(TunStatus::Off));
                            }
                        }
                        self.restore_helper_session(restored, &yaml).await?;
                        return Err(err.to_string());
                    }
                };

                let _ = atomic_write_private(&self.dirs.config_yaml, new_tun_off_yaml.as_bytes());
                self.helper.core_pid = status.core_pid;
                if let Ok(new_client) = make_helper_core_client(&status) {
                    self.client = Some(new_client);
                }
                let ver = reconcile_helper_status_version(
                    &self.store,
                    status.core_version.as_deref(),
                    "0.30.0",
                )
                .await;
                let _ = step_supervision_running(&mut self.machine, ver, status.core_pid, true);
                self.emit
                    .send(BackendEvent::CoreStatus(self.machine.status.clone()));

                // Step 3: Same-PID hot-reload TUN back on at new_port (1 brief retry on tun_apply_failed).
                let tun_restore_res = match hc.apply_core(new_yaml.clone(), true).await {
                    Err(HelperClientError::Remote { ref code, .. })
                        if code == "tun_apply_failed" =>
                    {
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
                        let _ = atomic_write_private(&self.dirs.config_yaml, new_yaml.as_bytes());
                        self.helper.core_pid = tun_st.core_pid;
                        if let Ok(new_client) = make_helper_core_client(&tun_st) {
                            self.client = Some(new_client);
                        }
                        if self.helper.tun_status != TunStatus::Running {
                            self.helper.tun_status = TunStatus::Running;
                            self.emit.send(BackendEvent::Tun(TunStatus::Running));
                        }
                        false
                    }
                    Err(tun_err) => {
                        warn!(
                            new_port = new_port.get(),
                            error = %tun_err,
                            "keeping new port after TUN restore failed; degrading TUN to off"
                        );
                        self.helper.tun_desired = false;
                        let (next_status, detail) = match &tun_err {
                            HelperClientError::Remote { code, message }
                                if code == "tun_blocked" =>
                            {
                                (
                                    TunStatus::BlockedByOther {
                                        reason: message.clone(),
                                    },
                                    message.clone(),
                                )
                            }
                            _ => (TunStatus::Off, tun_err.to_string()),
                        };
                        self.helper.tun_status = next_status.clone();
                        self.emit.send(BackendEvent::Tun(next_status));
                        self.emit.toast_formatted_error(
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

                if let Some(c) = self.client.as_ref() {
                    replay_active_disabled_rules(
                        c,
                        &self.dirs,
                        &self.settings,
                        &self.system_hosts,
                        &self.emit,
                    )
                    .await;
                    self.streams.reconnect(
                        Some(c),
                        self.machine.status.is_running(),
                        self.settings.log_level,
                        &self.emit,
                    );
                }
                return Ok(PortChangeOutcome { tun_degraded });
            }

            match hc.apply_core(new_yaml.clone(), false).await {
                Ok(status) => {
                    let _ = atomic_write_private(&self.dirs.config_yaml, new_yaml.as_bytes());
                    self.helper.core_pid = status.core_pid;
                    if let Ok(new_client) = make_helper_core_client(&status) {
                        self.client = Some(new_client);
                    }
                    if let Some(c) = self.client.as_ref() {
                        replay_active_disabled_rules(
                            c,
                            &self.dirs,
                            &self.settings,
                            &self.system_hosts,
                            &self.emit,
                        )
                        .await;
                        let ver = reconcile_helper_status_version(
                            &self.store,
                            status.core_version.as_deref(),
                            "0.30.0",
                        )
                        .await;
                        let _ =
                            step_supervision_running(&mut self.machine, ver, status.core_pid, true);
                        self.emit
                            .send(BackendEvent::CoreStatus(self.machine.status.clone()));
                        self.streams.reconnect(
                            Some(c),
                            self.machine.status.is_running(),
                            self.settings.log_level,
                            &self.emit,
                        );
                    }
                    return Ok(PortChangeOutcome {
                        tun_degraded: false,
                    });
                }
                Err(err) => {
                    self.client = None;
                    let restored = hc
                        .apply_core(rollback_yaml.clone(), false)
                        .await
                        .map_err(|failure| format!("{err}；恢复原端口失败：{failure}"))?;
                    self.restore_helper_session(restored, &rollback_yaml)
                        .await?;
                    return Err(err.to_string());
                }
            }
        }

        let binary = self.store.resolve_binary().map_err(|e| e.to_string())?;
        let control = self.client.clone().ok_or("内核控制接口不可用")?;
        validate_and_commit_yaml(&self.dirs, &binary, &new_yaml).await?;
        self.accounting
            .finalize_before_core_stop(Some(&control), self.mode, &self.settings, unix_now())
            .await;
        self.streams.disconnect();
        if let Some(mut old_core) = self.managed_core.take() {
            old_core.stop_gracefully().await;
        }
        let (core, live_ver, failure) =
            match start_checked(&binary, &self.dirs, &control, new_port).await {
                Ok((core, version)) => (core, version, None),
                Err(err) => {
                    let restored = async {
                        atomic_write_private(&self.dirs.config_yaml, rollback_yaml.as_bytes())
                            .map_err(|error| error.to_string())?;
                        start_checked(&binary, &self.dirs, &control, old_port).await
                    }
                    .await;
                    match restored {
                        Ok((core, version)) => (core, version, Some(err)),
                        Err(reason) => {
                            self.client = None;
                            return Err(format!("{err}；恢复原端口失败：{reason}"));
                        }
                    }
                }
            };
        self.managed_core = Some(core);
        let pid = self.managed_core.as_ref().and_then(ManagedCore::pid);
        let _ = self.machine.step(CoreEvent::SupervisionTransferred {
            version: live_ver,
            pid,
            started_at_unix: unix_now(),
            under_helper: false,
        });
        self.emit
            .send(BackendEvent::CoreStatus(self.machine.status.clone()));
        if let Some(c) = self.client.as_ref() {
            replay_active_disabled_rules(
                c,
                &self.dirs,
                &self.settings,
                &self.system_hosts,
                &self.emit,
            )
            .await;
            self.streams.reconnect(
                Some(c),
                self.machine.status.is_running(),
                self.settings.log_level,
                &self.emit,
            );
        }
        if let Some(err) = failure {
            return Err(format!("{err}；已恢复原端口 {old_port}"));
        }
        Ok(PortChangeOutcome {
            tun_degraded: false,
        })
    }
}

pub(super) fn active_core_pid<H: HelperServiceInstaller + 'static>(
    managed_core: Option<&ManagedCore>,
    helper: &HelperBridge<H>,
) -> Option<u32> {
    managed_core.and_then(ManagedCore::pid).or(helper.core_pid)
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
    step_supervision_running_since(machine, version, pid, under_helper, unix_now())
}

pub(super) fn step_supervision_running_since(
    machine: &mut CoreMachine,
    version: String,
    pid: Option<u32>,
    under_helper: bool,
    started_at_unix: u64,
) -> Vec<CoreEffect> {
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
    let binary_version = validate_version(binary).await.ok();
    let mut core = ManagedCore::spawn(binary, dirs).map_err(|err| err.to_string())?;
    match health_check(control, port.get(), Duration::from_secs(5)).await {
        Ok(api_version) => Ok((
            core,
            CoreVersion::reconcile_live_version(&api_version, binary_version.as_ref()),
        )),
        Err(err) => {
            core.stop_gracefully().await;
            Err(err.to_string())
        }
    }
}
