use super::*;
use tokio::task::{JoinError, JoinSet};

async fn proxy_call<B: SystemProxyBackend + 'static, T: Send + 'static>(
    service: &Arc<SystemProxyService<B>>,
    call: impl FnOnce(&SystemProxyService<B>) -> Result<T, SystemProxyError> + Send + 'static,
) -> Result<T, SystemProxyError> {
    let service = service.clone();
    tokio::task::spawn_blocking(move || call(&service))
        .await
        .map_err(|e| SystemProxyError::Command(e.to_string()))?
}

pub(super) async fn inspect_sysproxy<B: SystemProxyBackend + 'static>(
    service: &Arc<SystemProxyService<B>>,
    port: u16,
) -> Result<SystemProxyState, SystemProxyError> {
    proxy_call(service, move |svc| svc.inspect(port)).await
}

pub(super) async fn disable_sysproxy_if_ours<B: SystemProxyBackend + 'static>(
    service: &Arc<SystemProxyService<B>>,
    port: u16,
) -> Result<SystemProxyState, SystemProxyError> {
    proxy_call(service, move |svc| svc.disable_if_ours(port)).await
}

#[cfg(test)]
pub(super) async fn follow_sysproxy_port<B: SystemProxyBackend + 'static>(
    sysproxy: &Arc<SystemProxyService<B>>,
    old_port: u16,
    new_port: u16,
) -> Result<SystemProxyState, SystemProxyError> {
    proxy_call(sysproxy, move |svc| svc.follow_port(old_port, new_port)).await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UpdateBypassOrigin {
    User,
    SystemHostsSync,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Intent {
    Enable,
    AutoRestore,
    Takeover,
    UpdateBypass(UpdateBypassOrigin),
    Disable,
}

impl Emitter {
    fn takeover(&self, port: u16, summary: String) {
        self.toast(
            ToastLevel::Success,
            format!("已接管系统代理至 127.0.0.1:{port}"),
            Some(summary),
        );
    }

    pub(super) fn bypass_saved(&self) {
        self.toast(
            ToastLevel::Success,
            "已保存系统代理绕过列表",
            Some("开启系统代理后生效。".into()),
        );
    }
}

impl Intent {
    fn run<B: SystemProxyBackend>(
        self,
        svc: &SystemProxyService<B>,
        port: u16,
        bypass: &[String],
    ) -> Result<SysproxyExecOutcome, SystemProxyError> {
        let refs: Vec<_> = bypass.iter().map(String::as_str).collect();
        let state = match self {
            Self::Enable | Self::AutoRestore => {
                return svc
                    .enable_with_bypass(port, &refs)
                    .map(SysproxyExecOutcome::Enable);
            }
            Self::Takeover => svc.force_takeover_with_bypass(port, &refs),
            Self::UpdateBypass(_) => svc.update_bypass_if_ours(port, &refs),
            Self::Disable => svc.disable_if_ours(port),
        };
        state.map(SysproxyExecOutcome::Changed)
    }

    fn enables(self) -> bool {
        matches!(self, Self::Enable | Self::AutoRestore | Self::Takeover)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InspectEmitPolicy {
    Always,
    OnChangeOnly,
}

enum SysproxyExecOutcome {
    Enable(EnableSystemProxyOutcome),
    Changed(SystemProxyState),
}

pub(super) struct SysproxyTaskDone {
    bypass: Option<Arc<[String]>>,
    outcome: Result<SysproxyExecOutcome, SystemProxyError>,
    fallback_state: Option<SystemProxyState>,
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
    effective_bypass: Arc<[String]>,
    /// Last effective bypass list confirmed applied to the OS while `known_state.is_ours()`.
    /// Cleared on failure or non-`Ours` state so retries never short-circuit as "already applied".
    applied_bypass: Option<Arc<[String]>>,
    known_state: SystemProxyState,
    latest_generation: u64,
    in_flight: Option<(u16, Intent)>,
    pending: Option<(u16, Intent)>,
    pub(super) writes: JoinSet<SysproxyTaskDone>,
    pub(super) inspections: JoinSet<(u64, Option<SystemProxyState>)>,
}

impl<B: SystemProxyBackend + 'static> SysproxyCoordinator<B> {
    pub(super) fn new(
        service: Arc<SystemProxyService<B>>,
        initial_state: SystemProxyState,
    ) -> Self {
        Self {
            restore_when_ready: false,
            auto_restore_failed: false,
            explicit_enable_pending: false,
            cleaned_after_failure: false,
            service,
            effective_bypass: meowoo_model::default_system_proxy_bypass().into(),
            applied_bypass: None,
            known_state: initial_state,
            latest_generation: 0,
            in_flight: None,
            pending: None,
            writes: JoinSet::new(),
            inspections: JoinSet::new(),
        }
    }

    pub(super) fn with_effective_bypass(mut self, bypass: Vec<String>) -> Self {
        self.effective_bypass = bypass.into();
        self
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
        if !state.is_ours() {
            self.applied_bypass = None;
        }
        self.known_state = state;
    }

    pub(super) fn request_periodic_inspect(&mut self, port: u16) {
        if self.is_busy() || !self.inspections.is_empty() {
            return;
        }
        let generation = self.latest_generation;
        let svc = Arc::clone(&self.service);
        self.inspections
            .spawn_blocking(move || (generation, svc.inspect(port).ok()));
    }

    pub(super) fn on_periodic_inspect_done(
        &mut self,
        started_gen: u64,
        observed: Option<SystemProxyState>,
        has_queued_ui_cmds: bool,
        policy: InspectEmitPolicy,
        emit: &Emitter,
    ) {
        // Drop stale periodic snapshots whenever a user toggle/port-change advanced the
        // generation, an OS write is still running, or a fresh UI command is already queued.
        if let Some(sp) = observed
            && !self.is_busy()
            && started_gen == self.latest_generation
            && !has_queued_ui_cmds
            && (self.known_state != sp || policy == InspectEmitPolicy::Always)
            && emit.try_send(BackendEvent::SystemProxy(sp.clone()))
        {
            self.note_observed_state(sp);
        }
    }

    fn record_write(
        &mut self,
        result: Result<SysproxyTaskDone, JoinError>,
    ) -> Result<SysproxyExecOutcome, SystemProxyError> {
        use EnableSystemProxyOutcome::*;
        use SysproxyExecOutcome::*;
        self.applied_bypass = None;
        let done = result.map_err(|err| SystemProxyError::Command(err.to_string()))?;
        match &done.outcome {
            Ok(Enable(Enabled(st) | ReplacedStale { state: st, .. }) | Changed(st)) => {
                self.known_state = st.clone();
                if st.is_ours() {
                    self.applied_bypass = done.bypass;
                }
            }
            Ok(Enable(Conflict { endpoint, .. })) => {
                self.known_state = SystemProxyState::OtherApp {
                    endpoint: endpoint.clone(),
                };
            }
            Err(_) => {
                if let Some(st) = done.fallback_state {
                    self.known_state = st;
                }
            }
        }
        done.outcome
    }

    pub(super) async fn reconcile_core(&mut self, status: &CoreStatus, port: u16, emit: &Emitter) {
        let gave_up = matches!(status, CoreStatus::GaveUp { .. });
        let was_cleaned = std::mem::replace(&mut self.cleaned_after_failure, gave_up);
        if gave_up && !was_cleaned {
            self.suspend(port, emit).await;
        }
        if status.is_running() {
            self.explicit_enable_pending = false;
            if std::mem::take(&mut self.restore_when_ready) && !self.known_state.is_ours() {
                self.enqueue(port, Intent::AutoRestore);
            }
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
            Err(err) => emit.error("内核停止后清理系统代理失败", &err),
        }
    }

    pub(super) fn latest_expected_enabled(&self) -> bool {
        self.restore_when_ready
            || self.pending.or(self.in_flight).map_or_else(
                || self.known_state.is_ours(),
                |(_, intent)| intent != Intent::Disable,
            )
    }

    /// Desired enabled state to persist across restarts: preserves an expected `true` if a
    /// startup auto-restore failed transiently and the user has not explicitly turned proxy off.
    pub(super) fn desired_enabled_for_persistence(&self) -> bool {
        self.latest_expected_enabled() || self.auto_restore_failed
    }

    pub(super) fn request_toggle(&mut self, port: u16) {
        self.auto_restore_failed = false;
        let intent = if self.latest_expected_enabled() {
            Intent::Disable
        } else {
            Intent::Enable
        };
        self.enqueue(port, intent);
    }

    pub(super) fn toggle_for_core(&mut self, running: bool, port: u16, emit: &Emitter) -> bool {
        if !running && !self.is_busy() && !self.known_state.is_ours() {
            self.auto_restore_failed = false;
            self.explicit_enable_pending = !self.explicit_enable_pending;
            self.restore_when_ready = self.explicit_enable_pending;
            let message = if self.restore_when_ready {
                "内核就绪后将开启系统代理，再次点击可取消"
            } else {
                "已取消自动开启系统代理"
            };
            emit.info(message);
        } else {
            self.request_toggle(port);
            self.restore_when_ready = false;
            self.explicit_enable_pending = false;
        }
        self.latest_expected_enabled()
    }

    pub(super) fn request_force_takeover(&mut self, port: u16) {
        self.auto_restore_failed = false;
        self.enqueue(port, Intent::Takeover);
    }

    /// Updates the stored effective bypass list (user bypass + `/etc/hosts` custom domains) and
    /// hot-applies it asynchronously when Meowoo currently owns or is enabling the system proxy.
    ///
    /// Returns `true` when an async OS update is scheduled/pending so the caller can defer user
    /// confirmation until the OS write settles.
    pub(super) fn update_effective_bypass(
        &mut self,
        next_bypass: Vec<String>,
        port: u16,
        origin: UpdateBypassOrigin,
    ) -> bool {
        let changed = self.effective_bypass.as_ref() != next_bypass;
        if changed {
            self.effective_bypass = next_bypass.into();
        }
        use UpdateBypassOrigin::{SystemHostsSync, User};
        let origin = match self.in_flight {
            Some((_, Intent::UpdateBypass(User))) => User,
            _ => origin,
        };

        // Queued writes read the latest bypass only when launched.
        if let Some((pending_port, intent)) = &mut self.pending {
            if let Intent::UpdateBypass(previous) = intent {
                *pending_port = port;
                if origin == User {
                    *previous = origin;
                }
            }
            return *intent != Intent::Disable;
        }
        match self.in_flight {
            Some((_, Intent::Disable)) => return false,
            Some(_) if origin == SystemHostsSync && !changed => return true,
            None if !self.known_state.is_ours()
                || self.applied_bypass.as_ref().is_some_and(|applied| {
                    Arc::ptr_eq(applied, &self.effective_bypass)
                        || *applied == self.effective_bypass
                }) =>
            {
                return false;
            }
            _ => {}
        }
        self.enqueue(port, Intent::UpdateBypass(origin));
        true
    }

    pub(super) fn sync_effective_bypass_if_ours(&mut self, port: u16) {
        if self.known_state.is_ours() && !self.is_busy() {
            self.enqueue(
                port,
                Intent::UpdateBypass(UpdateBypassOrigin::SystemHostsSync),
            );
        }
    }

    fn enqueue(&mut self, port: u16, intent: Intent) {
        self.latest_generation = self.latest_generation.wrapping_add(1);
        if self.in_flight.is_some() {
            self.pending = Some((port, intent));
        } else {
            self.launch(port, intent);
        }
    }

    fn launch(&mut self, port: u16, intent: Intent) {
        self.in_flight = Some((port, intent));
        let svc = Arc::clone(&self.service);
        let bypass = (intent != Intent::Disable).then(|| self.effective_bypass.clone());
        self.writes.spawn_blocking(move || {
            let outcome = intent.run(&svc, port, bypass.as_deref().unwrap_or_default());
            let fallback_state = outcome.is_err().then(|| svc.inspect(port).ok()).flatten();
            SysproxyTaskDone {
                bypass,
                outcome,
                fallback_state,
            }
        });
    }

    pub(super) fn finish_task(
        &mut self,
        done: Result<SysproxyTaskDone, JoinError>,
        settings: &mut AppSettings,
        dirs: &AppDirs,
        emit: &Emitter,
    ) {
        let is_auto_restore = matches!(self.in_flight, Some((_, Intent::AutoRestore)));
        let settled = self.on_task_done(done, emit);
        let ours = self.known_state.is_ours();
        if is_auto_restore && (ours || settled) {
            // A failed restore must not erase the saved expectation.
            self.auto_restore_failed = !ours;
        }
        if settled && !self.restore_when_ready && (!is_auto_restore || ours) {
            LAST_PROXY.save(settings, dirs, emit, ours);
        }
    }

    pub(super) fn on_task_done(
        &mut self,
        done: Result<SysproxyTaskDone, JoinError>,
        emit: &Emitter,
    ) -> bool {
        let Some((port, intent)) = self.in_flight.take() else {
            return false;
        };
        use EnableSystemProxyOutcome::*;
        use SysproxyExecOutcome::*;
        let aborted = done.is_err();
        let result = self.record_write(done);
        if let Some((next_port, next)) = self.pending.take() {
            // Never suppress an enable conflict or failure behind a redundant bypass update.
            let blocked =
                intent.enables() && matches!(result, Err(_) | Ok(Enable(Conflict { .. })));
            if !blocked || !matches!(next, Intent::UpdateBypass(_)) {
                self.launch(next_port, next);
                return false;
            }
        }

        emit.send(BackendEvent::SystemProxy(self.known_state.clone()));
        match result {
            Err(err) => {
                let title = match intent {
                    Intent::Takeover => "接管系统代理失败",
                    Intent::UpdateBypass(_) => "更新系统代理绕过列表失败",
                    _ => "切换系统代理失败",
                };
                warn!(error = %err, aborted, operation = title, "system proxy operation failed");
                if intent != Intent::UpdateBypass(UpdateBypassOrigin::SystemHostsSync) {
                    if aborted {
                        emit.toast(
                            ToastLevel::Error,
                            title,
                            Some("系统代理后台任务异常中断，请重试。".into()),
                        );
                    } else {
                        emit.error(title, &err);
                    }
                }
            }
            Ok(Enable(Conflict { endpoint, kind })) => {
                emit.send(BackendEvent::SystemProxyTakeoverRequired(
                    SystemProxyTakeoverPrompt {
                        endpoint,
                        our_port: port,
                        kind,
                    },
                ));
            }
            Ok(Enable(ReplacedStale { stale_endpoint, .. })) => {
                emit.takeover(
                    port,
                    format!("原 macOS 系统代理 {stale_endpoint} 已无程序监听，已自动切换为 Meowoo 当前监听端口 {port}。"),
                );
            }
            Ok(Changed(_)) if intent == Intent::Takeover => {
                emit.takeover(
                    port,
                    format!("macOS 系统代理已强制切换至 Meowoo 当前监听端口 {port}。"),
                );
            }
            Ok(Changed(st)) if intent == Intent::UpdateBypass(UpdateBypassOrigin::User) => {
                if st.is_ours() {
                    emit.success("已更新并应用系统代理绕过列表");
                } else {
                    emit.bypass_saved();
                }
            }
            _ => {}
        }
        true
    }

    pub(super) async fn drain_for_shutdown(&mut self) {
        self.pending = None;
        self.latest_generation = self.latest_generation.wrapping_add(1);
        if let Some(result) = self.writes.join_next().await {
            let _ = self.record_write(result);
        }
        self.in_flight = None;
    }

    /// Settles in-flight/queued proxy intents across a mixed-port change without losing a pending
    /// disable or leaving `known_state` stale if `follow_port` fails.
    pub(super) async fn settle_for_port_change(
        &mut self,
        old_port: u16,
        new_port: u16,
        emit: &Emitter,
    ) -> bool {
        let queued = self.pending.take().map(|(_, intent)| intent);
        self.drain_for_shutdown().await;
        if let Some(intent) = queued
            && intent.enables()
            && !self.known_state.is_ours()
        {
            self.enqueue(new_port, intent);
            return true;
        }
        let bypass = (queued != Some(Intent::Disable)).then(|| self.effective_bypass.clone());
        let result = proxy_call(&self.service, move |svc| {
            let state = if let Some(entries) = &bypass {
                let refs: Vec<_> = entries.iter().map(String::as_str).collect();
                svc.follow_port_with_bypass(old_port, new_port, &refs)?
            } else {
                svc.disable_if_ours(old_port)?
            };
            Ok((state, bypass))
        })
        .await;
        match result {
            Ok((state, bypass)) => {
                self.known_state = state.clone();
                self.applied_bypass = bypass.filter(|_| state.is_ours());
                emit.send(BackendEvent::SystemProxy(state));
                true
            }
            Err(err) => {
                self.applied_bypass = None;
                if let Ok(actual) = inspect_sysproxy(&self.service, new_port).await {
                    self.known_state = actual;
                }
                emit.send(BackendEvent::SystemProxy(self.known_state.clone()));
                emit.error("内核端口已切换，系统代理更新失败", &err);
                false
            }
        }
    }
}
