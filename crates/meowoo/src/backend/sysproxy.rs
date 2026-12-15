use super::*;

pub(super) async fn inspect_sysproxy<B: SystemProxyBackend + 'static>(
    sysproxy: &Arc<SystemProxyService<B>>,
    port: u16,
) -> Result<SystemProxyState, SystemProxyError> {
    let svc = Arc::clone(sysproxy);
    tokio::task::spawn_blocking(move || svc.inspect(port))
        .await
        .map_err(|e| SystemProxyError::Command(e.to_string()))?
}

pub(super) async fn disable_sysproxy_if_ours<B: SystemProxyBackend + 'static>(
    sysproxy: &Arc<SystemProxyService<B>>,
    port: u16,
) -> Result<SystemProxyState, SystemProxyError> {
    let svc = Arc::clone(sysproxy);
    tokio::task::spawn_blocking(move || svc.disable_if_ours(port))
        .await
        .map_err(|e| SystemProxyError::Command(e.to_string()))?
}

pub(super) async fn follow_sysproxy_port<B: SystemProxyBackend + 'static>(
    sysproxy: &Arc<SystemProxyService<B>>,
    old_port: u16,
    new_port: u16,
) -> Result<SystemProxyState, SystemProxyError> {
    let svc = Arc::clone(sysproxy);
    tokio::task::spawn_blocking(move || svc.follow_port(old_port, new_port))
        .await
        .map_err(|e| SystemProxyError::Command(e.to_string()))?
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SysproxyIntentOrigin {
    User,
    AutoRestore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SysproxyIntent {
    Enable {
        port: u16,
        force: bool,
        origin: SysproxyIntentOrigin,
    },
    Disable {
        port: u16,
    },
}

impl SysproxyIntent {
    const fn wants_enabled(self) -> bool {
        matches!(self, Self::Enable { .. })
    }

    const fn port(self) -> u16 {
        match self {
            Self::Enable { port, .. } | Self::Disable { port } => port,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InspectEmitPolicy {
    Always,
    OnChangeOnly,
}

enum SysproxyExecOutcome {
    Enable(Result<EnableSystemProxyOutcome, SystemProxyError>),
    ForceTakeover(Result<SystemProxyState, SystemProxyError>),
    Disable(Result<SystemProxyState, SystemProxyError>),
}

pub(super) struct SysproxyTaskDone {
    generation: u64,
    intent: SysproxyIntent,
    outcome: SysproxyExecOutcome,
    fallback_state: Option<SystemProxyState>,
    aborted: bool,
}

/// Non-blocking single-flight coordinator for OS system-proxy mutations.
///
/// Decouples `networksetup`/`scutil` subprocess latency from the backend command loop, prevents
/// concurrent overlapping OS writes, coalesces rapid toggle bursts to the latest user intent, and
/// discards stale generation completions so UI switches never flicker or invert state.
pub(super) struct SysproxyCoordinator<B: SystemProxyBackend + 'static> {
    pub(super) restore_when_ready: bool,
    auto_restore_failed: bool,
    explicit_enable_pending: bool,
    cleaned_after_failure: bool,
    service: Arc<SystemProxyService<B>>,
    known_state: SystemProxyState,
    latest_generation: u64,
    in_flight: Option<(u64, SysproxyIntent, tokio::task::JoinHandle<()>)>,
    pending: Option<(u64, SysproxyIntent)>,
    done_tx: async_mpsc::Sender<SysproxyTaskDone>,
    pub(super) done_rx: async_mpsc::Receiver<SysproxyTaskDone>,
    periodic_inspect_in_flight: bool,
    inspect_tx: async_mpsc::Sender<(u64, Option<SystemProxyState>)>,
    pub(super) inspect_rx: async_mpsc::Receiver<(u64, Option<SystemProxyState>)>,
}

impl<B: SystemProxyBackend + 'static> SysproxyCoordinator<B> {
    pub(super) fn new(
        service: Arc<SystemProxyService<B>>,
        initial_state: SystemProxyState,
    ) -> Self {
        let (done_tx, done_rx) = async_mpsc::channel(16);
        let (inspect_tx, inspect_rx) = async_mpsc::channel(4);
        Self {
            restore_when_ready: false,
            auto_restore_failed: false,
            explicit_enable_pending: false,
            cleaned_after_failure: false,
            service,
            known_state: initial_state,
            latest_generation: 0,
            in_flight: None,
            pending: None,
            done_tx,
            done_rx,
            periodic_inspect_in_flight: false,
            inspect_tx,
            inspect_rx,
        }
    }

    pub(super) fn service(&self) -> &Arc<SystemProxyService<B>> {
        &self.service
    }

    pub(super) fn known_state(&self) -> &SystemProxyState {
        &self.known_state
    }

    pub(super) fn is_busy(&self) -> bool {
        self.in_flight.is_some() || self.pending.is_some()
    }

    pub(super) fn note_observed_state(&mut self, state: SystemProxyState) {
        self.known_state = state;
    }

    pub(super) fn request_periodic_inspect(&mut self, port: u16) {
        if self.is_busy() || self.periodic_inspect_in_flight {
            return;
        }
        let started_gen = self.latest_generation;
        self.periodic_inspect_in_flight = true;
        let svc = Arc::clone(&self.service);
        let tx = self.inspect_tx.clone();
        tokio::spawn(async move {
            let observed = inspect_sysproxy(&svc, port).await.ok();
            let _ = tx.send((started_gen, observed)).await;
        });
    }

    pub(super) fn on_periodic_inspect_done(
        &mut self,
        started_gen: u64,
        observed: Option<SystemProxyState>,
        has_queued_ui_cmds: bool,
        policy: InspectEmitPolicy,
        emit: &Emitter,
    ) {
        self.periodic_inspect_in_flight = false;
        // Drop stale periodic snapshots whenever a user toggle/port-change advanced the
        // generation, an OS write is still running, or a fresh UI command is already queued.
        if self.is_busy() || started_gen != self.latest_generation || has_queued_ui_cmds {
            return;
        }
        if let Some(sp) = observed {
            let changed = self.known_state != sp;
            if (changed || policy == InspectEmitPolicy::Always)
                && emit.try_send(BackendEvent::SystemProxy(sp.clone()))
            {
                self.known_state = sp;
            }
        }
    }

    fn sync_known_state_from_done(&mut self, done: &SysproxyTaskDone) {
        match &done.outcome {
            SysproxyExecOutcome::Enable(Ok(
                EnableSystemProxyOutcome::Enabled(st)
                | EnableSystemProxyOutcome::ReplacedStale { state: st, .. },
            ))
            | SysproxyExecOutcome::ForceTakeover(Ok(st))
            | SysproxyExecOutcome::Disable(Ok(st)) => {
                self.known_state = st.clone();
            }
            SysproxyExecOutcome::Enable(Ok(EnableSystemProxyOutcome::Conflict {
                endpoint,
                ..
            })) => {
                self.known_state = SystemProxyState::OtherApp {
                    endpoint: endpoint.clone(),
                };
            }
            SysproxyExecOutcome::Enable(Err(_))
            | SysproxyExecOutcome::ForceTakeover(Err(_))
            | SysproxyExecOutcome::Disable(Err(_)) => {
                if let Some(st) = &done.fallback_state {
                    self.known_state = st.clone();
                }
            }
        }
    }

    pub(super) async fn reconcile_core(&mut self, status: &CoreStatus, port: u16, emit: &Emitter) {
        if !matches!(status, CoreStatus::GaveUp { .. }) {
            self.cleaned_after_failure = false;
        } else if !self.cleaned_after_failure {
            self.cleaned_after_failure = true;
            self.suspend(port, emit).await;
        }
        if status.is_running() {
            self.explicit_enable_pending = false;
        }
        if status.is_running()
            && std::mem::take(&mut self.restore_when_ready)
            && !self.known_state.is_ours()
        {
            self.enqueue(SysproxyIntent::Enable {
                port,
                force: false,
                origin: SysproxyIntentOrigin::AutoRestore,
            });
        }
    }

    pub(super) async fn suspend(&mut self, port: u16, emit: &Emitter) {
        self.restore_when_ready = self.latest_expected_enabled();
        self.drain_for_shutdown().await;
        match disable_sysproxy_if_ours(&self.service, port).await {
            Ok(state) => {
                self.note_observed_state(state.clone());
                emit.send(BackendEvent::SystemProxy(state));
            }
            Err(err) => emit
                .toast_formatted_error("内核停止后清理系统代理失败", format_sysproxy_error(&err)),
        }
    }

    pub(super) fn latest_expected_enabled(&self) -> bool {
        if self.restore_when_ready {
            true
        } else if let Some((_, intent)) = self.pending {
            intent.wants_enabled()
        } else if let Some((_, intent, _)) = &self.in_flight {
            intent.wants_enabled()
        } else {
            self.known_state.is_ours()
        }
    }

    /// Desired enabled state to persist across restarts: preserves an expected `true` if a
    /// startup auto-restore failed transiently and the user has not explicitly turned proxy off.
    pub(super) fn desired_enabled_for_persistence(&self) -> bool {
        self.latest_expected_enabled() || self.auto_restore_failed
    }

    pub(super) fn request_toggle(&mut self, port: u16) {
        self.auto_restore_failed = false;
        let intent = if self.latest_expected_enabled() {
            SysproxyIntent::Disable { port }
        } else {
            SysproxyIntent::Enable {
                port,
                force: false,
                origin: SysproxyIntentOrigin::User,
            }
        };
        self.enqueue(intent);
    }

    pub(super) fn toggle_for_core(&mut self, running: bool, port: u16, emit: &Emitter) -> bool {
        self.auto_restore_failed = false;
        if !running && !self.is_busy() && !self.known_state.is_ours() {
            self.explicit_enable_pending = !self.explicit_enable_pending;
            self.restore_when_ready = self.explicit_enable_pending;
            let message = if self.restore_when_ready {
                "内核就绪后将开启系统代理，再次点击可取消"
            } else {
                "已取消自动开启系统代理"
            };
            emit.toast(ToastLevel::Info, message, None);
        } else {
            self.request_toggle(port);
            self.restore_when_ready = false;
            self.explicit_enable_pending = false;
        }
        self.latest_expected_enabled()
    }

    pub(super) fn request_force_takeover(&mut self, port: u16) {
        self.auto_restore_failed = false;
        self.enqueue(SysproxyIntent::Enable {
            port,
            force: true,
            origin: SysproxyIntentOrigin::User,
        });
    }

    pub(super) fn enqueue(&mut self, intent: SysproxyIntent) {
        self.latest_generation = self.latest_generation.wrapping_add(1);
        let generation = self.latest_generation;
        self.pending = Some((generation, intent));
        if self.in_flight.is_none() {
            self.launch_pending();
        }
    }

    fn launch_pending(&mut self) {
        let Some((generation, intent)) = self.pending.take() else {
            return;
        };
        let svc = Arc::clone(&self.service);
        let tx = self.done_tx.clone();
        let handle = tokio::spawn(async move {
            let join_res = tokio::task::spawn_blocking(move || match intent {
                SysproxyIntent::Enable {
                    port, force: false, ..
                } => {
                    let res = svc.enable(port);
                    let fallback = res.is_err().then(|| svc.inspect(port).ok()).flatten();
                    (SysproxyExecOutcome::Enable(res), fallback)
                }
                SysproxyIntent::Enable {
                    port, force: true, ..
                } => {
                    let res = svc.force_takeover(port);
                    let fallback = res.is_err().then(|| svc.inspect(port).ok()).flatten();
                    (SysproxyExecOutcome::ForceTakeover(res), fallback)
                }
                SysproxyIntent::Disable { port } => {
                    let res = svc.disable_if_ours(port);
                    let fallback = res.is_err().then(|| svc.inspect(port).ok()).flatten();
                    (SysproxyExecOutcome::Disable(res), fallback)
                }
            })
            .await;

            let msg = match join_res {
                Ok((outcome, fallback_state)) => SysproxyTaskDone {
                    generation,
                    intent,
                    outcome,
                    fallback_state,
                    aborted: false,
                },
                Err(join_err) => {
                    let err = SystemProxyError::Command(join_err.to_string());
                    let outcome = match intent {
                        SysproxyIntent::Enable { force: false, .. } => {
                            SysproxyExecOutcome::Enable(Err(err))
                        }
                        SysproxyIntent::Enable { force: true, .. } => {
                            SysproxyExecOutcome::ForceTakeover(Err(err))
                        }
                        SysproxyIntent::Disable { .. } => SysproxyExecOutcome::Disable(Err(err)),
                    };
                    SysproxyTaskDone {
                        generation,
                        intent,
                        outcome,
                        fallback_state: None,
                        aborted: true,
                    }
                }
            };
            let _ = tx.send(msg).await;
        });
        self.in_flight = Some((generation, intent, handle));
    }

    pub(super) fn finish_task(
        &mut self,
        done: SysproxyTaskDone,
        settings: &mut AppSettings,
        dirs: &AppDirs,
        emit: &Emitter,
    ) {
        let current = self.latest_generation == done.generation;
        let is_auto_restore = matches!(
            done.intent,
            SysproxyIntent::Enable {
                origin: SysproxyIntentOrigin::AutoRestore,
                ..
            }
        );
        self.on_task_done(done, emit);
        if is_auto_restore {
            if self.known_state.is_ours() {
                self.auto_restore_failed = false;
            } else if current {
                // Transient startup/recovery restore failures must not clobber the persisted
                // `last_session_sysproxy_enabled = Some(true)` expectation on disk.
                self.auto_restore_failed = true;
                return;
            }
        }
        if current && !self.is_busy() && !self.restore_when_ready {
            persist_session_proxy_expectation(settings, self, dirs, emit);
        }
    }

    pub(super) fn on_task_done(&mut self, done: SysproxyTaskDone, emit: &Emitter) {
        if let Some((active_gen, _, _)) = &self.in_flight
            && *active_gen == done.generation
        {
            self.in_flight = None;
        }

        // Always keep `known_state` synchronized with the latest real OS result.
        self.sync_known_state_from_done(&done);

        // Discard stale generation completions and immediately launch the latest coalesced intent.
        if done.generation != self.latest_generation {
            if self.in_flight.is_none() && self.pending.is_some() {
                self.launch_pending();
            }
            return;
        }

        let port = done.intent.port();
        match done.outcome {
            SysproxyExecOutcome::Enable(Ok(EnableSystemProxyOutcome::Enabled(st)))
            | SysproxyExecOutcome::Disable(Ok(st)) => {
                emit.send(BackendEvent::SystemProxy(st));
            }
            SysproxyExecOutcome::Enable(Ok(EnableSystemProxyOutcome::ReplacedStale {
                state,
                stale_endpoint,
            })) => {
                emit.send(BackendEvent::SystemProxy(state));
                emit.toast(
                    ToastLevel::Success,
                    format!("已接管系统代理至 127.0.0.1:{port}"),
                    Some(format!(
                        "原 macOS 系统代理 {stale_endpoint} 已无程序监听，已自动切换为 Meowoo 当前监听端口 {port}。"
                    )),
                );
            }
            SysproxyExecOutcome::Enable(Ok(EnableSystemProxyOutcome::Conflict {
                endpoint,
                kind,
            })) => {
                emit.send(BackendEvent::SystemProxy(SystemProxyState::OtherApp {
                    endpoint: endpoint.clone(),
                }));
                emit.send(BackendEvent::SystemProxyTakeoverRequired(
                    SystemProxyTakeoverPrompt {
                        endpoint,
                        our_port: port,
                        kind,
                    },
                ));
            }
            SysproxyExecOutcome::ForceTakeover(Ok(st)) => {
                emit.send(BackendEvent::SystemProxy(st));
                emit.toast(
                    ToastLevel::Success,
                    format!("已接管系统代理至 127.0.0.1:{port}"),
                    Some(format!(
                        "macOS 系统代理已强制切换至 Meowoo 当前监听端口 {port}。"
                    )),
                );
            }
            SysproxyExecOutcome::Enable(Err(err)) | SysproxyExecOutcome::Disable(Err(err)) => {
                let rollback = done
                    .fallback_state
                    .unwrap_or_else(|| self.known_state.clone());
                emit.send(BackendEvent::SystemProxy(rollback));
                if done.aborted {
                    warn!(error = %err, "toggle system proxy task aborted");
                    emit.toast(
                        ToastLevel::Error,
                        "切换系统代理失败",
                        Some("系统代理后台任务异常中断，请重试。".into()),
                    );
                } else {
                    warn!(error = %err, "toggle system proxy failed");
                    emit.toast_formatted_error("切换系统代理失败", format_sysproxy_error(&err));
                }
            }
            SysproxyExecOutcome::ForceTakeover(Err(err)) => {
                let rollback = done
                    .fallback_state
                    .unwrap_or_else(|| self.known_state.clone());
                emit.send(BackendEvent::SystemProxy(rollback));
                if done.aborted {
                    warn!(error = %err, "force takeover system proxy task aborted");
                    emit.toast(
                        ToastLevel::Error,
                        "接管系统代理失败",
                        Some("系统代理后台任务异常中断，请重试。".into()),
                    );
                } else {
                    warn!(error = %err, "force takeover system proxy failed");
                    emit.toast_formatted_error("接管系统代理失败", format_sysproxy_error(&err));
                }
            }
        }
    }

    async fn wait_in_flight_and_sync_state(&mut self) {
        if let Some((_, _, handle)) = self.in_flight.take()
            && let Err(err) = handle.await
        {
            warn!(error = %err, "system proxy writer failed during drain");
        }
        while let Ok(done) = self.done_rx.try_recv() {
            self.sync_known_state_from_done(&done);
        }
    }

    /// Cancels queued intents and waits for any in-flight OS mutation before shutdown teardown.
    pub(super) async fn drain_for_shutdown(&mut self) {
        self.pending = None;
        self.latest_generation = self.latest_generation.wrapping_add(1);
        self.wait_in_flight_and_sync_state().await;
    }

    /// Settles in-flight/queued proxy intents across a mixed-port change without losing a pending
    /// disable or leaving `known_state` stale if `follow_port` fails.
    pub(super) async fn settle_for_port_change(
        &mut self,
        old_port: u16,
        new_port: u16,
        emit: &Emitter,
    ) -> bool {
        let queued_intent = self.pending.take().map(|(_, intent)| intent);
        self.latest_generation = self.latest_generation.wrapping_add(1);
        self.wait_in_flight_and_sync_state().await;

        let result = match queued_intent {
            Some(SysproxyIntent::Disable { .. }) => {
                disable_sysproxy_if_ours(&self.service, old_port).await
            }
            Some(SysproxyIntent::Enable { force, origin, .. }) if !self.known_state.is_ours() => {
                self.enqueue(SysproxyIntent::Enable {
                    port: new_port,
                    force,
                    origin,
                });
                return true;
            }
            _ => follow_sysproxy_port(&self.service, old_port, new_port).await,
        };
        match result {
            Ok(state) => {
                self.known_state = state.clone();
                emit.send(BackendEvent::SystemProxy(state));
                true
            }
            Err(err) => {
                if let Ok(actual) = inspect_sysproxy(&self.service, new_port).await {
                    self.known_state = actual;
                }
                emit.send(BackendEvent::SystemProxy(self.known_state.clone()));
                emit.toast_formatted_error(
                    "内核端口已切换，系统代理更新失败",
                    format_sysproxy_error(&err),
                );
                false
            }
        }
    }
}

/// Persists the desired system-proxy state after every settled coordinator task so the next
/// session (startup / restart / upgrade-restart) restores it. Only writes when changed.
fn persist_session_proxy_expectation<B: SystemProxyBackend + 'static>(
    settings: &mut AppSettings,
    coord: &SysproxyCoordinator<B>,
    dirs: &AppDirs,
    emit: &Emitter,
) {
    persist_session_proxy_expectation_value(settings, coord.known_state().is_ours(), dirs, emit);
}

/// Persists an explicit desired system-proxy state (used when the user toggles, before the OS
/// write settles). Only writes when changed.
pub(super) fn persist_session_proxy_expectation_value(
    settings: &mut AppSettings,
    desired: bool,
    dirs: &AppDirs,
    emit: &Emitter,
) {
    let desired = Some(desired);
    if settings.last_session_sysproxy_enabled != desired {
        let previous = settings.last_session_sysproxy_enabled;
        settings.last_session_sysproxy_enabled = desired;
        if !save_or_notify(dirs, settings, emit) {
            settings.last_session_sysproxy_enabled = previous;
        }
    }
}
