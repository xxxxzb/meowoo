use super::*;
use CoreEffect::*;
use CoreEvent::{HealthCheckFailed, HealthCheckPassed, RollbackFailed, RollbackSucceeded};
use HelperClientError::Remote;
use TunRetry::{Immediate, Rebind, Recovery as RecoverTun};
use meowoo_core_manager::process::ProcessError;
use meowoo_helper_proto::HelperStatus;

pub(super) enum TunRetry<'a> {
    Immediate,
    Recovery(&'a CancellationToken),
    Rebind,
}

impl TunRetry<'_> {
    pub(super) async fn apply(
        self,
        hc: &HelperClient,
        yaml: String,
        tun: bool,
    ) -> Result<HelperActivation, HelperClientError> {
        let delays: &[u64] = match self {
            Immediate => &[],
            RecoverTun(_) => &[250, 500, 1000],
            Rebind => &[300],
        };
        let mut result = hc.apply_core(yaml.clone(), tun).await;
        for &delay_ms in delays {
            if !tun || !matches!(&result, Err(Remote { code, .. }) if code == "tun_apply_failed") {
                break;
            }
            warn!(
                delay_ms,
                "transient TUN apply failure; retrying after backoff"
            );
            let delay = tokio::time::sleep(Duration::from_millis(delay_ms));
            if let RecoverTun(shutdown) = self {
                cancel_first(shutdown, delay).await.ok_or_else(|| Remote {
                    code: "shutting_down".into(),
                    message: "cancelled during TUN recovery backoff".into(),
                })?;
            } else {
                delay.await;
            }
            result = hc.apply_core(yaml.clone(), true).await;
        }
        HelperActivation::confirmed(result?, yaml, tun)
    }
}

async fn pre_disable_tun(client: &HelperClient, yaml: String, settle_ms: u64) {
    match client.apply_core(yaml, false).await {
        Ok(_) => tokio::time::sleep(Duration::from_millis(settle_ms)).await,
        Err(err) => warn!(error = %err, "could not disable TUN before stopping the helper core"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PortChangeOutcome {
    Applied,
    TunDegraded,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct SpawnedCoreMeta {
    pub(super) under_helper: bool,
    pub(super) binary_version: Option<CoreVersion>,
}

pub(super) async fn committed_core(store: &CoreStore) -> Option<(CoreVersion, String)> {
    let ptr = store.read_pointer().ok()??;
    let bin = store.resolve_binary_for_version(&ptr.version).ok()??;
    Some((validate_version(&bin).await.ok()?, ptr.sha256))
}

pub(super) async fn resolve_helper_binary_version(
    store: &CoreStore,
    reported_version: Option<&str>,
) -> Option<CoreVersion> {
    if let Some(ver) = reported_version.and_then(CoreVersion::parse_api_version) {
        if ver.build.is_none()
            && let Some((committed, _)) = committed_core(store).await
            && (committed.major, committed.minor, committed.patch)
                == (ver.major, ver.minor, ver.patch)
            && (ver.pre.is_none() || (committed.pre == ver.pre && committed.build.is_some()))
        {
            return Some(committed);
        }
        return Some(ver);
    }
    Some(committed_core(store).await?.0)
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

#[derive(Clone, Copy)]
pub(super) enum RuleRestore {
    ReplayDisabled,
    Adopt,
}

impl<S: BackendServices> Runtime<S> {
    pub(super) async fn reap_exited_user_core(&mut self) -> bool {
        let Some(core) = &mut self.managed_core else {
            return false;
        };
        let Ok(Some(exit)) = core.try_wait() else {
            return false;
        };
        self.managed_core = None;
        let _ = self.accounting.flush_if_dirty(unix_now());
        self.accounting.reset_core_cursor();
        self.step_core(CoreEvent::ProcessExited {
            code: exit.code(),
            reason: format!("核心进程意外退出 ({exit})"),
        })
        .await;
        true
    }

    pub(super) async fn cancel_session_tasks(&mut self) {
        self.delay_test = None;
        self.queries.cancel_providers();
        self.sysproxy_coord.drain_for_shutdown().await;
    }

    fn owns_helper_core(&self) -> bool {
        core_is_under_helper(&self.machine)
            || self.pending_core.under_helper
            || self.helper.core_pid.is_some()
    }

    pub(super) async fn wait_for_helper_port(&self, grace_secs: u64, poll_ms: u64) -> bool {
        let grace = Duration::from_secs(grace_secs);
        wait_for_port(self.active_port, grace, Duration::from_millis(poll_ms)).await
    }

    pub(super) async fn teardown_core_and_proxy(&mut self) {
        info!("shutting down Meowoo backend");
        self.finalize_usage().await;
        self.cancel_session_tasks().await;
        match disable_sysproxy_if_ours(self.sysproxy_coord.service(), self.active_port.get()).await
        {
            Ok(state) => self.sysproxy_coord.note_observed_state(state),
            Err(err) => warn!(error = %err, "failed to restore system proxy on shutdown"),
        }
        self.streams.disconnect();
        self.stop_managed_core().await;
        if let Err(err) = self.rollback_pending_helper_core().await {
            warn!(error = %err, "failed to roll back unverified helper core on shutdown");
        }
        let should_stop_helper_core =
            self.owns_helper_core() || self.helper.should_supervise_under_helper();
        if should_stop_helper_core && let Some(hc) = self.helper.client() {
            // If TUN is currently active, hot-disable TUN before SIGTERM so macOS tears down
            // utun/DNS/routes cleanly and the relaunched instance avoids a utun race.
            if self.helper.wants_tun()
                && self.helper.core_pid.is_some()
                && let Ok(active_sub_yaml) = load_active_profile_yaml(&self.dirs, &self.settings)
                && let Ok(tun_off_yaml) = self.render_active(active_sub_yaml.as_deref(), false)
            {
                let client = hc.clone().with_timeout(Duration::from_secs(4));
                pre_disable_tun(&client, tun_off_yaml, 150).await;
            }

            // Confirm the helper actually stopped its core before the process exits: an ignored
            // stop error leaves the old core holding the saved mixed port, and the relaunched
            // instance then falls back to a temporary port (losing TUN/system-proxy continuity).
            let hc = hc.with_timeout(Duration::from_secs(8));
            let stopped = async || hc.stop_core().await.is_ok_and(|s| !s.core_running);
            if !stopped().await {
                warn!("helper stop_core unconfirmed during teardown; retrying once");
                if !stopped().await && !self.wait_for_helper_port(6, 150).await {
                    warn!(
                        port = self.active_port.get(),
                        "helper core may still hold the saved port after teardown"
                    );
                }
            }
            self.helper.core_pid = None;
            self.helper.tun_status = TunStatus::Off;
            self.pending_core = SpawnedCoreMeta::default();
        }
        let _ = self.machine.step(CoreEvent::StopRequested);
    }

    async fn check_spawned_core(&self, rollback: bool) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let port = self.active_port;
        let pid = active_core_pid(self.managed_core.as_ref(), &self.helper);
        let meta = self.pending_core.clone();
        let check = async move {
            let result = checked_version(&client, port, meta.binary_version.as_ref()).await;
            let session = || core_session(pid, meta.under_helper);
            match (rollback, result) {
                (true, Ok(version)) => RollbackSucceeded(version, session()),
                (true, Err(reason)) => RollbackFailed { reason },
                (false, Ok(version)) => HealthCheckPassed(version, session()),
                (false, Err(reason)) => HealthCheckFailed { reason },
            }
        };
        if rollback {
            self.send_core_event(check.await).await;
        } else {
            let shutdown = self.shutdown.clone();
            spawn_reply(&self.internal_tx, async move {
                cancel_first(&shutdown, check).await
            });
        }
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
        for effect in effects {
            match effect {
                ReapStalePid => {
                    if !self.helper.should_supervise_under_helper() {
                        reap_stale_pid(&self.dirs).await;
                    }
                }
                SpawnCore | SpawnPreviousCore => {
                    let rollback = matches!(effect, SpawnPreviousCore);
                    let previous = self.helper.core_pid;
                    if rollback {
                        self.stop_managed_core().await;
                    }
                    match self.prepare_and_spawn_core().await {
                        Ok(meta) => self.pending_core = meta,
                        Err(err) => {
                            let reason = err.to_string();
                            let failure = if rollback {
                                RollbackFailed { reason }
                            } else {
                                self.pending_core = SpawnedCoreMeta::default();
                                self.client = None;
                                HealthCheckFailed { reason }
                            };
                            self.send_core_event(failure).await;
                            continue;
                        }
                    }
                    if rollback {
                        if previous.is_some()
                            && (!self.pending_core.under_helper || previous != self.helper.core_pid)
                        {
                            self.accounting.reset_core_cursor();
                        }
                        self.check_spawned_core(true).await;
                    }
                }
                StartHealthCheck => self.check_spawned_core(false).await,
                ScheduleBackoff { wait_secs, .. } => {
                    self.backoff_deadline =
                        Some(tokio::time::Instant::now() + Duration::from_secs(wait_secs));
                }
                StopCore => {
                    self.finalize_usage().await;
                    self.stop_managed_core().await;
                    if self.owns_helper_core()
                        && let Some(hc) = self.helper.client()
                    {
                        self.helper.stop_core(hc, &self.emit).await;
                        self.pending_core = SpawnedCoreMeta::default();
                    }
                }
                DisconnectStreams => {
                    ActiveDelayTest::cancel_chain(&mut self.delay_test, &self.emit);
                    self.streams.disconnect();
                }
                ConnectStreams => {
                    let dialers = std::fs::read_to_string(&self.dirs.config_yaml)
                        .map(|yaml| meowoo_core_manager::config_gen::runtime_dialers(&yaml))
                        .unwrap_or_default();
                    self.emit.send(BackendEvent::ProxyDialers(dialers));
                    if let Some(c) = self.client.clone() {
                        self.restore_session_rules(&c, restore).await;
                        self.update_streams(StreamChange::Reconnect);
                        self.streams.bootstrap(c, self.emit.clone(), true);
                    }
                }
                RunUpgrade { .. } => {
                    self.send_core_event(CoreEvent::UpgradeAborted {
                        reason: "缺少已校验的升级包，请重新检查更新".into(),
                    })
                    .await;
                }
                NotifyError { title, detail } => {
                    self.emit.explain(
                        title,
                        "代理内核运行或升级异常，请展开详情查看原始诊断信息。",
                        &detail,
                    );
                }
            }
        }
    }

    pub(super) async fn prepare_and_spawn_core(&mut self) -> BackendResult<SpawnedCoreMeta> {
        self.rollback_pending_helper_core().await?;
        self.dirs.ensure_layout()?;
        let secret = ensure_secret_file(&self.dirs)?;
        let profile = load_active_profile_yaml(&self.dirs, &self.settings)?;
        let profile = profile.as_deref();

        if self.helper.should_supervise_under_helper()
            && let Some(hc) = self.helper.client()
        {
            self.stop_managed_core().await;
            let tun = self.helper.tun_desired;
            let eff = settings_for_port(&self.settings, self.active_port);
            let render = |tun| self.render_config(&eff, profile, tun);
            let yaml = render(tun)?;
            let plain = tun.then(|| render(false)).transpose()?;
            drop(eff);
            let activation = async {
                // Warm up an idle helper without TUN. Keep the working base if utun teardown races the hot switch.
                let base = if let Some(plain) = &plain
                    && self.helper.core_pid.is_none()
                {
                    let status = hc.apply_core(plain.clone(), false).await?;
                    let _ = atomic_write_private(&self.dirs.config_yaml, plain.as_bytes());
                    self.helper.core_pid = status.core_pid;
                    self.helper.consecutive_probe_failures = 0;
                    Some(status)
                } else {
                    None
                };
                activate_helper(
                    &hc,
                    yaml,
                    RecoverTun(&self.shutdown),
                    plain.map(|yaml| move || Ok((yaml, base))),
                )
                .await
            }
            .await;
            match activation {
                Ok(activation) => {
                    let previous = std::mem::take(&mut self.helper.tun_status);
                    let (status, message) = self.adopt_activation(activation);
                    if message.is_some() || self.helper.tun_status != previous {
                        self.helper.publish_tun(&self.emit);
                    }
                    if let Some(message) = message {
                        self.emit.explain(
                            "恢复 TUN 模式失败",
                            "无法恢复 TUN 模式，已回退为普通代理模式。",
                            &message,
                        );
                    }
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
                    self.helper.core_pid = None;
                    self.helper
                        .disable_mismatched_tun(installed, expected, &self.emit);
                }
                Err(err) if err.is_unavailable() && self.helper.is_permanently_absent_on_host() => {
                    warn!(error = %err, "helper removed externally; falling back to user-mode core");
                    self.helper.mark_absent(&self.emit);
                    // Fall through to user-mode ManagedCore so connectivity recovers automatically.
                }
                Err(err) => return Err(err.into()),
            }
        }

        Ok(SpawnedCoreMeta {
            under_helper: false,
            binary_version: self.spawn_user_mode_core(profile, secret).await?,
        })
    }

    pub(super) async fn spawn_user_mode_core(
        &mut self,
        active_sub_yaml: Option<&str>,
        secret: String,
    ) -> BackendResult<Option<CoreVersion>> {
        let binary = self.store.resolve_binary()?;
        let yaml = self.render_active(active_sub_yaml, false)?;
        atomic_write_private(&self.dirs.config_yaml, yaml.as_bytes())?;

        validate_config(&binary, &self.dirs.home_dir, &self.dirs.config_yaml).await?;
        let (core, version) = self.launch_user_binary(&binary).await?;
        self.managed_core = Some(core);
        self.client = Some(make_core_client(&self.dirs, secret));
        Ok(version)
    }

    async fn launch_user_binary(
        &self,
        binary: &Path,
    ) -> Result<(ManagedCore, Option<CoreVersion>), ProcessError> {
        let version = validate_version(binary).await.ok();
        Ok((ManagedCore::spawn(binary, &self.dirs)?, version))
    }

    pub(super) async fn transfer_to_helper(
        &mut self,
        status: &HelperStatus,
        fallback: Option<&str>,
    ) -> Vec<CoreEffect> {
        let version = reconcile_helper_status_version(
            &self.store,
            status.core_version.as_deref(),
            fallback
                .or_else(|| self.machine.status.running_version())
                .unwrap_or_default(),
        )
        .await;
        let effects = step_supervision_running(&mut self.machine, version, status.core_pid, true);
        self.publish_core_status();
        effects
    }

    async fn reconnect_after_rebind(&mut self, transfer: Option<&HelperStatus>) {
        if let Some(c) = &self.client {
            self.replay_rules(c).await;
            if let Some(status) = transfer {
                self.transfer_to_helper(status, Some("0.30.0")).await;
            }
            self.update_streams(StreamChange::Reconnect);
        }
    }

    pub(super) async fn restart_core_on_port(
        &mut self,
        new_port: Port,
        old_port: Port,
    ) -> Result<PortChangeOutcome, String> {
        let under_helper = core_is_under_helper(&self.machine);
        let tun = under_helper && self.helper.tun_desired;
        let profile = load_active_profile_yaml(&self.dirs, &self.settings)?;
        let mut settings = self.settings.clone();
        let mut render = |port, tun| {
            settings.mixed_port = port;
            self.render_config(&settings, profile.as_deref(), tun)
                .map_err(|e| e.to_string())
        };
        let new_yaml = render(new_port, tun)?;
        let rollback_yaml = render(old_port, false)?;
        if under_helper {
            let hc = self.helper.client().ok_or("特权助手客户端不可用")?;
            let (base_yaml, tun_configs) = if tun {
                (
                    render(new_port, false)?,
                    Some((new_yaml, render(old_port, true)?)),
                )
            } else {
                (new_yaml, None)
            };
            drop((settings, profile));
            let apply = async |yaml, tun| Immediate.apply(&hc, yaml, tun).await;
            self.disconnect_for_restart().await;
            if tun {
                pre_disable_tun(&hc, rollback_yaml.clone(), 200).await;
            }

            // Rebind with TUN off, then hot-enable it without another process restart.
            let base = match apply(base_yaml, false).await {
                Ok(activation) => activation,
                Err(err) => {
                    self.client = None;
                    let restore_error = |failure| format!("{err}；恢复原端口失败：{failure}");
                    let plain = apply(rollback_yaml, false).await.map_err(restore_error)?;
                    let restored = match tun_configs {
                        None => plain,
                        Some((_, yaml)) => match apply(yaml, true).await {
                            Ok(active) => active,
                            Err(tun_err) => {
                                warn!(error = %tun_err, "failed to restore TUN on rollback");
                                let restored =
                                    apply(plain.yaml, false).await.map_err(restore_error)?;
                                self.helper.clear_tun(&self.emit);
                                restored
                            }
                        },
                    };
                    let (status, _) = self.adopt_activation(restored);
                    self.transfer_to_helper(&status, None).await;
                    self.reconnect_after_rebind(None).await;
                    return Err(err.to_string());
                }
            };
            drop(rollback_yaml);
            let was_running = self.helper.tun_status.is_active();
            let (status, _) = self.adopt_activation(base);
            let Some((new_yaml, _)) = tun_configs else {
                self.reconnect_after_rebind(Some(&status)).await;
                return Ok(PortChangeOutcome::Applied);
            };
            self.transfer_to_helper(&status, Some("0.30.0")).await;
            let outcome = match Rebind.apply(&hc, new_yaml, true).await {
                Ok(activation) => {
                    self.adopt_activation(activation);
                    if !was_running {
                        self.helper.publish_tun(&self.emit);
                    }
                    PortChangeOutcome::Applied
                }
                Err(tun_err) => {
                    warn!(
                        new_port = new_port.get(),
                        error = %tun_err,
                        "keeping new port after TUN restore failed; degrading TUN to off"
                    );
                    let detail = match tun_err {
                        Remote { code, message } if code == "tun_blocked" => {
                            self.helper.tun_failed(&code, &message, &self.emit);
                            message
                        }
                        err => {
                            self.helper.clear_tun(&self.emit);
                            err.to_string()
                        }
                    };
                    self.emit.explain(
                        "代理端口已切换，但恢复 TUN 模式失败",
                        &format!(
                            "本地监听端口已切换为 {new_port}，但恢复 TUN 模式失败，已暂时关闭 TUN。"
                        ),
                        &detail,
                    );
                    PortChangeOutcome::TunDegraded
                }
            };

            self.reconnect_after_rebind(None).await;
            return Ok(outcome);
        }

        drop((settings, profile));
        let binary = self.store.resolve_binary().map_err(|e| e.to_string())?;
        self.client.as_ref().ok_or("内核控制接口不可用")?;
        validate_and_commit_yaml(&self.dirs, &binary, &new_yaml).await?;
        self.stop_for_restart().await;
        let client = self.client.as_ref().ok_or("内核控制接口不可用")?;
        let start = async |port, restore: Option<String>| {
            if let Some(yaml) = restore {
                atomic_write_private(&self.dirs.config_yaml, yaml.as_bytes())?;
            }
            let (mut core, version) = self.launch_user_binary(&binary).await?;
            let live = checked_version(client, port, version.as_ref()).await;
            if live.is_err() {
                core.stop_gracefully().await;
            }
            Ok::<_, BackendError>((core, live?))
        };
        let ((core, version), outcome) = match start(new_port, None).await {
            Ok(active) => (active, Ok(PortChangeOutcome::Applied)),
            Err(err) => {
                let restored = start(old_port, Some(rollback_yaml))
                    .await
                    .map_err(|reason| {
                        self.client = None;
                        format!("{err}；恢复原端口失败：{reason}")
                    })?;
                (restored, Err(format!("{err}；已恢复原端口 {old_port}")))
            }
        };
        let pid = core.pid();
        self.managed_core = Some(core);
        self.advance_core(CoreEvent::SupervisionTransferred(
            version,
            core_session(pid, false),
        ));
        self.reconnect_after_rebind(None).await;
        outcome
    }

    pub(super) async fn stop_for_restart(&mut self) {
        self.disconnect_for_restart().await;
        self.stop_managed_core().await;
    }
}

pub(super) fn core_session(pid: Option<u32>, under_helper: bool) -> CoreSession {
    CoreSession {
        pid,
        started_at_unix: unix_now(),
        under_helper,
    }
}

pub(super) fn active_core_pid<H: HelperServiceInstaller + 'static>(
    managed_core: Option<&ManagedCore>,
    helper: &HelperBridge<H>,
) -> Option<u32> {
    managed_core.and_then(ManagedCore::pid).or(helper.core_pid)
}

pub(super) fn make_core_client(dirs: &AppDirs, secret: String) -> CoreClient {
    CoreClient::new(control_endpoint(&dirs.control_sock), Some(secret))
}

fn control_endpoint(path: &Path) -> ControlEndpoint {
    #[cfg(unix)]
    {
        ControlEndpoint::Unix(path.into())
    }
    #[cfg(not(unix))]
    ControlEndpoint::Tcp(std::net::SocketAddr::from(([127, 0, 0, 1], 19090)))
}

pub(super) fn make_helper_core_client(status: &HelperStatus) -> Result<CoreClient, String> {
    let sock = status
        .control_socket_path
        .as_deref()
        .filter(|path| !path.is_empty())
        .ok_or_else(|| "特权助手未返回受控 API 套接字路径".to_string())?;
    // Helper's `<root>/run/api.sock` authenticates via kernel peer UID and injects the root-only
    // bearer secret internally before forwarding allowlisted requests to `meow`.
    Ok(CoreClient::new(control_endpoint(Path::new(sock)), None))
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
    let session = CoreSession {
        pid,
        started_at_unix,
        under_helper,
    };
    match machine.status {
        CoreStatus::Running { .. } => {
            return machine.step(CoreEvent::SupervisionTransferred(version, session));
        }
        CoreStatus::Stopped => machine.step(CoreEvent::StartRequested),
        CoreStatus::Backoff { .. } => machine.step(CoreEvent::BackoffElapsed),
        CoreStatus::GaveUp { .. } => machine.step(CoreEvent::RetryRequested),
        _ => Vec::new(),
    };
    machine.step(HealthCheckPassed(version, session))
}

pub(super) async fn validate_and_commit_yaml(
    dirs: &AppDirs,
    binary: &Path,
    yaml: &str,
) -> Result<(), String> {
    validate_yaml(dirs, binary, yaml).await?;
    atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).map_err(|err| err.to_string())
}

pub(super) async fn validate_candidate(
    dirs: &AppDirs,
    binary: &Path,
    yaml: &str,
) -> std::io::Result<Result<(), ProcessError>> {
    let path = dirs.root.join("config.candidate.yaml");
    atomic_write_private(&path, yaml.as_bytes())?;
    let file = TemporaryFile(path);
    Ok(validate_config(binary, &dirs.home_dir, file.path()).await)
}

pub(super) async fn validate_yaml(dirs: &AppDirs, binary: &Path, yaml: &str) -> Result<(), String> {
    validate_candidate(dirs, binary, yaml)
        .await
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())
}

pub(super) async fn checked_version(
    client: &CoreClient,
    port: Port,
    binary: Option<&CoreVersion>,
) -> Result<String, String> {
    health_check(client, port.get(), Duration::from_secs(5))
        .await
        .map(|version| CoreVersion::reconcile_live_version(&version, binary))
        .map_err(|err| err.to_string())
}
