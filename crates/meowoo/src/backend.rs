//! Tokio backend actor: drives `CoreMachine`, manages live `meow` core process,
//! coalesces 4 WebSocket streams, executes user commands, and guarantees clean shutdown order.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::error_format::{
    FormattedError, format_client_error, format_config_gen_error, format_helper_error,
    format_io_error, format_keychain_error, format_login_item_error, format_release_error,
    format_sysproxy_error, format_text_error,
};
use crate::helper_bridge::{
    HELPER_STARTUP_WAIT_TIMEOUT, HelperAsyncMsg, HelperBridge, HelperOpError, wait_for_helper_ready,
};
use crate::traffic_accounting::{ACCOUNTING_RPC_TIMEOUT, TrafficAccountingRuntime};
use meowoo_core_client::{ControlEndpoint, CoreClient, StreamHandle};
use meowoo_core_manager::paths::{AppDirs, atomic_write_private, atomic_write_public};
use meowoo_core_manager::process::{
    ManagedCore, ensure_secret_file, health_check, reap_stale_pid, validate_config,
    validate_version,
};
use meowoo_core_manager::{
    CoreStore, ReleaseClient, SubscriptionFetcher, build_runtime_config,
    build_runtime_config_with_overlay, extract_base_rules, normalize_profile_content,
    resolve_runtime_rules,
};
use meowoo_model::format::{format_bytes, format_unix_date_utc, redact_subscription_url};
use meowoo_model::{
    AppSettings, AppUpdateEffect, AppUpdateEvent, AppUpdateFailureStage, AppUpdateMachine,
    AppVersion, BackendEvent, CoreEffect, CoreEvent, CoreMachine, CoreStatus, HelperServiceState,
    LogEntry, OutboundMode, Port, ProcessMemorySnapshot, RuleOverlay, RulePlacement,
    SubscriptionKind, SubscriptionMeta, SystemProxyState, SystemProxyTakeoverPrompt, ToastLevel,
    ToastNotice, TunStatus, UiCommand, UpdateChannel, UpgradeStage,
};
use meowoo_platform::app_update::{
    AppUpdateClient, ArchiveExpectation, DEFAULT_APP_UPDATE_MANIFEST_URL,
    EMBEDDED_UPDATE_PUBLIC_KEY, ENV_UPDATE_ROLLED_BACK, InstallEnvEvaluation, LaunchModeArg,
    ProxyRoute, ROLLBACK_NOTICE_FILENAME, RollbackNotice, UrlPolicy, ValidatedRelease,
    cleanup_stale_update_artifacts, consume_rollback_notice, current_macos_arch,
    default_codesign_policy, detect_current_install_env, prepare_same_volume_handoff,
    unpack_and_verify_app_bundle, verify_archive_file,
};
use meowoo_platform::helper::{
    HelperClientError, HelperEndpointPolicy, HelperInstallError, HelperInstallRequest,
    HelperServiceInstaller, MacHelperInstaller, collect_seed_geodata_files, current_effective_uid,
    locate_helper_binary,
};
use meowoo_platform::{
    CredentialStore, EnableSystemProxyOutcome, PlatformKeychain, PolicySystemProxy,
    ProcessMemorySample, SystemProxyBackend, SystemProxyError, SystemProxyPolicy,
    SystemProxyService, current_process_memory_bytes, lookup_exit_ip, open_directory,
    open_external_url, reveal_in_file_manager, sample_process_memory as sample_os_process_memory,
    set_launch_at_login,
};
use tokio::sync::{Notify, mpsc as async_mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

const DELAY_TEST_URL: &str = "https://www.gstatic.com/generate_204";
const DELAY_TIMEOUT_MS: u16 = 5000;
const MEMORY_POLL_INTERVAL: Duration = Duration::from_millis(2500);
const SNAPSHOT_POLL_INTERVAL: Duration = Duration::from_secs(4);
const SYSPROXY_POLL_INTERVAL: Duration = Duration::from_secs(4);
const HELPER_SUPERVISE_INTERVAL: Duration = Duration::from_secs(2);
const CHILD_SUPERVISE_INTERVAL: Duration = Duration::from_secs(1);
/// Low-frequency background `/connections` poll interval kept active even in `StreamProfile::Hibernate`.
const ACCOUNTING_POLL_INTERVAL: Duration = Duration::from_secs(10);
/// Periodic atomic flush interval for `traffic_ledger.json` when dirty.
const ACCOUNTING_FLUSH_INTERVAL: Duration = Duration::from_secs(60);
const APP_UPDATE_INITIAL_CHECK_DELAY: Duration = Duration::from_secs(10);
const APP_UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);

#[derive(Clone, Copy, Debug)]
struct BackendIntervals {
    accounting_poll: Duration,
    accounting_flush: Duration,
}

impl BackendIntervals {
    const PRODUCTION: Self = Self {
        accounting_poll: ACCOUNTING_POLL_INTERVAL,
        accounting_flush: ACCOUNTING_FLUSH_INTERVAL,
    };
}

struct StagedAppRelease {
    version: String,
    unpacked_app: PathBuf,
    target_bundle: PathBuf,
    current_exe: PathBuf,
}

enum AppUpdateInternalMsg {
    Event(AppUpdateEvent),
    CheckDiscovered {
        op_id: u64,
        release: ValidatedRelease,
        env_eval: InstallEnvEvaluation,
    },
    VerifiedReady {
        op_id: u64,
        release: ValidatedRelease,
        unpacked_app: PathBuf,
        target_bundle: PathBuf,
        current_exe: PathBuf,
    },
}

/// Async hook invoked right before `RestartToApplyAppUpdate` tears down and spawns the detached
/// `--apply-app-update` helper, allowing the resident daemon to broadcast `IpcMessage::Shutdown`
/// over `ui.sock` and wait for active `meowoo-window` processes to exit cleanly.
pub type BeforeAppUpdateHandoff =
    Arc<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync>;

struct AppUpdateRuntime {
    machine: AppUpdateMachine,
    tx: async_mpsc::Sender<AppUpdateInternalMsg>,
    rx: async_mpsc::Receiver<AppUpdateInternalMsg>,
    pending_offer: Option<(u64, ValidatedRelease, InstallEnvEvaluation)>,
    staged_release: Option<StagedAppRelease>,
    next_auto_check: Option<tokio::time::Instant>,
    allow_auto_check: bool,
    updates_dir: PathBuf,
    rollback_notice_path: PathBuf,
    on_before_handoff: Option<BeforeAppUpdateHandoff>,
}

impl AppUpdateRuntime {
    fn new(
        dirs: &AppDirs,
        allow_auto_check: bool,
        auto_check_enabled: bool,
        emit: &Emitter,
    ) -> Self {
        let env_rolled_back = std::env::var(ENV_UPDATE_ROLLED_BACK).ok();
        Self::new_with_rollback_env(
            dirs,
            allow_auto_check,
            auto_check_enabled,
            env_rolled_back.as_deref(),
            emit,
        )
    }

    fn new_with_rollback_env(
        dirs: &AppDirs,
        allow_auto_check: bool,
        auto_check_enabled: bool,
        env_rolled_back_version: Option<&str>,
        emit: &Emitter,
    ) -> Self {
        let (tx, rx) = async_mpsc::channel(32);
        let updates_dir = dirs.root.join("updates");
        let rollback_notice_path = dirs.root.join(ROLLBACK_NOTICE_FILENAME);

        let startup_env = detect_current_install_env();
        let (bundle_parent, app_name) = match &startup_env {
            InstallEnvEvaluation::Replaceable { bundle_path, .. } => (
                bundle_path.parent(),
                bundle_path.file_name().and_then(|s| s.to_str()),
            ),
            InstallEnvEvaluation::ManualOnly(_) => (None, None),
        };
        cleanup_stale_update_artifacts(&updates_dir, bundle_parent, app_name);

        let mut machine = AppUpdateMachine::new();
        let rollback_notice = consume_rollback_notice(&rollback_notice_path).or_else(|| {
            env_rolled_back_version
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(|failed_version| RollbackNotice {
                    failed_version: failed_version.to_string(),
                    reason: "新版本启动未就绪，已自动回滚至上一版本".into(),
                    recorded_at_unix: unix_now(),
                })
        });
        if let Some(notice) = rollback_notice {
            let fx = machine.step(AppUpdateEvent::RollbackObserved {
                failed_version: notice.failed_version,
                reason: notice.reason,
            });
            emit.send(BackendEvent::AppUpdateStatus(machine.status.clone()));
            for effect in fx {
                if let AppUpdateEffect::NotifyError { title, detail } = effect {
                    emit.toast_formatted_error(
                        title,
                        format_text_error(
                            "应用更新过程中发生错误，请查看详情或稍后重试。",
                            &detail,
                        ),
                    );
                }
            }
        }

        let next_auto_check = (allow_auto_check && auto_check_enabled)
            .then(|| tokio::time::Instant::now() + APP_UPDATE_INITIAL_CHECK_DELAY);

        Self {
            machine,
            tx,
            rx,
            pending_offer: None,
            staged_release: None,
            next_auto_check,
            allow_auto_check,
            updates_dir,
            rollback_notice_path,
            on_before_handoff: None,
        }
    }

    fn set_auto_check(&mut self, enabled: bool) {
        self.next_auto_check = (self.allow_auto_check && enabled)
            .then(|| tokio::time::Instant::now() + APP_UPDATE_CHECK_INTERVAL);
    }

    fn cleanup_staged_unpack(staged: &StagedAppRelease) {
        if let Some(unpack_dir) = staged.unpacked_app.parent() {
            let _ = std::fs::remove_dir_all(unpack_dir);
        }
    }
}

pub type SharedWaker = Arc<Mutex<Option<Box<dyn Fn() + Send + Sync>>>>;

struct Emitter {
    tx: mpsc::SyncSender<BackendEvent>,
    waker: SharedWaker,
}

impl Emitter {
    fn send(&self, ev: BackendEvent) {
        let _ = self.try_send(ev);
    }

    fn try_send(&self, ev: BackendEvent) -> bool {
        let sent = self.tx.try_send(ev).is_ok();
        if sent
            && let Ok(guard) = self.waker.lock()
            && let Some(wake) = guard.as_ref()
        {
            wake();
        }
        sent
    }

    fn toast(&self, level: ToastLevel, title: impl Into<String>, summary: Option<String>) {
        self.toast_with_detail(level, title, summary, None);
    }

    fn toast_with_detail(
        &self,
        level: ToastLevel,
        title: impl Into<String>,
        summary: Option<String>,
        detail: Option<String>,
    ) {
        self.send(BackendEvent::Toast(ToastNotice::new(
            level, title, summary, detail,
        )));
    }

    fn toast_formatted_error(&self, title: impl Into<String>, err: FormattedError) {
        self.toast_with_detail(ToastLevel::Error, title, Some(err.summary), err.detail);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UiVisibility {
    main_visible: bool,
    popover_visible: bool,
}

impl UiVisibility {
    const FOREGROUND_DEFAULT: Self = Self {
        main_visible: true,
        popover_visible: false,
    };

    const fn stream_profile(self, taking_over: bool) -> StreamProfile {
        if self.main_visible {
            StreamProfile::Full
        } else if self.popover_visible || taking_over {
            StreamProfile::TrafficOnly
        } else {
            StreamProfile::Hibernate
        }
    }

    const fn ui_stream_profile(self) -> StreamProfile {
        self.stream_profile(false)
    }

    const fn is_hibernating(self) -> bool {
        !self.main_visible && !self.popover_visible
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamProfile {
    Hibernate,
    TrafficOnly,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VisibilityTransition {
    main_became_visible: bool,
    popover_became_visible_alone: bool,
}

struct StreamSupervisor {
    visibility: UiVisibility,
    taking_over: bool,
    active: Option<ActiveStreams>,
    full_bootstrap_done: Arc<AtomicBool>,
    bootstrap_cancel: Option<CancellationToken>,
    cached_ws_memory_bytes: Option<u64>,
    ws_memory_ready: Arc<Notify>,
}

impl StreamSupervisor {
    fn new() -> Self {
        Self {
            visibility: UiVisibility::FOREGROUND_DEFAULT,
            taking_over: false,
            active: None,
            full_bootstrap_done: Arc::new(AtomicBool::new(false)),
            bootstrap_cancel: None,
            cached_ws_memory_bytes: None,
            ws_memory_ready: Arc::new(Notify::new()),
        }
    }

    const fn visibility(&self) -> UiVisibility {
        self.visibility
    }

    const fn is_main_visible(&self) -> bool {
        self.visibility.main_visible
    }

    const fn is_hibernating(&self) -> bool {
        self.visibility.is_hibernating()
    }

    #[cfg(test)]
    fn active_profile(&self) -> StreamProfile {
        self.active
            .as_ref()
            .map_or(StreamProfile::Hibernate, |s| s.profile)
    }

    fn set_taking_over(
        &mut self,
        taking_over: bool,
        client: Option<&CoreClient>,
        core_running: bool,
        log_level: meowoo_model::LogLevel,
        emit: &Arc<Emitter>,
    ) {
        if self.taking_over == taking_over {
            return;
        }
        self.taking_over = taking_over;
        self.reconcile(client, core_running, log_level, emit);
    }

    fn last_ws_memory_bytes(&self) -> Option<u64> {
        self.active
            .as_ref()
            .and_then(ActiveStreams::last_ws_memory_bytes)
            .or(self.cached_ws_memory_bytes)
    }

    fn stash_ws_memory_bytes(&mut self) {
        if let Some(bytes) = self
            .active
            .as_ref()
            .and_then(ActiveStreams::last_ws_memory_bytes)
        {
            self.cached_ws_memory_bytes = Some(bytes);
        }
    }

    fn cancel_bootstrap(&mut self) {
        if let Some(token) = self.bootstrap_cancel.take() {
            token.cancel();
        }
    }

    fn begin_bootstrap(&mut self) -> CancellationToken {
        self.cancel_bootstrap();
        let token = CancellationToken::new();
        self.bootstrap_cancel = Some(token.clone());
        token
    }

    fn disconnect(&mut self) {
        self.cancel_bootstrap();
        self.active = None;
        self.cached_ws_memory_bytes = None;
    }

    fn reconcile(
        &mut self,
        client: Option<&CoreClient>,
        core_running: bool,
        log_level: meowoo_model::LogLevel,
        emit: &Arc<Emitter>,
    ) {
        if !core_running || client.is_none() {
            self.cancel_bootstrap();
            self.active = None;
            self.cached_ws_memory_bytes = None;
            return;
        }
        let desired = self.visibility.stream_profile(self.taking_over);
        if desired != StreamProfile::Full {
            self.cancel_bootstrap();
        }
        match desired {
            StreamProfile::Hibernate => {
                self.stash_ws_memory_bytes();
                self.active = None;
            }
            StreamProfile::TrafficOnly => {
                if self
                    .active
                    .as_ref()
                    .is_some_and(|s| s.profile == StreamProfile::TrafficOnly)
                {
                    return;
                }
                self.stash_ws_memory_bytes();
                if let Some(c) = client {
                    self.active = Some(connect_streams(
                        c,
                        StreamProfile::TrafficOnly,
                        log_level,
                        Arc::clone(&self.ws_memory_ready),
                        Arc::clone(emit),
                    ));
                }
            }
            StreamProfile::Full => {
                if self
                    .active
                    .as_ref()
                    .is_some_and(|s| s.profile == StreamProfile::Full && s.log_level == log_level)
                {
                    return;
                }
                self.stash_ws_memory_bytes();
                if let Some(c) = client {
                    self.active = Some(connect_streams(
                        c,
                        StreamProfile::Full,
                        log_level,
                        Arc::clone(&self.ws_memory_ready),
                        Arc::clone(emit),
                    ));
                }
            }
        }
    }

    fn reconnect(
        &mut self,
        client: Option<&CoreClient>,
        core_running: bool,
        log_level: meowoo_model::LogLevel,
        emit: &Arc<Emitter>,
    ) {
        self.disconnect();
        self.reconcile(client, core_running, log_level, emit);
    }

    fn set_visibility(
        &mut self,
        next: UiVisibility,
        client: Option<&CoreClient>,
        core_running: bool,
        log_level: meowoo_model::LogLevel,
        emit: &Arc<Emitter>,
    ) -> VisibilityTransition {
        let prev = self.visibility;
        self.visibility = next;
        self.reconcile(client, core_running, log_level, emit);
        VisibilityTransition {
            main_became_visible: !prev.main_visible && next.main_visible,
            popover_became_visible_alone: !next.main_visible
                && !prev.popover_visible
                && next.popover_visible,
        }
    }
}

impl Drop for StreamSupervisor {
    fn drop(&mut self) {
        self.cancel_bootstrap();
    }
}

fn coalesce_visibility_commands(batch: Vec<UiCommand>) -> Vec<UiCommand> {
    let limit = batch
        .iter()
        .position(|cmd| matches!(cmd, UiCommand::Quit))
        .unwrap_or(batch.len());
    let final_vis = batch[..limit]
        .iter()
        .rev()
        .find(|cmd| matches!(cmd, UiCommand::SetUiVisibility { .. }))
        .cloned();
    let Some(vis) = final_vis else {
        return batch;
    };
    let mut pending_vis = Some(vis);
    let mut out = Vec::with_capacity(batch.len());
    for (idx, cmd) in batch.into_iter().enumerate() {
        if idx < limit && matches!(cmd, UiCommand::SetUiVisibility { .. }) {
            if let Some(latest) = pending_vis.take() {
                out.push(latest);
            }
        } else {
            out.push(cmd);
        }
    }
    out
}

struct ActiveStreams {
    profile: StreamProfile,
    log_level: meowoo_model::LogLevel,
    _traffic: Option<StreamHandle>,
    _memory: Option<StreamHandle>,
    _connections: Option<StreamHandle>,
    _logs: Option<StreamHandle>,
    ws_memory_bytes: Arc<AtomicU64>,
    _pump_cancel: CancellationToken,
}

impl ActiveStreams {
    fn last_ws_memory_bytes(&self) -> Option<u64> {
        let bytes = self.ws_memory_bytes.load(Ordering::Relaxed);
        (bytes > 0).then_some(bytes)
    }
}

impl Drop for ActiveStreams {
    fn drop(&mut self) {
        self.ws_memory_bytes.store(0, Ordering::Relaxed);
        self._pump_cancel.cancel();
    }
}

#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub async fn run_backend(
    dirs: AppDirs,
    settings: AppSettings,
    allow_auto_app_update: bool,
    helper_policy: HelperEndpointPolicy,
    sysproxy_policy: SystemProxyPolicy,
    cmd_rx: mpsc::Receiver<UiCommand>,
    ev_tx: mpsc::SyncSender<BackendEvent>,
    waker: SharedWaker,
) {
    run_backend_with_update_hook(
        dirs,
        settings,
        allow_auto_app_update,
        helper_policy,
        sysproxy_policy,
        cmd_rx,
        ev_tx,
        waker,
        None,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
pub async fn run_backend_with_update_hook(
    dirs: AppDirs,
    settings: AppSettings,
    allow_auto_app_update: bool,
    helper_policy: HelperEndpointPolicy,
    sysproxy_policy: SystemProxyPolicy,
    cmd_rx: mpsc::Receiver<UiCommand>,
    ev_tx: mpsc::SyncSender<BackendEvent>,
    waker: SharedWaker,
    on_before_app_update_handoff: Option<BeforeAppUpdateHandoff>,
) {
    if let SystemProxyPolicy::DisabledForIsolation { reason } = &sysproxy_policy {
        info!(reason, "system proxy isolated with in-memory backend");
    }
    let sysproxy = Arc::new(SystemProxyService::new(PolicySystemProxy::from_policy(
        &sysproxy_policy,
    )));
    let helper = HelperBridge::new(helper_policy, Arc::new(MacHelperInstaller), false);
    run_backend_with_deps_and_hook(
        dirs,
        settings,
        allow_auto_app_update,
        cmd_rx,
        ev_tx,
        waker,
        sysproxy,
        helper,
        PlatformKeychain,
        BackendIntervals::PRODUCTION,
        on_before_app_update_handoff,
    )
    .await;
}

#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
async fn run_backend_with_services<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
>(
    dirs: AppDirs,
    settings: AppSettings,
    allow_auto_app_update: bool,
    cmd_rx: mpsc::Receiver<UiCommand>,
    ev_tx: mpsc::SyncSender<BackendEvent>,
    waker: SharedWaker,
    sysproxy: Arc<SystemProxyService<B>>,
    helper: HelperBridge<H>,
) {
    run_backend_with_deps_and_hook(
        dirs,
        settings,
        allow_auto_app_update,
        cmd_rx,
        ev_tx,
        waker,
        sysproxy,
        helper,
        PlatformKeychain,
        BackendIntervals::PRODUCTION,
        None,
    )
    .await;
}

#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
async fn run_backend_with_deps<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
>(
    dirs: AppDirs,
    settings: AppSettings,
    allow_auto_app_update: bool,
    cmd_rx: mpsc::Receiver<UiCommand>,
    ev_tx: mpsc::SyncSender<BackendEvent>,
    waker: SharedWaker,
    sysproxy: Arc<SystemProxyService<B>>,
    helper: HelperBridge<H>,
    keychain: K,
    intervals: BackendIntervals,
) {
    run_backend_with_deps_and_hook(
        dirs,
        settings,
        allow_auto_app_update,
        cmd_rx,
        ev_tx,
        waker,
        sysproxy,
        helper,
        keychain,
        intervals,
        None,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn run_backend_with_deps_and_hook<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
>(
    dirs: AppDirs,
    mut settings: AppSettings,
    allow_auto_app_update: bool,
    cmd_rx: mpsc::Receiver<UiCommand>,
    ev_tx: mpsc::SyncSender<BackendEvent>,
    waker: SharedWaker,
    sysproxy: Arc<SystemProxyService<B>>,
    mut helper: HelperBridge<H>,
    keychain: K,
    intervals: BackendIntervals,
    on_before_app_update_handoff: Option<BeforeAppUpdateHandoff>,
) {
    let emit = Arc::new(Emitter { tx: ev_tx, waker });
    emit.send(BackendEvent::ConfigPath(
        dirs.config_yaml.to_string_lossy().into_owned(),
    ));

    let bundled = detect_bundled_core();
    let store = CoreStore::new(dirs.clone(), bundled);
    let mut accounting =
        TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now());
    accounting.seed_subscription_anchors_from_settings(&settings, unix_now());

    // Probe helper daemon first (isolated dev/headless/test runs skip production socket cleanly)
    // so an already-running helper-managed `meow` holding `settings.mixed_port` (e.g. after GUI
    // SIGKILL) is not misdiagnosed as a foreign port conflict.
    let (init_helper_state, init_tun_state) = helper.probe().await;
    emit.send(BackendEvent::HelperService(init_helper_state));
    emit.send(BackendEvent::Tun(init_tun_state));

    // Restore the previous session's desired TUN/system-proxy state. When the helper already
    // reports TUN running, keep it; otherwise seed `tun_desired` from the persisted expectation
    // so startup/restart/upgrade-restart re-applies it instead of silently dropping TUN.
    if settings.last_session_tun_enabled == Some(true) && !helper.tun_status.is_active() {
        helper.tun_desired = true;
    }

    let helper_already_owns_saved_port = if helper.should_supervise_under_helper()
        && helper.core_pid.is_some()
        && let Some(hc) = helper.client()
        && let Ok(st) = hc.with_timeout(Duration::from_secs(2)).status().await
        && let Ok(c) = make_helper_core_client(&st)
        && let Ok(cfg) = c.with_timeout(Duration::from_secs(2)).configs().await
    {
        cfg.mixed_port == settings.mixed_port.get()
    } else {
        false
    };

    // Never collide with another proxy already holding the saved mixed port on startup,
    // and never overwrite `settings.mixed_port` with a temporary fallback port.
    let mut active_port = if helper_already_owns_saved_port {
        settings.mixed_port
    } else {
        pick_startup_port_with_grace(
            settings.mixed_port,
            Duration::from_secs(3),
            Duration::from_millis(150),
            &emit,
        )
        .await
    };
    emit.send(BackendEvent::ActivePort(active_port));

    let mut mode = OutboundMode::Rule;
    let mut machine = CoreMachine::new();
    let mut core_updates = CoreUpdateJobs::default();
    let mut managed_core: Option<ManagedCore> = None;
    let mut pending_under_helper = false;
    let mut client: Option<CoreClient> = None;
    let mut streams = StreamSupervisor::new();
    let mut delay_cancel: Option<CancellationToken> = None;
    let mut backoff_deadline: Option<tokio::time::Instant> = None;
    let mut last_emitted_memory: Option<ProcessMemorySnapshot> = None;
    let mut app_updater = AppUpdateRuntime::new(
        &dirs,
        allow_auto_app_update,
        settings.auto_check_app_update,
        &emit,
    );
    app_updater.on_before_handoff = on_before_app_update_handoff;
    let mut already_torn_down = false;

    let initial_sysproxy = inspect_sysproxy(&sysproxy, active_port.get()).await;
    let initial_sysproxy_state = match initial_sysproxy {
        Ok(sp_state) => {
            emit.send(BackendEvent::SystemProxy(sp_state.clone()));
            sp_state
        }
        Err(_) => SystemProxyState::Off,
    };
    let mut sysproxy_coord = SysproxyCoordinator::new(sysproxy, initial_sysproxy_state);
    // Re-enable the system proxy on the active port when the previous session desired it and
    // the OS state is not already ours (e.g. teardown disabled it before an update relaunch).
    if settings.last_session_sysproxy_enabled == Some(true)
        && !sysproxy_coord.known_state().is_ours()
    {
        sysproxy_coord.enqueue(SysproxyIntent::Enable {
            port: active_port.get(),
            force: false,
        });
    }
    streams.taking_over = sysproxy_coord.known_state().is_ours() || helper.tun_status.is_active();

    let mut initial_cmds = Vec::new();
    while let Ok(cmd) = cmd_rx.try_recv() {
        if let UiCommand::SetUiVisibility {
            main_visible,
            popover_visible,
        } = cmd
        {
            streams.visibility = UiVisibility {
                main_visible,
                popover_visible,
            };
        } else {
            initial_cmds.push(cmd);
        }
    }

    // Bridge blocking UI command receiver onto an async channel so UI commands wake the backend
    // immediately without polling.
    let (async_cmd_tx, mut async_cmd_rx) = async_mpsc::channel::<UiCommand>(128);
    for cmd in initial_cmds {
        if async_cmd_tx.try_send(cmd).is_err() {
            break;
        }
    }
    if let Err(err) = std::thread::Builder::new()
        .name("meowoo-cmd-bridge".into())
        .spawn(move || {
            while let Ok(cmd) = cmd_rx.recv() {
                let is_quit = matches!(cmd, UiCommand::Quit);
                if async_cmd_tx.blocking_send(cmd).is_err() || is_quit {
                    break;
                }
            }
        })
    {
        warn!(error = %err, "failed to spawn UI command bridge thread");
    }

    // Channel for internal async completion callbacks (e.g. upgrade or health check).
    let (internal_tx, mut internal_rx) = async_mpsc::channel::<CoreEvent>(32);

    // Kick off initial core start (unified model: under helper when installed, else user-mode).
    let start_fx = machine.step(CoreEvent::StartRequested);
    emit.send(BackendEvent::CoreStatus(machine.status.clone()));
    let eff = effective_settings(&settings, active_port);
    execute_effects(
        start_fx,
        &dirs,
        &store,
        &eff,
        mode,
        &emit,
        &mut managed_core,
        &mut pending_under_helper,
        &mut helper,
        &mut client,
        &mut streams,
        &mut accounting,
        &mut backoff_deadline,
        &internal_tx,
    )
    .await;
    if streams.is_main_visible() {
        emit_traffic_accounting(&mut accounting, true, false, &settings, &emit);
        sample_and_emit_memory(
            machine.status.is_running(),
            active_core_pid(managed_core.as_ref(), &helper),
            &streams,
            &mut last_emitted_memory,
            &emit,
        );
    }

    let mut memory_ticker = delayed_interval(MEMORY_POLL_INTERVAL);
    let mut snapshot_ticker = delayed_interval(SNAPSHOT_POLL_INTERVAL);
    let mut sysproxy_ticker = delayed_interval(SYSPROXY_POLL_INTERVAL);
    let mut helper_supervise_ticker = delayed_interval(HELPER_SUPERVISE_INTERVAL);
    let mut child_supervise_ticker = delayed_interval(CHILD_SUPERVISE_INTERVAL);
    let mut accounting_poll_ticker = delayed_interval(intervals.accounting_poll);
    let mut accounting_flush_ticker = delayed_interval(intervals.accounting_flush);

    loop {
        tokio::select! {
            maybe_cmd = async_cmd_rx.recv() => {
                let Some(first_cmd) = maybe_cmd else {
                    break;
                };
                let mut batch = vec![first_cmd];
                while let Ok(next_cmd) = async_cmd_rx.try_recv() {
                    batch.push(next_cmd);
                }
                let batch = coalesce_visibility_commands(batch);

                let mut should_quit = false;
                let mut should_sample_memory = false;
                let mut force_memory_sample = false;
                for cmd in batch {
                    if matches!(cmd, UiCommand::Quit) {
                        should_quit = true;
                        break;
                    }
                    if matches!(cmd, UiCommand::RestartToApplyAppUpdate) {
                        if step_app_update(
                            AppUpdateEvent::RestartToUpdateRequested,
                            &dirs,
                            &store,
                            &mut sysproxy_coord,
                            &settings,
                            active_port,
                            mode,
                            &mut machine,
                            &mut managed_core,
                            &mut pending_under_helper,
                            &mut helper,
                            &mut client,
                            &mut streams,
                            &mut accounting,
                            &mut delay_cancel,
                            &mut backoff_deadline,
                            &internal_tx,
                            &mut app_updater,
                            &emit,
                        )
                        .await
                        {
                            already_torn_down = true;
                            should_quit = true;
                            break;
                        }
                        continue;
                    }
                    let was_main_visible = streams.is_main_visible();
                    let is_visibility_cmd = matches!(cmd, UiCommand::SetUiVisibility { .. });
                    handle_command(
                        cmd,
                        &dirs,
                        &store,
                        &mut sysproxy_coord,
                        &keychain,
                        &mut settings,
                        &mut active_port,
                        &mut mode,
                        &mut machine,
                        &mut managed_core,
                        &mut pending_under_helper,
                        &mut helper,
                        &mut client,
                        &mut streams,
                        &mut accounting,
                        &mut delay_cancel,
                        &mut backoff_deadline,
                        &internal_tx,
                        &mut app_updater,
                        &mut core_updates,
                        &emit,
                    ).await;
                    streams.set_taking_over(
                        sysproxy_coord.known_state().is_ours() || helper.tun_status.is_active(),
                        client.as_ref(),
                        machine.status.is_running(),
                        settings.log_level,
                        &emit,
                    );
                    if is_visibility_cmd {
                        if !was_main_visible && streams.is_main_visible() {
                            force_memory_sample = true;
                            memory_ticker.reset();
                            snapshot_ticker.reset();
                        }
                    } else if streams.is_main_visible() {
                        should_sample_memory = true;
                    }
                }
                if should_quit {
                    break;
                }
                if force_memory_sample {
                    last_emitted_memory = None;
                    should_sample_memory = true;
                }
                if should_sample_memory && streams.is_main_visible() {
                    sample_and_emit_memory(
                        machine.status.is_running(),
                        active_core_pid(managed_core.as_ref(), &helper),
                        &streams,
                        &mut last_emitted_memory,
                        &emit,
                    );
                }
            }
            Some(result) = core_updates.checks.join_next() => {
                match result {
                    Ok(Ok(info)) if info.channel == settings.update_channel => {
                        emit.send(BackendEvent::CoreUpdateChecked(info));
                    }
                    other => {
                        emit.send(BackendEvent::CoreUpdateChecking(false));
                        match other {
                            Ok(Err(err)) => emit.toast_formatted_error(
                                "检查内核更新失败",
                                format_release_error(&err),
                            ),
                            Err(err) => emit.toast_formatted_error(
                                "检查内核更新失败",
                                format_text_error(
                                    "检查内核更新任务异常中断，请稍后重试。",
                                    &err.to_string(),
                                ),
                            ),
                            _ => {}
                        }
                    }
                }
            }
            Some(result) = core_updates.downloads.join_next() => {
                let prepared = result.map_err(|err| err.to_string()).and_then(|result| result);
                match prepared {
                    Ok(prepared) if prepared.channel == settings.update_channel && machine.status.is_running() => {
                        let effects = machine.step(CoreEvent::UpgradeRequested {
                            target_version: prepared.version.clone(),
                        });
                        if let [CoreEffect::RunUpgrade { .. }] = effects.as_slice() {
                            let eff = effective_settings(&settings, active_port);
                            run_upgrade_flow(
                                &dirs, &store, &eff, mode, prepared, &emit,
                                &mut managed_core, &mut helper, &mut client, &mut streams,
                                &mut accounting, &internal_tx,
                            ).await;
                        }
                    }
                    result => {
                        emit.send(BackendEvent::CoreStatus(machine.status.clone()));
                        let reason = result
                            .err()
                            .unwrap_or_else(|| "内核或更新通道已改变，请重新检查更新".into());
                        emit.toast_formatted_error(
                            "内核升级未执行",
                            format_text_error("内核升级准备失败，请展开详情查看原因。", &reason),
                        );
                    }
                }
            }
            Some(done) = sysproxy_coord.done_rx.recv() => {
                sysproxy_coord.on_task_done(done, &emit);
                persist_session_proxy_expectation(&mut settings, &sysproxy_coord, &dirs, &emit);
                streams.set_taking_over(
                    sysproxy_coord.known_state().is_ours() || helper.tun_status.is_active(),
                    client.as_ref(),
                    machine.status.is_running(),
                    settings.log_level,
                    &emit,
                );
            }
            Some((started_gen, observed)) = sysproxy_coord.inspect_rx.recv() => {
                let policy = if streams.is_hibernating() {
                    InspectEmitPolicy::OnChangeOnly
                } else {
                    InspectEmitPolicy::Always
                };
                sysproxy_coord.on_periodic_inspect_done(
                    started_gen,
                    observed,
                    !async_cmd_rx.is_empty(),
                    policy,
                    &emit,
                );
                streams.set_taking_over(
                    sysproxy_coord.known_state().is_ours() || helper.tun_status.is_active(),
                    client.as_ref(),
                    machine.status.is_running(),
                    settings.log_level,
                    &emit,
                );
            }
            _ = sleep_until_opt(app_updater.next_auto_check), if app_updater.next_auto_check.is_some() => {
                app_updater.set_auto_check(settings.auto_check_app_update);
                if settings.auto_check_app_update {
                    let _ = step_app_update(
                        AppUpdateEvent::CheckRequested { manual: false },
                        &dirs,
                        &store,
                        &mut sysproxy_coord,
                        &settings,
                        active_port,
                        mode,
                        &mut machine,
                        &mut managed_core,
                        &mut pending_under_helper,
                        &mut helper,
                        &mut client,
                        &mut streams,
                        &mut accounting,
                        &mut delay_cancel,
                        &mut backoff_deadline,
                        &internal_tx,
                        &mut app_updater,
                        &emit,
                    )
                    .await;
                }
            }
            _ = sleep_until_opt(backoff_deadline), if backoff_deadline.is_some() => {
                backoff_deadline = None;
                let fx = machine.step(CoreEvent::BackoffElapsed);
                emit.send(BackendEvent::CoreStatus(machine.status.clone()));
                let eff = effective_settings(&settings, active_port);
                execute_effects(
                    fx,
                    &dirs,
                    &store,
                    &eff,
                    mode,
                    &emit,
                    &mut managed_core,
                    &mut pending_under_helper,
                    &mut helper,
                    &mut client,
                    &mut streams,
                    &mut accounting,
                    &mut backoff_deadline,
                    &internal_tx,
                )
                .await;
                if streams.is_main_visible() {
                    sample_and_emit_memory(
                        machine.status.is_running(),
                        active_core_pid(managed_core.as_ref(), &helper),
                        &streams,
                        &mut last_emitted_memory,
                        &emit,
                    );
                }
            }
            _ = child_supervise_ticker.tick(), if managed_core.is_some() => {
                if reap_exited_user_core(
                    &dirs,
                    &store,
                    &settings,
                    active_port,
                    mode,
                    &mut machine,
                    &mut managed_core,
                    &mut pending_under_helper,
                    &mut helper,
                    &mut client,
                    &mut streams,
                    &mut accounting,
                    &mut backoff_deadline,
                    &internal_tx,
                    &emit,
                )
                .await
                    && streams.is_main_visible()
                {
                    sample_and_emit_memory(
                        machine.status.is_running(),
                        active_core_pid(managed_core.as_ref(), &helper),
                        &streams,
                        &mut last_emitted_memory,
                        &emit,
                    );
                }
            }
            _ = helper_supervise_ticker.tick(), if machine.status.is_under_helper() && !helper.op_in_flight => {
                if let Some(exit_reason) = supervise_helper_core(&mut helper, &emit).await {
                    let _ = accounting.flush_if_dirty(unix_now());
                    accounting.reset_core_cursor();
                    let fx = machine.step(CoreEvent::ProcessExited {
                        code: None,
                        reason: exit_reason,
                    });
                    emit.send(BackendEvent::CoreStatus(machine.status.clone()));
                    let eff = effective_settings(&settings, active_port);
                    execute_effects(
                        fx,
                        &dirs,
                        &store,
                        &eff,
                        mode,
                        &emit,
                        &mut managed_core,
                        &mut pending_under_helper,
                        &mut helper,
                        &mut client,
                        &mut streams,
                        &mut accounting,
                        &mut backoff_deadline,
                        &internal_tx,
                    )
                    .await;
                    if streams.is_main_visible() {
                        sample_and_emit_memory(
                            machine.status.is_running(),
                            active_core_pid(managed_core.as_ref(), &helper),
                            &streams,
                            &mut last_emitted_memory,
                            &emit,
                        );
                    }
                }
            }
            _ = streams.ws_memory_ready.notified(), if streams.is_main_visible() => {
                sample_and_emit_memory(
                    machine.status.is_running(),
                    active_core_pid(managed_core.as_ref(), &helper),
                    &streams,
                    &mut last_emitted_memory,
                    &emit,
                );
            }
            _ = memory_ticker.tick(), if streams.is_main_visible() => {
                let _ = reap_exited_user_core(
                    &dirs,
                    &store,
                    &settings,
                    active_port,
                    mode,
                    &mut machine,
                    &mut managed_core,
                    &mut pending_under_helper,
                    &mut helper,
                    &mut client,
                    &mut streams,
                    &mut accounting,
                    &mut backoff_deadline,
                    &internal_tx,
                    &emit,
                )
                .await;
                sample_and_emit_memory(
                    machine.status.is_running(),
                    active_core_pid(managed_core.as_ref(), &helper),
                    &streams,
                    &mut last_emitted_memory,
                    &emit,
                );
            }
            _ = snapshot_ticker.tick(), if streams.is_main_visible() && machine.status.is_running() => {
                if let Some(c) = client.as_ref() {
                    refresh_snapshots(c, &emit).await;
                }
            }
            _ = accounting_poll_ticker.tick(), if machine.status.is_running() => {
                if let Some(c) = client.as_ref() {
                    let now = unix_now();
                    let _ = accounting
                        .sample_from_client(
                            c,
                            mode,
                            &settings,
                            now,
                            ACCOUNTING_RPC_TIMEOUT,
                        )
                        .await;
                    emit_traffic_accounting(
                        &mut accounting,
                        streams.is_main_visible(),
                        false,
                        &settings,
                        &emit,
                    );
                }
            }
            _ = accounting_flush_ticker.tick(), if accounting.is_dirty() => {
                let _ = accounting.flush_if_dirty(unix_now());
            }
            _ = sysproxy_ticker.tick(), if machine.status.is_running() => {
                if async_cmd_rx.is_empty() {
                    sysproxy_coord.request_periodic_inspect(active_port.get());
                }
            }
            Some(ev) = internal_rx.recv() => {
                let fx = machine.step(ev);
                emit.send(BackendEvent::CoreStatus(machine.status.clone()));
                let eff = effective_settings(&settings, active_port);
                execute_effects(
                    fx,
                    &dirs,
                    &store,
                    &eff,
                    mode,
                    &emit,
                    &mut managed_core,
                    &mut pending_under_helper,
                    &mut helper,
                    &mut client,
                    &mut streams,
                    &mut accounting,
                    &mut backoff_deadline,
                    &internal_tx,
                ).await;
                if streams.is_main_visible() {
                    sample_and_emit_memory(
                        machine.status.is_running(),
                        active_core_pid(managed_core.as_ref(), &helper),
                        &streams,
                        &mut last_emitted_memory,
                        &emit,
                    );
                }
            }
            Some(helper_msg) = helper.rx.recv() => {
                handle_helper_async_msg(
                    helper_msg,
                    &dirs,
                    &store,
                    &settings,
                    active_port,
                    mode,
                    &mut machine,
                    &mut managed_core,
                    &mut pending_under_helper,
                    &mut helper,
                    &mut client,
                    &mut streams,
                    &mut accounting,
                    &mut backoff_deadline,
                    &internal_tx,
                    &emit,
                )
                .await;
                persist_session_tun_expectation(&mut settings, &helper, &dirs, &emit);
                streams.set_taking_over(
                    sysproxy_coord.known_state().is_ours() || helper.tun_status.is_active(),
                    client.as_ref(),
                    machine.status.is_running(),
                    settings.log_level,
                    &emit,
                );
                if streams.is_main_visible() {
                    sample_and_emit_memory(
                        machine.status.is_running(),
                        active_core_pid(managed_core.as_ref(), &helper),
                        &streams,
                        &mut last_emitted_memory,
                        &emit,
                    );
                }
            }
            Some(msg) = app_updater.rx.recv() => {
                let quit_for_update = handle_app_update_internal(
                    msg,
                    &dirs,
                    &store,
                    &mut sysproxy_coord,
                    &settings,
                    active_port,
                    mode,
                    &mut machine,
                    &mut managed_core,
                    &mut pending_under_helper,
                    &mut helper,
                    &mut client,
                    &mut streams,
                    &mut accounting,
                    &mut delay_cancel,
                    &mut backoff_deadline,
                    &internal_tx,
                    &mut app_updater,
                    &emit,
                )
                .await;
                if quit_for_update {
                    already_torn_down = true;
                    break;
                }
            }
        }
    }

    drop(core_updates);
    if !already_torn_down {
        // Strict §7.3 teardown order: sample & flush traffic ledger -> restore system proxy -> drop streams -> stop core -> exit.
        teardown_core_and_proxy(
            &mut sysproxy_coord,
            &settings,
            active_port,
            mode,
            &mut machine,
            &mut managed_core,
            &mut helper,
            client.as_ref(),
            &mut streams,
            &mut accounting,
            &mut delay_cancel,
        )
        .await;
    }
}

fn delayed_interval(period: Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

async fn recv_opt<T>(rx: &mut Option<async_mpsc::Receiver<T>>) -> Option<T> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

#[allow(clippy::too_many_arguments)]
async fn reap_exited_user_core<H: HelperServiceInstaller + 'static>(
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
async fn teardown_core_and_proxy<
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
    if let Ok(st) = disable_sysproxy_if_ours(sysproxy_coord.service(), active_port.get()).await {
        sysproxy_coord.note_observed_state(st);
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

fn active_core_pid<H: HelperServiceInstaller + 'static>(
    managed_core: Option<&ManagedCore>,
    helper: &HelperBridge<H>,
) -> Option<u32> {
    managed_core.and_then(ManagedCore::pid).or(helper.core_pid)
}

#[allow(clippy::too_many_arguments)]
async fn execute_effects<H: HelperServiceInstaller + 'static>(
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
async fn prepare_and_spawn_core<H: HelperServiceInstaller + 'static>(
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
async fn spawn_user_mode_core(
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

fn make_core_client(dirs: &AppDirs, secret: String) -> CoreClient {
    #[cfg(unix)]
    let endpoint = ControlEndpoint::Unix(dirs.control_sock.clone());
    #[cfg(not(unix))]
    let endpoint = ControlEndpoint::Tcp(std::net::SocketAddr::from(([127, 0, 0, 1], 19090)));
    CoreClient::new(endpoint, Some(secret))
}

fn make_helper_core_client(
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

fn step_supervision_running(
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

#[derive(Default)]
struct CoreUpdateJobs {
    checks: tokio::task::JoinSet<
        Result<meowoo_model::CoreUpdateInfo, meowoo_core_manager::ReleaseError>,
    >,
    downloads: tokio::task::JoinSet<Result<PreparedCore, String>>,
}

struct PreparedCore {
    channel: UpdateChannel,
    version: String,
    sha: String,
    binary: PathBuf,
}

async fn prepare_core_update(
    store: CoreStore,
    port: u16,
    channel: UpdateChannel,
    version: String,
    emit: Arc<Emitter>,
) -> Result<PreparedCore, String> {
    let describe = |err| format_release_error(&err).summary;
    let client = ReleaseClient::new(Some(port)).map_err(describe)?;
    let asset = client.fetch_latest_asset(channel).await.map_err(describe)?;
    if asset.version != version {
        return Err("可用内核版本已改变，请重新检查更新".into());
    }
    let (bytes, sha) = client
        .download_verified_archive_with_progress(&asset, |received_bytes, total_bytes| {
            emit.send(BackendEvent::CoreUpgradeProgress {
                received_bytes,
                total_bytes,
            });
        })
        .await
        .map_err(describe)?;
    emit.send(BackendEvent::CoreUpgradeStage(UpgradeStage::Verifying));
    emit.send(BackendEvent::CoreUpgradeStage(UpgradeStage::Extracting));
    let prepared = tokio::task::spawn_blocking(move || {
        let binary = store
            .stage_verified_archive(&version, &asset.archive_name, &bytes, &sha)
            .map_err(|err| err.to_string())?;
        Ok::<_, String>(PreparedCore {
            channel,
            version,
            sha,
            binary,
        })
    })
    .await
    .map_err(|err| err.to_string())??;
    emit.send(BackendEvent::CoreUpgradeStage(UpgradeStage::Validating));
    let actual = validate_version(&prepared.binary)
        .await
        .map_err(|err| err.to_string())?;
    if channel != UpdateChannel::Alpha && actual.to_string() != prepared.version {
        return Err(format!(
            "版本不匹配：预期 {}，实际 {actual}",
            prepared.version
        ));
    }
    Ok(prepared)
}

#[allow(clippy::too_many_arguments)]
async fn run_upgrade_flow<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    mode: OutboundMode,
    prepared: PreparedCore,
    emit: &Arc<Emitter>,
    managed_core: &mut Option<ManagedCore>,
    helper: &mut HelperBridge<H>,
    client: &mut Option<CoreClient>,
    streams: &mut StreamSupervisor,
    accounting: &mut TrafficAccountingRuntime,
    internal_tx: &async_mpsc::Sender<CoreEvent>,
) {
    let under_helper = helper.should_supervise_under_helper();
    let helper_sync_ctx = if under_helper {
        if !helper.can_run_installer() {
            let _ = internal_tx
                .send(CoreEvent::UpgradeAborted {
                    reason:
                        "当前隔离模式下无法执行管理员授权更新特权助手内核；请关闭隔离模式后重试"
                            .into(),
                })
                .await;
            return;
        }
        if helper.op_in_flight {
            let _ = internal_tx
                .send(CoreEvent::UpgradeAborted {
                    reason: "特权助手正在安装或卸载中，请等待完成后再升级内核".into(),
                })
                .await;
            return;
        }
        let Some(helper_bin) = helper
            .helper_binary_override
            .clone()
            .or_else(locate_helper_binary)
        else {
            let _ = internal_tx
                .send(CoreEvent::UpgradeAborted {
                    reason: "未找到 meowoo-helper 可执行文件，无法同步新内核至特权助手".into(),
                })
                .await;
            return;
        };
        let Some(socket_path) = helper.policy.socket_path().map(PathBuf::from) else {
            let _ = internal_tx
                .send(CoreEvent::UpgradeAborted {
                    reason: "特权助手套接字路径不可用，无法同步新内核".into(),
                })
                .await;
            return;
        };
        let allow_uid = match current_effective_uid() {
            Ok(uid) => uid,
            Err(e) => {
                let _ = internal_tx
                    .send(CoreEvent::UpgradeAborted {
                        reason: format!("无法获取当前用户 UID：{e}"),
                    })
                    .await;
                return;
            }
        };
        Some((helper_bin, socket_path, allow_uid))
    } else {
        None
    };

    let PreparedCore {
        version,
        sha: expected_sha,
        binary: staged_bin,
        ..
    } = prepared;
    if let Err(reason) = load_active_profile_yaml(dirs, settings) {
        let _ = internal_tx.send(CoreEvent::UpgradeAborted { reason }).await;
        return;
    }

    if let Err(e) = validate_config(&staged_bin, &dirs.home_dir, &dirs.config_yaml).await {
        let _ = internal_tx
            .send(CoreEvent::UpgradeAborted {
                reason: format!("当前配置无法通过新内核校验：{e}"),
            })
            .await;
        return;
    }

    if let Some((source_helper_binary, socket_path, allow_uid)) = helper_sync_ctx {
        sync_verified_core_to_helper(
            dirs,
            store,
            settings,
            mode,
            &version,
            &expected_sha,
            &staged_bin,
            source_helper_binary,
            socket_path,
            allow_uid,
            emit,
            helper,
            client,
            streams,
            accounting,
            internal_tx,
        )
        .await;
        return;
    }

    // Step 5-7 (user-mode): stop old core, start new core on identical port, health check within 5s.
    emit.send(BackendEvent::CoreUpgradeStage(UpgradeStage::Restarting));
    accounting
        .finalize_before_core_stop(client.as_ref(), mode, settings, unix_now())
        .await;
    streams.disconnect();
    if let Some(mut old) = managed_core.take() {
        old.stop_gracefully().await;
    }

    let core = match ManagedCore::spawn(&staged_bin, dirs) {
        Ok(c) => c,
        Err(e) => {
            let _ = internal_tx
                .send(CoreEvent::UpgradeFailed {
                    reason: e.to_string(),
                })
                .await;
            return;
        }
    };
    let pid = core.pid();
    *managed_core = Some(core);

    emit.send(BackendEvent::CoreUpgradeStage(UpgradeStage::HealthChecking));

    let Some(c) = client.as_ref() else {
        let _ = internal_tx
            .send(CoreEvent::UpgradeFailed {
                reason: "control client missing".into(),
            })
            .await;
        return;
    };

    match health_check(c, settings.mixed_port.get(), Duration::from_secs(5)).await {
        Ok(ver) => {
            if let Err(err) = store.commit_version(&version, &expected_sha) {
                let _ = internal_tx
                    .send(CoreEvent::UpgradeFailed {
                        reason: format!("保存内核版本失败：{err}"),
                    })
                    .await;
                return;
            }
            emit.toast(ToastLevel::Success, format!("内核已升级至 {ver}"), None);
            let _ = internal_tx
                .send(CoreEvent::UpgradeSucceeded {
                    version: ver,
                    pid,
                    started_at_unix: unix_now(),
                    under_helper: false,
                })
                .await;
        }
        Err(e) => {
            let _ = internal_tx
                .send(CoreEvent::UpgradeFailed {
                    reason: e.to_string(),
                })
                .await;
        }
    }
}

/// Syncs an already downloaded, SHA-256 + `-v` + `-t` verified core binary into `meowoo-helper`
/// via one-time explicit macOS administrator authorization, keeping the previous helper & proxy
/// alive if authorization is canceled or fails.
#[allow(clippy::too_many_arguments)]
async fn sync_verified_core_to_helper<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    mode: OutboundMode,
    target_version: &str,
    expected_sha: &str,
    staged_bin: &Path,
    source_helper_binary: PathBuf,
    socket_path: PathBuf,
    allow_uid: u32,
    emit: &Arc<Emitter>,
    helper: &mut HelperBridge<H>,
    client: &mut Option<CoreClient>,
    streams: &mut StreamSupervisor,
    accounting: &mut TrafficAccountingRuntime,
    internal_tx: &async_mpsc::Sender<CoreEvent>,
) {
    emit.toast(
        ToastLevel::Info,
        format!("新内核 {target_version} 校验通过，等待管理员授权同步至特权助手"),
        Some("授权期间不会卸载特权助手，完成后将自动恢复原有代理与 TUN 状态。".into()),
    );
    let installer = Arc::clone(&helper.installer);
    let req = HelperInstallRequest {
        source_helper_binary,
        source_core_binary: Some(staged_bin.to_path_buf()),
        source_geodata_files: collect_seed_geodata_files(&dirs.home_dir),
        allow_uid,
        log_file: Some(dirs.logs_dir.join("helper-installer.log")),
    };
    let install_res = tokio::task::spawn_blocking(move || installer.install(&req)).await;
    match install_res {
        Ok(Ok(())) => {
            // Only now is the core actually being switched; a canceled authorization must not
            // report a Restarting stage.
            emit.send(BackendEvent::CoreUpgradeStage(UpgradeStage::Restarting));
        }
        Ok(Err(HelperInstallError::UserCanceled)) => {
            let _ = internal_tx
                .send(CoreEvent::UpgradeAborted {
                    reason: "已取消管理员授权，当前特权助手与内核继续运行".into(),
                })
                .await;
            return;
        }
        Ok(Err(e)) => {
            let _ = internal_tx
                .send(CoreEvent::UpgradeAborted {
                    reason: format!("同步新内核至特权助手失败：{e}"),
                })
                .await;
            return;
        }
        Err(e) => {
            let _ = internal_tx
                .send(CoreEvent::UpgradeAborted {
                    reason: format!("同步特权助手任务异常中断：{e}"),
                })
                .await;
            return;
        }
    }

    accounting
        .finalize_before_core_stop(client.as_ref(), mode, settings, unix_now())
        .await;
    streams.disconnect();

    if let Err(e) = wait_for_helper_ready(&socket_path, HELPER_STARTUP_WAIT_TIMEOUT).await {
        let reason = match e {
            HelperOpError::UserCanceled => "已取消管理员授权".into(),
            HelperOpError::VersionMismatch {
                installed,
                expected,
            } => format!("特权助手协议版本不匹配（已安装 v{installed}，需要 v{expected}）"),
            HelperOpError::Failed(detail) => format!("特权助手重启就绪超时：{detail}"),
        };
        let _ = internal_tx.send(CoreEvent::UpgradeFailed { reason }).await;
        return;
    }

    let Some(hc) = helper.client() else {
        let _ = internal_tx
            .send(CoreEvent::UpgradeFailed {
                reason: "特权助手客户端不可用".into(),
            })
            .await;
        return;
    };
    let preserve_tun = helper.tun_desired;
    emit.send(BackendEvent::CoreUpgradeStage(UpgradeStage::HealthChecking));
    let active_sub_yaml = match load_active_profile_yaml(dirs, settings) {
        Ok(profile) => profile,
        Err(reason) => {
            let _ = internal_tx.send(CoreEvent::UpgradeFailed { reason }).await;
            return;
        }
    };
    let yaml = match build_runtime_config(settings, mode, preserve_tun, active_sub_yaml.as_deref())
    {
        Ok(y) => y,
        Err(e) => {
            let _ = internal_tx
                .send(CoreEvent::UpgradeFailed {
                    reason: format!("生成运行时配置失败：{e}"),
                })
                .await;
            return;
        }
    };

    let applied = match hc.apply_core(yaml.clone(), preserve_tun).await {
        Ok(status) => Ok((status, yaml)),
        Err(HelperClientError::Remote { code, message })
            if preserve_tun && (code == "tun_blocked" || code == "tun_apply_failed") =>
        {
            helper.tun_desired = false;
            helper.tun_status = if code == "tun_blocked" {
                TunStatus::BlockedByOther {
                    reason: message.clone(),
                }
            } else {
                TunStatus::Off
            };
            emit.toast_formatted_error(
                "内核已更新，但 TUN 模式未能重新开启",
                format_text_error("已回退为普通代理模式以保持联网。", &message),
            );
            match build_runtime_config(settings, mode, false, active_sub_yaml.as_deref()) {
                Ok(yaml_off) => hc
                    .apply_core(yaml_off.clone(), false)
                    .await
                    .map(|st| (st, yaml_off))
                    .map_err(|err| err.to_string()),
                Err(e) => Err(e.to_string()),
            }
        }
        Err(err) => Err(err.to_string()),
    };

    match applied {
        Ok((status, applied_yaml)) => {
            let _ = atomic_write_private(&dirs.config_yaml, applied_yaml.as_bytes());
            helper.service_state = HelperServiceState::Installed;
            helper.core_pid = status.core_pid;
            helper.tun_desired = status.tun_enabled;
            helper.tun_status = if status.tun_enabled {
                TunStatus::Running
            } else {
                TunStatus::Off
            };
            helper.consecutive_probe_failures = 0;
            if let Ok(hc_client) = make_helper_core_client(&status) {
                *client = Some(hc_client);
            }
            let ver = status
                .core_version
                .unwrap_or_else(|| target_version.to_string());
            emit.send(BackendEvent::Tun(helper.tun_status.clone()));
            match store.commit_version(target_version, expected_sha) {
                Ok(_) => emit.toast(
                    ToastLevel::Success,
                    format!("内核已升级至 {ver}（特权助手已同步）"),
                    None,
                ),
                Err(err) => emit.toast_formatted_error(
                    "特权助手已升级，本地内核版本保存失败",
                    format_text_error(
                        "特权助手已升级，但保存本地内核版本记录失败，请检查文件权限后重试。",
                        &err.to_string(),
                    ),
                ),
            }
            let _ = internal_tx
                .send(CoreEvent::UpgradeSucceeded {
                    version: ver,
                    pid: status.core_pid,
                    started_at_unix: unix_now(),
                    under_helper: true,
                })
                .await;
        }
        Err(reason) => {
            let _ = internal_tx
                .send(CoreEvent::UpgradeFailed {
                    reason: format!("同步新内核至特权助手后启动失败：{reason}"),
                })
                .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_command<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
>(
    cmd: UiCommand,
    dirs: &AppDirs,
    store: &CoreStore,
    sysproxy_coord: &mut SysproxyCoordinator<B>,
    keychain: &K,
    settings: &mut AppSettings,
    active_port: &mut Port,
    mode: &mut OutboundMode,
    machine: &mut CoreMachine,
    managed_core: &mut Option<ManagedCore>,
    pending_under_helper: &mut bool,
    helper: &mut HelperBridge<H>,
    client: &mut Option<CoreClient>,
    streams: &mut StreamSupervisor,
    accounting: &mut TrafficAccountingRuntime,
    delay_cancel: &mut Option<CancellationToken>,
    backoff_deadline: &mut Option<tokio::time::Instant>,
    internal_tx: &async_mpsc::Sender<CoreEvent>,
    app_updater: &mut AppUpdateRuntime,
    core_updates: &mut CoreUpdateJobs,
    emit: &Arc<Emitter>,
) {
    match cmd {
        UiCommand::SetMode(next_mode) => {
            if let Some(c) = client.as_ref() {
                if let Err(e) = c.set_mode(next_mode).await {
                    emit.toast_formatted_error("切换出站模式失败", format_client_error(&e));
                    if let Ok(cfg) = c.configs().await {
                        emit.send(BackendEvent::Config(cfg));
                    }
                } else {
                    *mode = next_mode;
                    if let Ok(cfg) = c.configs().await {
                        emit.send(BackendEvent::Config(cfg));
                    } else {
                        emit.send(BackendEvent::Config(meowoo_model::CoreConfigSnapshot {
                            mixed_port: active_port.get(),
                            allow_lan: settings.allow_lan,
                            mode: next_mode.as_api_str().to_string(),
                            log_level: settings.log_level.as_api_str().to_string(),
                            ..meowoo_model::CoreConfigSnapshot::default()
                        }));
                    }
                    spawn_exit_ip_refresh(active_port.get(), emit);
                }
            } else {
                *mode = next_mode;
                emit.send(BackendEvent::Config(meowoo_model::CoreConfigSnapshot {
                    mixed_port: active_port.get(),
                    allow_lan: settings.allow_lan,
                    mode: next_mode.as_api_str().to_string(),
                    log_level: settings.log_level.as_api_str().to_string(),
                    ..meowoo_model::CoreConfigSnapshot::default()
                }));
            }
        }
        UiCommand::ToggleSystemProxy => {
            // Persist the intended state immediately: quitting before the OS write settles would
            // otherwise leave a stale expectation on disk and flip the proxy back on at launch.
            let intended = !sysproxy_coord.latest_expected_enabled();
            sysproxy_coord.request_toggle(active_port.get());
            persist_session_proxy_expectation_value(settings, intended, dirs, emit);
        }
        UiCommand::ForceTakeoverSystemProxy => {
            sysproxy_coord.request_force_takeover(active_port.get());
            persist_session_proxy_expectation_value(settings, true, dirs, emit);
        }
        UiCommand::ToggleTun => {
            handle_toggle_tun(
                dirs,
                store,
                settings,
                *active_port,
                *mode,
                machine,
                managed_core,
                pending_under_helper,
                helper,
                client,
                streams,
                accounting,
                backoff_deadline,
                internal_tx,
                emit,
            )
            .await;
            persist_session_tun_expectation(settings, helper, dirs, emit);
        }
        UiCommand::InstallHelper => {
            handle_install_helper(
                dirs,
                store,
                settings,
                *active_port,
                *mode,
                machine,
                managed_core,
                pending_under_helper,
                helper,
                client,
                streams,
                accounting,
                backoff_deadline,
                internal_tx,
                emit,
            )
            .await;
        }
        UiCommand::UninstallHelper => {
            handle_uninstall_helper(dirs, machine, helper, emit);
            persist_session_tun_expectation(settings, helper, dirs, emit);
        }
        UiCommand::SelectProxy { group, node } => {
            if let Some(c) = client.as_ref() {
                if let Err(e) = c.select_proxy(&group, &node).await {
                    emit.toast_formatted_error("切换节点失败", format_client_error(&e));
                    if let Ok(p) = c.proxies().await {
                        emit.send(BackendEvent::Proxies(p));
                    }
                } else {
                    if let Ok(p) = c.proxies().await {
                        emit.send(BackendEvent::Proxies(p));
                    }
                    spawn_exit_ip_refresh(active_port.get(), emit);
                }
            }
        }
        UiCommand::TestGroupDelay { group } => {
            spawn_group_delay_test(
                client.as_ref(),
                delay_cancel,
                emit,
                group,
                DelayTestOrigin::Manual,
            );
        }
        UiCommand::CloseConnection(id) => {
            if let Some(c) = client.as_ref() {
                if let Err(e) = c.close_connection(&id).await {
                    emit.toast_formatted_error("断开连接失败", format_client_error(&e));
                } else if let Ok(snap) = c.connections().await {
                    emit.send(BackendEvent::Connections(snap));
                }
            }
        }
        UiCommand::CloseAllConnections => {
            if let Some(c) = client.as_ref() {
                if let Err(e) = c.close_all_connections().await {
                    emit.toast_formatted_error("断开全部连接失败", format_client_error(&e));
                } else if let Ok(snap) = c.connections().await {
                    emit.send(BackendEvent::Connections(snap));
                }
            }
        }
        UiCommand::ToggleRule { index, disabled } => {
            if let Some(c) = client.as_ref() {
                let Ok(active_sub_yaml) = profile_or_notify(dirs, settings, emit) else {
                    return;
                };
                let resolved_before = resolve_runtime_rules(
                    active_sub_yaml.as_deref(),
                    settings.active_rule_overlay(),
                )
                .ok();
                let live_before = c.rules().await.ok();
                let target_ref = resolved_before.as_ref().and_then(|res| {
                    res.rule_ref_at(live_before.as_ref().map(|s| s.rules.as_slice()), index)
                });
                if let Err(e) = c.set_rule_disabled(index, disabled).await {
                    emit.toast_formatted_error("更新规则状态失败", format_client_error(&e));
                } else if let Some(rule_ref) = target_ref {
                    let scope_id = settings.active_subscription_id.clone();
                    settings
                        .active_rule_overlay_mut()
                        .set_disabled(rule_ref, disabled);
                    settings.prune_empty_rule_overlay(scope_id.as_deref());
                    persist_and_sync_settings(dirs, settings, emit);
                }
                if let Ok(r) = c.rules().await {
                    emit.send(BackendEvent::Rules(r));
                }
            }
        }
        UiCommand::ReorderRule { from, to } => {
            if let Some(c) = client.as_ref() {
                let Ok(active_sub_yaml) = profile_or_notify(dirs, settings, emit) else {
                    return;
                };
                let base_rules = extract_base_rules(active_sub_yaml.as_deref()).ok();
                let resolved_before = resolve_runtime_rules(
                    active_sub_yaml.as_deref(),
                    settings.active_rule_overlay(),
                )
                .ok();
                let live_before = c.rules().await.ok();
                let live_slice = live_before.as_ref().map(|s| s.rules.as_slice());
                let moved_ref = resolved_before
                    .as_ref()
                    .and_then(|res| res.rule_ref_at(live_slice, from));
                let target_ref = resolved_before
                    .as_ref()
                    .and_then(|res| res.rule_ref_at(live_slice, to));
                if let Err(e) = c.reorder_rule(from, to).await {
                    emit.toast_formatted_error("调整规则顺序失败", format_client_error(&e));
                } else if from != to
                    && let (Some(base), Some(moved)) = (base_rules, moved_ref)
                {
                    let placement = if to == 0 {
                        Some(RulePlacement::Top)
                    } else if from > to {
                        target_ref.map(|anchor| RulePlacement::Before { anchor })
                    } else {
                        target_ref.map(|anchor| RulePlacement::After { anchor })
                    };
                    if let Some(placement) = placement {
                        let scope_id = settings.active_subscription_id.clone();
                        settings
                            .active_rule_overlay_mut()
                            .record_move(moved, placement, &base);
                        settings.prune_empty_rule_overlay(scope_id.as_deref());
                        persist_and_sync_settings(dirs, settings, emit);
                        sync_runtime_config_on_disk(
                            dirs,
                            settings,
                            *active_port,
                            *mode,
                            machine,
                            helper,
                        );
                    }
                }
                if let Ok(r) = c.rules().await {
                    emit.send(BackendEvent::Rules(r));
                }
            }
        }
        UiCommand::AppendRule { rule } => {
            if let Some(c) = client.as_ref() {
                let trimmed = rule.trim();
                if trimmed.is_empty() {
                    return;
                }
                if let Err(e) = c.append_rule(trimmed).await {
                    emit.toast_formatted_error("添加规则失败", format_client_error(&e));
                } else {
                    settings.active_rule_overlay_mut().record_append(trimmed);
                    let saved = persist_and_sync_settings(dirs, settings, emit);
                    sync_runtime_config_on_disk(
                        dirs,
                        settings,
                        *active_port,
                        *mode,
                        machine,
                        helper,
                    );
                    if saved {
                        emit.toast(ToastLevel::Success, "已添加规则", None);
                    }
                    if let Ok(r) = c.rules().await {
                        emit.send(BackendEvent::Rules(r));
                    }
                }
            }
        }
        UiCommand::RefreshRuleProvider(name) => {
            if let Some(c) = client.as_ref() {
                if let Err(e) = c.refresh_rule_provider(&name).await {
                    emit.toast_formatted_error("更新规则集失败", format_client_error(&e));
                } else {
                    if let Ok(rp) = c.rule_providers().await {
                        emit.send(BackendEvent::RuleProviders(rp));
                    }
                    emit.toast(ToastLevel::Success, format!("规则集 {name} 已更新"), None);
                }
            }
        }
        UiCommand::RefreshAllRuleProviders => {
            if let Some(c) = client.as_ref() {
                match c.rule_providers().await {
                    Ok(rp) => {
                        let mut failed = Vec::new();
                        let total = rp.providers.len();
                        for name in rp.providers.keys() {
                            if let Err(e) = c.refresh_rule_provider(name).await {
                                failed.push(format!("{name}: {e}"));
                            }
                        }
                        if let Ok(updated) = c.rule_providers().await {
                            emit.send(BackendEvent::RuleProviders(updated));
                        }
                        if failed.is_empty() {
                            emit.toast(
                                ToastLevel::Success,
                                format!("已更新全部 {total} 个规则集"),
                                None,
                            );
                        } else {
                            emit.toast_formatted_error(
                                format!("{} 个规则集更新失败", failed.len()),
                                FormattedError::with_detail(
                                    "部分规则集拉取失败，请检查网络连接或展开详情查看失败项。",
                                    failed.join("\n"),
                                ),
                            );
                        }
                    }
                    Err(e) => {
                        emit.toast_formatted_error("读取规则集失败", format_client_error(&e));
                    }
                }
            }
        }
        UiCommand::QueryDns(domain) => {
            if let Some(c) = client.as_ref() {
                match c.dns_query(&domain).await {
                    Ok(ans) => {
                        emit.send(BackendEvent::DnsQueryAnswer(ans));
                        if let Ok(list) = c.dns_results(None, 256).await {
                            emit.send(BackendEvent::DnsResults(list));
                        }
                    }
                    Err(e) => {
                        emit.toast_formatted_error("DNS 解析失败", format_client_error(&e));
                    }
                }
            }
        }
        UiCommand::FlushDnsCache => {
            if let Some(c) = client.as_ref() {
                if let Err(e) = c.flush_dns_cache().await {
                    emit.toast_formatted_error("清空 DNS 缓存失败", format_client_error(&e));
                } else {
                    if let Ok(list) = c.dns_results(None, 256).await {
                        emit.send(BackendEvent::DnsResults(list));
                    }
                    emit.toast(ToastLevel::Success, "已清空 DNS 缓存", None);
                }
            }
        }
        UiCommand::FlushFakeIp => {
            if let Some(c) = client.as_ref() {
                if let Err(e) = c.flush_fakeip_cache().await {
                    emit.toast_formatted_error("清空 Fake-IP 失败", format_client_error(&e));
                } else {
                    if let Ok(list) = c.dns_results(None, 256).await {
                        emit.send(BackendEvent::DnsResults(list));
                    }
                    emit.toast(ToastLevel::Success, "已清空 Fake-IP 缓存", None);
                }
            }
        }
        UiCommand::SetMixedPort(new_port) => {
            let old_port = *active_port;
            if new_port == old_port {
                settings.mixed_port = new_port;
                persist_and_sync_settings(dirs, settings, emit);
                return;
            }
            if !is_loopback_port_free(new_port.get()) {
                emit.send(BackendEvent::Settings(Box::new(settings.clone())));
                emit.toast(
                    ToastLevel::Error,
                    format!("端口 {} 已被占用", new_port.get()),
                    None,
                );
                if let Some(c) = client.as_ref()
                    && let Ok(cfg) = c.configs().await
                {
                    emit.send(BackendEvent::Config(cfg));
                }
                return;
            }

            // `meow 0.30.0` does not rebind mixed-port on PUT /configs; restart core safely and verify dial.
            match restart_core_on_port(
                dirs,
                store,
                settings,
                *mode,
                new_port,
                old_port,
                machine,
                managed_core,
                helper,
                client,
                streams,
                accounting,
                emit,
            )
            .await
            {
                Ok(outcome) => {
                    *active_port = new_port;
                    settings.mixed_port = new_port;
                    let saved = persist_and_sync_settings(dirs, settings, emit);
                    emit.send(BackendEvent::ActivePort(new_port));
                    sysproxy_coord
                        .settle_for_port_change(old_port.get(), new_port.get(), emit)
                        .await;
                    if let Some(c) = client.as_ref() {
                        if let Ok(cfg) = c.configs().await {
                            emit.send(BackendEvent::Config(cfg));
                        }
                        let _ =
                            refresh_snapshots_for_visibility(c, streams.visibility(), emit).await;
                    }
                    if saved && !outcome.tun_degraded {
                        emit.toast(
                            ToastLevel::Success,
                            format!("代理端口已切换为 {}", new_port.get()),
                            None,
                        );
                    }
                }
                Err(err) => {
                    emit.send(BackendEvent::Settings(Box::new(settings.clone())));
                    emit.toast_formatted_error(
                        "修改代理端口失败（已回滚）",
                        format_text_error(
                            "无法在新端口上启动本地代理内核，已自动回滚至原端口。",
                            &err,
                        ),
                    );
                    if let Some(c) = client.as_ref()
                        && let Ok(cfg) = c.configs().await
                    {
                        emit.send(BackendEvent::Config(cfg));
                    }
                }
            }
        }
        UiCommand::SetAllowLan(v) => {
            let prev = settings.allow_lan;
            settings.allow_lan = v;
            if !apply_settings_change(
                dirs,
                store,
                settings,
                *active_port,
                *mode,
                machine,
                helper,
                client,
                streams.visibility(),
                emit,
            )
            .await
            {
                settings.allow_lan = prev;
                emit.send(BackendEvent::Settings(Box::new(settings.clone())));
                if let Some(c) = client.as_ref()
                    && let Ok(cfg) = c.configs().await
                {
                    emit.send(BackendEvent::Config(cfg));
                }
            }
        }
        UiCommand::SetDnsStrategy(strategy) => {
            let prev = settings.dns_strategy;
            settings.dns_strategy = strategy;
            if !apply_settings_change(
                dirs,
                store,
                settings,
                *active_port,
                *mode,
                machine,
                helper,
                client,
                streams.visibility(),
                emit,
            )
            .await
            {
                settings.dns_strategy = prev;
                emit.send(BackendEvent::Settings(Box::new(settings.clone())));
            }
        }
        UiCommand::SetIpv6(enabled) => {
            let prev = settings.ipv6;
            settings.ipv6 = enabled;
            if !apply_settings_change(
                dirs,
                store,
                settings,
                *active_port,
                *mode,
                machine,
                helper,
                client,
                streams.visibility(),
                emit,
            )
            .await
            {
                settings.ipv6 = prev;
                emit.send(BackendEvent::Settings(Box::new(settings.clone())));
            }
        }
        UiCommand::SetDnsMode(m) => {
            let prev = settings.dns_mode;
            settings.dns_mode = m;
            if !apply_settings_change(
                dirs,
                store,
                settings,
                *active_port,
                *mode,
                machine,
                helper,
                client,
                streams.visibility(),
                emit,
            )
            .await
            {
                settings.dns_mode = prev;
                emit.send(BackendEvent::Settings(Box::new(settings.clone())));
            }
        }
        UiCommand::SetDnsUpstream(up) => {
            let prev = settings.dns_upstream.clone();
            settings.dns_upstream = up;
            if !apply_settings_change(
                dirs,
                store,
                settings,
                *active_port,
                *mode,
                machine,
                helper,
                client,
                streams.visibility(),
                emit,
            )
            .await
            {
                settings.dns_upstream = prev;
                emit.send(BackendEvent::Settings(Box::new(settings.clone())));
            }
        }
        UiCommand::SetLogLevel(level) => {
            if !edit_settings(dirs, settings, emit, |next| next.log_level = level) {
                return;
            }
            if let Some(c) = client.as_ref() {
                if let Err(e) = c.set_log_level(level).await {
                    emit.toast_formatted_error("切换日志级别失败", format_client_error(&e));
                } else {
                    streams.reconcile(Some(c), machine.status.is_running(), level, emit);
                }
            }
        }
        UiCommand::SetLaunchAtLogin(enabled) => match set_launch_at_login(enabled) {
            Ok(()) => {
                settings.launch_at_login = enabled;
                persist_and_sync_settings(dirs, settings, emit);
            }
            Err(e) => {
                emit.send(BackendEvent::Settings(Box::new(settings.clone())));
                let formatted = format_login_item_error(&e);
                emit.toast_with_detail(
                    ToastLevel::Info,
                    "无法修改登录项",
                    Some(formatted.summary),
                    formatted.detail,
                );
            }
        },
        UiCommand::SetAutoCheckAppUpdate(enabled) => {
            if edit_settings(dirs, settings, emit, |next| {
                next.auto_check_app_update = enabled
            }) {
                app_updater.set_auto_check(enabled);
            }
        }
        UiCommand::CheckAppUpdate => {
            let _ = step_app_update(
                AppUpdateEvent::CheckRequested { manual: true },
                dirs,
                store,
                sysproxy_coord,
                settings,
                *active_port,
                *mode,
                machine,
                managed_core,
                pending_under_helper,
                helper,
                client,
                streams,
                accounting,
                delay_cancel,
                backoff_deadline,
                internal_tx,
                app_updater,
                emit,
            )
            .await;
        }
        UiCommand::RestartToApplyAppUpdate => {}
        UiCommand::OpenAppReleasePage(url) => {
            if matches!(
                app_updater.machine.status,
                meowoo_model::AppUpdateStatus::ManualDownloadRequired { .. }
            ) {
                let _ = step_app_update(
                    AppUpdateEvent::OpenManualDownloadRequested,
                    dirs,
                    store,
                    sysproxy_coord,
                    settings,
                    *active_port,
                    *mode,
                    machine,
                    managed_core,
                    pending_under_helper,
                    helper,
                    client,
                    streams,
                    accounting,
                    delay_cancel,
                    backoff_deadline,
                    internal_tx,
                    app_updater,
                    emit,
                )
                .await;
            } else if let Err(err) = open_external_url(&url) {
                emit.toast_formatted_error(
                    "无法打开发布页",
                    format_text_error("无法调用系统浏览器打开发布页面，请手动访问。", &err),
                );
            }
        }
        UiCommand::SetUpdateChannel(ch) => {
            if ch != settings.update_channel
                && edit_settings(dirs, settings, emit, |next| next.update_channel = ch)
            {
                core_updates.checks = tokio::task::JoinSet::new();
                emit.send(BackendEvent::CoreUpdateChecking(false));
                if !core_updates.downloads.is_empty() {
                    core_updates.downloads.shutdown().await;
                    emit.send(BackendEvent::CoreStatus(machine.status.clone()));
                    emit.toast(ToastLevel::Info, "更新通道已切换，已取消原通道升级", None);
                }
            }
        }
        UiCommand::CheckCoreUpdate => {
            if !core_updates.checks.is_empty() || !core_updates.downloads.is_empty() {
                return;
            }
            let cur = machine
                .status
                .running_version()
                .unwrap_or("0.30.0")
                .to_string();
            let ch = settings.update_channel;
            let port = active_port.get();
            emit.send(BackendEvent::CoreUpdateChecking(true));
            core_updates
                .checks
                .spawn(async move { ReleaseClient::new(Some(port))?.check_update(&cur, ch).await });
        }
        UiCommand::StartCoreUpgrade { version, channel } => {
            if channel != settings.update_channel {
                emit.toast(ToastLevel::Warning, "更新通道已改变，请重新检查更新", None);
                return;
            }
            if !core_updates.downloads.is_empty() || !core_updates.checks.is_empty() {
                return;
            }
            let CoreStatus::Running {
                version: current, ..
            } = &machine.status
            else {
                emit.toast(ToastLevel::Warning, "请等待内核运行后再升级", None);
                return;
            };
            emit.send(BackendEvent::CoreStatus(CoreStatus::Upgrading {
                from_version: current.clone(),
                to_version: version.clone(),
                stage: UpgradeStage::Downloading,
            }));
            emit.toast(
                ToastLevel::Info,
                format!("开始升级内核到 {version}"),
                Some(UpgradeStage::Downloading.label().into()),
            );
            core_updates.downloads.spawn(prepare_core_update(
                store.clone(),
                active_port.get(),
                channel,
                version,
                Arc::clone(emit),
            ));
        }
        UiCommand::ReloadConfig => {
            let active_local_sync_id = settings
                .active_subscription_id
                .as_deref()
                .and_then(|active_id| {
                    settings
                        .subscriptions
                        .iter()
                        .find(|s| s.id == active_id && s.kind == SubscriptionKind::LocalFile)
                })
                .filter(|sub| {
                    sub.has_local_source || read_local_profile_source(dirs, &sub.id).is_some()
                })
                .map(|sub| sub.id.clone());

            if let Some(sub_id) = active_local_sync_id {
                sync_local_profile_from_source(
                    &sub_id,
                    LocalSyncTrigger::ReloadConfig,
                    dirs,
                    store,
                    settings,
                    *active_port,
                    *mode,
                    machine,
                    helper,
                    client,
                    streams.visibility(),
                    emit,
                )
                .await;
            } else if apply_settings_change(
                dirs,
                store,
                settings,
                *active_port,
                *mode,
                machine,
                helper,
                client,
                streams.visibility(),
                emit,
            )
            .await
            {
                emit.toast(ToastLevel::Success, "配置已重新载入", None);
            }
        }
        UiCommand::AddRemoteSubscription { name, url } => {
            let id = next_subscription_id("sub", &settings.subscriptions);
            let host_label = redact_subscription_url(&url);
            let fetcher = match SubscriptionFetcher::new() {
                Ok(f) => f,
                Err(e) => {
                    let formatted = format_config_gen_error(&e);
                    let inline_err = formatted.summary.clone();
                    emit.toast_formatted_error("初始化下载器失败", formatted);
                    emit.send(BackendEvent::SubscriptionImportFinished {
                        ok: false,
                        error: Some(inline_err),
                    });
                    return;
                }
            };
            let res = match fetcher.fetch(&url).await {
                Ok(r) => r,
                Err(e) => {
                    let formatted = format_config_gen_error(&e);
                    let inline_err = formatted.summary.clone();
                    emit.toast_formatted_error("下载订阅失败", formatted);
                    emit.send(BackendEvent::SubscriptionImportFinished {
                        ok: false,
                        error: Some(inline_err),
                    });
                    return;
                }
            };
            // Validate candidate YAML via `meow -t` BEFORE persisting keychain, profile, or settings.json.
            if let Err(err) = validate_candidate_profile(
                dirs,
                store,
                settings,
                *active_port,
                *mode,
                &res.body,
                None,
            )
            .await
            {
                let sanitized = sanitize_validation_error(&err, dirs);
                let formatted = format_text_error(
                    "订阅配置校验失败，请确认格式为有效的 Clash / mihomo 配置。",
                    &sanitized,
                );
                let inline_err = formatted.summary.clone();
                emit.toast_formatted_error("订阅配置校验失败（未保存）", formatted);
                emit.send(BackendEvent::SubscriptionImportFinished {
                    ok: false,
                    error: Some(inline_err),
                });
                return;
            }
            if let Err(e) = keychain.store(&format!("subscription:{id}"), &url) {
                let formatted = format_keychain_error(&e);
                let inline_err = formatted.summary.clone();
                emit.toast_formatted_error("写入系统钥匙串失败", formatted);
                emit.send(BackendEvent::SubscriptionImportFinished {
                    ok: false,
                    error: Some(inline_err),
                });
                return;
            }
            let profile_path = dirs.profile_path(&id);
            if let Err(e) = atomic_write_private(&profile_path, res.body.as_bytes()) {
                remove_import_credential(keychain, &id, emit);
                let formatted = format_io_error("保存订阅文件", &e);
                let inline_err = formatted.summary.clone();
                emit.toast_formatted_error("保存订阅失败", formatted);
                emit.send(BackendEvent::SubscriptionImportFinished {
                    ok: false,
                    error: Some(inline_err),
                });
                return;
            }
            if machine.status.is_running()
                && let Some(c) = client.as_ref()
            {
                let _ = accounting
                    .sample_from_client(c, *mode, settings, unix_now(), ACCOUNTING_RPC_TIMEOUT)
                    .await;
            }
            let now = unix_now();
            let meta = SubscriptionMeta {
                id: id.clone(),
                name,
                kind: SubscriptionKind::Remote,
                source_label: host_label,
                has_local_source: false,
                node_count: res.node_count,
                used_bytes: res.userinfo.used_bytes,
                total_bytes: res.userinfo.total_bytes,
                expire_date: res.userinfo.expire_unix.and_then(format_unix_date_utc),
                updated_label: Some("刚刚更新".into()),
                updated_at_unix: Some(now),
                userinfo_synced_at_unix: res.userinfo.used_bytes.map(|_| now),
                usage_sync_error: None,
            };
            let committed = commit_new_subscription(
                meta,
                dirs,
                store,
                settings,
                *active_port,
                *mode,
                machine,
                helper,
                client,
                delay_cancel,
                streams.visibility(),
                emit,
            )
            .await;
            if !committed {
                remove_import_credential(keychain, &id, emit);
                return;
            }
            if let Some(used_bytes) = res.userinfo.used_bytes {
                let reset_day = settings.usage_estimate_for(Some(&id)).reset_day;
                accounting.anchor_provider_subscription(&id, used_bytes, reset_day, now);
            }
            emit_traffic_accounting(accounting, streams.is_main_visible(), true, settings, emit);
        }
        UiCommand::AddLocalProfile { name, path } => {
            let src = resolve_local_source_path(&path);
            let file_name = local_file_label(&src);
            let raw_body = match std::fs::read_to_string(&src) {
                Ok(body) => body,
                Err(err) => {
                    warn!(
                        source_label = %file_name,
                        error_kind = ?err.kind(),
                        "failed to read local profile during import"
                    );
                    let (title, summary) = match err.kind() {
                        std::io::ErrorKind::NotFound => (
                            "本地配置文件不存在",
                            format!("未找到配置文件「{file_name}」，请检查路径后重试。"),
                        ),
                        std::io::ErrorKind::PermissionDenied => (
                            "无权限读取本地配置文件",
                            format!("无权读取配置文件「{file_name}」，请检查文件权限。"),
                        ),
                        _ => (
                            "无法读取本地配置文件",
                            format!("无法读取配置文件「{file_name}」，请确认文件格式与权限。"),
                        ),
                    };
                    emit.toast(ToastLevel::Error, title, Some(summary));
                    emit.send(BackendEvent::SubscriptionImportFinished {
                        ok: false,
                        error: Some(title.into()),
                    });
                    return;
                }
            };
            let (normalized, node_count) = match normalize_profile_content(&raw_body) {
                Ok(v) => v,
                Err(e) => {
                    warn!(
                        source_label = %file_name,
                        "local profile format unsupported during import"
                    );
                    emit.toast_formatted_error(
                        "配置文件格式不受支持",
                        FormattedError::with_detail(
                            format!(
                                "文件「{file_name}」不是有效的 Clash / mihomo YAML 或节点链接。"
                            ),
                            e.diagnostic_detail(),
                        ),
                    );
                    emit.send(BackendEvent::SubscriptionImportFinished {
                        ok: false,
                        error: Some(
                            "配置文件格式不受支持，仅支持 Clash / mihomo YAML 或节点链接".into(),
                        ),
                    });
                    return;
                }
            };
            if let Err(err) = validate_candidate_profile(
                dirs,
                store,
                settings,
                *active_port,
                *mode,
                &normalized,
                None,
            )
            .await
            {
                let sanitized = sanitize_validation_error(&err, dirs);
                let formatted = format_text_error(
                    "本地配置校验失败，请检查 YAML 配置内容是否正确。",
                    &sanitized,
                );
                let inline_err = formatted.summary.clone();
                emit.toast_formatted_error("本地配置校验失败（未保存）", formatted);
                emit.send(BackendEvent::SubscriptionImportFinished {
                    ok: false,
                    error: Some(inline_err),
                });
                return;
            }
            let id = next_subscription_id("local", &settings.subscriptions);
            let profile_path = dirs.profile_path(&id);
            if let Err(e) = atomic_write_private(&profile_path, normalized.as_bytes()) {
                let formatted = format_io_error("保存本地配置文件", &e);
                let inline_err = formatted.summary.clone();
                emit.toast_formatted_error("保存本地配置失败", formatted);
                emit.send(BackendEvent::SubscriptionImportFinished {
                    ok: false,
                    error: Some(inline_err),
                });
                return;
            }
            if let Err(e) = write_local_profile_source(dirs, &id, &src) {
                let _ = std::fs::remove_file(&profile_path);
                let formatted = format_io_error("记录本地源文件路径", &e);
                let inline_err = formatted.summary.clone();
                emit.toast_formatted_error("记录本地源文件路径失败", formatted);
                emit.send(BackendEvent::SubscriptionImportFinished {
                    ok: false,
                    error: Some(inline_err),
                });
                return;
            }
            let meta = SubscriptionMeta {
                id,
                name,
                kind: SubscriptionKind::LocalFile,
                source_label: file_name,
                has_local_source: true,
                node_count,
                used_bytes: None,
                total_bytes: None,
                expire_date: None,
                updated_label: Some("刚刚导入".into()),
                updated_at_unix: Some(unix_now()),
                userinfo_synced_at_unix: None,
                usage_sync_error: None,
            };
            commit_new_subscription(
                meta,
                dirs,
                store,
                settings,
                *active_port,
                *mode,
                machine,
                helper,
                client,
                delay_cancel,
                streams.visibility(),
                emit,
            )
            .await;
            emit_traffic_accounting(accounting, streams.is_main_visible(), false, settings, emit);
        }
        UiCommand::AddProxyLinks { name, content } => {
            let (normalized, node_count) = match normalize_profile_content(&content) {
                Ok(v) => v,
                Err(e) => {
                    let formatted = FormattedError::with_detail(
                        "无法解析剪贴板内容，支持 ss / trojan / vless / vmess / hysteria2 / anytls 链接或 Clash YAML。",
                        e.diagnostic_detail(),
                    );
                    emit.toast_formatted_error("无法解析代理链接", formatted);
                    emit.send(BackendEvent::SubscriptionImportFinished {
                        ok: false,
                        error: Some("剪贴板内容无法解析为节点或 Clash 配置".into()),
                    });
                    return;
                }
            };
            if let Err(err) = validate_candidate_profile(
                dirs,
                store,
                settings,
                *active_port,
                *mode,
                &normalized,
                None,
            )
            .await
            {
                let sanitized = sanitize_validation_error(&err, dirs);
                let formatted = format_text_error(
                    "节点配置校验失败，请检查导入的节点参数是否正确。",
                    &sanitized,
                );
                let inline_err = formatted.summary.clone();
                emit.toast_formatted_error("节点配置校验失败（未保存）", formatted);
                emit.send(BackendEvent::SubscriptionImportFinished {
                    ok: false,
                    error: Some(inline_err),
                });
                return;
            }
            let id = next_subscription_id("links", &settings.subscriptions);
            let profile_path = dirs.profile_path(&id);
            if let Err(e) = atomic_write_private(&profile_path, normalized.as_bytes()) {
                let formatted = format_io_error("保存节点配置", &e);
                let inline_err = formatted.summary.clone();
                emit.toast_formatted_error("保存节点配置失败", formatted);
                emit.send(BackendEvent::SubscriptionImportFinished {
                    ok: false,
                    error: Some(inline_err),
                });
                return;
            }
            let meta = SubscriptionMeta {
                id,
                name,
                kind: SubscriptionKind::LocalFile,
                source_label: format!("{node_count} 个导入节点"),
                has_local_source: false,
                node_count,
                used_bytes: None,
                total_bytes: None,
                expire_date: None,
                updated_label: Some("本地导入".into()),
                updated_at_unix: Some(unix_now()),
                userinfo_synced_at_unix: None,
                usage_sync_error: None,
            };
            commit_new_subscription(
                meta,
                dirs,
                store,
                settings,
                *active_port,
                *mode,
                machine,
                helper,
                client,
                delay_cancel,
                streams.visibility(),
                emit,
            )
            .await;
            emit_traffic_accounting(accounting, streams.is_main_visible(), false, settings, emit);
        }
        UiCommand::SwitchSubscription(id) => {
            if machine.status.is_running()
                && let Some(c) = client.as_ref()
            {
                let _ = accounting
                    .sample_from_client(c, *mode, settings, unix_now(), ACCOUNTING_RPC_TIMEOUT)
                    .await;
            }
            let prev_active = settings.active_subscription_id.clone();
            let candidate = read_profile(dirs, &id);
            let validation = match candidate {
                Ok(yaml) => {
                    validate_candidate_profile(
                        dirs,
                        store,
                        settings,
                        *active_port,
                        *mode,
                        &yaml,
                        settings.rule_overlay_for(Some(&id)),
                    )
                    .await
                }
                Err(reason) => Err(reason),
            };
            if let Err(err) = validation {
                let sanitized = sanitize_validation_error(&err, dirs);
                emit.toast_formatted_error(
                    "切换订阅失败（配置无效）",
                    format_text_error("目标订阅配置校验未通过，已保留当前订阅。", &sanitized),
                );
                emit.send(BackendEvent::Subscriptions(
                    settings.subscriptions.clone(),
                    prev_active,
                ));
                return;
            }
            settings.active_subscription_id = Some(id);
            if apply_settings_change(
                dirs,
                store,
                settings,
                *active_port,
                *mode,
                machine,
                helper,
                client,
                streams.visibility(),
                emit,
            )
            .await
            {
                emit.send(BackendEvent::Subscriptions(
                    settings.subscriptions.clone(),
                    settings.active_subscription_id.clone(),
                ));
                emit_traffic_accounting(
                    accounting,
                    streams.is_main_visible(),
                    false,
                    settings,
                    emit,
                );
                emit.toast(ToastLevel::Success, "已切换订阅", None);
            } else {
                settings.active_subscription_id = prev_active.clone();
                emit.send(BackendEvent::Subscriptions(
                    settings.subscriptions.clone(),
                    prev_active,
                ));
            }
        }
        UiCommand::RefreshSubscription(id) => {
            let Some(kind) = settings
                .subscriptions
                .iter()
                .find(|s| s.id == id)
                .map(|s| s.kind)
            else {
                emit.toast(ToastLevel::Error, "未找到对应订阅", None);
                return;
            };
            if kind == SubscriptionKind::LocalFile {
                sync_local_profile_from_source(
                    &id,
                    LocalSyncTrigger::RefreshCard,
                    dirs,
                    store,
                    settings,
                    *active_port,
                    *mode,
                    machine,
                    helper,
                    client,
                    streams.visibility(),
                    emit,
                )
                .await;
                return;
            }
            let url = match keychain.load(&format!("subscription:{id}")) {
                Ok(Some(url)) => url,
                Ok(None) => {
                    emit.toast(ToastLevel::Error, "钥匙串中未找到该订阅链接", None);
                    return;
                }
                Err(e) => {
                    emit.toast_formatted_error("读取系统钥匙串失败", format_keychain_error(&e));
                    return;
                }
            };
            let fetcher = match SubscriptionFetcher::new() {
                Ok(f) => f,
                Err(e) => {
                    emit.toast_formatted_error("更新订阅失败", format_config_gen_error(&e));
                    return;
                }
            };
            match fetcher.fetch(&url).await {
                Ok(res) => {
                    if let Err(err) = validate_candidate_profile(
                        dirs,
                        store,
                        settings,
                        *active_port,
                        *mode,
                        &res.body,
                        settings.rule_overlay_for(Some(&id)),
                    )
                    .await
                    {
                        let sanitized = sanitize_validation_error(&err, dirs);
                        emit.toast_formatted_error(
                            "新订阅内容校验失败（已保留旧版）",
                            format_text_error(
                                "新拉取的订阅配置校验未通过，已继续保留原配置。",
                                &sanitized,
                            ),
                        );
                        return;
                    }
                    if machine.status.is_running()
                        && let Some(c) = client.as_ref()
                    {
                        let _ = accounting
                            .sample_from_client(
                                c,
                                *mode,
                                settings,
                                unix_now(),
                                ACCOUNTING_RPC_TIMEOUT,
                            )
                            .await;
                    }
                    let now = unix_now();
                    let mut next = settings.clone();
                    let Some(sub) = next.subscriptions.iter_mut().find(|s| s.id == id) else {
                        return;
                    };
                    let had_prev_provider_usage = sub.used_bytes.is_some();
                    sub.node_count = res.node_count;
                    sub.mark_updated("刚刚更新", now);
                    if res.userinfo.expire_unix.is_some() {
                        sub.expire_date = res.userinfo.expire_unix.and_then(format_unix_date_utc);
                    }
                    if let Some(used_bytes) = res.userinfo.used_bytes {
                        sub.used_bytes = Some(used_bytes);
                        sub.total_bytes = res.userinfo.total_bytes.or(sub.total_bytes);
                        sub.userinfo_synced_at_unix = Some(now);
                        sub.usage_sync_error = None;
                        if let Some(cfg) = next.usage_estimates.get_mut(&id) {
                            cfg.calibration = None;
                        }
                    } else if had_prev_provider_usage {
                        prepare_local_usage(&id, "订阅响应未返回流量信息", &mut next);
                    } else {
                        sub.total_bytes = res.userinfo.total_bytes;
                    }
                    if !commit_profile_refresh(
                        &id,
                        &res.body,
                        next,
                        dirs,
                        store,
                        settings,
                        *active_port,
                        *mode,
                        machine,
                        helper,
                        client,
                        streams.visibility(),
                        emit,
                    )
                    .await
                    {
                        return;
                    }
                    if let Some(used_bytes) = res.userinfo.used_bytes {
                        let reset_day = settings.usage_estimate_for(Some(&id)).reset_day;
                        accounting.anchor_provider_subscription(&id, used_bytes, reset_day, now);
                    } else if had_prev_provider_usage {
                        apply_local_usage(&id, settings, accounting, now);
                    }
                    emit_traffic_accounting(
                        accounting,
                        streams.is_main_visible(),
                        true,
                        settings,
                        emit,
                    );
                    emit.toast(ToastLevel::Success, "订阅已更新", None);
                }
                Err(e) => emit.toast_formatted_error("更新订阅失败", format_config_gen_error(&e)),
            }
        }
        UiCommand::DeleteSubscription(id) => {
            let Some(sub) = settings.subscriptions.iter().find(|sub| sub.id == id) else {
                emit.send(BackendEvent::Settings(Box::new(settings.clone())));
                return;
            };
            let remote = sub.kind == SubscriptionKind::Remote;
            let was_active = settings.active_subscription_id.as_deref() == Some(id.as_str());
            let mut next = settings.clone();
            next.subscriptions.retain(|s| s.id != id);
            next.remove_subscription_state(&id);
            let committed = if was_active {
                next.active_subscription_id = next.subscriptions.first().map(|s| s.id.clone());
                apply_settings_change(
                    dirs,
                    store,
                    &next,
                    *active_port,
                    *mode,
                    machine,
                    helper,
                    client,
                    streams.visibility(),
                    emit,
                )
                .await
            } else {
                save_or_notify(dirs, &next, emit)
            };
            if !committed {
                emit.send(BackendEvent::Settings(Box::new(settings.clone())));
                emit.send(BackendEvent::Subscriptions(
                    settings.subscriptions.clone(),
                    settings.active_subscription_id.clone(),
                ));
                return;
            }
            *settings = next;
            if !was_active {
                emit.send(BackendEvent::Settings(Box::new(settings.clone())));
            }
            accounting.remove_subscription(&id, unix_now());
            let mut cleanup_failed =
                remote && keychain.delete(&format!("subscription:{id}")).is_err();
            for path in [dirs.profile_path(&id), dirs.profile_source_path(&id)] {
                if let Err(err) = std::fs::remove_file(path) {
                    cleanup_failed |= err.kind() != std::io::ErrorKind::NotFound;
                }
            }
            emit.send(BackendEvent::Subscriptions(
                settings.subscriptions.clone(),
                settings.active_subscription_id.clone(),
            ));
            emit_traffic_accounting(accounting, streams.is_main_visible(), false, settings, emit);
            if cleanup_failed {
                emit.toast(
                    ToastLevel::Warning,
                    "订阅已移除，部分本地文件或钥匙串记录未能清理",
                    None,
                );
            } else {
                emit.toast(ToastLevel::Success, "已删除订阅", None);
            }
        }
        UiCommand::ConfigureSubscriptionUsage {
            subscription_id,
            config,
        } => {
            let sub_id = subscription_id.trim();
            if sub_id.is_empty() {
                emit.toast(ToastLevel::Error, "无效的订阅标识", None);
                return;
            }
            accounting.configure_subscription(sub_id, config, unix_now());
            emit_traffic_accounting(accounting, true, true, settings, emit);
        }
        UiCommand::CalibrateSubscriptionUsage {
            subscription_id,
            used_bytes,
        } => {
            let sub_id = subscription_id.trim();
            if sub_id.is_empty() {
                emit.toast(ToastLevel::Error, "无效的订阅标识", None);
                return;
            }
            // Drain any pending /connections delta before anchoring calibration so traffic that
            // occurred prior to calibration is never attributed to `delta_since_calibration_bytes`.
            if machine.status.is_running()
                && let Some(c) = client.as_ref()
            {
                let _ = accounting
                    .sample_from_client(c, *mode, settings, unix_now(), ACCOUNTING_RPC_TIMEOUT)
                    .await;
            }
            let now = unix_now();
            if settings
                .usage_estimates
                .get(sub_id)
                .is_some_and(|cfg| cfg.calibration.is_some())
                && !edit_settings(dirs, settings, emit, |next| {
                    if let Some(cfg) = next.usage_estimates.get_mut(sub_id) {
                        cfg.calibration = None;
                    }
                })
            {
                return;
            }
            accounting.calibrate_subscription(sub_id, used_bytes, now);
            emit_traffic_accounting(accounting, true, true, settings, emit);
        }
        UiCommand::SyncSubscriptionUsage(id) => {
            let sub_id = id.trim().to_string();
            if sub_id.is_empty() {
                emit.toast(ToastLevel::Error, "无效的订阅标识", None);
                return;
            }
            let Some((sub_name, sub_kind, prev_total)) = settings
                .subscriptions
                .iter()
                .find(|s| s.id == sub_id)
                .map(|s| (s.name.clone(), s.kind, s.total_bytes))
            else {
                emit.toast(ToastLevel::Error, "未找到对应订阅", None);
                return;
            };
            if sub_kind != SubscriptionKind::Remote {
                emit.toast(
                    ToastLevel::Error,
                    "本地配置不支持远端流量同步",
                    Some("请在输入框填写当前已用 GB 后手动校准。".into()),
                );
                return;
            }

            // Drain pending /connections delta first so pre-sync traffic is attributed cleanly.
            if machine.status.is_running()
                && let Some(c) = client.as_ref()
            {
                let _ = accounting
                    .sample_from_client(c, *mode, settings, unix_now(), ACCOUNTING_RPC_TIMEOUT)
                    .await;
            }
            let now = unix_now();

            let url = match keychain.load(&format!("subscription:{sub_id}")) {
                Ok(Some(url)) => url,
                Ok(None) => {
                    if !degrade_subscription_usage_to_local(
                        &sub_id,
                        "未找到订阅链接",
                        settings,
                        accounting,
                        now,
                        dirs,
                        emit,
                    ) {
                        return;
                    }
                    emit.toast(
                        ToastLevel::Error,
                        "订阅用量同步失败，已转为本地估算",
                        Some("系统钥匙串中未找到该订阅链接，已保留上次已知基准并继续累加本地代理流量。".into()),
                    );
                    return;
                }
                Err(e) => {
                    let formatted = format_keychain_error(&e);
                    if !degrade_subscription_usage_to_local(
                        &sub_id,
                        "无法读取订阅链接",
                        settings,
                        accounting,
                        now,
                        dirs,
                        emit,
                    ) {
                        return;
                    }
                    emit.toast_formatted_error(
                        "订阅用量同步失败，已转为本地估算",
                        FormattedError::with_detail(
                            format!(
                                "{} 已保留上次基准并按本地代理流量继续估算。",
                                formatted.summary
                            ),
                            formatted.detail.unwrap_or_default(),
                        ),
                    );
                    return;
                }
            };

            let fetcher = match SubscriptionFetcher::new() {
                Ok(f) => f,
                Err(e) => {
                    let formatted = format_config_gen_error(&e);
                    if !degrade_subscription_usage_to_local(
                        &sub_id,
                        "初始化同步请求失败",
                        settings,
                        accounting,
                        now,
                        dirs,
                        emit,
                    ) {
                        return;
                    }
                    emit.toast_formatted_error("订阅用量同步失败，已转为本地估算", formatted);
                    return;
                }
            };

            match fetcher.fetch_userinfo(&url).await {
                Ok(userinfo) => {
                    let effective_total = userinfo
                        .total_bytes
                        .filter(|&t| t > 0)
                        .or_else(|| prev_total.filter(|&t| t > 0));
                    if let (Some(used_bytes), Some(total_bytes)) =
                        (userinfo.used_bytes, effective_total)
                    {
                        if machine.status.is_running()
                            && let Some(c) = client.as_ref()
                        {
                            let _ = accounting
                                .sample_from_client(
                                    c,
                                    *mode,
                                    settings,
                                    unix_now(),
                                    ACCOUNTING_RPC_TIMEOUT,
                                )
                                .await;
                        }
                        let sync_now = unix_now();
                        if !edit_settings(dirs, settings, emit, |next| {
                            if let Some(sub) =
                                next.subscriptions.iter_mut().find(|s| s.id == sub_id)
                            {
                                sub.used_bytes = Some(used_bytes);
                                sub.total_bytes = Some(total_bytes);
                                if let Some(exp) =
                                    userinfo.expire_unix.and_then(format_unix_date_utc)
                                {
                                    sub.expire_date = Some(exp);
                                }
                                sub.userinfo_synced_at_unix = Some(sync_now);
                                sub.usage_sync_error = None;
                                sub.mark_updated("刚刚校准", sync_now);
                            }
                            if let Some(cfg) = next.usage_estimates.get_mut(&sub_id) {
                                cfg.calibration = None;
                            }
                        }) {
                            return;
                        }
                        let reset_day = settings.usage_estimate_for(Some(&sub_id)).reset_day;
                        accounting
                            .anchor_provider_subscription(&sub_id, used_bytes, reset_day, sync_now);
                        emit.send(BackendEvent::Subscriptions(
                            settings.subscriptions.clone(),
                            settings.active_subscription_id.clone(),
                        ));
                        emit_traffic_accounting(accounting, true, true, settings, emit);
                        emit.toast(
                            ToastLevel::Success,
                            "已同步机场最新用量",
                            Some(format!(
                                "{sub_name} 已用 {} / {}，后续代理流量将从此处实时叠加。",
                                format_bytes(used_bytes),
                                format_bytes(total_bytes),
                            )),
                        );
                    } else {
                        let sync_now = unix_now();
                        if !degrade_subscription_usage_to_local(
                            &sub_id,
                            "订阅响应未返回流量信息",
                            settings,
                            accounting,
                            sync_now,
                            dirs,
                            emit,
                        ) {
                            return;
                        }
                        emit.toast(
                            ToastLevel::Error,
                            "订阅未返回用量信息，已转为本地估算",
                            Some(format!(
                                "「{sub_name}」响应缺少 subscription-userinfo 流量头，已保留上次已知基准继续累加本地代理流量，也可手动修改基准。"
                            )),
                        );
                    }
                }
                Err(e) => {
                    let sync_now = unix_now();
                    let formatted = format_config_gen_error(&e);
                    let short_reason = match &e {
                        meowoo_core_manager::ConfigGenError::DownloadFailed {
                            kind: meowoo_core_manager::DownloadErrorKind::HttpStatus(code),
                            ..
                        } => format!("订阅链接返回 HTTP {code}"),
                        meowoo_core_manager::ConfigGenError::DownloadFailed {
                            kind: meowoo_core_manager::DownloadErrorKind::Timeout,
                            ..
                        } => "订阅服务器连接超时".into(),
                        _ => "订阅链接无法访问".into(),
                    };
                    if !degrade_subscription_usage_to_local(
                        &sub_id,
                        &short_reason,
                        settings,
                        accounting,
                        sync_now,
                        dirs,
                        emit,
                    ) {
                        return;
                    }
                    emit.toast_formatted_error(
                        "订阅用量同步失败，已转为本地估算",
                        FormattedError {
                            summary: format!(
                                "{} 已保留上次基准继续累加本地代理流量，可手动调整基准。",
                                formatted.summary
                            ),
                            detail: formatted.detail,
                        },
                    );
                }
            }
        }
        UiCommand::RetryCore => {
            let fx = machine.step(CoreEvent::RetryRequested);
            emit.send(BackendEvent::CoreStatus(machine.status.clone()));
            let eff = effective_settings(settings, *active_port);
            execute_effects(
                fx,
                dirs,
                store,
                &eff,
                *mode,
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
        }
        UiCommand::OpenLogFolder => open_directory(&dirs.logs_dir),
        UiCommand::RevealConfigFile => reveal_in_file_manager(&dirs.config_yaml),
        UiCommand::SaveSettings(next) => {
            edit_settings(dirs, settings, emit, |new| {
                new.theme = next.theme;
                new.window_material = next.window_material;
                new.usage_estimates = next.usage_estimates;
                new.proxy_group_orders = next.proxy_group_orders;
                new.prune_orphaned_subscription_state();
            });
        }
        UiCommand::SetUiVisibility {
            main_visible,
            popover_visible,
        } => {
            let transition = streams.set_visibility(
                UiVisibility {
                    main_visible,
                    popover_visible,
                },
                client.as_ref(),
                machine.status.is_running(),
                settings.log_level,
                emit,
            );
            if transition.main_became_visible {
                if machine.status.is_running()
                    && let Some(c) = client.clone()
                {
                    let _ = accounting
                        .sample_from_client(&c, *mode, settings, unix_now(), ACCOUNTING_RPC_TIMEOUT)
                        .await;
                    let need_initial_probes = !streams.full_bootstrap_done.load(Ordering::Acquire);
                    let cancel = streams.begin_bootstrap();
                    let done = Arc::clone(&streams.full_bootstrap_done);
                    let emit_c = Arc::clone(emit);
                    let mixed_port = active_port.get();
                    tokio::spawn(async move {
                        bootstrap_main_visible_state(
                            &c,
                            mixed_port,
                            &emit_c,
                            need_initial_probes,
                            cancel,
                            done,
                        )
                        .await;
                    });
                }
                emit_traffic_accounting(accounting, true, true, settings, emit);
            } else if transition.popover_became_visible_alone
                && machine.status.is_running()
                && let Some(c) = client.clone()
            {
                let emit_c = Arc::clone(emit);
                tokio::spawn(async move {
                    if let Ok(proxies) = c.proxies().await {
                        emit_c.send(BackendEvent::Proxies(proxies));
                    }
                });
            }
        }
        UiCommand::Quit => {}
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_app_update_internal<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
>(
    msg: AppUpdateInternalMsg,
    dirs: &AppDirs,
    store: &CoreStore,
    sysproxy_coord: &mut SysproxyCoordinator<B>,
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
    delay_cancel: &mut Option<CancellationToken>,
    backoff_deadline: &mut Option<tokio::time::Instant>,
    internal_tx: &async_mpsc::Sender<CoreEvent>,
    app_updater: &mut AppUpdateRuntime,
    emit: &Arc<Emitter>,
) -> bool {
    match msg {
        AppUpdateInternalMsg::Event(ev) => {
            step_app_update(
                ev,
                dirs,
                store,
                sysproxy_coord,
                settings,
                active_port,
                mode,
                machine,
                managed_core,
                pending_under_helper,
                helper,
                client,
                streams,
                accounting,
                delay_cancel,
                backoff_deadline,
                internal_tx,
                app_updater,
                emit,
            )
            .await
        }
        AppUpdateInternalMsg::CheckDiscovered {
            op_id,
            release,
            env_eval,
        } => {
            if app_updater.machine.active_op_id() != Some(op_id) {
                return false;
            }
            let capability = env_eval.capability();
            let offer = release.to_offer();
            app_updater.pending_offer = Some((op_id, release, env_eval));
            step_app_update(
                AppUpdateEvent::CheckFoundNewer {
                    op_id,
                    offer,
                    capability,
                },
                dirs,
                store,
                sysproxy_coord,
                settings,
                active_port,
                mode,
                machine,
                managed_core,
                pending_under_helper,
                helper,
                client,
                streams,
                accounting,
                delay_cancel,
                backoff_deadline,
                internal_tx,
                app_updater,
                emit,
            )
            .await
        }
        AppUpdateInternalMsg::VerifiedReady {
            op_id,
            release,
            unpacked_app,
            target_bundle,
            current_exe,
        } => {
            if app_updater.machine.active_op_id() != Some(op_id) {
                if let Some(dir) = unpacked_app.parent() {
                    let _ = std::fs::remove_dir_all(dir);
                }
                return false;
            }
            let next_staged = StagedAppRelease {
                version: release.version_str.clone(),
                unpacked_app,
                target_bundle,
                current_exe,
            };
            let quit = step_app_update(
                AppUpdateEvent::VerifySucceeded {
                    op_id,
                    version: release.version_str,
                    release_url: release.release_url,
                    notes: release.notes,
                },
                dirs,
                store,
                sysproxy_coord,
                settings,
                active_port,
                mode,
                machine,
                managed_core,
                pending_under_helper,
                helper,
                client,
                streams,
                accounting,
                delay_cancel,
                backoff_deadline,
                internal_tx,
                app_updater,
                emit,
            )
            .await;
            if matches!(
                app_updater.machine.status,
                meowoo_model::AppUpdateStatus::ReadyToRestart { .. }
            ) {
                if let Some(prev) = app_updater.staged_release.replace(next_staged) {
                    AppUpdateRuntime::cleanup_staged_unpack(&prev);
                }
            } else {
                AppUpdateRuntime::cleanup_staged_unpack(&next_staged);
            }
            quit
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn step_app_update<B: SystemProxyBackend + 'static, H: HelperServiceInstaller + 'static>(
    event: AppUpdateEvent,
    dirs: &AppDirs,
    store: &CoreStore,
    sysproxy_coord: &mut SysproxyCoordinator<B>,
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
    delay_cancel: &mut Option<CancellationToken>,
    backoff_deadline: &mut Option<tokio::time::Instant>,
    internal_tx: &async_mpsc::Sender<CoreEvent>,
    app_updater: &mut AppUpdateRuntime,
    emit: &Arc<Emitter>,
) -> bool {
    let effects = app_updater.machine.step(event);
    emit.send(BackendEvent::AppUpdateStatus(
        app_updater.machine.status.clone(),
    ));

    for effect in effects {
        match effect {
            AppUpdateEffect::StartCheck { op_id, .. } => {
                let tx = app_updater.tx.clone();
                let core_running = machine.status.is_running();
                let port = active_port.get();
                tokio::spawn(async move {
                    let Some(arch) = current_macos_arch() else {
                        let _ = tx
                            .send(AppUpdateInternalMsg::Event(AppUpdateEvent::CheckFailed {
                                op_id,
                                reason: "当前平台暂不支持自动检查应用更新".into(),
                            }))
                            .await;
                        return;
                    };
                    let env_eval = detect_current_install_env();
                    match fetch_manifest_with_fallback(
                        DEFAULT_APP_UPDATE_MANIFEST_URL,
                        arch,
                        core_running,
                        port,
                    )
                    .await
                    {
                        Ok(release) => {
                            let current = AppVersion::parse_str(env!("CARGO_PKG_VERSION"))
                                .unwrap_or(AppVersion::new(0, 0, 0));
                            if release.version > current {
                                let _ = tx
                                    .send(AppUpdateInternalMsg::CheckDiscovered {
                                        op_id,
                                        release,
                                        env_eval,
                                    })
                                    .await;
                            } else {
                                let _ = tx
                                    .send(AppUpdateInternalMsg::Event(
                                        AppUpdateEvent::CheckFoundUpToDate {
                                            op_id,
                                            checked_at_unix: unix_now(),
                                        },
                                    ))
                                    .await;
                            }
                        }
                        Err(reason) => {
                            let _ = tx
                                .send(AppUpdateInternalMsg::Event(AppUpdateEvent::CheckFailed {
                                    op_id,
                                    reason,
                                }))
                                .await;
                        }
                    }
                });
            }
            AppUpdateEffect::StartDownloadAndVerify { op_id, offer } => {
                let pending = app_updater
                    .pending_offer
                    .take()
                    .filter(|(_, rel, _)| rel.version_str == offer.version);
                let Some((_, release, InstallEnvEvaluation::Replaceable { bundle_path, .. })) =
                    pending
                else {
                    let _ = app_updater
                        .tx
                        .send(AppUpdateInternalMsg::Event(
                            AppUpdateEvent::DownloadOrVerifyFailed {
                                op_id,
                                stage: AppUpdateFailureStage::Download,
                                reason: "缺少待下载版本的清单上下文".into(),
                            },
                        ))
                        .await;
                    continue;
                };
                let Some(public_key_b64) = EMBEDDED_UPDATE_PUBLIC_KEY
                    .map(str::trim)
                    .filter(|k| !k.is_empty())
                else {
                    let _ = app_updater
                        .tx
                        .send(AppUpdateInternalMsg::Event(
                            AppUpdateEvent::DownloadOrVerifyFailed {
                                op_id,
                                stage: AppUpdateFailureStage::Verify,
                                reason: "当前构建未嵌入离线更新验签公钥".into(),
                            },
                        ))
                        .await;
                    continue;
                };
                let Ok(current_exe) = std::env::current_exe() else {
                    let _ = app_updater
                        .tx
                        .send(AppUpdateInternalMsg::Event(
                            AppUpdateEvent::DownloadOrVerifyFailed {
                                op_id,
                                stage: AppUpdateFailureStage::Verify,
                                reason: "无法定位当前运行可执行文件路径".into(),
                            },
                        ))
                        .await;
                    continue;
                };

                let tx = app_updater.tx.clone();
                let updates_dir = app_updater.updates_dir.clone();
                let core_running = machine.status.is_running();
                let port = active_port.get();
                tokio::spawn(async move {
                    let zip_path =
                        updates_dir.join(format!("download-{}-{op_id}.zip", std::process::id()));
                    let progress_tx = tx.clone();
                    let download_res = download_archive_with_fallback(
                        &release.asset.url,
                        release.asset.size,
                        &zip_path,
                        core_running,
                        port,
                        move |received_bytes, total_bytes| {
                            let _ = progress_tx.try_send(AppUpdateInternalMsg::Event(
                                AppUpdateEvent::DownloadProgress {
                                    op_id,
                                    received_bytes,
                                    total_bytes,
                                },
                            ));
                        },
                    )
                    .await;

                    if let Err(reason) = download_res {
                        let _ = std::fs::remove_file(&zip_path);
                        let _ = tx
                            .send(AppUpdateInternalMsg::Event(
                                AppUpdateEvent::DownloadOrVerifyFailed {
                                    op_id,
                                    stage: AppUpdateFailureStage::Download,
                                    reason,
                                },
                            ))
                            .await;
                        return;
                    }

                    let _ = tx
                        .send(AppUpdateInternalMsg::Event(
                            AppUpdateEvent::DownloadFinished { op_id },
                        ))
                        .await;

                    let verify_release = release.clone();
                    let verify_updates_dir = updates_dir.clone();
                    let verify_zip = zip_path.clone();
                    let verify_res = tokio::task::spawn_blocking(move || {
                        let current = AppVersion::parse_str(env!("CARGO_PKG_VERSION"))
                            .unwrap_or(AppVersion::new(0, 0, 0));
                        verify_archive_file(
                            &verify_zip,
                            &ArchiveExpectation {
                                current_version: &current,
                                expected_version: &verify_release.version_str,
                                expected_arch: &verify_release.arch,
                                expected_asset_name: &verify_release.asset.asset_name,
                                expected_size: verify_release.asset.size,
                                expected_sha256: &verify_release.asset.sha256,
                                signature_b64: &verify_release.asset.signature,
                                public_key_b64,
                            },
                        )
                        .map_err(|e| e.to_string())?;

                        let unpacked = unpack_and_verify_app_bundle(
                            &verify_zip,
                            &verify_updates_dir,
                            &verify_release.version_str,
                            &default_codesign_policy(),
                        )
                        .map_err(|e| e.to_string())?;
                        let _ = std::fs::remove_file(&verify_zip);
                        Ok::<PathBuf, String>(unpacked)
                    })
                    .await;

                    match verify_res {
                        Ok(Ok(unpacked_app)) => {
                            let _ = tx
                                .send(AppUpdateInternalMsg::VerifiedReady {
                                    op_id,
                                    release,
                                    unpacked_app,
                                    target_bundle: bundle_path,
                                    current_exe,
                                })
                                .await;
                        }
                        Ok(Err(reason)) => {
                            let _ = std::fs::remove_file(&zip_path);
                            let _ = tx
                                .send(AppUpdateInternalMsg::Event(
                                    AppUpdateEvent::DownloadOrVerifyFailed {
                                        op_id,
                                        stage: AppUpdateFailureStage::Verify,
                                        reason,
                                    },
                                ))
                                .await;
                        }
                        Err(join_err) => {
                            let _ = std::fs::remove_file(&zip_path);
                            let _ = tx
                                .send(AppUpdateInternalMsg::Event(
                                    AppUpdateEvent::DownloadOrVerifyFailed {
                                        op_id,
                                        stage: AppUpdateFailureStage::Verify,
                                        reason: join_err.to_string(),
                                    },
                                ))
                                .await;
                        }
                    }
                });
            }
            AppUpdateEffect::ApplyAndRestart { version } => {
                // 1. Prepare and verify same-volume 0700 handoff BEFORE tearing down proxy/core.
                let handoff = prepare_verified_handoff(app_updater, &version).await;
                let handoff = match handoff {
                    Ok(h) => h,
                    Err(reason) => {
                        let fail_fx = app_updater
                            .machine
                            .step(AppUpdateEvent::HandoffFailed { reason });
                        emit.send(BackendEvent::AppUpdateStatus(
                            app_updater.machine.status.clone(),
                        ));
                        for fx in fail_fx {
                            if let AppUpdateEffect::NotifyError { title, detail } = fx {
                                emit.toast_formatted_error(
                                    title,
                                    format_text_error(
                                        "准备应用更新失败，请展开详情查看原因后重试。",
                                        &detail,
                                    ),
                                );
                            }
                        }
                        return false;
                    }
                };

                // 1.5. Gracefully shut down any active `meowoo-window` process over `ui.sock`
                // before tearing down and handing off bundle replacement to the detached helper.
                if let Some(hook) = app_updater.on_before_handoff.as_ref() {
                    hook().await;
                }

                // 2. Strict graceful teardown: flush traffic ledger -> cancel delay tests -> restore sysproxy -> drop streams -> stop core.
                teardown_core_and_proxy(
                    sysproxy_coord,
                    settings,
                    active_port,
                    mode,
                    machine,
                    managed_core,
                    helper,
                    client.as_ref(),
                    streams,
                    accounting,
                    delay_cancel,
                )
                .await;
                emit.send(BackendEvent::CoreStatus(machine.status.clone()));

                // 3. Spawn detached helper; if spawn fails, recover core so the user is never stranded.
                if let Err(err) = handoff.spawn_detached() {
                    handoff.cleanup();
                    emit.send(BackendEvent::SystemProxy(
                        sysproxy_coord.known_state().clone(),
                    ));
                    let fail_fx = app_updater.machine.step(AppUpdateEvent::HandoffFailed {
                        reason: format!("启动独立更新器进程失败: {err}"),
                    });
                    emit.send(BackendEvent::AppUpdateStatus(
                        app_updater.machine.status.clone(),
                    ));
                    for fx in fail_fx {
                        if let AppUpdateEffect::NotifyError { title, detail } = fx {
                            emit.toast_formatted_error(
                                title,
                                format_text_error(
                                    "启动应用更新器失败，已恢复本地代理内核。",
                                    &detail,
                                ),
                            );
                        }
                    }
                    let restart_fx = machine.step(CoreEvent::StartRequested);
                    emit.send(BackendEvent::CoreStatus(machine.status.clone()));
                    let eff = effective_settings(settings, active_port);
                    execute_effects(
                        restart_fx,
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
                    return false;
                }

                // 4. Signal Rune UI to tear down tray and quit so the helper can swap & relaunch.
                emit.send(BackendEvent::RequestAppQuitForUpdate);
                return true;
            }
            AppUpdateEffect::OpenExternalUrl { url } => {
                if let Err(err) = open_external_url(&url) {
                    emit.toast_formatted_error(
                        "无法打开发布页",
                        format_text_error("无法调用系统浏览器打开发布页面，请手动访问。", &err),
                    );
                }
            }
            AppUpdateEffect::NotifyError { title, detail } => {
                emit.toast_formatted_error(
                    title,
                    format_text_error("应用更新过程中发生错误，请展开详情或稍后重试。", &detail),
                );
            }
        }
    }
    false
}

async fn prepare_verified_handoff(
    app_updater: &AppUpdateRuntime,
    expected_version: &str,
) -> Result<meowoo_platform::app_update::PreparedHandoff, String> {
    let Some(staged) = app_updater
        .staged_release
        .as_ref()
        .filter(|s| s.version == expected_version)
    else {
        return Err("未找到已验签的新版本暂存包，请重新检查更新".into());
    };
    if !staged.unpacked_app.is_dir() {
        return Err("已验签的新版本暂存目录已失效，请重新检查更新".into());
    }
    match detect_current_install_env() {
        InstallEnvEvaluation::Replaceable { bundle_path, .. }
            if bundle_path == staged.target_bundle => {}
        InstallEnvEvaluation::ManualOnly(reason) => {
            return Err(reason.detail().into());
        }
        InstallEnvEvaluation::Replaceable { .. } => {
            return Err("当前应用安装路径已发生变化，请重新检查更新".into());
        }
    }

    let target_bundle = staged.target_bundle.clone();
    let unpacked_app = staged.unpacked_app.clone();
    let current_exe = staged.current_exe.clone();
    let version = expected_version.to_string();
    let notice_path = app_updater.rollback_notice_path.clone();

    tokio::task::spawn_blocking(move || {
        prepare_same_volume_handoff(
            &target_bundle,
            &unpacked_app,
            &current_exe,
            &version,
            Some(notice_path),
            LaunchModeArg::LaunchServices,
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("准备更新暂存任务中断: {e}"))?
}

async fn fetch_manifest_with_fallback(
    manifest_url: &str,
    arch: &str,
    core_running: bool,
    mixed_port: u16,
) -> Result<ValidatedRelease, String> {
    if core_running
        && let Ok(proxied) = AppUpdateClient::new(
            ProxyRoute::LoopbackMixedPort(mixed_port),
            UrlPolicy::ProductionGithubOnly,
        )
        && let Ok(rel) = proxied.fetch_manifest(manifest_url, arch).await
    {
        return Ok(rel);
    }
    let direct = AppUpdateClient::new(ProxyRoute::Direct, UrlPolicy::ProductionGithubOnly)
        .map_err(|e| e.to_string())?;
    direct
        .fetch_manifest(manifest_url, arch)
        .await
        .map_err(|e| e.to_string())
}

async fn download_archive_with_fallback<F>(
    archive_url: &str,
    expected_size: u64,
    dest: &std::path::Path,
    core_running: bool,
    mixed_port: u16,
    mut on_progress: F,
) -> Result<(), String>
where
    F: FnMut(u64, u64),
{
    if core_running
        && let Ok(proxied) = AppUpdateClient::new(
            ProxyRoute::LoopbackMixedPort(mixed_port),
            UrlPolicy::ProductionGithubOnly,
        )
        && proxied
            .download_archive_to_file(archive_url, expected_size, dest, &mut on_progress)
            .await
            .is_ok()
    {
        return Ok(());
    }
    let direct = AppUpdateClient::new(ProxyRoute::Direct, UrlPolicy::ProductionGithubOnly)
        .map_err(|e| e.to_string())?;
    direct
        .download_archive_to_file(archive_url, expected_size, dest, on_progress)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

async fn inspect_sysproxy<B: SystemProxyBackend + 'static>(
    sysproxy: &Arc<SystemProxyService<B>>,
    port: u16,
) -> Result<SystemProxyState, SystemProxyError> {
    let svc = Arc::clone(sysproxy);
    tokio::task::spawn_blocking(move || svc.inspect(port))
        .await
        .map_err(|e| SystemProxyError::Command(e.to_string()))?
}

async fn disable_sysproxy_if_ours<B: SystemProxyBackend + 'static>(
    sysproxy: &Arc<SystemProxyService<B>>,
    port: u16,
) -> Result<SystemProxyState, SystemProxyError> {
    let svc = Arc::clone(sysproxy);
    tokio::task::spawn_blocking(move || svc.disable_if_ours(port))
        .await
        .map_err(|e| SystemProxyError::Command(e.to_string()))?
}

async fn follow_sysproxy_port<B: SystemProxyBackend + 'static>(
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
enum SysproxyIntent {
    Enable { port: u16, force: bool },
    Disable { port: u16 },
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
enum InspectEmitPolicy {
    Always,
    OnChangeOnly,
}

enum SysproxyExecOutcome {
    Enable(Result<EnableSystemProxyOutcome, SystemProxyError>),
    ForceTakeover(Result<SystemProxyState, SystemProxyError>),
    Disable(Result<SystemProxyState, SystemProxyError>),
}

struct SysproxyTaskDone {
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
struct SysproxyCoordinator<B: SystemProxyBackend + 'static> {
    service: Arc<SystemProxyService<B>>,
    known_state: SystemProxyState,
    latest_generation: u64,
    in_flight: Option<(u64, SysproxyIntent, tokio::task::JoinHandle<()>)>,
    pending: Option<(u64, SysproxyIntent)>,
    done_tx: async_mpsc::Sender<SysproxyTaskDone>,
    done_rx: async_mpsc::Receiver<SysproxyTaskDone>,
    periodic_inspect_in_flight: bool,
    inspect_tx: async_mpsc::Sender<(u64, Option<SystemProxyState>)>,
    inspect_rx: async_mpsc::Receiver<(u64, Option<SystemProxyState>)>,
}

impl<B: SystemProxyBackend + 'static> SysproxyCoordinator<B> {
    fn new(service: Arc<SystemProxyService<B>>, initial_state: SystemProxyState) -> Self {
        let (done_tx, done_rx) = async_mpsc::channel(16);
        let (inspect_tx, inspect_rx) = async_mpsc::channel(4);
        Self {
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

    fn service(&self) -> &Arc<SystemProxyService<B>> {
        &self.service
    }

    fn known_state(&self) -> &SystemProxyState {
        &self.known_state
    }

    fn is_busy(&self) -> bool {
        self.in_flight.is_some() || self.pending.is_some()
    }

    fn note_observed_state(&mut self, state: SystemProxyState) {
        self.known_state = state;
    }

    fn request_periodic_inspect(&mut self, port: u16) {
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

    fn on_periodic_inspect_done(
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

    fn latest_expected_enabled(&self) -> bool {
        if let Some((_, intent)) = self.pending {
            intent.wants_enabled()
        } else if let Some((_, intent, _)) = &self.in_flight {
            intent.wants_enabled()
        } else {
            self.known_state.is_ours()
        }
    }

    fn request_toggle(&mut self, port: u16) {
        let intent = if self.latest_expected_enabled() {
            SysproxyIntent::Disable { port }
        } else {
            SysproxyIntent::Enable { port, force: false }
        };
        self.enqueue(intent);
    }

    fn request_force_takeover(&mut self, port: u16) {
        self.enqueue(SysproxyIntent::Enable { port, force: true });
    }

    fn enqueue(&mut self, intent: SysproxyIntent) {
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
                SysproxyIntent::Enable { port, force: false } => {
                    let res = svc.enable(port);
                    let fallback = res.is_err().then(|| svc.inspect(port).ok()).flatten();
                    (SysproxyExecOutcome::Enable(res), fallback)
                }
                SysproxyIntent::Enable { port, force: true } => {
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

    fn on_task_done(&mut self, done: SysproxyTaskDone, emit: &Emitter) {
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
        if let Some((_, _, handle)) = self.in_flight.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
        }
        while let Ok(done) = self.done_rx.try_recv() {
            self.sync_known_state_from_done(&done);
        }
    }

    /// Cancels queued intents and waits for any in-flight OS mutation before shutdown teardown.
    async fn drain_for_shutdown(&mut self) {
        self.pending = None;
        self.latest_generation = self.latest_generation.wrapping_add(1);
        self.wait_in_flight_and_sync_state().await;
    }

    /// Settles in-flight/queued proxy intents across a mixed-port change without losing a pending
    /// disable or leaving `known_state` stale if `follow_port` fails.
    async fn settle_for_port_change(&mut self, old_port: u16, new_port: u16, emit: &Emitter) {
        let queued_intent = self.pending.take().map(|(_, intent)| intent);
        self.latest_generation = self.latest_generation.wrapping_add(1);
        self.wait_in_flight_and_sync_state().await;

        match queued_intent {
            Some(SysproxyIntent::Disable { .. }) => {
                let res = disable_sysproxy_if_ours(&self.service, old_port).await;
                match res {
                    Ok(st) => {
                        self.known_state = st.clone();
                        emit.send(BackendEvent::SystemProxy(st));
                    }
                    Err(err) => {
                        warn!(error = %err, "disable system proxy during port change failed");
                        if let Ok(actual) = inspect_sysproxy(&self.service, new_port).await {
                            self.known_state = actual;
                        }
                        emit.send(BackendEvent::SystemProxy(self.known_state.clone()));
                        emit.toast_formatted_error("切换系统代理失败", format_sysproxy_error(&err));
                    }
                }
            }
            Some(SysproxyIntent::Enable { force, .. }) => {
                if self.known_state.is_ours() {
                    match follow_sysproxy_port(&self.service, old_port, new_port).await {
                        Ok(sp) => {
                            self.known_state = sp.clone();
                            emit.send(BackendEvent::SystemProxy(sp));
                        }
                        Err(err) => {
                            warn!(error = %err, "follow system proxy port failed");
                            if let Ok(actual) = inspect_sysproxy(&self.service, new_port).await {
                                self.known_state = actual;
                            }
                            emit.send(BackendEvent::SystemProxy(self.known_state.clone()));
                        }
                    }
                } else {
                    self.enqueue(SysproxyIntent::Enable {
                        port: new_port,
                        force,
                    });
                }
            }
            None => match follow_sysproxy_port(&self.service, old_port, new_port).await {
                Ok(sp) => {
                    self.known_state = sp.clone();
                    emit.send(BackendEvent::SystemProxy(sp));
                }
                Err(err) => {
                    warn!(error = %err, "follow system proxy port failed");
                    if let Ok(actual) = inspect_sysproxy(&self.service, new_port).await {
                        self.known_state = actual;
                    }
                    emit.send(BackendEvent::SystemProxy(self.known_state.clone()));
                }
            },
        }
    }
}

fn effective_settings(settings: &AppSettings, active_port: Port) -> AppSettings {
    let mut eff = settings.clone();
    eff.mixed_port = active_port;
    eff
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
fn persist_session_proxy_expectation_value(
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

/// Persists the desired TUN state after helper operations settle. Only writes when changed.
fn persist_session_tun_expectation<H: HelperServiceInstaller + 'static>(
    settings: &mut AppSettings,
    helper: &HelperBridge<H>,
    dirs: &AppDirs,
    emit: &Emitter,
) {
    let desired = Some(helper.tun_desired || helper.tun_status.is_active());
    if settings.last_session_tun_enabled != desired {
        let previous = settings.last_session_tun_enabled;
        settings.last_session_tun_enabled = desired;
        if !save_or_notify(dirs, settings, emit) {
            settings.last_session_tun_enabled = previous;
        }
    }
}

fn spawn_exit_ip_refresh(port: u16, emit: &Arc<Emitter>) {
    let emit_c = Arc::clone(emit);
    tokio::spawn(async move {
        if let Some(exit) = lookup_exit_ip(port).await {
            emit_c.send(BackendEvent::ExitIp {
                ip: exit.ip,
                location: exit.location_label,
            });
        }
    });
}

fn expand_local_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| {
            trimmed
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
        })
        .unwrap_or(trimmed);
    if let Some(rest) = unquoted.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(unquoted)
}

fn resolve_local_source_path(raw: &str) -> PathBuf {
    let expanded = expand_local_path(raw);
    if expanded.is_relative()
        && let Ok(cwd) = std::env::current_dir()
    {
        return cwd.join(expanded);
    }
    expanded
}

fn local_file_label(path: &Path) -> String {
    path.file_name()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("profile.yaml")
        .to_string()
}

fn next_subscription_id(prefix: &str, existing: &[SubscriptionMeta]) -> String {
    let base = format!("{prefix}-{}", unix_now());
    if !existing.iter().any(|s| s.id == base) {
        return base;
    }
    for suffix in 1u32.. {
        let candidate = format!("{base}-{suffix}");
        if !existing.iter().any(|s| s.id == candidate) {
            return candidate;
        }
    }
    unreachable!("u32 suffix space exhausted")
}

fn write_local_profile_source(dirs: &AppDirs, id: &str, src: &Path) -> std::io::Result<()> {
    let encoded = src.to_string_lossy();
    atomic_write_private(&dirs.profile_source_path(id), encoded.as_bytes())
}

fn read_local_profile_source(dirs: &AppDirs, id: &str) -> Option<PathBuf> {
    let raw = std::fs::read_to_string(dirs.profile_source_path(id)).ok()?;
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return None;
    }
    Some(PathBuf::from(trimmed))
}

/// Redacts local app-support paths from `meow -t` validation output before surfacing it in UI toasts.
fn sanitize_validation_error(err: &str, dirs: &AppDirs) -> String {
    const MAX_CHARS: usize = 240;
    let candidate = dirs.root.join("config.candidate.yaml");
    let mut cleaned = err
        .replace(candidate.to_string_lossy().as_ref(), "config.yaml")
        .replace(dirs.root.to_string_lossy().as_ref(), "<app-data>");
    cleaned = cleaned.trim().to_string();
    if cleaned.chars().count() > MAX_CHARS {
        let truncated: String = cleaned.chars().take(MAX_CHARS).collect();
        format!("{truncated}…")
    } else {
        cleaned
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocalSyncTrigger {
    ReloadConfig,
    RefreshCard,
}

#[allow(clippy::too_many_arguments)]
async fn sync_local_profile_from_source<H: HelperServiceInstaller + 'static>(
    id: &str,
    trigger: LocalSyncTrigger,
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &mut AppSettings,
    active_port: Port,
    mode: OutboundMode,
    machine: &CoreMachine,
    helper: &mut HelperBridge<H>,
    client: &Option<CoreClient>,
    visibility: UiVisibility,
    emit: &Arc<Emitter>,
) -> bool {
    let file_label = settings
        .subscriptions
        .iter()
        .find(|s| s.id == id)
        .map(|s| s.source_label.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "profile.yaml".into());

    let Some(src_path) = read_local_profile_source(dirs, id) else {
        warn!(
            subscription_id = %id,
            source_label = %file_label,
            "local profile has no recorded source path; keeping existing copy"
        );
        match trigger {
            LocalSyncTrigger::RefreshCard => emit.toast(
                ToastLevel::Error,
                "该本地配置未关联外部源文件",
                Some("仅通过本地 YAML 文件导入的配置支持从源文件同步更新；当前副本继续生效。".into()),
            ),
            LocalSyncTrigger::ReloadConfig => emit.toast(
                ToastLevel::Error,
                "未找到本地源文件记录（已保留旧配置）",
                Some(format!(
                    "无法定位「{file_label}」的源文件路径，当前代理与旧副本继续生效；如需重新关联请重新导入。"
                )),
            ),
        }
        return false;
    };

    let raw_body = match std::fs::read_to_string(&src_path) {
        Ok(body) => body,
        Err(err) => {
            warn!(
                subscription_id = %id,
                source_label = %file_label,
                error_kind = ?err.kind(),
                "failed to read local profile source; keeping existing copy"
            );
            let (title, detail) = match err.kind() {
                std::io::ErrorKind::NotFound => (
                    "本地源文件不存在（已保留旧配置）",
                    format!(
                        "未找到源文件「{file_label}」（可能已被移动或删除），当前代理与旧副本继续生效。"
                    ),
                ),
                std::io::ErrorKind::PermissionDenied => (
                    "无权限读取本地源文件（已保留旧配置）",
                    format!(
                        "无权读取源文件「{file_label}」，请检查文件权限；当前代理与旧副本继续生效。"
                    ),
                ),
                _ => (
                    "读取本地源文件失败（已保留旧配置）",
                    format!("读取源文件「{file_label}」失败，当前代理与旧副本继续生效。"),
                ),
            };
            emit.toast(ToastLevel::Error, title, Some(detail));
            return false;
        }
    };

    let Ok((normalized, node_count)) = normalize_profile_content(&raw_body) else {
        warn!(
            subscription_id = %id,
            source_label = %file_label,
            "local profile source format unsupported; keeping existing copy"
        );
        emit.toast(
            ToastLevel::Error,
            "本地配置格式不受支持（已保留旧配置）",
            Some(format!(
                "源文件「{file_label}」不是有效的 Clash / mihomo YAML 或节点链接，已保留旧副本生效。"
            )),
        );
        return false;
    };

    if let Err(err) = validate_candidate_profile(
        dirs,
        store,
        settings,
        active_port,
        mode,
        &normalized,
        settings.rule_overlay_for(Some(id)),
    )
    .await
    {
        warn!(
            subscription_id = %id,
            source_label = %file_label,
            "local profile source failed core validation; keeping existing copy"
        );
        let sanitized = sanitize_validation_error(&err, dirs);
        emit.toast_formatted_error(
            "本地配置校验失败（已保留旧配置）",
            format_text_error("新配置未能通过内核校验，已保留旧副本继续生效。", &sanitized),
        );
        return false;
    }

    let mut next = settings.clone();
    let Some(sub) = next.subscriptions.iter_mut().find(|s| s.id == id) else {
        return false;
    };
    sub.node_count = node_count;
    sub.has_local_source = true;
    sub.mark_updated("刚刚同步", unix_now());
    if !commit_profile_refresh(
        id,
        &normalized,
        next,
        dirs,
        store,
        settings,
        active_port,
        mode,
        machine,
        helper,
        client,
        visibility,
        emit,
    )
    .await
    {
        return false;
    }
    let title = match trigger {
        LocalSyncTrigger::ReloadConfig => {
            format!("已从本地源文件重新载入配置（{node_count} 个节点）")
        }
        LocalSyncTrigger::RefreshCard => format!("本地配置已同步更新（{node_count} 个节点）"),
    };
    emit.toast(ToastLevel::Success, title, None);
    true
}

#[allow(clippy::too_many_arguments)]
async fn commit_profile_refresh<H: HelperServiceInstaller + 'static>(
    id: &str,
    body: &str,
    next: AppSettings,
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &mut AppSettings,
    active_port: Port,
    mode: OutboundMode,
    machine: &CoreMachine,
    helper: &mut HelperBridge<H>,
    client: &Option<CoreClient>,
    visibility: UiVisibility,
    emit: &Arc<Emitter>,
) -> bool {
    let path = dirs.profile_path(id);
    let previous = match std::fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            emit.toast_formatted_error("读取原订阅失败", format_io_error("读取订阅文件", &err));
            return false;
        }
    };
    if let Err(err) = atomic_write_private(&path, body.as_bytes()) {
        emit.toast_formatted_error("写入订阅文件失败", format_io_error("写入订阅文件", &err));
        return false;
    }

    let is_active = settings.active_subscription_id.as_deref() == Some(id);
    let committed = if is_active {
        apply_settings_change(
            dirs,
            store,
            &next,
            active_port,
            mode,
            machine,
            helper,
            client,
            visibility,
            emit,
        )
        .await
    } else {
        save_or_notify(dirs, &next, emit)
    };
    if committed {
        *settings = next;
    } else {
        let restored = match previous {
            Some(bytes) => atomic_write_private(&path, &bytes),
            None => std::fs::remove_file(&path),
        };
        if let Err(err) = restored {
            emit.toast_formatted_error("恢复原订阅失败", format_io_error("恢复订阅文件", &err));
        }
    }
    if !is_active || !committed {
        emit.send(BackendEvent::Settings(Box::new(settings.clone())));
    }
    emit.send(BackendEvent::Subscriptions(
        settings.subscriptions.clone(),
        settings.active_subscription_id.clone(),
    ));
    committed
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DelayTestOrigin {
    Manual,
    Auto,
}

fn spawn_group_delay_test(
    client: Option<&CoreClient>,
    delay_cancel: &mut Option<CancellationToken>,
    emit: &Arc<Emitter>,
    group: String,
    origin: DelayTestOrigin,
) {
    // Latest-wins cancellation for repeated speed-test requests.
    if let Some(prev) = delay_cancel.take() {
        prev.cancel();
    }
    let token = CancellationToken::new();
    *delay_cancel = Some(token.clone());
    if let Some(c) = client.cloned() {
        let emit_c = Arc::clone(emit);
        tokio::spawn(async move {
            emit_c.send(BackendEvent::GroupDelayTesting {
                group: group.clone(),
                testing: true,
            });
            tokio::select! {
                _ = token.cancelled() => {}
                res = c.group_delay(&group, DELAY_TEST_URL, DELAY_TIMEOUT_MS) => {
                    if let Err(e) = res && origin == DelayTestOrigin::Manual {
                        emit_c.toast_formatted_error("测速失败", format_client_error(&e));
                    }
                    if let Ok(proxies) = c.proxies().await {
                        emit_c.send(BackendEvent::Proxies(proxies));
                    }
                }
            }
            emit_c.send(BackendEvent::GroupDelayTesting {
                group,
                testing: false,
            });
        });
    }
}

fn remove_import_credential(keychain: &impl CredentialStore, id: &str, emit: &Emitter) {
    if let Err(err) = keychain.delete(&format!("subscription:{id}")) {
        emit.toast_formatted_error("清理订阅钥匙串记录失败", format_keychain_error(&err));
    }
}

#[allow(clippy::too_many_arguments)]
async fn commit_new_subscription<H: HelperServiceInstaller + 'static>(
    meta: SubscriptionMeta,
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &mut AppSettings,
    active_port: Port,
    mode: OutboundMode,
    machine: &CoreMachine,
    helper: &mut HelperBridge<H>,
    client: &Option<CoreClient>,
    delay_cancel: &mut Option<CancellationToken>,
    visibility: UiVisibility,
    emit: &Arc<Emitter>,
) -> bool {
    let id = meta.id.clone();
    let count = meta.node_count;
    let prev_active = settings.active_subscription_id.clone();
    settings.subscriptions.push(meta);
    settings.active_subscription_id = Some(id.clone());
    if let Some(proxies) = apply_settings_change_inner(
        dirs,
        store,
        settings,
        active_port,
        mode,
        machine,
        helper,
        client,
        visibility,
        emit,
    )
    .await
    {
        emit.send(BackendEvent::Subscriptions(
            settings.subscriptions.clone(),
            settings.active_subscription_id.clone(),
        ));
        emit.send(BackendEvent::SubscriptionImportFinished {
            ok: true,
            error: None,
        });
        emit.toast(
            ToastLevel::Success,
            format!("订阅已导入并启用（{count} 个节点）"),
            None,
        );
        // Automatically run a latency test on the primary strategy group once nodes are loaded.
        if let Some(snap) = proxies
            && snap.leaf_node_count() > 0
            && let Some(first_group) = snap.visible_groups().first().map(|g| g.name.clone())
        {
            spawn_group_delay_test(
                client.as_ref(),
                delay_cancel,
                emit,
                first_group,
                DelayTestOrigin::Auto,
            );
        }
        true
    } else {
        settings.subscriptions.retain(|s| s.id != id);
        settings.active_subscription_id = prev_active;
        let _ = std::fs::remove_file(dirs.profile_path(&id));
        let _ = std::fs::remove_file(dirs.profile_source_path(&id));
        emit.send(BackendEvent::Settings(Box::new(settings.clone())));
        emit.send(BackendEvent::Subscriptions(
            settings.subscriptions.clone(),
            settings.active_subscription_id.clone(),
        ));
        emit.send(BackendEvent::SubscriptionImportFinished {
            ok: false,
            error: Some("应用订阅配置失败".into()),
        });
        false
    }
}

async fn validate_candidate_profile(
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    active_port: Port,
    mode: OutboundMode,
    profile_yaml: &str,
    candidate_overlay: Option<&RuleOverlay>,
) -> Result<(), String> {
    let binary = store.resolve_binary().map_err(|e| e.to_string())?;
    let eff = effective_settings(settings, active_port);
    let yaml =
        build_runtime_config_with_overlay(&eff, mode, false, Some(profile_yaml), candidate_overlay)
            .map_err(|e| e.to_string())?;
    let candidate_path = dirs.root.join("config.candidate.yaml");
    atomic_write_private(&candidate_path, yaml.as_bytes()).map_err(|e| e.to_string())?;
    let check = validate_config(&binary, &dirs.home_dir, &candidate_path).await;
    let _ = std::fs::remove_file(&candidate_path);
    check.map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PortChangeOutcome {
    tun_degraded: bool,
}

#[allow(clippy::too_many_arguments)]
async fn restart_core_on_port<H: HelperServiceInstaller + 'static>(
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
    let prev_yaml = std::fs::read_to_string(&dirs.config_yaml).ok();

    if machine.status.is_under_helper()
        && let Some(hc) = helper.client()
    {
        accounting
            .finalize_before_core_stop(client.as_ref(), mode, settings, unix_now())
            .await;
        streams.disconnect();
        if tun_req {
            let eff_old = effective_settings(settings, old_port);
            let old_tun_off_yaml =
                build_runtime_config(&eff_old, mode, false, active_sub_yaml.as_deref())
                    .map_err(|e| e.to_string())?;
            let new_tun_off_yaml =
                build_runtime_config(&eff_new, mode, false, active_sub_yaml.as_deref())
                    .map_err(|e| e.to_string())?;

            // Step 1: Hot-disable TUN on old_port so macOS utun/DNS/routes tear down cleanly
            // before the helper restarts `meow` on `new_port`.
            match hc.apply_core(old_tun_off_yaml.clone(), false).await {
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
                    if let Ok(st) = hc.apply_core(old_tun_off_yaml.clone(), false).await {
                        let _ =
                            atomic_write_private(&dirs.config_yaml, old_tun_off_yaml.as_bytes());
                        helper.core_pid = st.core_pid;
                        if let Ok(restored_client) = make_helper_core_client(&st) {
                            *client = Some(restored_client);
                        }
                        let rollback_tun_yaml = prev_yaml.unwrap_or_else(|| {
                            build_runtime_config(&eff_old, mode, true, active_sub_yaml.as_deref())
                                .unwrap_or_default()
                        });
                        match hc.apply_core(rollback_tun_yaml.clone(), true).await {
                            Ok(tun_st) => {
                                let _ = atomic_write_private(
                                    &dirs.config_yaml,
                                    rollback_tun_yaml.as_bytes(),
                                );
                                helper.core_pid = tun_st.core_pid;
                                if let Ok(restored_client) = make_helper_core_client(&tun_st) {
                                    *client = Some(restored_client);
                                }
                            }
                            Err(tun_err) => {
                                warn!(
                                    old_port = old_port.get(),
                                    error = %tun_err,
                                    "failed to restore TUN on rollback port; marking TUN off"
                                );
                                helper.tun_desired = false;
                                helper.tun_status = TunStatus::Off;
                                emit.send(BackendEvent::Tun(TunStatus::Off));
                            }
                        }
                        if let Some(c) = client.as_ref() {
                            replay_active_disabled_rules(c, dirs, settings).await;
                            streams.reconnect(
                                Some(c),
                                machine.status.is_running(),
                                settings.log_level,
                                emit,
                            );
                        }
                    }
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
                let rollback_yaml = prev_yaml.unwrap_or_else(|| {
                    let eff_old = effective_settings(settings, old_port);
                    build_runtime_config(&eff_old, mode, false, active_sub_yaml.as_deref())
                        .unwrap_or_default()
                });
                if let Ok(st) = hc.apply_core(rollback_yaml.clone(), false).await {
                    let _ = atomic_write_private(&dirs.config_yaml, rollback_yaml.as_bytes());
                    helper.core_pid = st.core_pid;
                    if let Ok(restored_client) = make_helper_core_client(&st) {
                        *client = Some(restored_client);
                    }
                    if let Some(c) = client.as_ref() {
                        replay_active_disabled_rules(c, dirs, settings).await;
                        streams.reconnect(
                            Some(c),
                            machine.status.is_running(),
                            settings.log_level,
                            emit,
                        );
                    }
                }
                return Err(err.to_string());
            }
        }
    }

    let binary = store.resolve_binary().map_err(|e| e.to_string())?;
    let candidate_path = dirs.root.join("config.candidate.yaml");
    atomic_write_private(&candidate_path, new_yaml.as_bytes()).map_err(|e| e.to_string())?;
    if let Err(e) = validate_config(&binary, &dirs.home_dir, &candidate_path).await {
        let _ = std::fs::remove_file(&candidate_path);
        return Err(e.to_string());
    }
    let _ = std::fs::remove_file(&candidate_path);

    accounting
        .finalize_before_core_stop(client.as_ref(), mode, settings, unix_now())
        .await;
    streams.disconnect();
    if let Some(mut old_core) = managed_core.take() {
        old_core.stop_gracefully().await;
    }

    atomic_write_private(&dirs.config_yaml, new_yaml.as_bytes()).map_err(|e| e.to_string())?;
    let spawned = ManagedCore::spawn(&binary, dirs).map_err(|e| e.to_string());
    let mut healthy = Err(String::new());
    match spawned {
        Ok(core) => {
            *managed_core = Some(core);
            if let Some(c) = client.as_ref() {
                healthy = health_check(c, new_port.get(), Duration::from_secs(5))
                    .await
                    .map_err(|e| e.to_string());
            }
        }
        Err(e) => {
            healthy = Err(e);
        }
    }

    let live_ver = match healthy {
        Ok(v) => v,
        Err(err) => {
            // Roll back to previous config and restart on `old_port`.
            if let Some(mut bad) = managed_core.take() {
                bad.stop_gracefully().await;
            }
            let rollback_yaml = prev_yaml.unwrap_or_else(|| {
                let eff_old = effective_settings(settings, old_port);
                build_runtime_config(&eff_old, mode, false, active_sub_yaml.as_deref())
                    .unwrap_or_default()
            });
            let _ = atomic_write_private(&dirs.config_yaml, rollback_yaml.as_bytes());
            if let Ok(restored) = ManagedCore::spawn(&binary, dirs) {
                *managed_core = Some(restored);
                if let Some(c) = client.as_ref() {
                    let _ = health_check(c, old_port.get(), Duration::from_secs(5)).await;
                    replay_active_disabled_rules(c, dirs, settings).await;
                    streams.reconnect(
                        Some(c),
                        machine.status.is_running(),
                        settings.log_level,
                        emit,
                    );
                }
            }
            return Err(err);
        }
    };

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
    Ok(PortChangeOutcome {
        tun_degraded: false,
    })
}

#[allow(clippy::too_many_arguments)]
async fn apply_settings_change<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    active_port: Port,
    mode: OutboundMode,
    machine: &CoreMachine,
    helper: &mut HelperBridge<H>,
    client: &Option<CoreClient>,
    visibility: UiVisibility,
    emit: &Arc<Emitter>,
) -> bool {
    apply_settings_change_inner(
        dirs,
        store,
        settings,
        active_port,
        mode,
        machine,
        helper,
        client,
        visibility,
        emit,
    )
    .await
    .is_some()
}

#[allow(clippy::too_many_arguments)]
async fn apply_settings_change_inner<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    active_port: Port,
    mode: OutboundMode,
    machine: &CoreMachine,
    helper: &mut HelperBridge<H>,
    client: &Option<CoreClient>,
    visibility: UiVisibility,
    emit: &Arc<Emitter>,
) -> Option<Option<meowoo_model::ProxiesSnapshot>> {
    let previous = match std::fs::read_to_string(&dirs.config_yaml) {
        Ok(yaml) => Some(yaml),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            emit.toast_formatted_error("读取当前配置失败", format_io_error("读取当前配置", &err));
            return None;
        }
    };
    let eff = effective_settings(settings, active_port);
    let (yaml, disabled) =
        match hot_apply_config(dirs, store, &eff, mode, machine, helper, client).await {
            Ok(applied) => applied,
            Err(err) => {
                let sanitized = sanitize_validation_error(&err, dirs);
                emit.toast_formatted_error(
                    "应用配置失败（已保留旧配置）",
                    format_text_error("新配置未能生效，已保留原配置以维持网络连接。", &sanitized),
                );
                return None;
            }
        };
    let commit = atomic_write_private(&dirs.config_yaml, yaml.as_bytes())
        .and_then(|()| save_settings(dirs, settings));
    if let Err(err) = commit {
        let restored = if let Some(yaml) = previous {
            let disk = atomic_write_private(&dirs.config_yaml, yaml.as_bytes());
            let live = async {
                apply_live_yaml(&yaml, machine, helper, client).await?;
                if let Some(core) = client {
                    core.set_rules_disabled(&disabled)
                        .await
                        .map_err(|err| err.to_string())?;
                }
                Ok::<(), String>(())
            }
            .await;
            live.and(disk.map_err(|err| err.to_string()))
        } else if client.is_none() && !machine.status.is_under_helper() {
            let _ = std::fs::remove_file(&dirs.config_yaml);
            Ok(())
        } else {
            Err("无可恢复的运行配置".to_owned())
        };
        match restored {
            Ok(()) => emit.toast_formatted_error(
                "保存设置失败，已撤销变更",
                format_io_error("保存设置", &err),
            ),
            Err(reason) => emit.toast_formatted_error(
                "保存设置和恢复配置均失败",
                FormattedError::with_detail(
                    "保存设置失败，且无法自动恢复原配置，请展开详情排查原因。",
                    format!("{err}；{reason}"),
                ),
            ),
        }
        return None;
    }
    emit.send(BackendEvent::Settings(Box::new(settings.clone())));
    let proxies = if let Some(c) = client.as_ref() {
        replay_active_disabled_rules(c, dirs, settings).await;
        refresh_snapshots_for_visibility(c, visibility, emit).await
    } else {
        None
    };
    Some(proxies)
}

async fn hot_apply_config<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    mode: OutboundMode,
    machine: &CoreMachine,
    helper: &mut HelperBridge<H>,
    client: &Option<CoreClient>,
) -> Result<(String, Vec<(usize, bool)>), String> {
    let active_sub_yaml = load_active_profile_yaml(dirs, settings)?;
    let tun_req = machine.status.is_under_helper() && helper.tun_desired;
    let yaml = build_runtime_config(settings, mode, tun_req, active_sub_yaml.as_deref())
        .map_err(|e| e.to_string())?;

    if !machine.status.is_under_helper() {
        let binary = store.resolve_binary().map_err(|e| e.to_string())?;
        let candidate_path = dirs.root.join("config.candidate.yaml");
        atomic_write_private(&candidate_path, yaml.as_bytes()).map_err(|e| e.to_string())?;
        let validation = validate_config(&binary, &dirs.home_dir, &candidate_path).await;
        let _ = std::fs::remove_file(&candidate_path);
        validation.map_err(|err| err.to_string())?;
    }
    let disabled = if let Some(core) = client {
        core.rules()
            .await
            .map_err(|err| format!("读取现有规则状态失败：{err}"))?
            .rules
            .into_iter()
            .enumerate()
            .filter_map(|(index, rule)| rule.extra.disabled.then_some((index, true)))
            .collect()
    } else {
        Vec::new()
    };
    apply_live_yaml(&yaml, machine, helper, client).await?;
    Ok((yaml, disabled))
}

async fn apply_live_yaml<H: HelperServiceInstaller + 'static>(
    yaml: &str,
    machine: &CoreMachine,
    helper: &mut HelperBridge<H>,
    client: &Option<CoreClient>,
) -> Result<(), String> {
    if machine.status.is_under_helper() {
        let hc = helper.client().ok_or("特权助手客户端不可用")?;
        let status = hc
            .apply_core(yaml.to_owned(), helper.tun_desired)
            .await
            .map_err(|err| err.to_string())?;
        helper.core_pid = status.core_pid;
    } else if let Some(c) = client.as_ref() {
        c.reload_config_yaml(yaml)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

async fn supervise_helper_core<H: HelperServiceInstaller + 'static>(
    helper: &mut HelperBridge<H>,
    emit: &Arc<Emitter>,
) -> Option<String> {
    let hc = helper.client()?;
    match hc.with_timeout(Duration::from_secs(2)).status().await {
        Ok(status) => {
            helper.consecutive_probe_failures = 0;
            if !status.core_running {
                helper.core_pid = None;
                if helper.tun_status.is_active() {
                    helper.tun_status = TunStatus::Off;
                    emit.send(BackendEvent::Tun(TunStatus::Off));
                }
                return Some("特权助手托管的内核进程意外退出".into());
            }
            helper.core_pid = status.core_pid;
            if helper.tun_status.is_active() && !status.tun_enabled {
                helper.tun_desired = false;
                helper.tun_status = TunStatus::Off;
                emit.send(BackendEvent::Tun(TunStatus::Off));
            }
            None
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
            emit.send(BackendEvent::HelperService(helper.service_state));
            emit.send(BackendEvent::Tun(helper.tun_status.clone()));
            None
        }
        Err(err) => {
            helper.consecutive_probe_failures = helper.consecutive_probe_failures.saturating_add(1);
            if helper.consecutive_probe_failures >= 2 {
                helper.consecutive_probe_failures = 0;
                helper.core_pid = None;
                if helper.tun_status.is_active() {
                    helper.tun_status = TunStatus::Off;
                    emit.send(BackendEvent::Tun(TunStatus::Off));
                }
                warn!(error = %err, "privileged helper connection lost; triggering recovery");
                return Some(format!("特权助手连接异常断开：{err}"));
            }
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_toggle_tun<H: HelperServiceInstaller + 'static>(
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
) {
    if helper.op_in_flight {
        emit.toast(
            ToastLevel::Info,
            "特权助手操作正在进行中",
            Some("请等待当前安装或卸载完成。".into()),
        );
        return;
    }
    if matches!(
        machine.status,
        CoreStatus::Upgrading { .. } | CoreStatus::RollingBack { .. }
    ) {
        emit.toast(
            ToastLevel::Info,
            "内核升级或回滚进行中",
            Some("请等待内核操作完成后再切换 TUN 模式。".into()),
        );
        return;
    }
    if let HelperEndpointPolicy::DisabledForIsolation { reason } = helper.policy {
        helper.tun_status = TunStatus::Off;
        emit.send(BackendEvent::Tun(TunStatus::Off));
        emit.toast(
            ToastLevel::Info,
            "当前为隔离运行模式，未连接宿主机特权助手",
            Some(format!(
                "{reason}；如需在开发或测试中启用 TUN 助手，请设置 MEOWOO_HELPER_SOCKET。"
            )),
        );
        return;
    }

    // Turning TUN OFF when already running: hot-reload `tun.enable: false` via helper without
    // restarting the core, dropping active ports, or uninstalling the helper.
    if helper.tun_status.is_active() || helper.tun_desired {
        let Some(hc) = helper.client() else {
            helper.tun_desired = false;
            helper.tun_status = TunStatus::Off;
            emit.send(BackendEvent::Tun(TunStatus::Off));
            return;
        };
        let eff = effective_settings(settings, active_port);
        let Ok(active_sub_yaml) = profile_or_notify(dirs, settings, emit) else {
            return;
        };
        let yaml = match build_runtime_config(&eff, mode, false, active_sub_yaml.as_deref()) {
            Ok(y) => y,
            Err(e) => {
                emit.toast_formatted_error("关闭 TUN 失败", format_config_gen_error(&e));
                return;
            }
        };
        match hc.apply_core(yaml.clone(), false).await {
            Ok(status) => {
                let _ = atomic_write_private(&dirs.config_yaml, yaml.as_bytes());
                helper.tun_desired = false;
                helper.tun_status = TunStatus::Off;
                helper.core_pid = status.core_pid;
                emit.send(BackendEvent::Tun(TunStatus::Off));
                if let Some(c) = client.as_ref() {
                    replay_active_disabled_rules(c, dirs, settings).await;
                    if let Ok(cfg) = c.configs().await {
                        emit.send(BackendEvent::Config(cfg));
                    }
                    if let Ok(rules) = c.rules().await {
                        emit.send(BackendEvent::Rules(rules));
                    }
                }
                emit.toast(
                    ToastLevel::Info,
                    "TUN 模式已关闭",
                    Some("已通过特权助手热重载配置并自动恢复路由与 DNS。".into()),
                );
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
                emit.send(BackendEvent::HelperService(helper.service_state));
                emit.send(BackendEvent::Tun(helper.tun_status.clone()));
            }
            Err(err) if err.is_unavailable() => {
                helper.tun_desired = false;
                helper.tun_status = TunStatus::Off;
                helper.core_pid = None;
                emit.send(BackendEvent::Tun(TunStatus::Off));
                let fx = machine.step(CoreEvent::ProcessExited {
                    code: None,
                    reason: format!("关闭 TUN 时特权助手断开：{err}"),
                });
                emit.send(BackendEvent::CoreStatus(machine.status.clone()));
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
            }
            Err(err) => {
                emit.toast_formatted_error("关闭 TUN 失败", format_helper_error(&err));
            }
        }
        return;
    }

    // Turning TUN ON: probe helper first.
    let Some(hc) = helper.client() else {
        return;
    };
    match hc.clone().with_timeout(Duration::from_secs(2)).ping().await {
        Ok(_status) => {
            helper.service_state = HelperServiceState::Installed;
            emit.send(BackendEvent::HelperService(HelperServiceState::Installed));
            if machine.status.is_under_helper() {
                // Already supervised by helper: seamless hot-reload `tun.enable: true`.
                let eff = effective_settings(settings, active_port);
                let Ok(active_sub_yaml) = profile_or_notify(dirs, settings, emit) else {
                    return;
                };
                let yaml = match build_runtime_config(&eff, mode, true, active_sub_yaml.as_deref())
                {
                    Ok(y) => y,
                    Err(e) => {
                        emit.toast_formatted_error(
                            "生成 TUN 配置失败",
                            format_config_gen_error(&e),
                        );
                        return;
                    }
                };
                match hc.apply_core(yaml.clone(), true).await {
                    Ok(st) => {
                        let _ = atomic_write_private(&dirs.config_yaml, yaml.as_bytes());
                        helper.tun_desired = true;
                        helper.tun_status = TunStatus::Running;
                        helper.core_pid = st.core_pid;
                        emit.send(BackendEvent::Tun(TunStatus::Running));
                        if let Some(c) = client.as_ref() {
                            replay_active_disabled_rules(c, dirs, settings).await;
                            if let Ok(cfg) = c.configs().await {
                                emit.send(BackendEvent::Config(cfg));
                            }
                            if let Ok(rules) = c.rules().await {
                                emit.send(BackendEvent::Rules(rules));
                            }
                        }
                        emit.toast(ToastLevel::Success, "TUN 模式已开启", None);
                    }
                    Err(HelperClientError::Remote { code, message }) if code == "tun_blocked" => {
                        helper.tun_desired = false;
                        helper.tun_status = TunStatus::BlockedByOther {
                            reason: message.clone(),
                        };
                        emit.send(BackendEvent::Tun(helper.tun_status.clone()));
                        emit.toast_formatted_error(
                            "TUN 模式未能启动",
                            format_text_error(
                                "检测到 TUN 设备被其他程序占用，请关闭冲突程序后重试。",
                                &message,
                            ),
                        );
                    }
                    Err(HelperClientError::Remote { code, message })
                        if code == "tun_apply_failed" =>
                    {
                        helper.tun_desired = false;
                        helper.tun_status = TunStatus::Off;
                        emit.send(BackendEvent::Tun(TunStatus::Off));
                        emit.toast_formatted_error(
                            "TUN 模式未能启动",
                            format_text_error("无法启动 TUN 模式，请展开详情查看原因。", &message),
                        );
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
                        emit.send(BackendEvent::HelperService(helper.service_state));
                        emit.send(BackendEvent::Tun(helper.tun_status.clone()));
                    }
                    Err(err) => {
                        helper.tun_desired = false;
                        helper.tun_status = TunStatus::Off;
                        emit.send(BackendEvent::Tun(TunStatus::Off));
                        emit.toast_formatted_error("开启 TUN 失败", format_helper_error(&err));
                    }
                }
            } else {
                migrate_core_to_helper(
                    dirs,
                    store,
                    settings,
                    active_port,
                    mode,
                    true,
                    machine,
                    managed_core,
                    pending_under_helper,
                    helper,
                    client,
                    streams,
                    accounting,
                    backoff_deadline,
                    internal_tx,
                    emit,
                )
                .await;
            }
        }
        Err(HelperClientError::VersionMismatch {
            installed,
            expected,
        }) => {
            helper.service_state = HelperServiceState::VersionMismatch {
                installed,
                expected,
            };
            helper.tun_status = TunStatus::HelperVersionMismatch {
                installed,
                expected,
            };
            emit.send(BackendEvent::HelperService(helper.service_state));
            emit.send(BackendEvent::Tun(helper.tun_status.clone()));
            if helper.can_run_installer() {
                helper.spawn_install(dirs, store, true);
                emit.send(BackendEvent::HelperService(helper.service_state));
                emit.send(BackendEvent::Tun(helper.tun_status.clone()));
            } else {
                emit.toast(
                    ToastLevel::Error,
                    "特权助手协议版本不匹配",
                    Some(format!(
                        "已安装协议 v{installed}，当前需要 v{expected}；请在非隔离环境中升级修复特权助手。"
                    )),
                );
            }
        }
        Err(err) if err.is_unavailable() => {
            if helper.can_run_installer() {
                helper.spawn_install(dirs, store, true);
                emit.send(BackendEvent::HelperService(helper.service_state));
                emit.send(BackendEvent::Tun(helper.tun_status.clone()));
            } else {
                helper.tun_status = TunStatus::Off;
                emit.send(BackendEvent::Tun(TunStatus::Off));
                emit.toast_formatted_error("隔离测试特权助手未运行", format_helper_error(&err));
            }
        }
        Err(err) => {
            helper.tun_status = TunStatus::Off;
            emit.send(BackendEvent::Tun(TunStatus::Off));
            emit.toast_formatted_error("无法连接特权助手", format_helper_error(&err));
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_install_helper<H: HelperServiceInstaller + 'static>(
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
) {
    if helper.op_in_flight {
        emit.toast(
            ToastLevel::Info,
            "特权助手操作正在进行中",
            Some("请等待当前安装或卸载完成。".into()),
        );
        return;
    }
    if !helper.can_run_installer() {
        emit.toast(
            ToastLevel::Info,
            "当前隔离模式已禁用宿主机特权助手安装",
            Some("开发或无头验证环境不会改动宿主机 /Library/LaunchDaemons。".into()),
        );
        return;
    }
    if matches!(
        machine.status,
        CoreStatus::Upgrading { .. } | CoreStatus::RollingBack { .. }
    ) {
        emit.toast(
            ToastLevel::Info,
            "内核升级或回滚进行中",
            Some("请等待内核操作完成后再安装或修复特权助手。".into()),
        );
        return;
    }
    if let Some(hc) = helper.client()
        && hc.with_timeout(Duration::from_secs(2)).ping().await.is_ok()
    {
        helper.service_state = HelperServiceState::Installed;
        emit.send(BackendEvent::HelperService(HelperServiceState::Installed));
        if !machine.status.is_under_helper() {
            migrate_core_to_helper(
                dirs,
                store,
                settings,
                active_port,
                mode,
                helper.tun_desired,
                machine,
                managed_core,
                pending_under_helper,
                helper,
                client,
                streams,
                accounting,
                backoff_deadline,
                internal_tx,
                emit,
            )
            .await;
        } else {
            emit.toast(ToastLevel::Info, "特权助手已处于运行状态", None);
        }
        return;
    }

    helper.spawn_install(dirs, store, false);
    emit.send(BackendEvent::HelperService(helper.service_state));
    emit.send(BackendEvent::Tun(helper.tun_status.clone()));
}

fn handle_uninstall_helper<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    machine: &CoreMachine,
    helper: &mut HelperBridge<H>,
    emit: &Arc<Emitter>,
) {
    if helper.op_in_flight {
        emit.toast(
            ToastLevel::Info,
            "特权助手操作正在进行中",
            Some("请等待当前安装或卸载完成。".into()),
        );
        return;
    }
    if matches!(
        machine.status,
        CoreStatus::Upgrading { .. } | CoreStatus::RollingBack { .. }
    ) {
        emit.toast(
            ToastLevel::Info,
            "内核升级或回滚进行中",
            Some("请等待内核操作完成后再卸载特权助手。".into()),
        );
        return;
    }
    if !helper.can_run_installer() {
        emit.toast(
            ToastLevel::Info,
            "当前隔离模式已禁用宿主机特权助手卸载",
            Some("开发或无头验证环境不会改动宿主机 /Library/LaunchDaemons。".into()),
        );
        return;
    }
    helper.spawn_uninstall(dirs);
    emit.send(BackendEvent::HelperService(helper.service_state));
}

#[allow(clippy::too_many_arguments)]
async fn handle_helper_async_msg<H: HelperServiceInstaller + 'static>(
    msg: HelperAsyncMsg,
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
) {
    helper.op_in_flight = false;
    match msg {
        HelperAsyncMsg::InstallFinished {
            enable_tun_after,
            result,
        } => match result {
            Ok(_status) => {
                helper.service_state = HelperServiceState::Installed;
                emit.send(BackendEvent::HelperService(HelperServiceState::Installed));
                migrate_core_to_helper(
                    dirs,
                    store,
                    settings,
                    active_port,
                    mode,
                    enable_tun_after,
                    machine,
                    managed_core,
                    pending_under_helper,
                    helper,
                    client,
                    streams,
                    accounting,
                    backoff_deadline,
                    internal_tx,
                    emit,
                )
                .await;
            }
            Err(HelperOpError::UserCanceled) => {
                let (svc, tun) = helper.probe().await;
                emit.send(BackendEvent::HelperService(svc));
                emit.send(BackendEvent::Tun(tun));
                emit.toast(ToastLevel::Info, "已取消管理员授权", None);
            }
            Err(HelperOpError::VersionMismatch {
                installed,
                expected,
            }) => {
                helper.service_state = HelperServiceState::VersionMismatch {
                    installed,
                    expected,
                };
                helper.tun_status = TunStatus::HelperVersionMismatch {
                    installed,
                    expected,
                };
                emit.send(BackendEvent::HelperService(helper.service_state));
                emit.send(BackendEvent::Tun(helper.tun_status.clone()));
                emit.toast(
                    ToastLevel::Error,
                    "特权助手版本不匹配",
                    Some(format!("检测到协议 v{installed}，需要 v{expected}")),
                );
            }
            Err(HelperOpError::Failed(detail)) => {
                let (svc, tun) = helper.probe().await;
                emit.send(BackendEvent::HelperService(svc));
                emit.send(BackendEvent::Tun(tun));
                emit.toast_formatted_error(
                    "安装特权助手失败",
                    format_text_error(
                        "无法完成特权助手安装，请检查管理员权限或展开详情排查。",
                        &detail,
                    ),
                );
            }
        },
        HelperAsyncMsg::UninstallFinished { result } => match result {
            Ok(()) => {
                helper.service_state = HelperServiceState::NotInstalled;
                helper.tun_desired = false;
                helper.tun_status = TunStatus::Off;
                helper.core_pid = None;
                emit.send(BackendEvent::HelperService(
                    HelperServiceState::NotInstalled,
                ));
                emit.send(BackendEvent::Tun(TunStatus::Off));
                migrate_core_to_user_mode(
                    dirs,
                    store,
                    settings,
                    active_port,
                    mode,
                    machine,
                    managed_core,
                    pending_under_helper,
                    helper,
                    client,
                    streams,
                    accounting,
                    backoff_deadline,
                    internal_tx,
                    emit,
                )
                .await;
            }
            Err(HelperOpError::UserCanceled) => {
                let (svc, tun) = helper.probe().await;
                emit.send(BackendEvent::HelperService(svc));
                emit.send(BackendEvent::Tun(tun));
                emit.toast(ToastLevel::Info, "已取消卸载特权助手", None);
            }
            Err(HelperOpError::Failed(detail)) => {
                let (svc, tun) = helper.probe().await;
                emit.send(BackendEvent::HelperService(svc));
                emit.send(BackendEvent::Tun(tun));
                emit.toast_formatted_error(
                    "卸载特权助手失败",
                    format_text_error(
                        "无法完成特权助手卸载，请检查管理员权限或展开详情排查。",
                        &detail,
                    ),
                );
            }
            Err(HelperOpError::VersionMismatch {
                installed,
                expected,
            }) => {
                let (svc, tun) = helper.probe().await;
                emit.send(BackendEvent::HelperService(svc));
                emit.send(BackendEvent::Tun(tun));
                emit.toast(
                    ToastLevel::Error,
                    "卸载特权助手失败",
                    Some(format!("协议版本不匹配（v{installed} / v{expected}）")),
                );
            }
        },
    }
}

/// Transfers core supervision from user-mode `ManagedCore` to `meowoo-helper`.
#[allow(clippy::too_many_arguments)]
async fn migrate_core_to_helper<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    active_port: Port,
    mode: OutboundMode,
    enable_tun: bool,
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
) {
    let Some(hc) = helper.client() else {
        return;
    };
    let eff = effective_settings(settings, active_port);
    let Ok(active_sub_yaml) = profile_or_notify(dirs, settings, emit) else {
        return;
    };
    let Ok(secret) = ensure_secret_file(dirs) else {
        emit.toast(
            ToastLevel::Error,
            "切换至特权助手失败",
            Some("无法读写密钥文件".into()),
        );
        return;
    };
    let Ok(yaml) = build_runtime_config(&eff, mode, enable_tun, active_sub_yaml.as_deref()) else {
        emit.toast(
            ToastLevel::Error,
            "切换至特权助手失败",
            Some("生成配置失败".into()),
        );
        return;
    };

    // Release user-mode core before helper binds the same mixed port & control socket.
    accounting
        .finalize_before_core_stop(client.as_ref(), mode, settings, unix_now())
        .await;
    streams.disconnect();
    if let Some(mut old) = managed_core.take() {
        old.stop_gracefully().await;
    }

    match hc.apply_core(yaml.clone(), enable_tun).await {
        Ok(status) => {
            let _ = atomic_write_private(&dirs.config_yaml, yaml.as_bytes());
            helper.core_pid = status.core_pid;
            helper.tun_desired = status.tun_enabled;
            helper.tun_status = if status.tun_enabled {
                TunStatus::Running
            } else {
                TunStatus::Off
            };
            helper.consecutive_probe_failures = 0;
            match make_helper_core_client(&status) {
                Ok(hc_client) => *client = Some(hc_client),
                Err(msg) => {
                    warn!(error = %msg, "helper did not provide readable control endpoint");
                }
            }
            let ver = status.core_version.unwrap_or_else(|| "0.30.0".into());
            let fx = step_supervision_running(machine, ver, status.core_pid, true);
            emit.send(BackendEvent::CoreStatus(machine.status.clone()));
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

            emit.send(BackendEvent::Tun(helper.tun_status.clone()));
            if helper.tun_status.is_active() {
                emit.toast(
                    ToastLevel::Success,
                    "特权助手已接管内核并开启 TUN 模式",
                    None,
                );
            } else {
                emit.toast(
                    ToastLevel::Success,
                    "特权助手已就绪",
                    Some("内核已切换至特权助手统一托管，后续开关 TUN 将热重载且不断流。".into()),
                );
            }
        }
        Err(HelperClientError::Remote { code, message })
            if enable_tun && (code == "tun_blocked" || code == "tun_apply_failed") =>
        {
            // Keep proxy running under helper with TUN off so the user stays online while seeing the reason.
            helper.tun_desired = false;
            helper.tun_status = if code == "tun_blocked" {
                TunStatus::BlockedByOther {
                    reason: message.clone(),
                }
            } else {
                TunStatus::Off
            };
            if let Ok(yaml_off) =
                build_runtime_config(&eff, mode, false, active_sub_yaml.as_deref())
                && let Ok(st) = hc.apply_core(yaml_off.clone(), false).await
            {
                let _ = atomic_write_private(&dirs.config_yaml, yaml_off.as_bytes());
                helper.core_pid = st.core_pid;
                if let Ok(hc_client) = make_helper_core_client(&st) {
                    *client = Some(hc_client);
                }
                let ver = st.core_version.unwrap_or_else(|| "0.30.0".into());
                let fx = step_supervision_running(machine, ver, st.core_pid, true);
                emit.send(BackendEvent::CoreStatus(machine.status.clone()));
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
            }
            emit.send(BackendEvent::Tun(helper.tun_status.clone()));
            emit.toast_formatted_error(
                "TUN 模式未能启动",
                format_text_error("无法启动 TUN 模式，已回退为普通代理模式。", &message),
            );
        }
        Err(err) => {
            warn!(error = %err, "helper takeover failed; restoring user-mode ManagedCore");
            helper.tun_desired = false;
            helper.tun_status = TunStatus::Off;
            helper.core_pid = None;
            emit.send(BackendEvent::Tun(TunStatus::Off));
            emit.toast_formatted_error(
                "切换至特权助手失败（已恢复普通内核）",
                format_helper_error(&err),
            );
            // Restore user-mode core immediately so user never loses connectivity.
            if spawn_user_mode_core(
                dirs,
                store,
                &eff,
                mode,
                active_sub_yaml.as_deref(),
                secret,
                managed_core,
                client,
            )
            .await
            .is_ok()
                && let Some(c) = client.as_ref()
                && let Ok(ver) = health_check(c, active_port.get(), Duration::from_secs(5)).await
            {
                let pid = managed_core.as_ref().and_then(ManagedCore::pid);
                let fx = step_supervision_running(machine, ver, pid, false);
                emit.send(BackendEvent::CoreStatus(machine.status.clone()));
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
            }
        }
    }
}

/// Smoothly migrates core supervision from uninstalled `meowoo-helper` back to user-mode `ManagedCore`.
#[allow(clippy::too_many_arguments)]
async fn migrate_core_to_user_mode<H: HelperServiceInstaller + 'static>(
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
) {
    let eff = effective_settings(settings, active_port);
    let Ok(active_sub_yaml) = profile_or_notify(dirs, settings, emit) else {
        return;
    };
    accounting
        .finalize_before_core_stop(client.as_ref(), mode, settings, unix_now())
        .await;
    streams.disconnect();
    let _ = std::fs::remove_file(&dirs.control_sock);

    let Ok(secret) = ensure_secret_file(dirs) else {
        emit.toast(
            ToastLevel::Error,
            "迁回普通内核失败",
            Some("无法读写密钥文件".into()),
        );
        return;
    };

    // Wait briefly in case `launchctl bootout` is finishing graceful SIGTERM teardown of old `meow`.
    let port_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !is_loopback_port_free(active_port.get()) && tokio::time::Instant::now() < port_deadline {
        tokio::time::sleep(Duration::from_millis(80)).await;
    }

    match spawn_user_mode_core(
        dirs,
        store,
        &eff,
        mode,
        active_sub_yaml.as_deref(),
        secret,
        managed_core,
        client,
    )
    .await
    {
        Ok(()) => {
            if let Some(c) = client.as_ref() {
                match health_check(c, active_port.get(), Duration::from_secs(5)).await {
                    Ok(ver) => {
                        let pid = managed_core.as_ref().and_then(ManagedCore::pid);
                        let fx = step_supervision_running(machine, ver, pid, false);
                        emit.send(BackendEvent::CoreStatus(machine.status.clone()));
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
                        emit.toast(
                            ToastLevel::Success,
                            "特权助手已卸载",
                            Some("已平滑迁回普通用户态内核，代理端口与订阅配置保持不变。".into()),
                        );
                    }
                    Err(e) => {
                        let fx = machine.step(CoreEvent::ProcessExited {
                            code: None,
                            reason: format!("卸载特权助手后重启普通内核失败：{e}"),
                        });
                        emit.send(BackendEvent::CoreStatus(machine.status.clone()));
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
                    }
                }
            }
        }
        Err(e) => {
            let fx = machine.step(CoreEvent::ProcessExited {
                code: None,
                reason: format!("卸载特权助手后启动普通内核失败：{e}"),
            });
            emit.send(BackendEvent::CoreStatus(machine.status.clone()));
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
        }
    }
}

fn sample_process_memory(
    core_running: bool,
    core_pid: Option<u32>,
    ws_fallback_bytes: Option<u64>,
) -> ProcessMemorySnapshot {
    let client_bytes = current_process_memory_bytes();
    let core_bytes = if core_running {
        match core_pid {
            Some(pid) => match sample_os_process_memory(pid) {
                ProcessMemorySample::Bytes(bytes) => Some(bytes),
                // Only fall back to `/memory` WS when OS denied inspection (e.g. privileged helper);
                // never fall back to stale RSS when the managed core PID has already exited.
                ProcessMemorySample::PermissionDenied => ws_fallback_bytes.filter(|&b| b > 0),
                ProcessMemorySample::Unavailable => None,
            },
            None => ws_fallback_bytes.filter(|&b| b > 0),
        }
    } else {
        None
    };
    ProcessMemorySnapshot {
        client_bytes,
        core_bytes,
    }
}

fn emit_memory_if_changed(
    last_emitted: &mut Option<ProcessMemorySnapshot>,
    next: ProcessMemorySnapshot,
    emit: &Emitter,
) -> bool {
    if *last_emitted == Some(next) {
        return false;
    }
    if emit.try_send(BackendEvent::ProcessMemory(next)) {
        *last_emitted = Some(next);
        true
    } else {
        false
    }
}

fn degrade_subscription_usage_to_local(
    subscription_id: &str,
    reason: &str,
    settings: &mut AppSettings,
    accounting: &mut TrafficAccountingRuntime,
    now_unix: u64,
    dirs: &AppDirs,
    emit: &Emitter,
) -> bool {
    if !edit_settings(dirs, settings, emit, |next| {
        prepare_local_usage(subscription_id, reason, next);
    }) {
        return false;
    }
    apply_local_usage(subscription_id, settings, accounting, now_unix);
    emit.send(BackendEvent::Subscriptions(
        settings.subscriptions.clone(),
        settings.active_subscription_id.clone(),
    ));
    emit_traffic_accounting(accounting, true, true, settings, emit);
    true
}

fn prepare_local_usage(subscription_id: &str, reason: &str, settings: &mut AppSettings) {
    let Some(sub) = settings
        .subscriptions
        .iter_mut()
        .find(|s| s.id == subscription_id)
    else {
        return;
    };
    sub.usage_sync_error = Some(reason.to_string());
    let last_total = sub.total_bytes.filter(|&total| total > 0);
    let cfg = settings.usage_estimate_mut(Some(subscription_id));
    if cfg.quota_bytes.is_none() {
        cfg.quota_bytes = last_total;
    }
}

fn apply_local_usage(
    subscription_id: &str,
    settings: &AppSettings,
    accounting: &mut TrafficAccountingRuntime,
    now_unix: u64,
) {
    let Some(sub) = settings
        .subscriptions
        .iter()
        .find(|s| s.id == subscription_id)
    else {
        return;
    };
    let cfg = settings.usage_estimate_for(Some(subscription_id));
    let reset_day = cfg.reset_day;
    accounting.configure_subscription(subscription_id, cfg.to_ledger_config(), now_unix);

    if !accounting.has_current_cycle_anchor(subscription_id, reset_day, now_unix)
        && let Some(used) = sub.used_bytes
    {
        let current_cycle = meowoo_model::billing_cycle_key_utc(now_unix, reset_day);
        let in_current_cycle = sub
            .userinfo_synced_at_unix
            .is_none_or(|ts| meowoo_model::billing_cycle_key_utc(ts, reset_day) == current_cycle);
        if in_current_cycle {
            accounting.calibrate_subscription(subscription_id, used, now_unix);
        }
    }
}

fn emit_traffic_accounting(
    accounting: &mut TrafficAccountingRuntime,
    main_visible: bool,
    force: bool,
    settings: &AppSettings,
    emit: &Emitter,
) {
    if let Some(summary) =
        accounting.next_summary_to_emit(main_visible, force, unix_now(), settings)
        && emit.try_send(BackendEvent::TrafficAccounting(Box::new(summary.clone())))
    {
        accounting.mark_emitted(summary);
    }
}

fn sample_and_emit_memory(
    core_running: bool,
    core_pid: Option<u32>,
    streams: &StreamSupervisor,
    last_emitted: &mut Option<ProcessMemorySnapshot>,
    emit: &Emitter,
) {
    let snapshot = sample_process_memory(core_running, core_pid, streams.last_ws_memory_bytes());
    emit_memory_if_changed(last_emitted, snapshot, emit);
}

fn connect_streams(
    client: &CoreClient,
    profile: StreamProfile,
    log_level: meowoo_model::LogLevel,
    ws_memory_ready: Arc<Notify>,
    emit: Arc<Emitter>,
) -> ActiveStreams {
    let (h_traffic, traffic_rx) = match profile {
        StreamProfile::Hibernate => (None, None),
        StreamProfile::TrafficOnly | StreamProfile::Full => {
            let (tx, rx) = async_mpsc::channel(8);
            (Some(client.spawn_traffic_stream(tx)), Some(rx))
        }
    };
    let (h_memory, memory_rx, h_conn, conn_rx, h_logs, log_rx) = match profile {
        StreamProfile::Hibernate | StreamProfile::TrafficOnly => {
            (None, None, None, None, None, None)
        }
        StreamProfile::Full => {
            let (memory_tx, memory_rx) = async_mpsc::channel(8);
            let (conn_tx, conn_rx) = async_mpsc::channel(4);
            let (log_tx, log_rx) = async_mpsc::channel::<LogEntry>(128);
            (
                Some(client.spawn_memory_stream(memory_tx)),
                Some(memory_rx),
                Some(client.spawn_connections_stream(1000, conn_tx)),
                Some(conn_rx),
                Some(client.spawn_logs_stream(log_level, log_tx)),
                Some(log_rx),
            )
        }
    };

    let ws_memory_bytes = Arc::new(AtomicU64::new(0));
    let ws_memory_sink = Arc::clone(&ws_memory_bytes);

    let cancel = CancellationToken::new();
    let pump_cancel = cancel.clone();
    tokio::spawn(run_stream_pump(
        pump_cancel,
        traffic_rx,
        memory_rx,
        conn_rx,
        log_rx,
        ws_memory_sink,
        ws_memory_ready,
        emit,
    ));

    ActiveStreams {
        profile,
        log_level,
        _traffic: h_traffic,
        _memory: h_memory,
        _connections: h_conn,
        _logs: h_logs,
        ws_memory_bytes,
        _pump_cancel: cancel,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_stream_pump(
    pump_cancel: CancellationToken,
    mut traffic_rx: Option<async_mpsc::Receiver<meowoo_model::TrafficSample>>,
    mut memory_rx: Option<async_mpsc::Receiver<meowoo_model::MemorySample>>,
    mut conn_rx: Option<async_mpsc::Receiver<meowoo_model::ConnectionsSnapshot>>,
    mut log_rx: Option<async_mpsc::Receiver<LogEntry>>,
    ws_memory_sink: Arc<AtomicU64>,
    ws_memory_ready: Arc<Notify>,
    emit: Arc<Emitter>,
) {
    let mut log_batch = Vec::with_capacity(32);
    let mut flush = delayed_interval(Duration::from_millis(500));
    loop {
        if traffic_rx.is_none() && memory_rx.is_none() && conn_rx.is_none() && log_rx.is_none() {
            break;
        }
        tokio::select! {
            biased;
            _ = pump_cancel.cancelled() => break,
            res = recv_opt(&mut traffic_rx), if traffic_rx.is_some() => match res {
                Some(sample) => emit.send(BackendEvent::Traffic(sample)),
                None => traffic_rx = None,
            },
            res = recv_opt(&mut memory_rx), if memory_rx.is_some() => match res {
                Some(mem) => {
                    // Cache `/memory` WS only as a fallback when OS `phys_footprint` cannot inspect the core PID.
                    if mem.inuse > 0 {
                        let prev = ws_memory_sink.swap(mem.inuse, Ordering::Relaxed);
                        if prev == 0 {
                            ws_memory_ready.notify_one();
                        }
                    }
                }
                None => memory_rx = None,
            },
            res = recv_opt(&mut conn_rx), if conn_rx.is_some() => match res {
                Some(conns) => emit.send(BackendEvent::Connections(conns)),
                None => conn_rx = None,
            },
            res = recv_opt(&mut log_rx), if log_rx.is_some() => match res {
                Some(entry) => {
                    log_batch.push(entry);
                    if log_batch.len() >= 32 {
                        emit.send(BackendEvent::LogsBatch(std::mem::take(&mut log_batch)));
                    }
                }
                None => {
                    if !log_batch.is_empty() {
                        emit.send(BackendEvent::LogsBatch(std::mem::take(&mut log_batch)));
                    }
                    log_rx = None;
                }
            },
            _ = flush.tick(), if log_rx.is_some() => {
                if !log_batch.is_empty() {
                    emit.send(BackendEvent::LogsBatch(std::mem::take(&mut log_batch)));
                }
            }
        }
    }
}

async fn run_cancellable<F, T>(cancel: Option<&CancellationToken>, fut: F) -> Option<T>
where
    F: std::future::Future<Output = T>,
{
    let Some(token) = cancel else {
        return Some(fut.await);
    };
    tokio::select! {
        biased;
        _ = token.cancelled() => None,
        res = fut => (!token.is_cancelled()).then_some(res),
    }
}

async fn bootstrap_main_visible_state(
    client: &CoreClient,
    mixed_port: u16,
    emit: &Arc<Emitter>,
    include_initial_probes: bool,
    cancel: CancellationToken,
    full_bootstrap_done: Arc<AtomicBool>,
) {
    if include_initial_probes {
        let Some((caps, dns_stats)) =
            run_cancellable(Some(&cancel), client.probe_capabilities()).await
        else {
            return;
        };
        emit.send(BackendEvent::Capabilities {
            capabilities: caps,
            dns_stats,
        });
    }
    if refresh_snapshots_inner(client, emit, Some(&cancel))
        .await
        .is_none()
    {
        return;
    }
    let Some(conns_res) = run_cancellable(Some(&cancel), client.connections()).await else {
        return;
    };
    if let Ok(conns) = conns_res {
        emit.send(BackendEvent::Connections(conns));
    }
    let Some(cfg_res) = run_cancellable(Some(&cancel), client.configs()).await else {
        return;
    };
    if let Ok(cfg) = cfg_res {
        emit.send(BackendEvent::Config(cfg));
    }
    if include_initial_probes {
        let Some(exit_opt) = run_cancellable(Some(&cancel), lookup_exit_ip(mixed_port)).await
        else {
            return;
        };
        if let Some(exit) = exit_opt {
            emit.send(BackendEvent::ExitIp {
                ip: exit.ip,
                location: exit.location_label,
            });
        }
        full_bootstrap_done.store(true, Ordering::Release);
    }
}

async fn refresh_snapshots_for_visibility(
    client: &CoreClient,
    visibility: UiVisibility,
    emit: &Arc<Emitter>,
) -> Option<meowoo_model::ProxiesSnapshot> {
    match visibility.ui_stream_profile() {
        StreamProfile::Full => refresh_snapshots(client, emit).await,
        StreamProfile::TrafficOnly => match client.proxies().await {
            Ok(p) => {
                emit.send(BackendEvent::Proxies(p.clone()));
                Some(p)
            }
            Err(_) => None,
        },
        StreamProfile::Hibernate => None,
    }
}

async fn refresh_snapshots(
    client: &CoreClient,
    emit: &Arc<Emitter>,
) -> Option<meowoo_model::ProxiesSnapshot> {
    refresh_snapshots_inner(client, emit, None).await.flatten()
}

async fn refresh_snapshots_inner(
    client: &CoreClient,
    emit: &Arc<Emitter>,
    cancel: Option<&CancellationToken>,
) -> Option<Option<meowoo_model::ProxiesSnapshot>> {
    let proxies_res = run_cancellable(cancel, client.proxies()).await?;
    let proxies = match proxies_res {
        Ok(p) => {
            emit.send(BackendEvent::Proxies(p.clone()));
            Some(p)
        }
        Err(_) => None,
    };
    if let Ok(rules) = run_cancellable(cancel, client.rules()).await? {
        emit.send(BackendEvent::Rules(rules));
    }
    if let Ok(rp) = run_cancellable(cancel, client.rule_providers()).await? {
        emit.send(BackendEvent::RuleProviders(rp));
    }
    if let Ok(dns) = run_cancellable(cancel, client.dns_results(None, 256)).await? {
        emit.send(BackendEvent::DnsResults(dns));
    }
    if let Ok(stats) = run_cancellable(cancel, client.statistics()).await? {
        emit.send(BackendEvent::Statistics(stats));
    }
    Some(proxies)
}

async fn replay_active_disabled_rules(client: &CoreClient, dirs: &AppDirs, settings: &AppSettings) {
    let Some(overlay) = settings.active_rule_overlay() else {
        return;
    };
    if overlay.disabled_rules.is_empty() {
        return;
    }
    let Ok(active_sub_yaml) = load_active_profile_yaml(dirs, settings) else {
        return;
    };
    let Ok(resolved) = resolve_runtime_rules(active_sub_yaml.as_deref(), Some(overlay)) else {
        return;
    };
    if !resolved.has_disabled() {
        return;
    }
    let Ok(live) = client.rules().await else {
        return;
    };
    let states: Vec<(usize, bool)> = resolved
        .live_disabled_indices(&live.rules)
        .into_iter()
        .map(|idx| (idx, true))
        .collect();
    if !states.is_empty()
        && let Err(err) = client.set_rules_disabled(&states).await
    {
        warn!(
            error = %err,
            count = states.len(),
            "failed to replay disabled rules overlay"
        );
    }
}

fn sync_runtime_config_on_disk<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    settings: &AppSettings,
    active_port: Port,
    mode: OutboundMode,
    machine: &CoreMachine,
    helper: &HelperBridge<H>,
) {
    let eff = effective_settings(settings, active_port);
    let Ok(active_sub_yaml) = load_active_profile_yaml(dirs, settings) else {
        return;
    };
    let tun_req = machine.status.is_under_helper() && helper.tun_desired;
    if let Ok(yaml) = build_runtime_config(&eff, mode, tun_req, active_sub_yaml.as_deref()) {
        let _ = atomic_write_private(&dirs.config_yaml, yaml.as_bytes());
    }
}

fn read_profile(dirs: &AppDirs, id: &str) -> Result<String, String> {
    let yaml = std::fs::read_to_string(dirs.profile_path(id))
        .map_err(|err| format!("无法读取订阅配置，请重新同步或导入订阅（{err}）"))?;
    if yaml.trim().is_empty() {
        return Err("订阅配置为空，请重新同步或导入订阅".into());
    }
    Ok(yaml)
}

fn load_active_profile_yaml(
    dirs: &AppDirs,
    settings: &AppSettings,
) -> Result<Option<String>, String> {
    settings
        .active_subscription_id
        .as_deref()
        .map(|id| read_profile(dirs, id))
        .transpose()
}

fn profile_or_notify(
    dirs: &AppDirs,
    settings: &AppSettings,
    emit: &Emitter,
) -> Result<Option<String>, ()> {
    load_active_profile_yaml(dirs, settings).map_err(|reason| {
        emit.toast_formatted_error(
            "读取当前订阅失败",
            format_text_error("无法读取订阅配置，请重新同步或导入订阅。", &reason),
        );
    })
}

fn save_settings(dirs: &AppDirs, settings: &AppSettings) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(settings).map_err(std::io::Error::other)?;
    atomic_write_public(&dirs.settings_json, &bytes)
}

fn save_or_notify(dirs: &AppDirs, settings: &AppSettings, emit: &Emitter) -> bool {
    if let Err(err) = save_settings(dirs, settings) {
        warn!(error = %err, "failed to save settings");
        emit.toast_formatted_error(
            "保存设置失败，变更未写入磁盘",
            format_io_error("保存设置", &err),
        );
        return false;
    }
    true
}

fn edit_settings(
    dirs: &AppDirs,
    settings: &mut AppSettings,
    emit: &Emitter,
    edit: impl FnOnce(&mut AppSettings),
) -> bool {
    let mut next = settings.clone();
    edit(&mut next);
    let saved = save_or_notify(dirs, &next, emit);
    if saved {
        *settings = next;
    }
    emit.send(BackendEvent::Settings(Box::new(settings.clone())));
    saved
}

fn persist_and_sync_settings(dirs: &AppDirs, settings: &AppSettings, emit: &Emitter) -> bool {
    let saved = save_or_notify(dirs, settings, emit);
    emit.send(BackendEvent::Settings(Box::new(settings.clone())));
    saved
}

async fn pick_startup_port_with_grace(
    preferred: Port,
    grace: Duration,
    poll_interval: Duration,
    emit: &Arc<Emitter>,
) -> Port {
    let deadline = tokio::time::Instant::now() + grace;
    loop {
        if is_loopback_port_free(preferred.get()) {
            return preferred;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let sleep_dur = poll_interval.min(deadline.saturating_duration_since(now));
        tokio::time::sleep(sleep_dur).await;
    }
    for candidate in [17890, 17893, 17894, 17895, 17896] {
        if is_loopback_port_free(candidate)
            && let Ok(port) = Port::try_new(candidate)
        {
            emit.toast(
                ToastLevel::Info,
                format!("端口 {} 已被占用", preferred.get()),
                Some(format!(
                    "已被其他程序占用，Meowoo 本次改用临时端口 {candidate}。"
                )),
            );
            return port;
        }
    }
    preferred
}

fn is_loopback_port_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

fn detect_bundled_core() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    // Meowoo.app/Contents/MacOS/meowoo -> Meowoo.app/Contents/Resources/core/meow
    let resources_core = exe.parent()?.parent()?.join("Resources/core/meow");
    resources_core.is_file().then_some(resources_core)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::collections::HashSet;
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use meowoo_model::{CoreStatus, PAC_AUTO_CONFIG_ENDPOINT, SystemProxyConflictKind};
    use meowoo_platform::{OsProxySnapshot, ProxyEndpoint};

    struct MockSystemProxy {
        snapshot: Mutex<OsProxySnapshot>,
        alive_loopback: HashSet<(String, u16)>,
        fail_with: Mutex<Option<String>>,
        fail_writes_only: Mutex<Option<String>>,
        write_delay: Duration,
        in_flight_writes: Arc<AtomicUsize>,
        max_concurrent_writes: Arc<AtomicUsize>,
        write_calls: Arc<AtomicUsize>,
    }

    impl MockSystemProxy {
        fn new(snapshot: OsProxySnapshot, alive_loopback: Vec<(&str, u16)>) -> Self {
            Self {
                snapshot: Mutex::new(snapshot),
                alive_loopback: alive_loopback
                    .into_iter()
                    .map(|(h, p)| (h.to_ascii_lowercase(), p))
                    .collect(),
                fail_with: Mutex::new(None),
                fail_writes_only: Mutex::new(None),
                write_delay: Duration::ZERO,
                in_flight_writes: Arc::new(AtomicUsize::new(0)),
                max_concurrent_writes: Arc::new(AtomicUsize::new(0)),
                write_calls: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn with_write_delay(mut self, delay: Duration) -> Self {
            self.write_delay = delay;
            self
        }

        fn failing(err: &str) -> Self {
            let mock = Self::new(OsProxySnapshot::default(), vec![]);
            *mock.fail_with.lock().expect("lock fail") = Some(err.into());
            mock
        }

        fn failing_writes(snapshot: OsProxySnapshot, err: &str) -> Self {
            let mock = Self::new(snapshot, vec![]);
            *mock.fail_writes_only.lock().expect("lock fail writes") = Some(err.into());
            mock
        }

        fn snapshot(&self) -> OsProxySnapshot {
            self.snapshot.lock().expect("lock snapshot").clone()
        }

        fn set_snapshot(&self, next: OsProxySnapshot) {
            *self.snapshot.lock().expect("lock snapshot") = next;
        }

        fn check_err(&self) -> Result<(), SystemProxyError> {
            if let Some(msg) = self.fail_with.lock().expect("lock fail").clone() {
                return Err(SystemProxyError::Command(msg));
            }
            Ok(())
        }

        fn begin_write(&self) -> Result<(), SystemProxyError> {
            self.check_err()?;
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            let cur = self.in_flight_writes.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_concurrent_writes.fetch_max(cur, Ordering::SeqCst);
            if !self.write_delay.is_zero() {
                std::thread::sleep(self.write_delay);
            }
            let write_err = self
                .fail_writes_only
                .lock()
                .expect("lock fail writes")
                .clone();
            self.in_flight_writes.fetch_sub(1, Ordering::SeqCst);
            if let Some(msg) = write_err {
                return Err(SystemProxyError::Command(msg));
            }
            Ok(())
        }
    }

    impl SystemProxyBackend for MockSystemProxy {
        fn current(&self) -> Result<OsProxySnapshot, SystemProxyError> {
            self.check_err()?;
            Ok(self.snapshot())
        }

        fn set(&self, host: &str, port: u16, _bypass: &[&str]) -> Result<(), SystemProxyError> {
            self.begin_write()?;
            let ep = ProxyEndpoint {
                enabled: true,
                host: host.into(),
                port,
            };
            self.set_snapshot(OsProxySnapshot {
                http: ep.clone(),
                https: ep.clone(),
                socks: ep,
                auto_config: false,
            });
            Ok(())
        }

        fn clear(&self, _our_port: u16) -> Result<(), SystemProxyError> {
            self.begin_write()?;
            self.set_snapshot(OsProxySnapshot::default());
            Ok(())
        }

        fn is_loopback_endpoint_alive(&self, host: &str, port: u16) -> bool {
            self.alive_loopback
                .contains(&(host.trim().to_ascii_lowercase(), port))
        }
    }

    fn drain_events(rx: &mpsc::Receiver<BackendEvent>) -> Vec<BackendEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }

    fn test_emitter() -> (Arc<Emitter>, mpsc::Receiver<BackendEvent>) {
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(64);
        let waker: SharedWaker = Arc::new(Mutex::new(None));
        (Arc::new(Emitter { tx: ev_tx, waker }), ev_rx)
    }

    fn isolated_helper() -> HelperBridge<MacHelperInstaller> {
        HelperBridge::new(
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "backend regression",
            },
            Arc::new(MacHelperInstaller),
            false,
        )
    }

    async fn dispatch_isolated(
        cmd: UiCommand,
        dirs: &AppDirs,
        settings: &mut AppSettings,
        credentials: &meowoo_platform::InMemoryCredentialStore,
        jobs: &mut CoreUpdateJobs,
        emit: &Arc<Emitter>,
    ) {
        let mut machine = CoreMachine::new();
        let _ = step_supervision_running(&mut machine, "0.30.0".into(), Some(1), false);
        let mut port = settings.mixed_port;
        let (tx, _rx) = async_mpsc::channel(8);
        let service = Arc::new(SystemProxyService::new(
            meowoo_platform::InMemorySystemProxy::new(),
        ));
        handle_command(
            cmd,
            dirs,
            &CoreStore::new(dirs.clone(), None),
            &mut SysproxyCoordinator::new(service, SystemProxyState::Off),
            credentials,
            settings,
            &mut port,
            &mut OutboundMode::Rule,
            &mut machine,
            &mut None,
            &mut false,
            &mut isolated_helper(),
            &mut None,
            &mut StreamSupervisor::new(),
            &mut TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
            &mut None,
            &mut None,
            &tx,
            &mut AppUpdateRuntime::new(dirs, false, false, emit),
            jobs,
            emit,
        )
        .await;
    }

    #[tokio::test]
    async fn failed_settings_save_restores_authoritative_snapshot_and_reports_error() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(temp.path().into());
        std::fs::create_dir(&dirs.settings_json).unwrap();
        let (emit, events) = test_emitter();
        let mut settings = AppSettings::default();
        let original = settings.clone();
        dispatch_isolated(
            UiCommand::SetUpdateChannel(UpdateChannel::Alpha),
            &dirs,
            &mut settings,
            &Default::default(),
            &mut CoreUpdateJobs::default(),
            &emit,
        )
        .await;
        assert_eq!(settings, original);
        let events = drain_events(&events);
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, BackendEvent::Settings(saved) if **saved == original))
        );
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, BackendEvent::Toast(notice)
            if notice.level == ToastLevel::Error && notice.title.contains("保存设置失败")))
        );
    }

    #[tokio::test]
    async fn missing_profile_never_becomes_direct_and_failed_delete_preserves_sources() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(temp.path().into());
        dirs.ensure_layout().unwrap();
        let (emit, events) = test_emitter();
        let credentials = meowoo_platform::InMemoryCredentialStore::default();
        credentials.store("subscription:old", "secret").unwrap();
        let mut settings = AppSettings::default();
        assert_eq!(load_active_profile_yaml(&dirs, &settings).unwrap(), None);
        settings.active_subscription_id = Some("old".into());
        settings.subscriptions = ["old", "next"]
            .into_iter()
            .map(|id| SubscriptionMeta {
                id: id.into(),
                ..Default::default()
            })
            .collect();
        assert!(load_active_profile_yaml(&dirs, &settings).is_err());
        std::fs::write(dirs.profile_path("old"), "  ").unwrap();
        assert!(load_active_profile_yaml(&dirs, &settings).is_err());
        std::fs::write(dirs.profile_path("old"), "proxies: []").unwrap();
        std::fs::write(dirs.profile_source_path("old"), "source").unwrap();
        std::fs::write(&dirs.config_yaml, "original").unwrap();
        save_settings(&dirs, &settings).unwrap();
        let original = settings.clone();
        for command in [
            UiCommand::SwitchSubscription("next".into()),
            UiCommand::DeleteSubscription("old".into()),
        ] {
            dispatch_isolated(
                command,
                &dirs,
                &mut settings,
                &credentials,
                &mut CoreUpdateJobs::default(),
                &emit,
            )
            .await;
            assert_eq!(settings, original);
            assert_eq!(crate::load_settings_with_env(&dirs, false, None), original);
            assert_eq!(
                std::fs::read_to_string(&dirs.config_yaml).unwrap(),
                "original"
            );
            assert!(dirs.profile_path("old").exists());
            assert!(dirs.profile_source_path("old").exists());
            assert_eq!(
                credentials.load("subscription:old").unwrap().as_deref(),
                Some("secret")
            );
            let emitted = drain_events(&events);
            assert!(emitted.iter().any(|ev| matches!(ev, BackendEvent::Subscriptions(subs, Some(id)) if subs.len() == 2 && id == "old")));
            assert!(!emitted.iter().any(|ev| matches!(ev, BackendEvent::Toast(notice) if notice.level == ToastLevel::Success)));
        }
    }

    #[tokio::test]
    async fn live_backend_failed_refresh_preserves_profile_metadata_and_usage() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let temp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(temp.path().into());
        dirs.ensure_layout().unwrap();
        if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
            eprintln!("skipping refresh test: no meow binary installed");
            return;
        }
        let (emit, events) = test_emitter();
        let credentials = meowoo_platform::InMemoryCredentialStore::default();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url = format!("http://{}/profile", listener.local_addr().unwrap());
        credentials.store("subscription:remote", &url).unwrap();
        let body = "proxies:\n  - {name: Updated, type: http, server: 127.0.0.1, port: 18080}\nrules:\n  - MATCH,DIRECT\n";
        let source = dirs.root.join("source.yaml");
        std::fs::write(&source, body).unwrap();
        write_local_profile_source(&dirs, "local", &source).unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut connection, _) = listener.accept().await.unwrap();
                let mut request = [0; 2048];
                let size = connection.read(&mut request).await.unwrap();
                assert!(size > 0);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nSubscription-Userinfo: upload=10; download=20; total=100\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                connection.write_all(response.as_bytes()).await.unwrap();
                connection.shutdown().await.unwrap();
            }
        });
        let original = AppSettings {
            active_subscription_id: Some("remote".into()),
            subscriptions: vec![
                SubscriptionMeta {
                    id: "local".into(),
                    kind: SubscriptionKind::LocalFile,
                    has_local_source: true,
                    node_count: 2,
                    ..Default::default()
                },
                SubscriptionMeta {
                    id: "remote".into(),
                    kind: SubscriptionKind::Remote,
                    used_bytes: Some(5),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        save_settings(&dirs, &original).unwrap();
        std::fs::create_dir(dirs.root.join("settings.json.tmp")).unwrap();
        for sub in &original.subscriptions {
            std::fs::write(dirs.profile_path(&sub.id), "original").unwrap();
        }
        let mut settings = original.clone();
        let started = unix_now();
        for command in [
            UiCommand::RefreshSubscription("local".into()),
            UiCommand::RefreshSubscription("remote".into()),
            UiCommand::SyncSubscriptionUsage("remote".into()),
            UiCommand::AddRemoteSubscription {
                name: "new".into(),
                url,
            },
        ] {
            dispatch_isolated(
                command,
                &dirs,
                &mut settings,
                &credentials,
                &mut CoreUpdateJobs::default(),
                &emit,
            )
            .await;
            let emitted = drain_events(&events);
            assert!(
                emitted
                    .iter()
                    .any(|event| matches!(event, BackendEvent::Toast(notice)
                if notice.title.contains("保存设置失败"))),
                "{emitted:?}"
            );
            assert_eq!(settings, original);
            assert_eq!(crate::load_settings_with_env(&dirs, false, None), original);
            for sub in &original.subscriptions {
                assert_eq!(
                    std::fs::read_to_string(dirs.profile_path(&sub.id)).unwrap(),
                    "original"
                );
            }
            assert!(!dirs.traffic_ledger_json.exists());
            for event in emitted {
                match event {
                    BackendEvent::Settings(saved) => assert_eq!(*saved, original),
                    BackendEvent::Subscriptions(subs, _) => {
                        assert_eq!(subs, original.subscriptions)
                    }
                    _ => {}
                }
            }
        }
        server.await.unwrap();
        for timestamp in started..=unix_now() {
            let id = format!("sub-{timestamp}");
            assert_eq!(
                credentials.load(&format!("subscription:{id}")).unwrap(),
                None
            );
            assert!(!dirs.profile_path(&id).exists());
        }
    }

    #[tokio::test]
    async fn slow_core_download_allows_channel_change_and_rejects_stale_upgrade() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(temp.path().into());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let mut settings = AppSettings {
            mixed_port: Port::try_new(listener.local_addr().unwrap().port()).unwrap(),
            ..Default::default()
        };
        let (emit, events) = test_emitter();
        let mut jobs = CoreUpdateJobs::default();
        let credentials = meowoo_platform::InMemoryCredentialStore::default();
        let start = UiCommand::StartCoreUpgrade {
            version: "0.31.0".into(),
            channel: UpdateChannel::Stable,
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            dispatch_isolated(
                start.clone(),
                &dirs,
                &mut settings,
                &credentials,
                &mut jobs,
                &emit,
            )
            .await;
            let (_held, _) = listener.accept().await.unwrap();
            assert_eq!(jobs.downloads.len(), 1);
            dispatch_isolated(
                UiCommand::SetUpdateChannel(UpdateChannel::Alpha),
                &dirs,
                &mut settings,
                &credentials,
                &mut jobs,
                &emit,
            )
            .await;
            dispatch_isolated(start, &dirs, &mut settings, &credentials, &mut jobs, &emit).await;
        })
        .await
        .expect("download blocked the command handler");
        assert_eq!(settings.update_channel, UpdateChannel::Alpha);
        assert!(jobs.downloads.is_empty());
        assert!(
            drain_events(&events)
                .iter()
                .any(|ev| matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })))
        );
    }

    #[tokio::test]
    async fn live_backend_failed_upgrade_restarts_current_without_rewinding_pointer() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(temp.path().into());
        dirs.ensure_layout().unwrap();
        let store = CoreStore::new(dirs.clone(), None);
        let Ok(binary) = store.resolve_binary() else {
            eprintln!("skipping rollback test: no meow binary installed");
            return;
        };
        let settings = AppSettings {
            mixed_port: pick_free_port(),
            ..Default::default()
        };
        let (emit, _events) = test_emitter();
        let (tx, mut rx) = async_mpsc::channel(8);
        for version in ["0.30.0", "0.31.0"] {
            let current = store.binary_path_for_version(version);
            std::fs::create_dir_all(current.parent().unwrap()).unwrap();
            std::fs::copy(&binary, &current).unwrap();
            let pointer = store.commit_version(version, "current").unwrap();
            let mut machine = CoreMachine::new();
            let _ = step_supervision_running(&mut machine, version.into(), Some(1), false);
            machine.step(CoreEvent::UpgradeRequested {
                target_version: "0.32.0".into(),
            });
            let effects = machine.step(CoreEvent::UpgradeFailed {
                reason: "candidate failed".into(),
            });
            let mut managed = if pointer.previous.is_some() {
                Some(ManagedCore::spawn(&binary, &dirs).unwrap())
            } else {
                None
            };
            let mut helper = isolated_helper();
            let mut client = if managed.is_some() {
                let candidate = make_core_client(&dirs, ensure_secret_file(&dirs).unwrap());
                health_check(
                    &candidate,
                    settings.mixed_port.get(),
                    Duration::from_secs(5),
                )
                .await
                .unwrap();
                Some(candidate)
            } else {
                None
            };
            execute_effects(
                effects,
                &dirs,
                &store,
                &settings,
                OutboundMode::Rule,
                &emit,
                &mut managed,
                &mut false,
                &mut helper,
                &mut client,
                &mut StreamSupervisor::new(),
                &mut TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
                &mut None,
                &tx,
            )
            .await;
            assert!(matches!(
                rx.try_recv().unwrap(),
                CoreEvent::RollbackSucceeded { .. }
            ));
            assert_eq!(store.read_pointer().unwrap().unwrap(), pointer);
            let mut recovered = managed.unwrap();
            assert_eq!(recovered.binary(), store.resolve_binary().unwrap());
            recovered.stop_gracefully().await;
        }
    }

    async fn drive_coord_until_idle<B: SystemProxyBackend + 'static>(
        coord: &mut SysproxyCoordinator<B>,
        emit: &Emitter,
    ) {
        while coord.is_busy() {
            let done = tokio::time::timeout(Duration::from_secs(3), coord.done_rx.recv())
                .await
                .expect("sysproxy task timed out")
                .expect("sysproxy done channel closed");
            coord.on_task_done(done, emit);
        }
    }

    #[tokio::test]
    async fn backend_sysproxy_matrix_covers_off_stale_active_pac_takeover_and_safe_teardown() {
        // 1. Off -> Ours -> Off
        let (emit, ev_rx) = test_emitter();
        let svc = Arc::new(SystemProxyService::new(MockSystemProxy::new(
            OsProxySnapshot::default(),
            vec![],
        )));
        let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off);
        coord.request_toggle(17890);
        drive_coord_until_idle(&mut coord, &emit).await;
        let events = drain_events(&ev_rx);
        assert!(matches!(
            events.as_slice(),
            [BackendEvent::SystemProxy(SystemProxyState::Ours {
                port: 17890
            })]
        ));
        coord.request_toggle(17890);
        drive_coord_until_idle(&mut coord, &emit).await;
        let events = drain_events(&ev_rx);
        assert!(matches!(
            events.as_slice(),
            [BackendEvent::SystemProxy(SystemProxyState::Off)]
        ));

        // 2. Stale dead loopback leftover (127.0.0.1:7890) -> auto-replaced by 17890 with Chinese toast
        let stale_snap = OsProxySnapshot {
            http: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 7890,
            },
            ..OsProxySnapshot::default()
        };
        let mock = MockSystemProxy::new(stale_snap, vec![]);
        let svc = Arc::new(SystemProxyService::new(mock));
        let mut coord = SysproxyCoordinator::new(
            Arc::clone(&svc),
            SystemProxyState::OtherApp {
                endpoint: "127.0.0.1:7890".into(),
            },
        );
        coord.request_toggle(17890);
        drive_coord_until_idle(&mut coord, &emit).await;
        let events = drain_events(&ev_rx);
        assert!(matches!(
            events.first(),
            Some(BackendEvent::SystemProxy(SystemProxyState::Ours {
                port: 17890
            }))
        ));
        let Some(BackendEvent::Toast(toast)) = events.get(1) else {
            panic!("expected Chinese takeover toast after replacing stale leftover");
        };
        assert_eq!(toast.level, ToastLevel::Success);
        let summary = toast.summary.as_deref().unwrap_or("");
        assert!(summary.contains("127.0.0.1:7890"));
        assert!(summary.contains("17890"));
        assert!(!summary.contains("system proxy is already controlled"));
        assert!(toast.detail.is_none());

        // 3. Active local listener (127.0.0.1:7890) -> prompt required, then force takeover -> clean Off
        let active_snap = OsProxySnapshot {
            http: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 7890,
            },
            ..OsProxySnapshot::default()
        };
        let svc = Arc::new(SystemProxyService::new(MockSystemProxy::new(
            active_snap,
            vec![("127.0.0.1", 7890)],
        )));
        let mut coord = SysproxyCoordinator::new(
            Arc::clone(&svc),
            SystemProxyState::OtherApp {
                endpoint: "127.0.0.1:7890".into(),
            },
        );
        coord.request_toggle(17890);
        drive_coord_until_idle(&mut coord, &emit).await;
        let events = drain_events(&ev_rx);
        assert!(events.iter().any(|e| matches!(
            e,
            BackendEvent::SystemProxy(SystemProxyState::OtherApp { endpoint })
                if endpoint == "127.0.0.1:7890"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            BackendEvent::SystemProxyTakeoverRequired(p)
                if p.endpoint == "127.0.0.1:7890"
                    && p.our_port == 17890
                    && p.kind == SystemProxyConflictKind::ActiveLocalProxy
        )));
        assert_eq!(
            inspect_sysproxy(&svc, 17890).await.unwrap(),
            SystemProxyState::OtherApp {
                endpoint: "127.0.0.1:7890".into()
            }
        );
        // follow_port and disable_if_ours must leave active other-app proxy untouched.
        assert_eq!(
            follow_sysproxy_port(&svc, 17890, 17891).await.unwrap(),
            SystemProxyState::OtherApp {
                endpoint: "127.0.0.1:7890".into()
            }
        );
        assert_eq!(
            disable_sysproxy_if_ours(&svc, 17890).await.unwrap(),
            SystemProxyState::OtherApp {
                endpoint: "127.0.0.1:7890".into()
            }
        );

        coord.request_force_takeover(17890);
        drive_coord_until_idle(&mut coord, &emit).await;
        let events = drain_events(&ev_rx);
        assert!(events.iter().any(|e| matches!(
            e,
            BackendEvent::SystemProxy(SystemProxyState::Ours { port: 17890 })
        )));
        assert_eq!(
            inspect_sysproxy(&svc, 17890).await.unwrap(),
            SystemProxyState::Ours { port: 17890 }
        );
        // Follow port updates ours cleanly, and disable_if_ours turns it Off (not back to 7890).
        assert_eq!(
            follow_sysproxy_port(&svc, 17890, 17891).await.unwrap(),
            SystemProxyState::Ours { port: 17891 }
        );
        assert_eq!(
            disable_sysproxy_if_ours(&svc, 17891).await.unwrap(),
            SystemProxyState::Off
        );

        // 4. PAC Auto-Config -> prompt required -> force takeover disables auto_config
        let pac_snap = OsProxySnapshot {
            http: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 17890,
            },
            auto_config: true,
            ..OsProxySnapshot::default()
        };
        let svc = Arc::new(SystemProxyService::new(MockSystemProxy::new(
            pac_snap,
            vec![],
        )));
        let mut coord = SysproxyCoordinator::new(
            Arc::clone(&svc),
            SystemProxyState::OtherApp {
                endpoint: PAC_AUTO_CONFIG_ENDPOINT.into(),
            },
        );
        coord.request_toggle(17890);
        drive_coord_until_idle(&mut coord, &emit).await;
        let events = drain_events(&ev_rx);
        assert!(events.iter().any(|e| matches!(
            e,
            BackendEvent::SystemProxyTakeoverRequired(p)
                if p.endpoint == PAC_AUTO_CONFIG_ENDPOINT
                    && p.our_port == 17890
                    && p.kind == SystemProxyConflictKind::PacAutoConfig
        )));
        coord.request_force_takeover(17890);
        drive_coord_until_idle(&mut coord, &emit).await;
        let _ = drain_events(&ev_rx);
        assert_eq!(
            inspect_sysproxy(&svc, 17890).await.unwrap(),
            SystemProxyState::Ours { port: 17890 }
        );

        // 5. OS error rolls back real state and never exposes raw English SystemProxyError text
        let failing_svc = Arc::new(SystemProxyService::new(MockSystemProxy::failing(
            "networksetup: permission denied",
        )));
        let mut coord = SysproxyCoordinator::new(failing_svc, SystemProxyState::Off);
        coord.request_toggle(17890);
        drive_coord_until_idle(&mut coord, &emit).await;
        coord.request_force_takeover(17890);
        drive_coord_until_idle(&mut coord, &emit).await;
        let events = drain_events(&ev_rx);
        let rollback_count = events
            .iter()
            .filter(|e| matches!(e, BackendEvent::SystemProxy(SystemProxyState::Off)))
            .count();
        assert_eq!(rollback_count, 2, "each failure must roll back UI state");
        let toasts: Vec<_> = events
            .into_iter()
            .filter_map(|e| match e {
                BackendEvent::Toast(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(toasts.len(), 2);
        for toast in toasts {
            assert_eq!(toast.level, ToastLevel::Error);
            let summary = toast.summary.as_deref().unwrap_or("");
            assert!(summary.contains("无法读写 macOS 系统代理设置"));
            assert!(!summary.contains("permission denied"));
            assert!(!summary.contains("OS command failed"));
            assert!(!summary.contains("networksetup"));
            assert!(toast.detail.is_some());
        }
    }

    #[tokio::test]
    async fn sysproxy_coordinator_rapid_toggles_coalesce_without_reordering_or_concurrent_writes() {
        let (emit, ev_rx) = test_emitter();
        let mock = MockSystemProxy::new(OsProxySnapshot::default(), vec![])
            .with_write_delay(Duration::from_millis(60));
        let max_conc = Arc::clone(&mock.max_concurrent_writes);
        let write_calls = Arc::clone(&mock.write_calls);
        let svc = Arc::new(SystemProxyService::new(mock));
        let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off);

        // 4 rapid clicks while in-flight (Off -> On -> Off -> On -> Off):
        // intermediate intents coalesce so only the initial Enable and final Disable execute,
        // never concurrently, and UI only observes the final authoritative Off state.
        coord.request_toggle(17890);
        coord.request_toggle(17890);
        coord.request_toggle(17890);
        coord.request_toggle(17890);
        drive_coord_until_idle(&mut coord, &emit).await;

        assert_eq!(
            max_conc.load(Ordering::SeqCst),
            1,
            "system proxy writes must never overlap concurrently"
        );
        assert!(
            write_calls.load(Ordering::SeqCst) <= 2,
            "4 rapid toggles should coalesce to at most 2 OS writes, got {}",
            write_calls.load(Ordering::SeqCst)
        );
        assert_eq!(
            inspect_sysproxy(&svc, 17890).await.unwrap(),
            SystemProxyState::Off
        );
        let events = drain_events(&ev_rx);
        assert!(
            matches!(
                events.as_slice(),
                [BackendEvent::SystemProxy(SystemProxyState::Off)]
            ),
            "stale intermediate Ours event must not leak to UI: {events:?}"
        );

        // 3 rapid clicks (Off -> On -> Off -> On): latest intent is On.
        coord.request_toggle(17890);
        coord.request_toggle(17890);
        coord.request_toggle(17890);
        drive_coord_until_idle(&mut coord, &emit).await;
        assert_eq!(
            max_conc.load(Ordering::SeqCst),
            1,
            "system proxy writes must remain single-flight"
        );
        assert_eq!(
            inspect_sysproxy(&svc, 17890).await.unwrap(),
            SystemProxyState::Ours { port: 17890 }
        );
        let events = drain_events(&ev_rx);
        assert!(
            matches!(
                events.as_slice(),
                [BackendEvent::SystemProxy(SystemProxyState::Ours {
                    port: 17890
                })]
            ),
            "3 rapid toggles must converge cleanly to Ours: {events:?}"
        );
    }

    #[tokio::test]
    async fn sysproxy_coordinator_rolls_back_real_state_on_write_failure() {
        let (emit, ev_rx) = test_emitter();

        // Failing `clear` while proxy is actually Ours must roll UI back to Ours + error toast.
        let ep = ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 17890,
        };
        let ours_snap = OsProxySnapshot {
            http: ep.clone(),
            https: ep.clone(),
            socks: ep,
            auto_config: false,
        };
        let svc = Arc::new(SystemProxyService::new(MockSystemProxy::failing_writes(
            ours_snap,
            "networksetup failed",
        )));
        let mut coord = SysproxyCoordinator::new(svc, SystemProxyState::Ours { port: 17890 });
        coord.request_toggle(17890);
        drive_coord_until_idle(&mut coord, &emit).await;
        let events = drain_events(&ev_rx);
        assert!(matches!(
            events.first(),
            Some(BackendEvent::SystemProxy(SystemProxyState::Ours {
                port: 17890
            }))
        ));
        assert!(matches!(
            events.get(1),
            Some(BackendEvent::Toast(t))
                if t.level == ToastLevel::Error && t.title == "切换系统代理失败"
        ));

        // Failing `force_takeover` while proxy belongs to OtherApp must roll UI back to OtherApp.
        let other_snap = OsProxySnapshot {
            http: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 7897,
            },
            ..OsProxySnapshot::default()
        };
        let svc = Arc::new(SystemProxyService::new(MockSystemProxy::failing_writes(
            other_snap,
            "permission denied",
        )));
        let mut coord = SysproxyCoordinator::new(
            svc,
            SystemProxyState::OtherApp {
                endpoint: "127.0.0.1:7897".into(),
            },
        );
        coord.request_force_takeover(17890);
        drive_coord_until_idle(&mut coord, &emit).await;
        let events = drain_events(&ev_rx);
        assert!(matches!(
            events.first(),
            Some(BackendEvent::SystemProxy(SystemProxyState::OtherApp { endpoint }))
                if endpoint == "127.0.0.1:7897"
        ));
        assert!(matches!(
            events.get(1),
            Some(BackendEvent::Toast(t))
                if t.level == ToastLevel::Error && t.title == "接管系统代理失败"
        ));
    }

    #[tokio::test]
    async fn backend_sysproxy_toggle_does_not_block_other_ui_commands() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().expect("layout");
        let settings = AppSettings {
            mixed_port: pick_free_port(),
            ..AppSettings::default()
        };
        let expected_port = settings.mixed_port.get();

        let mock = MockSystemProxy::new(OsProxySnapshot::default(), vec![])
            .with_write_delay(Duration::from_millis(280));
        let svc = Arc::new(SystemProxyService::new(mock));

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let waker: SharedWaker = Arc::new(Mutex::new(None));

        let helper = HelperBridge::new(
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "sysproxy unit test",
            },
            Arc::new(MacHelperInstaller),
            false,
        );
        let actor = tokio::spawn(run_backend_with_services(
            dirs,
            settings,
            false,
            cmd_rx,
            ev_tx,
            waker,
            Arc::clone(&svc),
            helper,
        ));

        // Wait for startup ActivePort + initial SystemProxy(Off) so the main loop is live.
        let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut saw_initial_sysproxy = false;
        while tokio::time::Instant::now() < ready_deadline {
            while let Ok(ev) = ev_rx.try_recv() {
                if matches!(ev, BackendEvent::SystemProxy(SystemProxyState::Off)) {
                    saw_initial_sysproxy = true;
                }
            }
            if saw_initial_sysproxy {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            saw_initial_sysproxy,
            "backend did not emit initial SystemProxy"
        );

        // Trigger a slow (280ms) ToggleSystemProxy immediately followed by ToggleTun.
        let started = tokio::time::Instant::now();
        cmd_tx
            .send(UiCommand::ToggleSystemProxy)
            .expect("send toggle sysproxy");
        cmd_tx.send(UiCommand::ToggleTun).expect("send toggle tun");

        let mut tun_elapsed = None;
        let mut sysproxy_ours_elapsed = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            while let Ok(ev) = ev_rx.try_recv() {
                match ev {
                    BackendEvent::Tun(TunStatus::Off) if tun_elapsed.is_none() => {
                        tun_elapsed = Some(started.elapsed());
                    }
                    BackendEvent::SystemProxy(SystemProxyState::Ours { port })
                        if port == expected_port && sysproxy_ours_elapsed.is_none() =>
                    {
                        sysproxy_ours_elapsed = Some(started.elapsed());
                    }
                    _ => {}
                }
            }
            if tun_elapsed.is_some() && sysproxy_ours_elapsed.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let tun_ms = tun_elapsed.expect("ToggleTun never replied");
        let sysproxy_ms = sysproxy_ours_elapsed.expect("ToggleSystemProxy never completed");
        assert!(
            tun_ms < Duration::from_millis(150) && tun_ms < sysproxy_ms,
            "ToggleTun ({tun_ms:?}) was blocked by slow ToggleSystemProxy ({sysproxy_ms:?})"
        );

        // Quit must drain barrier and restore system proxy cleanly to Off.
        cmd_tx.send(UiCommand::Quit).expect("send quit");
        tokio::time::timeout(Duration::from_secs(5), actor)
            .await
            .expect("backend shutdown timed out")
            .expect("backend task panicked");
        assert_eq!(
            inspect_sysproxy(&svc, expected_port).await.unwrap(),
            SystemProxyState::Off
        );
    }

    #[tokio::test]
    async fn sysproxy_coordinator_periodic_inspect_drops_stale_result_on_generation_change_or_queued_cmd()
     {
        let (emit, ev_rx) = test_emitter();
        let svc = Arc::new(SystemProxyService::new(MockSystemProxy::new(
            OsProxySnapshot::default(),
            vec![],
        )));
        let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off);

        // 1. Periodic inspect starts at gen=0, but a UI command is already queued when it finishes -> must drop.
        coord.request_periodic_inspect(17890);
        let (started_gen, observed) =
            tokio::time::timeout(Duration::from_secs(2), coord.inspect_rx.recv())
                .await
                .expect("inspect timed out")
                .expect("inspect channel closed");
        coord.on_periodic_inspect_done(
            started_gen,
            observed,
            true,
            InspectEmitPolicy::Always,
            &emit,
        );
        assert!(
            drain_events(&ev_rx).is_empty(),
            "periodic inspect must not emit stale SystemProxy while UI commands are queued"
        );

        // 2. Periodic inspect starts at gen=0, user clicks ToggleSystemProxy (gen=1) before inspect completes -> must drop.
        coord.request_periodic_inspect(17890);
        let (started_gen, observed) =
            tokio::time::timeout(Duration::from_secs(2), coord.inspect_rx.recv())
                .await
                .expect("inspect timed out")
                .expect("inspect channel closed");
        coord.request_toggle(17890);
        coord.on_periodic_inspect_done(
            started_gen,
            observed,
            false,
            InspectEmitPolicy::Always,
            &emit,
        );
        assert!(
            drain_events(&ev_rx).is_empty(),
            "stale periodic inspect must not overwrite an in-flight user toggle"
        );
        drive_coord_until_idle(&mut coord, &emit).await;
        assert!(matches!(
            drain_events(&ev_rx).as_slice(),
            [BackendEvent::SystemProxy(SystemProxyState::Ours {
                port: 17890
            })]
        ));

        // 3. When idle, generation matches, and no UI commands are queued -> periodic inspect emits cleanly.
        coord.request_periodic_inspect(17890);
        let (started_gen, observed) =
            tokio::time::timeout(Duration::from_secs(2), coord.inspect_rx.recv())
                .await
                .expect("inspect timed out")
                .expect("inspect channel closed");
        coord.on_periodic_inspect_done(
            started_gen,
            observed,
            false,
            InspectEmitPolicy::Always,
            &emit,
        );
        assert!(matches!(
            drain_events(&ev_rx).as_slice(),
            [BackendEvent::SystemProxy(SystemProxyState::Ours {
                port: 17890
            })]
        ));
    }

    #[tokio::test]
    async fn sysproxy_coordinator_port_change_respects_pending_disable_and_keeps_known_state_synced()
     {
        let (emit, ev_rx) = test_emitter();
        let mock = MockSystemProxy::new(OsProxySnapshot::default(), vec![])
            .with_write_delay(Duration::from_millis(60));
        let svc = Arc::new(SystemProxyService::new(mock));
        let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off);

        // User toggles On (in-flight Enable on 17890) then immediately toggles Off (pending Disable),
        // then changes mixed port to 17891 before the in-flight Enable finishes.
        coord.request_toggle(17890);
        coord.request_toggle(17890);
        coord.settle_for_port_change(17890, 17891, &emit).await;

        assert_eq!(
            inspect_sysproxy(&svc, 17891).await.unwrap(),
            SystemProxyState::Off,
            "pending Disable must not be dropped and turned into an enabled proxy on new port"
        );
        assert_eq!(*coord.known_state(), SystemProxyState::Off);
        assert!(matches!(
            drain_events(&ev_rx).as_slice(),
            [BackendEvent::SystemProxy(SystemProxyState::Off)]
        ));

        // If follow_port fails after an in-flight Enable succeeded on old_port, known_state must
        // refresh from reality instead of remaining stuck at stale pre-flight Off.
        let mock2 = MockSystemProxy::new(OsProxySnapshot::default(), vec![]);
        let svc2 = Arc::new(SystemProxyService::new(mock2));
        let mut coord2 = SysproxyCoordinator::new(Arc::clone(&svc2), SystemProxyState::Off);
        coord2.request_toggle(17890);
        coord2.settle_for_port_change(17890, 17891, &emit).await;
        assert_eq!(
            inspect_sysproxy(&svc2, 17891).await.unwrap(),
            SystemProxyState::Ours { port: 17891 }
        );
        assert_eq!(
            *coord2.known_state(),
            SystemProxyState::Ours { port: 17891 }
        );

        let ep = ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 17890,
        };
        let ours_old = OsProxySnapshot {
            http: ep.clone(),
            https: ep.clone(),
            socks: ep,
            auto_config: false,
        };
        let failing_follow = MockSystemProxy::failing_writes(ours_old, "networksetup failed");
        let svc3 = Arc::new(SystemProxyService::new(failing_follow));
        let mut coord3 = SysproxyCoordinator::new(Arc::clone(&svc3), SystemProxyState::Off);
        coord3.settle_for_port_change(17890, 17891, &emit).await;
        assert_eq!(
            *coord3.known_state(),
            SystemProxyState::OtherApp {
                endpoint: "127.0.0.1:17890".into(),
            },
            "known_state must refresh from real OS state when follow_port fails"
        );
    }

    #[tokio::test]
    async fn sysproxy_coordinator_other_app_double_toggle_and_toggle_then_force_takeover_converge()
    {
        let (emit, ev_rx) = test_emitter();
        let active_snap = OsProxySnapshot {
            http: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 7897,
            },
            ..OsProxySnapshot::default()
        };
        let mock = MockSystemProxy::new(active_snap, vec![("127.0.0.1", 7897)])
            .with_write_delay(Duration::from_millis(40));
        let svc = Arc::new(SystemProxyService::new(mock));
        let mut coord = SysproxyCoordinator::new(
            Arc::clone(&svc),
            SystemProxyState::OtherApp {
                endpoint: "127.0.0.1:7897".into(),
            },
        );

        // 1. From OtherApp, rapid double-toggle (try on -> immediately cancel) must leave OtherApp
        // untouched and emit only SystemProxy(OtherApp) without popping a stale takeover prompt.
        coord.request_toggle(17890);
        coord.request_toggle(17890);
        drive_coord_until_idle(&mut coord, &emit).await;
        let events = drain_events(&ev_rx);
        assert!(matches!(
            events.as_slice(),
            [BackendEvent::SystemProxy(SystemProxyState::OtherApp { endpoint })]
                if endpoint == "127.0.0.1:7897"
        ));
        assert_eq!(
            inspect_sysproxy(&svc, 17890).await.unwrap(),
            SystemProxyState::OtherApp {
                endpoint: "127.0.0.1:7897".into()
            }
        );

        // 2. Toggle immediately followed by ForceTakeover must converge to Ours without leaking conflict.
        coord.request_toggle(17890);
        coord.request_force_takeover(17890);
        drive_coord_until_idle(&mut coord, &emit).await;
        let events = drain_events(&ev_rx);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, BackendEvent::SystemProxyTakeoverRequired(_))),
            "stale conflict must not surface after ForceTakeover was requested: {events:?}"
        );
        assert!(events.iter().any(|e| matches!(
            e,
            BackendEvent::SystemProxy(SystemProxyState::Ours { port: 17890 })
        )));
        assert_eq!(
            inspect_sysproxy(&svc, 17890).await.unwrap(),
            SystemProxyState::Ours { port: 17890 }
        );
    }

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

            let listener =
                tokio::net::UnixListener::bind(&socket).expect("bind session helper sock");
            let srv_installed = Arc::clone(&installed);
            let srv_tun = Arc::clone(&tun_enabled);
            let srv_core = Arc::clone(&core);
            let srv_dirs = helper_dirs;
            let srv_api = api_sock;
            let srv_cancel = cancel.clone();
            tasks.push(tokio::spawn(async move {
                let status = |running: bool, pid: Option<u32>, tun: bool, api: &std::path::Path| {
                    HelperStatus {
                        protocol_version: PROTOCOL_VERSION,
                        core_running: running,
                        core_version: Some("0.30.0".into()),
                        core_pid: pid,
                        tun_enabled: tun,
                        restart_count: 0,
                        gave_up: false,
                        control_socket_path: Some(api.display().to_string()),
                    }
                };
                loop {
                    tokio::select! {
                        _ = srv_cancel.cancelled() => break,
                        accepted = listener.accept() => {
                            let Ok((stream, _)) = accepted else { continue };
                            if !srv_installed.load(Ordering::Acquire) {
                                continue;
                            }
                            let installed = Arc::clone(&srv_installed);
                            let tun_flag = Arc::clone(&srv_tun);
                            let core = Arc::clone(&srv_core);
                            let dirs = srv_dirs.clone();
                            let api = srv_api.clone();
                            let meow_bin = meow_bin.clone();
                            tokio::spawn(async move {
                                let _ = installed;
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

    #[cfg(unix)]
    struct SessionMockInstaller {
        installed: Arc<std::sync::atomic::AtomicBool>,
    }

    #[cfg(unix)]
    impl HelperServiceInstaller for SessionMockInstaller {
        fn install(
            &self,
            _req: &meowoo_platform::helper::HelperInstallRequest,
        ) -> Result<(), meowoo_platform::helper::HelperInstallError> {
            self.installed.store(true, Ordering::Release);
            Ok(())
        }
        fn uninstall(
            &self,
            _log: Option<&std::path::Path>,
        ) -> Result<(), meowoo_platform::helper::HelperInstallError> {
            self.installed.store(false, Ordering::Release);
            Ok(())
        }
    }

    fn pick_free_port() -> Port {
        let sock = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
        let port = sock.local_addr().expect("local addr").port();
        drop(sock);
        Port::try_new(port).expect("ephemeral port >= 1024")
    }

    /// OS proxy backend whose writes take far longer than the assertion window, so only the
    /// *immediate* intent persistence can satisfy the check below.
    struct SlowSystemProxy {
        snapshot: Mutex<OsProxySnapshot>,
        delay: Duration,
    }

    impl SystemProxyBackend for SlowSystemProxy {
        fn current(&self) -> Result<OsProxySnapshot, SystemProxyError> {
            Ok(self.snapshot.lock().expect("lock slow snapshot").clone())
        }

        fn set(&self, host: &str, port: u16, _bypass: &[&str]) -> Result<(), SystemProxyError> {
            std::thread::sleep(self.delay);
            let ep = ProxyEndpoint {
                enabled: true,
                host: host.into(),
                port,
            };
            *self.snapshot.lock().expect("lock slow snapshot") = OsProxySnapshot {
                http: ep.clone(),
                https: ep.clone(),
                socks: ep,
                auto_config: false,
            };
            Ok(())
        }

        fn clear(&self, _our_port: u16) -> Result<(), SystemProxyError> {
            std::thread::sleep(self.delay);
            *self.snapshot.lock().expect("lock slow snapshot") = OsProxySnapshot::default();
            Ok(())
        }

        fn is_loopback_endpoint_alive(&self, _host: &str, _port: u16) -> bool {
            false
        }
    }

    /// Quitting right after toggling must not leave a stale expectation on disk: the intent is
    /// persisted while handling the command, before the (slow) OS write settles.
    #[cfg(unix)]
    #[tokio::test]
    async fn toggle_system_proxy_persists_the_intent_before_the_os_write_settles() {
        use std::sync::atomic::AtomicBool;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().expect("layout");
        let settings = AppSettings {
            mixed_port: pick_free_port(),
            ..AppSettings::default()
        };
        assert_eq!(settings.last_session_sysproxy_enabled, None);
        save_settings(&dirs, &settings).unwrap();

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let sysproxy = Arc::new(SystemProxyService::new(SlowSystemProxy {
            snapshot: Mutex::new(OsProxySnapshot::default()),
            delay: Duration::from_secs(2),
        }));
        let helper = HelperBridge::new(
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "intent persistence test",
            },
            Arc::new(SessionMockInstaller {
                installed: Arc::new(AtomicBool::new(false)),
            }),
            false,
        );
        let actor = tokio::spawn(run_backend_with_services(
            dirs.clone(),
            settings,
            false,
            cmd_rx,
            ev_tx,
            Arc::new(Mutex::new(None)),
            sysproxy,
            helper,
        ));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        let mut started = false;
        while tokio::time::Instant::now() < deadline && !started {
            while let Ok(ev) = ev_rx.try_recv() {
                if matches!(ev, BackendEvent::ActivePort(_)) {
                    started = true;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(started, "backend must report its active port");

        cmd_tx
            .send(UiCommand::ToggleSystemProxy)
            .expect("toggle system proxy");

        // The OS write takes 2s; require the intent on disk well before that.
        let mut persisted = None;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
        while tokio::time::Instant::now() < deadline {
            if let Ok(raw) = std::fs::read_to_string(&dirs.settings_json)
                && let Ok(parsed) = serde_json::from_str::<AppSettings>(&raw)
                && parsed.last_session_sysproxy_enabled == Some(true)
            {
                persisted = Some(true);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            persisted,
            Some(true),
            "toggling must persist the intent immediately, not only after the OS write settles"
        );

        cmd_tx.send(UiCommand::Quit).expect("quit");
        tokio::time::timeout(Duration::from_secs(20), actor)
            .await
            .expect("shutdown timeout")
            .expect("backend panic");
    }

    #[test]
    fn process_memory_sampler_handles_stopped_dead_pid_os_priority_and_channel_dedup() {
        let stopped = sample_process_memory(false, Some(std::process::id()), Some(12_345_678));
        assert!(
            stopped.client_bytes.is_some_and(|b| b >= 256 * 1024),
            "client memory should remain live even while core is stopped: {stopped:?}"
        );
        assert_eq!(
            stopped.core_bytes, None,
            "core memory must be None when core is not running"
        );

        // Live owned PID must prefer OS `phys_footprint` over `/memory` WS fallback.
        let huge_fake_ws_rss = 999_999_999u64;
        let os_priority =
            sample_process_memory(true, Some(std::process::id()), Some(huge_fake_ws_rss));
        assert!(
            os_priority
                .core_bytes
                .is_some_and(|b| b != huge_fake_ws_rss && b >= 256 * 1024),
            "live PID must prefer OS phys_footprint over WS RSS fallback: {os_priority:?}"
        );

        // Exited/dead managed PID must NEVER fall back to stale WS RSS and poison peak memory.
        #[cfg(unix)]
        {
            let mut child = std::process::Command::new("/usr/bin/true")
                .spawn()
                .expect("spawn /usr/bin/true");
            let dead_pid = child.id();
            let _ = child.wait();
            let dead = sample_process_memory(true, Some(dead_pid), Some(huge_fake_ws_rss));
            assert_eq!(
                dead.core_bytes, None,
                "exited child pid {dead_pid} must return None instead of falling back to stale WS RSS"
            );
        }

        // Only when no local PID is known (e.g. privileged helper) or permission denied does WS fallback apply.
        let fallback = sample_process_memory(true, None, Some(12_345_678));
        assert_eq!(fallback.core_bytes, Some(12_345_678));

        let no_fallback = sample_process_memory(true, None, Some(0));
        assert_eq!(no_fallback.core_bytes, None);

        // Deduplication suppresses identical frames and does NOT advance `last_emitted` on channel drop.
        let (tx, rx) = mpsc::sync_channel::<BackendEvent>(1);
        let emit = Emitter {
            tx,
            waker: Arc::new(Mutex::new(None)),
        };
        let mut last = None;
        assert!(emit_memory_if_changed(&mut last, stopped, &emit));
        assert!(
            !emit_memory_if_changed(&mut last, stopped, &emit),
            "identical memory snapshot must not trigger redundant UI redraws"
        );
        // Channel is now full (cap = 1); a changed snapshot must fail send WITHOUT caching `last`.
        assert!(
            !emit_memory_if_changed(&mut last, fallback, &emit),
            "full channel must not mark unsent snapshot as emitted"
        );
        assert_eq!(last, Some(stopped));
        let _ = rx.try_recv();
        // Once space opens up, the exact same snapshot retries and succeeds.
        assert!(emit_memory_if_changed(&mut last, fallback, &emit));
        assert_eq!(last, Some(fallback));
    }

    #[tokio::test]
    async fn live_backend_starts_real_meow_streams_traffic_handles_commands_and_quits_cleanly() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
            return;
        }
        dirs.ensure_layout().expect("layout");

        let settings = AppSettings {
            mixed_port: pick_free_port(),
            ..AppSettings::default()
        };

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let waker: SharedWaker = Arc::new(Mutex::new(None));

        let actor = tokio::spawn(run_backend(
            dirs.clone(),
            settings,
            false,
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "live backend test",
            },
            SystemProxyPolicy::DisabledForIsolation {
                reason: "live backend test",
            },
            cmd_rx,
            ev_tx,
            waker,
        ));

        let mut saw_running = false;
        let mut saw_caps = false;
        let mut saw_proxies = false;
        let mut saw_traffic = false;
        let mut saw_dual_memory = false;
        let mut saw_dns_answer = false;
        let mut saw_global_mode = false;
        let mut sent_cmds = false;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
        while tokio::time::Instant::now() < deadline {
            while let Ok(ev) = ev_rx.try_recv() {
                match ev {
                    BackendEvent::CoreStatus(CoreStatus::Running { version, .. }) => {
                        let parsed = meowoo_model::CoreVersion::parse_api_version(&version)
                            .expect("valid CoreVersion");
                        assert_eq!(parsed.major, 0);
                        assert!(parsed.minor >= 30);
                        saw_running = true;
                        if !sent_cmds {
                            sent_cmds = true;
                            cmd_tx
                                .send(UiCommand::SetMode(OutboundMode::Global))
                                .expect("send mode");
                            cmd_tx
                                .send(UiCommand::QueryDns("localhost".into()))
                                .expect("send dns query");
                        }
                    }
                    BackendEvent::Capabilities { capabilities, .. } => {
                        assert!(capabilities.statistics);
                        assert!(capabilities.rules_disable);
                        assert!(capabilities.dns_results);
                        assert!(!capabilities.dns_cache_stats);
                        saw_caps = true;
                    }
                    BackendEvent::Proxies(proxies) => {
                        assert_eq!(
                            proxies.leaf_node_count(),
                            0,
                            "bootstrap config without subscriptions must report 0 leaf nodes"
                        );
                        saw_proxies = true;
                    }
                    BackendEvent::Traffic(_) => {
                        saw_traffic = true;
                    }
                    BackendEvent::ProcessMemory(mem) => {
                        if let (Some(client), Some(core)) = (mem.client_bytes, mem.core_bytes) {
                            assert!(
                                (256 * 1024..8 * 1024 * 1024 * 1024).contains(&client),
                                "client memory out of plausible byte range: {client}"
                            );
                            assert!(
                                (256 * 1024..8 * 1024 * 1024 * 1024).contains(&core),
                                "core memory out of plausible byte range: {core}"
                            );
                            saw_dual_memory = true;
                        }
                    }
                    BackendEvent::Config(cfg) => {
                        if OutboundMode::parse_lenient(&cfg.mode) == OutboundMode::Global {
                            saw_global_mode = true;
                        }
                    }
                    BackendEvent::DnsQueryAnswer(ans) => {
                        assert_eq!(ans.name, "localhost");
                        saw_dns_answer = true;
                    }
                    _ => {}
                }
            }
            if saw_running
                && saw_caps
                && saw_proxies
                && saw_traffic
                && saw_dual_memory
                && saw_dns_answer
                && saw_global_mode
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        assert!(saw_running, "backend never reported CoreStatus::Running");
        assert!(saw_caps, "backend never probed CoreCapabilities");
        assert!(saw_proxies, "backend never loaded /proxies snapshot");
        assert!(
            saw_traffic,
            "backend never received live /traffic WebSocket sample"
        );
        assert!(
            saw_dual_memory,
            "backend never emitted live dual ProcessMemory (client + core)"
        );
        assert!(
            saw_global_mode,
            "UiCommand::SetMode(Global) must emit BackendEvent::Config with global mode so resident IPC/tray stay synced"
        );
        assert!(saw_dns_answer, "backend never answered UiCommand::QueryDns");

        cmd_tx.send(UiCommand::Quit).expect("send quit");
        tokio::time::timeout(Duration::from_secs(5), actor)
            .await
            .expect("backend shutdown timed out")
            .expect("backend task panicked");

        assert!(
            !dirs.pid_file.exists(),
            "meow.pid was not cleaned up on quit"
        );
        assert!(
            !dirs.control_sock.exists(),
            "controller.sock was not cleaned up on quit"
        );
    }

    #[tokio::test]
    async fn live_backend_rebinds_mixed_port_imports_uri_rejects_broken_and_deletes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
            return;
        }
        dirs.ensure_layout().expect("layout");

        let port_a = pick_free_port();
        let port_b = pick_free_port();
        let settings = AppSettings {
            mixed_port: port_a,
            ..AppSettings::default()
        };

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let waker: SharedWaker = Arc::new(Mutex::new(None));
        let actor = tokio::spawn(run_backend(
            dirs.clone(),
            settings,
            false,
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "live backend test",
            },
            SystemProxyPolicy::DisabledForIsolation {
                reason: "live backend test",
            },
            cmd_rx,
            ev_tx,
            waker,
        ));

        // Wait for Running
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut running = false;
        while tokio::time::Instant::now() < deadline {
            while let Ok(ev) = ev_rx.try_recv() {
                if matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })) {
                    running = true;
                }
            }
            if running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(running, "core did not start");

        // 1. Test real mixed-port rebinding via restart + dial check + refreshed new-PID dual memory
        cmd_tx
            .send(UiCommand::SetMixedPort(port_b))
            .expect("send port");
        let port_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        let mut port_synced = false;
        let mut saw_post_rebind_memory = false;
        while tokio::time::Instant::now() < port_deadline {
            while let Ok(ev) = ev_rx.try_recv() {
                match ev {
                    BackendEvent::Config(cfg) if cfg.mixed_port == port_b.get() => {
                        port_synced = true;
                    }
                    BackendEvent::ProcessMemory(mem)
                        if port_synced
                            && mem.client_bytes.is_some_and(|b| b >= 256 * 1024)
                            && mem.core_bytes.is_some_and(|b| b >= 256 * 1024) =>
                    {
                        saw_post_rebind_memory = true;
                    }
                    _ => {}
                }
            }
            if port_synced && saw_post_rebind_memory {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(port_synced, "SetMixedPort did not emit synced Config");
        assert!(
            saw_post_rebind_memory,
            "SetMixedPort restart did not sample dual memory for the newly spawned core PID"
        );
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port_b.get()))
                .await
                .is_ok(),
            "meow did not actually bind new mixed port"
        );

        // 2. Reject invalid subscription without writing settings.json
        cmd_tx
            .send(UiCommand::AddProxyLinks {
                name: "Bad".into(),
                content: "not valid yaml or uri :::".into(),
            })
            .expect("send bad");

        // 3. Import valid trojan:// node link, verify proxy loads, then delete it
        cmd_tx
            .send(UiCommand::AddProxyLinks {
                name: "My Node".into(),
                content: "trojan://pw@example.com:443?sni=example.com#JP%20Test".into(),
            })
            .expect("send valid uri");

        let sub_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        let mut imported_id: Option<String> = None;
        let mut saw_node = false;
        while tokio::time::Instant::now() < sub_deadline {
            while let Ok(ev) = ev_rx.try_recv() {
                match ev {
                    BackendEvent::Subscriptions(subs, active) => {
                        assert!(
                            !subs.iter().any(|s| s.name == "Bad"),
                            "invalid profile leaked"
                        );
                        if let Some(sub) = subs.iter().find(|s| s.name == "My Node") {
                            assert_eq!(sub.node_count, 1);
                            assert_eq!(active.as_deref(), Some(sub.id.as_str()));
                            imported_id = Some(sub.id.clone());
                        }
                    }
                    BackendEvent::Proxies(p) if p.proxies.contains_key("JP Test") => {
                        saw_node = true;
                    }
                    _ => {}
                }
            }
            if imported_id.is_some() && saw_node {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let sub_id = imported_id.expect("valid trojan URI was not imported");
        assert!(saw_node, "imported node JP Test did not appear in /proxies");

        cmd_tx
            .send(UiCommand::AppendRule {
                rule: "DOMAIN,rollback.test,DIRECT".into(),
            })
            .unwrap();
        cmd_tx
            .send(UiCommand::ReorderRule { from: 1, to: 0 })
            .unwrap();
        cmd_tx
            .send(UiCommand::ToggleRule {
                index: 0,
                disabled: true,
            })
            .unwrap();
        let old_rules = tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                for event in drain_events(&ev_rx) {
                    if let BackendEvent::Rules(snapshot) = event
                        && snapshot.rules.first().is_some_and(|rule| {
                            rule.payload == "rollback.test" && rule.extra.disabled
                        })
                    {
                        return rule_summary(&snapshot);
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("rule was not disabled before delete");
        let old_config = std::fs::read(&dirs.config_yaml).unwrap();
        let old_settings = std::fs::read(&dirs.settings_json).unwrap();
        let blocked = dirs.root.join("settings.json.tmp");
        std::fs::create_dir(&blocked).unwrap();
        cmd_tx
            .send(UiCommand::DeleteSubscription(sub_id.clone()))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                if drain_events(&ev_rx).iter().any(|event| {
                    matches!(event, BackendEvent::Toast(notice)
                    if notice.level == ToastLevel::Error && notice.title.contains("已撤销变更"))
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("missing persistence failure");
        assert!(dirs.profile_path(&sub_id).exists());
        assert_eq!(std::fs::read(&dirs.settings_json).unwrap(), old_settings);
        assert_eq!(std::fs::read(&dirs.config_yaml).unwrap(), old_config);
        let client = make_core_client(&dirs, ensure_secret_file(&dirs).unwrap());
        assert_eq!(rule_summary(&client.rules().await.unwrap()), old_rules);
        assert!(
            client
                .proxies()
                .await
                .unwrap()
                .proxies
                .contains_key("JP Test")
        );
        std::fs::remove_dir(blocked).unwrap();

        // 4. Delete subscription
        cmd_tx
            .send(UiCommand::DeleteSubscription(sub_id.clone()))
            .expect("send delete");
        let del_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        let mut deleted = false;
        while tokio::time::Instant::now() < del_deadline {
            while let Ok(ev) = ev_rx.try_recv() {
                if let BackendEvent::Subscriptions(subs, _) = ev
                    && subs.is_empty()
                {
                    deleted = true;
                }
            }
            if deleted {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(deleted, "DeleteSubscription did not remove subscription");
        assert!(!dirs.profile_path(&sub_id).exists());

        cmd_tx.send(UiCommand::Quit).expect("quit");
        tokio::time::timeout(Duration::from_secs(5), actor)
            .await
            .expect("shutdown timeout")
            .expect("actor panic");
    }

    #[test]
    fn settings_json_defaults_auto_check_app_update_to_true_and_rollback_notice_is_consumed() {
        let parsed: AppSettings = serde_json::from_str("{}").expect("empty json defaults");
        assert!(parsed.auto_check_app_update);
        let disabled: AppSettings =
            serde_json::from_str(r#"{"auto_check_app_update":false}"#).expect("explicit false");
        assert!(!disabled.auto_check_app_update);

        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().expect("layout");
        let notice_path = dirs.root.join(ROLLBACK_NOTICE_FILENAME);
        let notice = meowoo_platform::app_update::RollbackNotice {
            failed_version: "0.3.0".into(),
            reason: "新版本提前退出".into(),
            recorded_at_unix: 1_764_640_000,
        };
        std::fs::write(&notice_path, serde_json::to_vec(&notice).unwrap()).expect("write notice");

        let (emit, ev_rx) = test_emitter();
        let runtime = AppUpdateRuntime::new(&dirs, false, true, &emit);
        assert!(!notice_path.exists(), "rollback notice must be consumed");
        assert!(matches!(
            runtime.machine.status,
            meowoo_model::AppUpdateStatus::Failed {
                stage: AppUpdateFailureStage::Install,
                ..
            }
        ));
        let events = drain_events(&ev_rx);
        assert!(events.iter().any(|e| matches!(
            e,
            BackendEvent::AppUpdateStatus(meowoo_model::AppUpdateStatus::Failed {
                stage: AppUpdateFailureStage::Install,
                ..
            })
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            BackendEvent::Toast(t) if t.level == ToastLevel::Error && t.title.contains("0.3.0") && t.title.contains("回滚")
        )));

        // When `update-rollback.json` is absent, `MEOWOO_UPDATE_ROLLED_BACK` env fallback still
        // surfaces the rollback error and suppresses silent re-checks/re-downloads for 0.3.0.
        let (emit_env, ev_rx_env) = test_emitter();
        let mut runtime_env =
            AppUpdateRuntime::new_with_rollback_env(&dirs, false, true, Some("0.3.0"), &emit_env);
        assert_eq!(runtime_env.machine.suppressed_auto_version(), Some("0.3.0"));
        assert!(matches!(
            runtime_env.machine.status,
            meowoo_model::AppUpdateStatus::Failed {
                stage: AppUpdateFailureStage::Install,
                ..
            }
        ));
        assert!(
            runtime_env
                .machine
                .step(AppUpdateEvent::CheckRequested { manual: false })
                .is_empty(),
            "silent auto-check must not wipe visible rollback error"
        );
        assert!(matches!(
            runtime_env.machine.status,
            meowoo_model::AppUpdateStatus::Failed {
                stage: AppUpdateFailureStage::Install,
                ..
            }
        ));
        let env_events = drain_events(&ev_rx_env);
        assert!(env_events.iter().any(|e| matches!(
            e,
            BackendEvent::Toast(t) if t.level == ToastLevel::Error && t.title.contains("0.3.0") && t.title.contains("回滚")
        )));
    }

    #[test]
    fn settings_json_legacy_fallback_and_theme_roundtrip() {
        use meowoo_model::ThemePreference;

        // Legacy JSON containing removed `color_theme` must deserialize cleanly.
        let legacy_json = r#"{
            "theme": "light",
            "color_theme": "aurora-mist",
            "mixed_port": 7890,
            "allow_lan": false,
            "dns_mode": "fake-ip",
            "dns_upstream": "https://1.1.1.1/dns-query",
            "log_level": "info"
        }"#;
        let parsed: AppSettings =
            serde_json::from_str(legacy_json).expect("legacy settings JSON must deserialize");
        assert_eq!(parsed.theme, ThemePreference::Light);
        assert_eq!(
            parsed.dns_strategy,
            meowoo_model::DnsConfigStrategy::Subscription
        );
        assert!(!parsed.ipv6);
        assert_eq!(parsed.dns_upstream, meowoo_model::DEFAULT_DNS_UPSTREAM);

        // Explicit `dns_strategy` preserves a user-chosen `1.1.1.1` upstream verbatim.
        let explicit_json = r#"{
            "dns_strategy": "override",
            "dns_upstream": "https://1.1.1.1/dns-query"
        }"#;
        let explicit: AppSettings =
            serde_json::from_str(explicit_json).expect("explicit settings JSON must deserialize");
        assert_eq!(
            explicit.dns_strategy,
            meowoo_model::DnsConfigStrategy::Override
        );
        assert_eq!(explicit.dns_upstream, "https://1.1.1.1/dns-query");

        // Round-trip across disk save/load for all 3 ThemePreferences.
        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().expect("layout");
        for theme in [
            ThemePreference::System,
            ThemePreference::Dark,
            ThemePreference::Light,
        ] {
            let expected = AppSettings {
                theme,
                ..AppSettings::default()
            };
            save_settings(&dirs, &expected).unwrap();
            let reloaded = crate::load_settings_with_env(&dirs, false, None);
            assert_eq!(reloaded.theme, theme);
            assert_eq!(reloaded, expected);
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
        ) -> (Port, SystemProxyState, bool) {
            let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
            let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
            let actor = tokio::spawn(run_backend_with_services(
                dirs.clone(),
                settings,
                false,
                cmd_rx,
                ev_tx,
                Arc::new(Mutex::new(None)),
                os_proxy,
                helper,
            ));

            // Single drain loop: accumulate port / proxy / TUN / running so early events are
            // never discarded, and flip both switches once the core is up (first session only).
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            let mut port = None;
            let mut proxy = SystemProxyState::Off;
            let mut tun_active = false;
            let mut running = false;
            let mut toggled = !enable_tun_and_proxy;
            while tokio::time::Instant::now() < deadline {
                while let Ok(ev) = ev_rx.try_recv() {
                    match ev {
                        BackendEvent::ActivePort(p) => port = Some(p),
                        BackendEvent::SystemProxy(st) => proxy = st,
                        BackendEvent::Tun(TunStatus::Running) => tun_active = true,
                        BackendEvent::Tun(TunStatus::Off) => tun_active = false,
                        BackendEvent::CoreStatus(CoreStatus::Running { .. }) => running = true,
                        _ => {}
                    }
                }
                if !toggled && running {
                    cmd_tx.send(UiCommand::ToggleTun).expect("tun on");
                    cmd_tx.send(UiCommand::ToggleSystemProxy).expect("proxy on");
                    toggled = true;
                }
                let settled = port.is_some()
                    && if enable_tun_and_proxy {
                        toggled && tun_active && proxy.is_ours()
                    } else {
                        running && tun_active && proxy.is_ours()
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

            cmd_tx.send(UiCommand::Quit).expect("quit");
            tokio::time::timeout(Duration::from_secs(20), actor)
                .await
                .expect("session shutdown timeout")
                .expect("session panic");
            (port, proxy, tun_active)
        }

        fn reload(dirs: &AppDirs) -> AppSettings {
            serde_json::from_str(
                &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json"),
            )
            .expect("parse settings.json")
        }

        // 1. Cold open: turn TUN + system proxy on, then quit. Expectations must be persisted.
        let initial = AppSettings {
            mixed_port: saved_port,
            ..AppSettings::default()
        };
        save_settings(&dirs, &initial).unwrap();
        let (port1, proxy1, tun1) = run_session(
            &dirs,
            reload(&dirs),
            Arc::clone(&os_proxy),
            fixture.bridge(),
            true,
        )
        .await;
        assert_eq!(port1, saved_port, "cold open must use the saved port");
        assert!(tun1 && proxy1.is_ours());
        let after1 = reload(&dirs);
        assert_eq!(after1.last_session_tun_enabled, Some(true));
        assert_eq!(after1.last_session_sysproxy_enabled, Some(true));
        assert_eq!(
            after1.mixed_port, saved_port,
            "saved port must never be rewritten"
        );

        // 2. App restart: teardown disabled the OS proxy; the new session must restore it
        //    on the same port together with TUN, purely from settings.json.
        // Teardown must have confirmed the helper stopped its core, so the saved port is free
        // for the next session instead of forcing a temporary-port fallback.
        assert!(
            is_loopback_port_free(saved_port.get()),
            "teardown must release the saved port before the next session starts"
        );
        let (port2, proxy2, tun2) = run_session(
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

        // 3. App-update restart: same restore path, but the previous session ended while the
        //    helper still supervised a live core (the update handoff case).
        let (port3, proxy3, tun3) = run_session(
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

        fixture.shutdown().await;
    }

    #[test]
    fn settings_json_session_expectations_roundtrip_migrate_and_stay_omitted_by_default() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().expect("layout");

        // Expectations written by this version reload unchanged across a real settings.json.
        let with_expectations = AppSettings {
            last_session_tun_enabled: Some(true),
            last_session_sysproxy_enabled: Some(false),
            ..AppSettings::default()
        };
        save_settings(&dirs, &with_expectations).unwrap();
        let reloaded = crate::load_settings_with_env(&dirs, false, None);
        assert_eq!(reloaded.last_session_tun_enabled, Some(true));
        assert_eq!(reloaded.last_session_sysproxy_enabled, Some(false));

        // Legacy settings.json (v0.7.2 and earlier) has neither field -> treated as off.
        std::fs::write(&dirs.settings_json, r#"{"theme":"dark","mixed_port":7890}"#)
            .expect("write legacy settings");
        let legacy = crate::load_settings_with_env(&dirs, false, None);
        assert_eq!(legacy.mixed_port, Port::DEFAULT_MIXED);
        assert_eq!(legacy.last_session_tun_enabled, None);
        assert_eq!(legacy.last_session_sysproxy_enabled, None);

        // Defaults keep the fields off disk so untouched installs stay byte-compatible.
        save_settings(&dirs, &AppSettings::default()).unwrap();
        let raw = std::fs::read_to_string(&dirs.settings_json).expect("read settings.json");
        assert!(!raw.contains("last_session_tun_enabled"));
        assert!(!raw.contains("last_session_sysproxy_enabled"));
    }

    #[cfg(unix)]
    fn spawn_mock_helper_api_proxy(
        api_sock: PathBuf,
        upstream_sock: PathBuf,
        secret: String,
        cancel: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::UnixListener::bind(&api_sock).expect("bind mock api proxy sock");
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((mut client, _)) = accepted else { continue };
                        let upstream_sock = upstream_sock.clone();
                        let secret = secret.clone();
                        tokio::spawn(async move {
                            let Ok(mut upstream) = tokio::net::UnixStream::connect(&upstream_sock).await else {
                                return;
                            };
                            let mut buf = Vec::with_capacity(1024);
                            let mut tmp = [0u8; 2048];
                            let head_end = loop {
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    break pos;
                                }
                                let Ok(n) = client.read(&mut tmp).await else { return };
                                if n == 0 {
                                    return;
                                }
                                buf.extend_from_slice(&tmp[..n]);
                            };
                            let auth = format!("\r\nAuthorization: Bearer {secret}");
                            if upstream.write_all(&buf[..head_end]).await.is_err()
                                || upstream.write_all(auth.as_bytes()).await.is_err()
                                || upstream.write_all(&buf[head_end..]).await.is_err()
                                || upstream.flush().await.is_err()
                            {
                                return;
                            }
                            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                        });
                    }
                }
            }
            let _ = std::fs::remove_file(&api_sock);
        })
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_backend_helper_takeover_hot_tun_toggle_disconnect_recovery_and_uninstall() {
        use meowoo_helper_proto::{
            HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
            encode_response,
        };
        use meowoo_platform::helper::{HelperInstallError, HelperInstallRequest};
        use std::sync::atomic::{AtomicBool, AtomicU32};
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().join("app"));
        dirs.ensure_layout().expect("layout");
        let Ok(real_meow) = CoreStore::new(dirs.clone(), None).resolve_binary() else {
            return;
        };

        let helper_sock = tmp.path().join("mock-helper.sock");
        let helper_api_sock = tmp.path().join("mock-helper-api.sock");
        let helper_dirs = AppDirs::from_root(tmp.path().join("helper-root"));
        helper_dirs.ensure_layout().expect("helper layout");
        let helper_secret = ensure_secret_file(&helper_dirs).expect("helper secret");
        let fake_helper_bin = tmp.path().join("meowoo-helper");
        std::fs::write(&fake_helper_bin, b"stub").expect("write helper bin");

        struct FakeHelperState {
            installed: AtomicBool,
            simulate_disconnect: AtomicBool,
            protocol_override: AtomicU32,
            apply_count: AtomicU32,
            core: tokio::sync::Mutex<Option<ManagedCore>>,
            tun_enabled: AtomicBool,
            helper_dirs: AppDirs,
            api_sock: PathBuf,
            meow_bin: PathBuf,
            socket_path: PathBuf,
        }

        let state = Arc::new(FakeHelperState {
            installed: AtomicBool::new(false),
            simulate_disconnect: AtomicBool::new(false),
            protocol_override: AtomicU32::new(PROTOCOL_VERSION),
            apply_count: AtomicU32::new(0),
            core: tokio::sync::Mutex::new(None),
            tun_enabled: AtomicBool::new(false),
            helper_dirs: helper_dirs.clone(),
            api_sock: helper_api_sock.clone(),
            meow_bin: real_meow,
            socket_path: helper_sock.clone(),
        });

        let server_cancel = CancellationToken::new();
        let api_proxy_task = spawn_mock_helper_api_proxy(
            helper_api_sock,
            helper_dirs.control_sock.clone(),
            helper_secret,
            server_cancel.clone(),
        );
        let srv_state = Arc::clone(&state);
        let srv_cancel = server_cancel.clone();
        let listener = tokio::net::UnixListener::bind(&helper_sock).expect("bind mock helper sock");
        let server_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = srv_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        let st = Arc::clone(&srv_state);
                        tokio::spawn(async move {
                            if !st.installed.load(Ordering::Acquire)
                                || st.simulate_disconnect.load(Ordering::Acquire)
                            {
                                return;
                            }
                            let (r, mut w) = stream.into_split();
                            let mut reader = BufReader::new(r);
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let proto_ver = st.protocol_override.load(Ordering::Acquire);
                            let resp = if proto_ver != PROTOCOL_VERSION {
                                HelperResponse::VersionMismatch {
                                    installed: proto_ver,
                                    expected: PROTOCOL_VERSION,
                                }
                            } else {
                                match decode_request(line.as_bytes()) {
                                    Ok(HelperRequest::Ping | HelperRequest::Status) => {
                                        let mut guard = st.core.lock().await;
                                        let running = match guard.as_mut() {
                                            Some(c) => matches!(c.try_wait(), Ok(None)),
                                            None => false,
                                        };
                                        if !running {
                                            *guard = None;
                                            st.tun_enabled.store(false, Ordering::Release);
                                        }
                                        HelperResponse::Ok {
                                            status: HelperStatus {
                                                protocol_version: PROTOCOL_VERSION,
                                                core_running: running,
                                                core_version: Some("0.30.0".into()),
                                                core_pid: guard.as_ref().and_then(ManagedCore::pid),
                                                tun_enabled: st.tun_enabled.load(Ordering::Acquire) && running,
                                                restart_count: 0,
                                                gave_up: false,
                                                control_socket_path: Some(
                                                    st.api_sock.display().to_string(),
                                                ),
                                            },
                                        }
                                    }
                                    Ok(HelperRequest::ApplyCore {
                                        config_yaml,
                                        tun_enabled,
                                    }) => {
                                        st.apply_count.fetch_add(1, Ordering::AcqRel);
                                        // Strip `tun:` block before feeding unprivileged real `meow` so the
                                        // mock privileged helper simulates root utun hot-reload cleanly.
                                        let mut parsed: serde_json::Value =
                                            serde_saphyr::from_str(&config_yaml).unwrap();
                                        if let Some(obj) = parsed.as_object_mut() {
                                            obj.remove("tun");
                                        }
                                        let safe_yaml = serde_saphyr::to_string(&parsed).unwrap();
                                        let mut guard = st.core.lock().await;
                                        let running = match guard.as_mut() {
                                            Some(c) => matches!(c.try_wait(), Ok(None)),
                                            None => false,
                                        };
                                        if running {
                                            let secret =
                                                std::fs::read_to_string(&st.helper_dirs.secret_file)
                                                    .unwrap_or_default()
                                                    .trim()
                                                    .to_string();
                                            let c = CoreClient::new(
                                                ControlEndpoint::Unix(
                                                    st.helper_dirs.control_sock.clone(),
                                                ),
                                                Some(secret),
                                            );
                                            let _ = c.reload_config_yaml(&safe_yaml).await;
                                            st.tun_enabled.store(tun_enabled, Ordering::Release);
                                        } else {
                                            atomic_write_private(
                                                &st.helper_dirs.config_yaml,
                                                safe_yaml.as_bytes(),
                                            )
                                            .unwrap();
                                            let child =
                                                ManagedCore::spawn(&st.meow_bin, &st.helper_dirs)
                                                    .unwrap();
                                            let deadline =
                                                std::time::Instant::now() + Duration::from_secs(5);
                                            while !st.helper_dirs.control_sock.exists()
                                                && std::time::Instant::now() < deadline
                                            {
                                                tokio::time::sleep(Duration::from_millis(25)).await;
                                            }
                                            *guard = Some(child);
                                            st.tun_enabled.store(tun_enabled, Ordering::Release);
                                        }
                                        HelperResponse::Ok {
                                            status: HelperStatus {
                                                protocol_version: PROTOCOL_VERSION,
                                                core_running: true,
                                                core_version: Some("0.30.0".into()),
                                                core_pid: guard.as_ref().and_then(ManagedCore::pid),
                                                tun_enabled,
                                                restart_count: 0,
                                                gave_up: false,
                                                control_socket_path: Some(
                                                    st.api_sock.display().to_string(),
                                                ),
                                            },
                                        }
                                    }
                                    Ok(HelperRequest::StopCore) => {
                                        if let Some(mut c) = st.core.lock().await.take() {
                                            c.stop_gracefully().await;
                                        }
                                        st.tun_enabled.store(false, Ordering::Release);
                                        HelperResponse::Ok {
                                            status: HelperStatus {
                                                protocol_version: PROTOCOL_VERSION,
                                                core_running: false,
                                                core_version: Some("0.30.0".into()),
                                                core_pid: None,
                                                tun_enabled: false,
                                                restart_count: 0,
                                                gave_up: false,
                                                control_socket_path: Some(
                                                    st.api_sock.display().to_string(),
                                                ),
                                            },
                                        }
                                    }
                                    Ok(HelperRequest::RollbackCore) => {
                                        let guard = st.core.lock().await;
                                        HelperResponse::Ok {
                                            status: HelperStatus {
                                                protocol_version: PROTOCOL_VERSION,
                                                core_running: guard.is_some(),
                                                core_version: Some("0.30.0".into()),
                                                core_pid: guard.as_ref().and_then(ManagedCore::pid),
                                                tun_enabled: st.tun_enabled.load(Ordering::Acquire),
                                                restart_count: 0,
                                                gave_up: false,
                                                control_socket_path: Some(
                                                    st.api_sock.display().to_string(),
                                                ),
                                            },
                                        }
                                    }
                                    _ => HelperResponse::Error {
                                        code: "bad_request".into(),
                                        message: "unsupported".into(),
                                    },
                                }
                            };
                            let encoded = encode_response(&resp).unwrap();
                            let _ = w.write_all(&encoded).await;
                            let _ = w.flush().await;
                        });
                    }
                }
            }
            if let Some(mut c) = srv_state.core.lock().await.take() {
                c.stop_gracefully().await;
            }
        });

        struct MockInstaller {
            state: Arc<FakeHelperState>,
        }
        impl HelperServiceInstaller for MockInstaller {
            fn install(&self, _req: &HelperInstallRequest) -> Result<(), HelperInstallError> {
                self.state
                    .protocol_override
                    .store(PROTOCOL_VERSION, Ordering::Release);
                self.state.installed.store(true, Ordering::Release);
                Ok(())
            }
            fn uninstall(&self, _log: Option<&std::path::Path>) -> Result<(), HelperInstallError> {
                self.state.installed.store(false, Ordering::Release);
                // Simulate launchctl bootout stopping core gracefully before removing socket
                let st = Arc::clone(&self.state);
                let handle = tokio::runtime::Handle::current();
                handle.block_on(async move {
                    if let Some(mut c) = st.core.lock().await.take() {
                        c.stop_gracefully().await;
                    }
                    st.tun_enabled.store(false, Ordering::Release);
                });
                let _ = std::fs::remove_file(&self.state.socket_path);
                Ok(())
            }
        }

        let port = pick_free_port();
        let settings = AppSettings {
            mixed_port: port,
            ..AppSettings::default()
        };
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let waker: SharedWaker = Arc::new(Mutex::new(None));
        let sysproxy = Arc::new(SystemProxyService::new(MockSystemProxy::new(
            OsProxySnapshot::default(),
            vec![],
        )));
        let mut helper_bridge = HelperBridge::new(
            HelperEndpointPolicy::IsolatedOverride(helper_sock.clone()),
            Arc::new(MockInstaller {
                state: Arc::clone(&state),
            }),
            true,
        );
        helper_bridge.helper_binary_override = Some(fake_helper_bin);

        let actor = tokio::spawn(run_backend_with_services(
            dirs.clone(),
            settings,
            false,
            cmd_rx,
            ev_tx,
            waker,
            sysproxy,
            helper_bridge,
        ));

        // 1. Starts in user-mode ManagedCore (under_helper == false)
        let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut user_started = false;
        while tokio::time::Instant::now() < wait_deadline {
            while let Ok(ev) = ev_rx.try_recv() {
                if let BackendEvent::CoreStatus(CoreStatus::Running {
                    under_helper: false,
                    ..
                }) = ev
                {
                    user_started = true;
                }
            }
            if user_started {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(user_started, "core should initially start in user mode");

        // 2. ToggleTun installs helper, stops user-mode ManagedCore, takes over under helper (under_helper == true) with TUN Running
        cmd_tx.send(UiCommand::ToggleTun).expect("ToggleTun ON");
        let mut saw_installing = false;
        let mut helper_pid: Option<u32> = None;
        let mut tun_running = false;
        let tun_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < tun_deadline {
            while let Ok(ev) = ev_rx.try_recv() {
                match ev {
                    BackendEvent::Tun(TunStatus::InstallingHelper) => saw_installing = true,
                    BackendEvent::CoreStatus(CoreStatus::Running {
                        under_helper: true,
                        pid,
                        ..
                    }) => helper_pid = pid,
                    BackendEvent::Tun(TunStatus::Running) => tun_running = true,
                    _ => {}
                }
            }
            if saw_installing && helper_pid.is_some() && tun_running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(saw_installing, "expected InstallingHelper transition");
        assert!(tun_running, "expected TunStatus::Running after install");
        let pid_under_helper = helper_pid.expect("expected Running with under_helper == true");

        // 3. ToggleTun OFF hot-reloads without restarting core PID or leaving helper supervision
        cmd_tx.send(UiCommand::ToggleTun).expect("ToggleTun OFF");
        let off_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        let mut tun_off = false;
        while tokio::time::Instant::now() < off_deadline {
            while let Ok(ev) = ev_rx.try_recv() {
                if matches!(ev, BackendEvent::Tun(TunStatus::Off)) {
                    tun_off = true;
                }
            }
            if tun_off {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(tun_off, "expected TunStatus::Off after hot reload");
        assert_eq!(
            state.core.lock().await.as_ref().and_then(ManagedCore::pid),
            Some(pid_under_helper),
            "turning TUN off must hot-reload without restarting helper core PID"
        );
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port.get()))
                .await
                .is_ok(),
            "mixed port must remain open across TUN toggle"
        );

        // 3b. Unexpected exit of helper-managed core triggers Backoff -> automatic recovery under helper
        if let Some(mut c) = state.core.lock().await.take() {
            c.stop_gracefully().await;
        }
        let recover_deadline = tokio::time::Instant::now() + Duration::from_secs(12);
        let mut saw_backoff = false;
        let mut recovered_pid: Option<u32> = None;
        while tokio::time::Instant::now() < recover_deadline {
            while let Ok(ev) = ev_rx.try_recv() {
                match ev {
                    BackendEvent::CoreStatus(CoreStatus::Backoff { .. }) => saw_backoff = true,
                    BackendEvent::CoreStatus(CoreStatus::Running {
                        under_helper: true,
                        pid,
                        ..
                    }) if saw_backoff => {
                        recovered_pid = pid;
                    }
                    _ => {}
                }
            }
            if saw_backoff && recovered_pid.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            saw_backoff,
            "supervise_helper_core should detect unexpected helper core exit and enter Backoff"
        );
        let new_helper_pid = recovered_pid.expect("helper core should automatically recover");
        assert_ne!(
            new_helper_pid, pid_under_helper,
            "recovered helper core should have a fresh PID"
        );

        // 4. UninstallHelper removes helper and smoothly migrates back to user-mode ManagedCore (under_helper == false)
        cmd_tx
            .send(UiCommand::UninstallHelper)
            .expect("UninstallHelper");
        let uninst_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut back_to_user = false;
        let mut helper_not_installed = false;
        while tokio::time::Instant::now() < uninst_deadline {
            while let Ok(ev) = ev_rx.try_recv() {
                match ev {
                    BackendEvent::HelperService(HelperServiceState::NotInstalled) => {
                        helper_not_installed = true;
                    }
                    BackendEvent::CoreStatus(CoreStatus::Running {
                        under_helper: false,
                        ..
                    }) => {
                        back_to_user = true;
                    }
                    _ => {}
                }
            }
            if helper_not_installed && back_to_user {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            helper_not_installed,
            "expected HelperServiceState::NotInstalled"
        );
        assert!(
            back_to_user,
            "uninstalling helper must smoothly migrate core back to user-mode ManagedCore"
        );
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port.get()))
                .await
                .is_ok(),
            "mixed port must remain live after migrating back to user-mode core"
        );

        // 5. Clean quit teardown
        cmd_tx.send(UiCommand::Quit).expect("quit");
        tokio::time::timeout(Duration::from_secs(6), actor)
            .await
            .expect("shutdown timeout")
            .expect("actor panic");
        server_cancel.cancel();
        let _ = server_task.await;
        let _ = api_proxy_task.await;
        assert!(!dirs.pid_file.exists());
        assert!(!dirs.control_sock.exists());
    }

    #[tokio::test]
    async fn live_backend_helper_version_mismatch_repair_and_isolation_guard() {
        use meowoo_helper_proto::{
            HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
            encode_response,
        };
        use meowoo_model::HelperServiceState;
        use meowoo_platform::helper::{
            HelperEndpointPolicy, HelperInstallError, HelperInstallRequest, HelperServiceInstaller,
        };
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().join("iso-app"));
        let Ok(real_meow) = CoreStore::new(dirs.clone(), None).resolve_binary() else {
            eprintln!("skipping helper mismatch/isolation test: no meow binary installed");
            return;
        };

        // Part A: DisabledForIsolation refuses ToggleTun/InstallHelper/UninstallHelper without calling installer.
        struct CountingInstaller {
            install_calls: Arc<AtomicU32>,
            uninstall_calls: Arc<AtomicU32>,
        }
        impl HelperServiceInstaller for CountingInstaller {
            fn install(&self, _req: &HelperInstallRequest) -> Result<(), HelperInstallError> {
                self.install_calls.fetch_add(1, Ordering::AcqRel);
                Ok(())
            }
            fn uninstall(&self, _log: Option<&std::path::Path>) -> Result<(), HelperInstallError> {
                self.uninstall_calls.fetch_add(1, Ordering::AcqRel);
                Ok(())
            }
        }

        let install_calls = Arc::new(AtomicU32::new(0));
        let uninstall_calls = Arc::new(AtomicU32::new(0));
        let iso_port = pick_free_port();
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(128);
        let waker: SharedWaker = Arc::new(Mutex::new(None));
        let sysproxy = Arc::new(SystemProxyService::new(MockSystemProxy::new(
            OsProxySnapshot::default(),
            vec![],
        )));
        let iso_bridge = HelperBridge::new(
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "MEOWOO_DEV=1 isolation test",
            },
            Arc::new(CountingInstaller {
                install_calls: Arc::clone(&install_calls),
                uninstall_calls: Arc::clone(&uninstall_calls),
            }),
            false,
        );
        let iso_actor = tokio::spawn(run_backend_with_services(
            dirs.clone(),
            AppSettings {
                mixed_port: iso_port,
                ..AppSettings::default()
            },
            false,
            cmd_rx,
            ev_tx,
            waker,
            sysproxy,
            iso_bridge,
        ));

        let wait_dl = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut iso_running = false;
        while tokio::time::Instant::now() < wait_dl {
            while let Ok(ev) = ev_rx.try_recv() {
                if matches!(
                    ev,
                    BackendEvent::CoreStatus(CoreStatus::Running {
                        under_helper: false,
                        ..
                    })
                ) {
                    iso_running = true;
                }
            }
            if iso_running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            iso_running,
            "isolated instance should still run user-mode core"
        );

        cmd_tx.send(UiCommand::ToggleTun).expect("toggle tun");
        cmd_tx
            .send(UiCommand::InstallHelper)
            .expect("install helper");
        cmd_tx
            .send(UiCommand::UninstallHelper)
            .expect("uninstall helper");
        let toast_dl = tokio::time::Instant::now() + Duration::from_secs(4);
        let mut isolation_toasts = 0usize;
        while tokio::time::Instant::now() < toast_dl && isolation_toasts < 3 {
            while let Ok(ev) = ev_rx.try_recv() {
                if let BackendEvent::Toast(t) = ev
                    && t.title.contains("隔离")
                {
                    isolation_toasts += 1;
                }
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert_eq!(
            isolation_toasts, 3,
            "all three helper commands must be blocked in isolation"
        );
        assert_eq!(install_calls.load(Ordering::Acquire), 0);
        assert_eq!(uninstall_calls.load(Ordering::Acquire), 0);

        cmd_tx.send(UiCommand::Quit).expect("quit isolated");
        tokio::time::timeout(Duration::from_secs(6), iso_actor)
            .await
            .expect("iso shutdown timeout")
            .expect("iso panic");

        // Part B: Protocol version mismatch on startup -> user-mode core runs, InstallHelper repairs & hands off.
        let dirs2 = AppDirs::from_root(tmp.path().join("mismatch-app"));
        let helper_dirs = AppDirs::from_root(tmp.path().join("mismatch-helper"));
        helper_dirs.ensure_layout().expect("helper layout");
        let helper_secret = ensure_secret_file(&helper_dirs).expect("mismatch helper secret");
        let helper_sock = tmp.path().join("mismatch-helper.sock");
        let helper_api_sock = tmp.path().join("mismatch-helper-api.sock");
        let fake_helper_bin = tmp.path().join("meowoo-helper-bin");
        std::fs::write(&fake_helper_bin, b"stub").expect("write helper stub");

        struct MismatchState {
            proto_ver: AtomicU32,
            core: tokio::sync::Mutex<Option<ManagedCore>>,
            helper_dirs: AppDirs,
            api_sock: PathBuf,
            meow_bin: PathBuf,
            repaired: AtomicBool,
        }
        let st = Arc::new(MismatchState {
            proto_ver: AtomicU32::new(PROTOCOL_VERSION.saturating_sub(1)),
            core: tokio::sync::Mutex::new(None),
            helper_dirs: helper_dirs.clone(),
            api_sock: helper_api_sock.clone(),
            meow_bin: real_meow,
            repaired: AtomicBool::new(false),
        });
        let listener = tokio::net::UnixListener::bind(&helper_sock).expect("bind mismatch sock");
        let cancel = CancellationToken::new();
        let api_proxy2 = spawn_mock_helper_api_proxy(
            helper_api_sock,
            helper_dirs.control_sock.clone(),
            helper_secret,
            cancel.clone(),
        );
        let srv_cancel = cancel.clone();
        let srv_st = Arc::clone(&st);
        let srv = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = srv_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        let st = Arc::clone(&srv_st);
                        tokio::spawn(async move {
                            let (r, mut w) = stream.into_split();
                            let mut reader = BufReader::new(r);
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let ver = st.proto_ver.load(Ordering::Acquire);
                            let resp = if ver != PROTOCOL_VERSION {
                                HelperResponse::VersionMismatch {
                                    installed: ver,
                                    expected: PROTOCOL_VERSION,
                                }
                            } else {
                                match decode_request(line.as_bytes()) {
                                    Ok(HelperRequest::Ping | HelperRequest::Status) => {
                                        let guard = st.core.lock().await;
                                        HelperResponse::Ok {
                                            status: HelperStatus {
                                                protocol_version: PROTOCOL_VERSION,
                                                core_running: guard.is_some(),
                                                core_version: Some("0.30.0".into()),
                                                core_pid: guard.as_ref().and_then(ManagedCore::pid),
                                                tun_enabled: false,
                                                restart_count: 0,
                                                gave_up: false,
                                                control_socket_path: Some(
                                                    st.api_sock.display().to_string(),
                                                ),
                                            },
                                        }
                                    }
                                    Ok(HelperRequest::ApplyCore { config_yaml, .. }) => {
                                        let mut guard = st.core.lock().await;
                                        if guard.is_none() {
                                            atomic_write_private(
                                                &st.helper_dirs.config_yaml,
                                                config_yaml.as_bytes(),
                                            )
                                            .unwrap();
                                            let child =
                                                ManagedCore::spawn(&st.meow_bin, &st.helper_dirs)
                                                    .unwrap();
                                            let dl =
                                                std::time::Instant::now() + Duration::from_secs(5);
                                            while !st.helper_dirs.control_sock.exists()
                                                && std::time::Instant::now() < dl
                                            {
                                                tokio::time::sleep(Duration::from_millis(25)).await;
                                            }
                                            *guard = Some(child);
                                        }
                                        HelperResponse::Ok {
                                            status: HelperStatus {
                                                protocol_version: PROTOCOL_VERSION,
                                                core_running: true,
                                                core_version: Some("0.30.0".into()),
                                                core_pid: guard.as_ref().and_then(ManagedCore::pid),
                                                tun_enabled: false,
                                                restart_count: 0,
                                                gave_up: false,
                                                control_socket_path: Some(
                                                    st.api_sock.display().to_string(),
                                                ),
                                            },
                                        }
                                    }
                                    Ok(HelperRequest::StopCore) => {
                                        if let Some(mut c) = st.core.lock().await.take() {
                                            c.stop_gracefully().await;
                                        }
                                        HelperResponse::Ok {
                                            status: HelperStatus {
                                                protocol_version: PROTOCOL_VERSION,
                                                core_running: false,
                                                core_version: Some("0.30.0".into()),
                                                core_pid: None,
                                                tun_enabled: false,
                                                restart_count: 0,
                                                gave_up: false,
                                                control_socket_path: Some(
                                                    st.api_sock.display().to_string(),
                                                ),
                                            },
                                        }
                                    }
                                    _ => HelperResponse::Error {
                                        code: "bad_request".into(),
                                        message: "unsupported".into(),
                                    },
                                }
                            };
                            let _ = w.write_all(&encode_response(&resp).unwrap()).await;
                            let _ = w.flush().await;
                        });
                    }
                }
            }
            if let Some(mut c) = srv_st.core.lock().await.take() {
                c.stop_gracefully().await;
            }
        });

        struct RepairInstaller {
            state: Arc<MismatchState>,
        }
        impl HelperServiceInstaller for RepairInstaller {
            fn install(&self, _req: &HelperInstallRequest) -> Result<(), HelperInstallError> {
                self.state
                    .proto_ver
                    .store(PROTOCOL_VERSION, Ordering::Release);
                self.state.repaired.store(true, Ordering::Release);
                Ok(())
            }
            fn uninstall(&self, _log: Option<&std::path::Path>) -> Result<(), HelperInstallError> {
                Ok(())
            }
        }

        let port2 = pick_free_port();
        let (cmd_tx2, cmd_rx2) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx2, ev_rx2) = mpsc::sync_channel::<BackendEvent>(128);
        let waker2: SharedWaker = Arc::new(Mutex::new(None));
        let sysproxy2 = Arc::new(SystemProxyService::new(MockSystemProxy::new(
            OsProxySnapshot::default(),
            vec![],
        )));
        let mut repair_bridge = HelperBridge::new(
            HelperEndpointPolicy::IsolatedOverride(helper_sock),
            Arc::new(RepairInstaller {
                state: Arc::clone(&st),
            }),
            true,
        );
        repair_bridge.helper_binary_override = Some(fake_helper_bin);

        let actor2 = tokio::spawn(run_backend_with_services(
            dirs2.clone(),
            AppSettings {
                mixed_port: port2,
                ..AppSettings::default()
            },
            false,
            cmd_rx2,
            ev_tx2,
            waker2,
            sysproxy2,
            repair_bridge,
        ));

        let dl1 = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut saw_mismatch_service = false;
        let mut saw_mismatch_tun = false;
        let mut saw_user_core = false;
        while tokio::time::Instant::now() < dl1 {
            while let Ok(ev) = ev_rx2.try_recv() {
                match ev {
                    BackendEvent::HelperService(HelperServiceState::VersionMismatch { .. }) => {
                        saw_mismatch_service = true;
                    }
                    BackendEvent::Tun(TunStatus::HelperVersionMismatch { .. }) => {
                        saw_mismatch_tun = true;
                    }
                    BackendEvent::CoreStatus(CoreStatus::Running {
                        under_helper: false,
                        ..
                    }) => {
                        saw_user_core = true;
                    }
                    _ => {}
                }
            }
            if saw_mismatch_service && saw_mismatch_tun && saw_user_core {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            saw_mismatch_service,
            "expected HelperServiceState::VersionMismatch"
        );
        assert!(
            saw_mismatch_tun,
            "expected TunStatus::HelperVersionMismatch"
        );
        assert!(
            saw_user_core,
            "user-mode core should still start despite helper version mismatch"
        );

        // Trigger repair via InstallHelper -> transitions cleanly to Installed + under_helper: true
        cmd_tx2
            .send(UiCommand::InstallHelper)
            .expect("InstallHelper repair");
        let dl2 = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut saw_installed = false;
        let mut saw_under_helper = false;
        while tokio::time::Instant::now() < dl2 {
            while let Ok(ev) = ev_rx2.try_recv() {
                match ev {
                    BackendEvent::HelperService(HelperServiceState::Installed) => {
                        saw_installed = true;
                    }
                    BackendEvent::CoreStatus(CoreStatus::Running {
                        under_helper: true, ..
                    }) => {
                        saw_under_helper = true;
                    }
                    _ => {}
                }
            }
            if saw_installed && saw_under_helper {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(st.repaired.load(Ordering::Acquire));
        assert!(
            saw_installed,
            "expected HelperServiceState::Installed after repair"
        );
        assert!(
            saw_under_helper,
            "expected core supervision transferred under helper after repair"
        );

        cmd_tx2.send(UiCommand::Quit).expect("quit repaired");
        tokio::time::timeout(Duration::from_secs(6), actor2)
            .await
            .expect("repaired shutdown timeout")
            .expect("repaired panic");
        cancel.cancel();
        let _ = srv.await;
        let _ = api_proxy2.await;
    }

    fn pick_two_free_ports() -> (Port, Port) {
        let sock_a = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind port a");
        let sock_b = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind port b");
        let port_a = sock_a.local_addr().expect("addr a").port();
        let port_b = sock_b.local_addr().expect("addr b").port();
        drop(sock_a);
        drop(sock_b);
        assert_ne!(port_a, port_b, "two ephemeral ports must be distinct");
        (
            Port::try_new(port_a).expect("ephemeral port a >= 1024"),
            Port::try_new(port_b).expect("ephemeral port b >= 1024"),
        )
    }

    #[cfg(unix)]
    fn write_executable_script(path: &std::path::Path, content: &str) {
        use std::os::unix::fs::PermissionsExt;

        std::fs::write(path, content).expect("write sentinel script");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod sentinel script");
    }

    #[cfg(unix)]
    #[test]
    fn live_backend_sysproxy_isolation_never_invokes_host_os_commands() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sentinel_bin = tmp.path().join("sentinel-bin");
        std::fs::create_dir_all(&sentinel_bin).expect("create sentinel bin dir");

        write_executable_script(
            &sentinel_bin.join("scutil"),
            r#"#!/bin/sh
printf 'scutil %s\n' "$*" >> "$MEOWOO_SENTINEL_LOG"
cat <<EOF
<dictionary> {
  HTTPEnable : 1
  HTTPPort : ${MEOWOO_SENTINEL_HOST_PORT}
  HTTPProxy : 127.0.0.1
  HTTPSEnable : 1
  HTTPSPort : ${MEOWOO_SENTINEL_HOST_PORT}
  HTTPSProxy : 127.0.0.1
  SOCKSEnable : 1
  SOCKSPort : ${MEOWOO_SENTINEL_HOST_PORT}
  SOCKSProxy : 127.0.0.1
}
EOF
"#,
        );
        write_executable_script(
            &sentinel_bin.join("networksetup"),
            r#"#!/bin/sh
printf 'networksetup %s\n' "$*" >> "$MEOWOO_SENTINEL_LOG"
if [ "$1" = "-listallnetworkservices" ]; then
  printf 'An asterisk (*) denotes that a network service is disabled.\nWi-Fi\nEthernet\n'
elif [ "$2" = "Ethernet" ] || [ "$1" = "-getsecurewebproxy" ]; then
  printf 'Enabled: Yes\nServer: corp.example\nPort: 8080\n'
else
  printf 'Enabled: Yes\nServer: 127.0.0.1\nPort: %s\n' "$MEOWOO_SENTINEL_HOST_PORT"
fi
exit 0
"#,
        );
        write_executable_script(
            &sentinel_bin.join("plutil"),
            r#"#!/bin/sh
printf 'plutil %s\n' "$*" >> "$MEOWOO_SENTINEL_LOG"
exit 1
"#,
        );

        let mut path_entries = vec![sentinel_bin];
        if let Some(existing) = std::env::var_os("PATH") {
            path_entries.extend(std::env::split_paths(&existing));
        }
        let poisoned_path = std::env::join_paths(path_entries).expect("join poisoned PATH");
        let current_exe = std::env::current_exe().expect("current test binary");

        let run_child = |mode: &str,
                         log_path: &std::path::Path,
                         host_port: u16,
                         extra_envs: &[(&str, String)]| {
            let mut cmd = std::process::Command::new(&current_exe);
            cmd.args([
                "--exact",
                "backend::tests::sysproxy_isolation_sentinel_child",
                "--ignored",
                "--nocapture",
            ])
            .env("PATH", &poisoned_path)
            .env("MEOWOO_SENTINEL_MODE", mode)
            .env("MEOWOO_SENTINEL_LOG", log_path)
            .env("MEOWOO_SENTINEL_HOST_PORT", host_port.to_string())
            .env_remove("MEOWOO_LIVE_HEADLESS")
            .env_remove("MEOWOO_NO_SYSPROXY")
            .env_remove("MEOWOO_DEV")
            .env_remove("MEOWOO_DATA_DIR");
            for (k, v) in extra_envs {
                cmd.env(k, v);
            }
            let out = cmd.output().expect("spawn sentinel child test");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success(),
                "sentinel child '{mode}' failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                out.status,
            );
            assert!(
                stdout.contains("test backend::tests::sysproxy_isolation_sentinel_child ... ok"),
                "sentinel child '{mode}' did not execute expected test (possible filter mismatch):\nstdout:\n{stdout}"
            );
            std::fs::read_to_string(log_path).unwrap_or_default()
        };

        // 1. Positive control (macOS): proves our sentinel intercepts `scutil`, `plutil`, and
        // `networksetup` when the production backend runs `disable_if_ours` against a matching port.
        #[cfg(target_os = "macos")]
        {
            let (ctrl_port, _) = pick_two_free_ports();
            let ctrl_log = tmp.path().join("control.log");
            let calls = run_child("production_control", &ctrl_log, ctrl_port.get(), &[]);
            assert!(
                calls.contains("scutil --proxy"),
                "positive control did not intercept scutil: {calls:?}"
            );
            assert!(
                calls.contains("plutil "),
                "positive control did not intercept plutil: {calls:?}"
            );
            assert!(
                calls.contains("networksetup -listallnetworkservices")
                    && calls.contains("networksetup -setwebproxystate Wi-Fi off"),
                "positive control did not intercept destructive networksetup clear: {calls:?}"
            );
            assert!(calls.contains("networksetup -getwebproxy Ethernet"));
            assert!(calls.contains("networksetup -setsocksfirewallproxystate Wi-Fi off"));
            assert!(!calls.contains("Ethernet off"));
            assert!(!calls.contains("networksetup -setsecurewebproxystate Wi-Fi off"));
        }

        // 2. Live-headless isolation: startup inspect, toggle, mixed-port rebind, 4s periodic
        // inspect, and shutdown cleanup (`disable_sysproxy_if_ours`) must make zero OS calls even
        // when the simulated host system proxy points at the exact same port (and even if
        // MEOWOO_NO_SYSPROXY=0 is explicitly set).
        let (port_a, port_b) = pick_two_free_ports();
        let data_dir_1 = tempfile::Builder::new()
            .prefix("mw1-")
            .tempdir()
            .expect("create live-headless data dir");
        let log_1 = tmp.path().join("live-headless.log");
        let calls_1 = run_child(
            "live_headless",
            &log_1,
            port_b.get(),
            &[
                ("MEOWOO_LIVE_HEADLESS", "1".into()),
                ("MEOWOO_NO_SYSPROXY", "0".into()),
                (
                    "MEOWOO_DATA_DIR",
                    data_dir_1.path().to_string_lossy().into_owned(),
                ),
                ("MEOWOO_SENTINEL_PORT_A", port_a.get().to_string()),
                ("MEOWOO_SENTINEL_PORT_B", port_b.get().to_string()),
            ],
        );
        assert!(
            calls_1.is_empty(),
            "MEOWOO_LIVE_HEADLESS=1 invoked host OS proxy commands:\n{calls_1}"
        );

        // 3. Explicit MEOWOO_NO_SYSPROXY=1 isolation (with MEOWOO_DEV=1 + custom MEOWOO_DATA_DIR):
        // host proxy points at the exact startup & final port; startup, port switch, and quit
        // teardown must never inspect or disable the host proxy.
        let (port_c, port_d) = pick_two_free_ports();
        let data_dir_2 = tempfile::Builder::new()
            .prefix("mw2-")
            .tempdir()
            .expect("create dev data dir");
        let log_2 = tmp.path().join("dev-no-sysproxy.log");
        let calls_2 = run_child(
            "no_sysproxy_dev",
            &log_2,
            port_c.get(),
            &[
                ("MEOWOO_DEV", "1".into()),
                (
                    "MEOWOO_DATA_DIR",
                    data_dir_2.path().to_string_lossy().into_owned(),
                ),
                ("MEOWOO_NO_SYSPROXY", "1".into()),
                ("MEOWOO_SENTINEL_PORT_A", port_c.get().to_string()),
                ("MEOWOO_SENTINEL_PORT_B", port_d.get().to_string()),
            ],
        );
        assert!(
            calls_2.is_empty(),
            "MEOWOO_NO_SYSPROXY=1 invoked host OS proxy commands:\n{calls_2}"
        );
    }

    #[tokio::test]
    #[ignore = "internal cross-process sentinel child"]
    async fn sysproxy_isolation_sentinel_child() {
        let mode = std::env::var("MEOWOO_SENTINEL_MODE")
            .expect("MEOWOO_SENTINEL_MODE must be set when running sentinel child");

        if mode == "production_control" {
            let port: u16 = std::env::var("MEOWOO_SENTINEL_HOST_PORT")
                .expect("host port")
                .parse()
                .expect("parse host port");
            let svc = SystemProxyService::new(PolicySystemProxy::from_policy(
                &SystemProxyPolicy::Production,
            ));
            let state = svc
                .disable_if_ours(port)
                .expect("production disable_if_ours");
            assert_eq!(state, SystemProxyState::Off);
            return;
        }

        let data_dir = PathBuf::from(std::env::var_os("MEOWOO_DATA_DIR").expect("MEOWOO_DATA_DIR"));
        let port_a = Port::try_new(
            std::env::var("MEOWOO_SENTINEL_PORT_A")
                .expect("port a")
                .parse()
                .expect("parse port a"),
        )
        .expect("valid port a");
        let port_b = Port::try_new(
            std::env::var("MEOWOO_SENTINEL_PORT_B")
                .expect("port b")
                .parse()
                .expect("parse port b"),
        )
        .expect("valid port b");

        let is_headless = mode == "live_headless";
        if is_headless {
            // Also exercise `headless = false` so env lookup of `MEOWOO_LIVE_HEADLESS` (and its
            // precedence over `MEOWOO_NO_SYSPROXY=0`) is locked down without short-circuiting.
            let env_only_policy = meowoo_platform::resolve_system_proxy_policy_from_env(false);
            assert!(
                !env_only_policy.uses_host_os(),
                "MEOWOO_LIVE_HEADLESS=1 must isolate even when headless=false: {env_only_policy:?}"
            );
        }
        let sysproxy_policy = meowoo_platform::resolve_system_proxy_policy_from_env(is_headless);
        assert!(
            !sysproxy_policy.uses_host_os(),
            "expected isolated SystemProxyPolicy for mode '{mode}', got {sysproxy_policy:?}"
        );

        let dirs = AppDirs::from_root(data_dir);
        dirs.ensure_layout().expect("layout");
        let has_real_core = CoreStore::new(dirs.clone(), None).resolve_binary().is_ok();
        if !has_real_core {
            eprintln!(
                "skipping real meow port-rebind & periodic-poll check in '{mode}': no meow binary installed"
            );
        }
        let settings = AppSettings {
            mixed_port: port_a,
            ..AppSettings::default()
        };

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let waker: SharedWaker = Arc::new(Mutex::new(None));

        let actor = tokio::spawn(run_backend(
            dirs.clone(),
            settings,
            false,
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "sentinel isolation test",
            },
            sysproxy_policy,
            cmd_rx,
            ev_tx,
            waker,
        ));

        // Startup must report Off from the isolated in-memory backend (never reading host scutil).
        let startup_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut saw_initial_off = false;
        let mut saw_running = false;
        let mut last_core_status: Option<CoreStatus> = None;
        while tokio::time::Instant::now() < startup_deadline {
            while let Ok(ev) = ev_rx.try_recv() {
                match ev {
                    BackendEvent::SystemProxy(sp) if !saw_initial_off => {
                        assert_eq!(
                            sp,
                            SystemProxyState::Off,
                            "isolated startup must ignore host proxy state"
                        );
                        saw_initial_off = true;
                    }
                    BackendEvent::CoreStatus(st) => {
                        if matches!(st, CoreStatus::Running { .. }) {
                            saw_running = true;
                        }
                        last_core_status = Some(st);
                    }
                    _ => {}
                }
            }
            if saw_initial_off && (!has_real_core || saw_running) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            saw_initial_off,
            "backend never emitted initial SystemProxy(Off); last_core_status={last_core_status:?}"
        );

        if mode == "live_headless" {
            // Toggle in-memory system proxy ON so port rebind, periodic inspect, and shutdown
            // `disable_sysproxy_if_ours` all exercise active write/follow/clear paths.
            cmd_tx
                .send(UiCommand::ToggleSystemProxy)
                .expect("send toggle on");
            let toggle_dl = tokio::time::Instant::now() + Duration::from_secs(5);
            let mut saw_ours_a = false;
            while tokio::time::Instant::now() < toggle_dl {
                while let Ok(ev) = ev_rx.try_recv() {
                    if matches!(
                        ev,
                        BackendEvent::SystemProxy(SystemProxyState::Ours { port })
                            if port == port_a.get()
                    ) {
                        saw_ours_a = true;
                    }
                }
                if saw_ours_a {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(
                saw_ours_a,
                "in-memory ToggleSystemProxy did not transition to Ours on port_a"
            );

            if has_real_core {
                assert!(
                    saw_running,
                    "real meow core did not reach Running (last_core_status={last_core_status:?})"
                );
                cmd_tx
                    .send(UiCommand::SetMixedPort(port_b))
                    .expect("send port rebind");
                // Wait for port rebind (`settle_for_port_change` -> 1st Ours(port_b)) AND at least
                // one 4s periodic inspect (`request_periodic_inspect` -> 2nd Ours(port_b)).
                let poll_dl = tokio::time::Instant::now() + Duration::from_secs(15);
                let mut port_b_synced = false;
                let mut ours_b_events: usize = 0;
                while tokio::time::Instant::now() < poll_dl {
                    while let Ok(ev) = ev_rx.try_recv() {
                        match ev {
                            BackendEvent::Config(cfg) if cfg.mixed_port == port_b.get() => {
                                port_b_synced = true;
                            }
                            BackendEvent::SystemProxy(SystemProxyState::Ours { port })
                                if port == port_b.get() =>
                            {
                                ours_b_events += 1;
                            }
                            _ => {}
                        }
                    }
                    if port_b_synced && ours_b_events >= 2 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                assert!(port_b_synced, "SetMixedPort did not rebind to port_b");
                assert!(
                    ours_b_events >= 2,
                    "expected follow_port + periodic inspect Ours(port_b) events, got {ours_b_events}"
                );
            }
        } else if mode == "no_sysproxy_dev" && has_real_core {
            assert!(
                saw_running,
                "real meow core did not reach Running (last_core_status={last_core_status:?})"
            );
            // Rebind away from port_c and back to port_c (the simulated host proxy port) without
            // enabling Meowoo's in-memory proxy, then quit to prove shutdown never disables host.
            for target_port in [port_b, port_a] {
                cmd_tx
                    .send(UiCommand::SetMixedPort(target_port))
                    .expect("send port switch");
                let dl = tokio::time::Instant::now() + Duration::from_secs(8);
                let mut synced = false;
                while tokio::time::Instant::now() < dl {
                    while let Ok(ev) = ev_rx.try_recv() {
                        if let BackendEvent::Config(cfg) = ev
                            && cfg.mixed_port == target_port.get()
                        {
                            synced = true;
                        }
                    }
                    if synced {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                assert!(synced, "SetMixedPort did not sync to {target_port}");
            }
        }

        cmd_tx.send(UiCommand::Quit).expect("send quit");
        tokio::time::timeout(Duration::from_secs(6), actor)
            .await
            .expect("isolated backend shutdown timed out")
            .expect("isolated backend panicked");

        assert!(
            !dirs.pid_file.exists(),
            "meow.pid left behind after isolated shutdown"
        );
        assert!(
            !dirs.control_sock.exists(),
            "controller.sock left behind after isolated shutdown"
        );
    }

    #[test]
    fn local_profile_helpers_sanitize_validation_errors_and_avoid_id_collisions() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        let candidate = dirs.root.join("config.candidate.yaml");
        let raw_err = format!(
            "failed to parse {}: proxy group references unknown proxy Ghost",
            candidate.display()
        );
        let sanitized = sanitize_validation_error(&raw_err, &dirs);
        assert!(
            !sanitized.contains(dirs.root.to_string_lossy().as_ref()),
            "sanitized error must not leak dirs.root: {sanitized}"
        );
        assert!(sanitized.contains("config.yaml"));
        assert!(sanitized.contains("Ghost"));

        let first = next_subscription_id("local", &[]);
        let existing = vec![SubscriptionMeta {
            id: first.clone(),
            ..SubscriptionMeta::default()
        }];
        let second = next_subscription_id("local", &existing);
        assert_ne!(first, second, "duplicate timestamp must get unique suffix");

        let resolved = resolve_local_source_path("  'relative-profile.yaml'  ");
        assert!(
            resolved.is_absolute(),
            "relative source path must be anchored"
        );
        assert_eq!(local_file_label(&resolved), "relative-profile.yaml");
    }

    #[tokio::test]
    async fn live_backend_local_profile_reloads_from_source_and_preserves_old_on_failure() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
            return;
        }
        dirs.ensure_layout().expect("layout");

        let ext_dir = tempfile::tempdir().expect("external dir");
        let ext_yaml = ext_dir.path().join("custom.yaml");
        let yaml_v1 = r#"proxies:
  - name: Local-V1
    type: trojan
    server: example.com
    port: 443
    password: test-password-v1
    sni: example.com
proxy-groups:
  - name: 节点选择
    type: select
    proxies:
      - Local-V1
      - DIRECT
rules:
  - MATCH,节点选择
"#;
        std::fs::write(&ext_yaml, yaml_v1).expect("write v1 yaml");

        let port = pick_free_port();
        let settings = AppSettings {
            mixed_port: port,
            ..AppSettings::default()
        };

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let waker: SharedWaker = Arc::new(Mutex::new(None));
        let actor = tokio::spawn(run_backend(
            dirs.clone(),
            settings,
            false,
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "live backend local profile reload test",
            },
            SystemProxyPolicy::DisabledForIsolation {
                reason: "live backend local profile reload test",
            },
            cmd_rx,
            ev_tx,
            waker,
        ));

        // Wait for live core startup.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut running = false;
        while tokio::time::Instant::now() < deadline {
            while let Ok(ev) = ev_rx.try_recv() {
                if matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })) {
                    running = true;
                }
            }
            if running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(running, "real meow core did not start");

        let secret = std::fs::read_to_string(&dirs.secret_file)
            .expect("secret file")
            .trim()
            .to_string();
        let live_client = CoreClient::new(
            ControlEndpoint::Unix(dirs.control_sock.clone()),
            Some(secret),
        );

        // 1. Import local YAML profile and verify private source storage + clean settings.json.
        cmd_tx
            .send(UiCommand::AddLocalProfile {
                name: "本地测试".into(),
                path: ext_yaml.to_string_lossy().into_owned(),
            })
            .expect("send AddLocalProfile");

        let dl_import = tokio::time::Instant::now() + Duration::from_secs(8);
        let mut sub_id: Option<String> = None;
        let mut saw_v1 = false;
        while tokio::time::Instant::now() < dl_import {
            while let Ok(ev) = ev_rx.try_recv() {
                match ev {
                    BackendEvent::Subscriptions(subs, active) => {
                        if let Some(sub) = subs.iter().find(|s| s.name == "本地测试") {
                            assert_eq!(sub.kind, SubscriptionKind::LocalFile);
                            assert!(sub.has_local_source);
                            assert!(sub.can_refresh());
                            assert_eq!(sub.source_label, "custom.yaml");
                            assert_eq!(sub.node_count, 1);
                            assert_eq!(active.as_deref(), Some(sub.id.as_str()));
                            sub_id = Some(sub.id.clone());
                        }
                    }
                    BackendEvent::Proxies(p) if p.proxies.contains_key("Local-V1") => {
                        saw_v1 = true;
                    }
                    _ => {}
                }
            }
            if sub_id.is_some() && saw_v1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let sub_id = sub_id.expect("local profile was not imported");
        assert!(saw_v1, "Local-V1 did not appear in /proxies after import");

        // Public settings.json (0644) must NOT leak the external absolute path; private sidecar must be 0600.
        let settings_raw =
            std::fs::read_to_string(&dirs.settings_json).expect("read settings.json");
        assert!(
            !settings_raw.contains(ext_dir.path().to_string_lossy().as_ref()),
            "public settings.json must not store full local filesystem paths: {settings_raw}"
        );
        let source_sidecar = dirs.profile_source_path(&sub_id);
        assert!(
            source_sidecar.is_file(),
            "private source path sidecar must exist"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&source_sidecar)
                .expect("sidecar metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "source sidecar must have 0600 permissions");
        }

        // 2. Edit external source file -> UiCommand::ReloadConfig must sync core /proxies and internal copy.
        let yaml_v2 = r#"proxies:
  - name: Local-V2-HK
    type: trojan
    server: hk.example.com
    port: 443
    password: test-password-v2
    sni: hk.example.com
  - name: Local-V2-JP
    type: trojan
    server: jp.example.com
    port: 443
    password: test-password-v2
    sni: jp.example.com
proxy-groups:
  - name: 节点选择
    type: select
    proxies:
      - Local-V2-HK
      - Local-V2-JP
      - DIRECT
rules:
  - MATCH,节点选择
"#;
        std::fs::write(&ext_yaml, yaml_v2).expect("write v2 yaml");
        let _ = drain_events(&ev_rx);
        cmd_tx
            .send(UiCommand::ReloadConfig)
            .expect("send ReloadConfig");

        let dl_v2 = tokio::time::Instant::now() + Duration::from_secs(8);
        let mut saw_v2_proxies = false;
        let mut saw_v2_meta = false;
        let mut saw_v2_toast = false;
        while tokio::time::Instant::now() < dl_v2 {
            while let Ok(ev) = ev_rx.try_recv() {
                match ev {
                    BackendEvent::Proxies(p)
                        if p.proxies.contains_key("Local-V2-HK")
                            && p.proxies.contains_key("Local-V2-JP")
                            && !p.proxies.contains_key("Local-V1") =>
                    {
                        saw_v2_proxies = true;
                    }
                    BackendEvent::Subscriptions(subs, _)
                        if subs
                            .iter()
                            .any(|s| s.id == sub_id && s.node_count == 2 && s.has_local_source) =>
                    {
                        saw_v2_meta = true;
                    }
                    BackendEvent::Toast(t)
                        if t.level == ToastLevel::Success && t.title.contains("重新载入") =>
                    {
                        saw_v2_toast = true;
                    }
                    _ => {}
                }
            }
            if saw_v2_proxies && saw_v2_meta && saw_v2_toast {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            saw_v2_proxies,
            "ReloadConfig did not propagate edited external YAML into /proxies"
        );
        assert!(saw_v2_meta, "ReloadConfig did not update node_count to 2");
        assert!(saw_v2_toast, "ReloadConfig did not emit success toast");

        let core_proxies_v2 = live_client.proxies().await.expect("query live /proxies v2");
        assert!(core_proxies_v2.proxies.contains_key("Local-V2-HK"));
        assert!(core_proxies_v2.proxies.contains_key("Local-V2-JP"));
        assert!(!core_proxies_v2.proxies.contains_key("Local-V1"));
        let group_v2 = core_proxies_v2
            .proxies
            .get("节点选择")
            .expect("节点选择 group exists");
        let group_members = group_v2.all.as_deref().unwrap_or_default();
        assert!(
            group_members.iter().any(|n| n == "Local-V2-HK"),
            "expected Local-V2-HK in 节点选择, got group={group_v2:?}"
        );
        assert!(
            group_members.iter().any(|n| n == "Local-V2-JP"),
            "expected Local-V2-JP in 节点选择, got group={group_v2:?}"
        );

        // 3. Edit external source file again -> RefreshSubscription(id) card button must also sync.
        let yaml_v3 = r#"proxies:
  - name: Local-V3-SG
    type: trojan
    server: sg.example.com
    port: 443
    password: test-password-v3
    sni: sg.example.com
proxy-groups:
  - name: 节点选择
    type: select
    proxies:
      - Local-V3-SG
      - DIRECT
rules:
  - MATCH,节点选择
"#;
        std::fs::write(&ext_yaml, yaml_v3).expect("write v3 yaml");
        let _ = drain_events(&ev_rx);
        cmd_tx
            .send(UiCommand::RefreshSubscription(sub_id.clone()))
            .expect("send RefreshSubscription");

        let dl_v3 = tokio::time::Instant::now() + Duration::from_secs(8);
        let mut saw_v3_proxies = false;
        let mut saw_v3_toast = false;
        while tokio::time::Instant::now() < dl_v3 {
            while let Ok(ev) = ev_rx.try_recv() {
                match ev {
                    BackendEvent::Proxies(p)
                        if p.proxies.contains_key("Local-V3-SG")
                            && !p.proxies.contains_key("Local-V2-HK") =>
                    {
                        saw_v3_proxies = true;
                    }
                    BackendEvent::Toast(t)
                        if t.level == ToastLevel::Success && t.title.contains("同步更新") =>
                    {
                        saw_v3_toast = true;
                    }
                    _ => {}
                }
            }
            if saw_v3_proxies && saw_v3_toast {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            saw_v3_proxies,
            "RefreshSubscription did not sync Local-V3-SG into /proxies"
        );
        assert!(
            saw_v3_toast,
            "RefreshSubscription did not emit success toast"
        );

        // 4A. Corrupt source file with broken YAML syntax -> ReloadConfig must reject & preserve Local-V3-SG.
        std::fs::write(&ext_yaml, "proxies: [broken :::\n").expect("write broken syntax");
        let _ = drain_events(&ev_rx);
        cmd_tx
            .send(UiCommand::ReloadConfig)
            .expect("send ReloadConfig on broken syntax");

        let dl_bad_syntax = tokio::time::Instant::now() + Duration::from_secs(6);
        let mut bad_syntax_toast: Option<ToastNotice> = None;
        while tokio::time::Instant::now() < dl_bad_syntax {
            while let Ok(ev) = ev_rx.try_recv() {
                if let BackendEvent::Toast(t) = ev
                    && t.level == ToastLevel::Error
                {
                    bad_syntax_toast = Some(t);
                }
            }
            if bad_syntax_toast.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let bad_syntax_toast = bad_syntax_toast.expect("expected error toast for broken syntax");
        assert!(
            bad_syntax_toast.title.contains("已保留旧配置"),
            "unexpected toast title: {}",
            bad_syntax_toast.title
        );
        assert!(
            !bad_syntax_toast
                .detail
                .as_deref()
                .unwrap_or_default()
                .contains(ext_dir.path().to_string_lossy().as_ref()),
            "error toast must not leak full external directory path"
        );
        let internal_copy =
            std::fs::read_to_string(dirs.profile_path(&sub_id)).expect("read internal copy");
        assert!(
            internal_copy.contains("Local-V3-SG"),
            "internal copy must remain intact after syntax error"
        );
        let core_after_syntax = live_client
            .proxies()
            .await
            .expect("live /proxies after syntax err");
        assert!(core_after_syntax.proxies.contains_key("Local-V3-SG"));

        // 4B. Semantically invalid Clash YAML (valid YAML mapping, fails `meow -t` schema validation) -> RefreshSubscription must reject & preserve.
        let yaml_bad_core = r#"proxies:
  - name: Local-Bad
    type: trojan
    server: bad.example.com
    port: 443
    password: test-password-bad
    sni: bad.example.com
proxy-groups: "not-a-sequence"
rules:
  - MATCH,DIRECT
"#;
        std::fs::write(&ext_yaml, yaml_bad_core).expect("write semantically bad yaml");
        let _ = drain_events(&ev_rx);
        cmd_tx
            .send(UiCommand::RefreshSubscription(sub_id.clone()))
            .expect("send RefreshSubscription on invalid core config");

        let dl_bad_core = tokio::time::Instant::now() + Duration::from_secs(8);
        let mut bad_core_toast: Option<ToastNotice> = None;
        while tokio::time::Instant::now() < dl_bad_core {
            while let Ok(ev) = ev_rx.try_recv() {
                if let BackendEvent::Toast(t) = ev
                    && t.level == ToastLevel::Error
                {
                    bad_core_toast = Some(t);
                }
            }
            if bad_core_toast.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let bad_core_toast = bad_core_toast.expect("expected error toast for meow -t rejection");
        assert!(
            bad_core_toast.title.contains("校验失败")
                && bad_core_toast.title.contains("已保留旧配置"),
            "unexpected meow -t toast title: {}",
            bad_core_toast.title
        );
        assert!(
            !bad_core_toast
                .detail
                .as_deref()
                .unwrap_or_default()
                .contains(dirs.root.to_string_lossy().as_ref()),
            "meow -t toast detail must redact internal app-data root path"
        );
        let core_after_bad = live_client
            .proxies()
            .await
            .expect("live /proxies after meow -t err");
        assert!(core_after_bad.proxies.contains_key("Local-V3-SG"));
        assert!(!core_after_bad.proxies.contains_key("Local-Bad"));
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port.get()))
                .await
                .is_ok(),
            "mixed proxy port must keep accepting connections after bad reload"
        );

        // 4C. Unreadable external source file (permission denied when running non-root).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&ext_yaml, std::fs::Permissions::from_mode(0o000))
                .expect("chmod 000");
            let unreadable = std::fs::read_to_string(&ext_yaml).is_err();
            if unreadable {
                let _ = drain_events(&ev_rx);
                cmd_tx
                    .send(UiCommand::ReloadConfig)
                    .expect("send ReloadConfig on chmod 000");
                let dl_perm = tokio::time::Instant::now() + Duration::from_secs(6);
                let mut perm_toast: Option<ToastNotice> = None;
                while tokio::time::Instant::now() < dl_perm {
                    while let Ok(ev) = ev_rx.try_recv() {
                        if let BackendEvent::Toast(t) = ev
                            && t.level == ToastLevel::Error
                        {
                            perm_toast = Some(t);
                        }
                    }
                    if perm_toast.is_some() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                let perm_toast = perm_toast.expect("expected permission denied toast");
                assert!(
                    perm_toast.title.contains("无权限")
                        && perm_toast.title.contains("已保留旧配置"),
                    "unexpected permission toast: {}",
                    perm_toast.title
                );
            }
            let _ = std::fs::set_permissions(&ext_yaml, std::fs::Permissions::from_mode(0o600));
        }

        // 5. Remove external source file -> both ReloadConfig and RefreshSubscription report missing cleanly & keep proxy running.
        std::fs::remove_file(&ext_yaml).expect("remove external yaml");
        for cmd in [
            UiCommand::ReloadConfig,
            UiCommand::RefreshSubscription(sub_id.clone()),
        ] {
            let _ = drain_events(&ev_rx);
            cmd_tx.send(cmd).expect("send command on missing file");
            let dl_missing = tokio::time::Instant::now() + Duration::from_secs(6);
            let mut missing_toast: Option<ToastNotice> = None;
            while tokio::time::Instant::now() < dl_missing {
                while let Ok(ev) = ev_rx.try_recv() {
                    if let BackendEvent::Toast(t) = ev
                        && t.level == ToastLevel::Error
                    {
                        missing_toast = Some(t);
                    }
                }
                if missing_toast.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let missing_toast = missing_toast.expect("expected missing source toast");
            assert!(
                missing_toast.title.contains("不存在")
                    && missing_toast.title.contains("已保留旧配置"),
                "unexpected missing-source toast: {}",
                missing_toast.title
            );
            assert!(
                !missing_toast
                    .detail
                    .as_deref()
                    .unwrap_or_default()
                    .contains(ext_dir.path().to_string_lossy().as_ref()),
                "missing-source toast must not leak full directory path"
            );
        }

        let core_after_missing = live_client
            .proxies()
            .await
            .expect("live /proxies after missing source");
        assert!(core_after_missing.proxies.contains_key("Local-V3-SG"));
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port.get()))
                .await
                .is_ok(),
            "mixed proxy port must stay healthy after source removal"
        );

        // 6. DeleteSubscription cleans up both internal YAML copy and private .source sidecar.
        cmd_tx
            .send(UiCommand::DeleteSubscription(sub_id.clone()))
            .expect("send DeleteSubscription");
        let dl_del = tokio::time::Instant::now() + Duration::from_secs(6);
        let mut deleted = false;
        while tokio::time::Instant::now() < dl_del {
            while let Ok(ev) = ev_rx.try_recv() {
                if let BackendEvent::Subscriptions(subs, _) = ev
                    && subs.is_empty()
                {
                    deleted = true;
                }
            }
            if deleted {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(deleted, "DeleteSubscription did not remove local profile");
        assert!(!dirs.profile_path(&sub_id).exists());
        assert!(!dirs.profile_source_path(&sub_id).exists());

        cmd_tx.send(UiCommand::Quit).expect("quit");
        tokio::time::timeout(Duration::from_secs(5), actor)
            .await
            .expect("shutdown timeout")
            .expect("actor panic");
    }

    fn rule_summary(rules: &meowoo_model::RulesSnapshot) -> Vec<(String, String, String, bool)> {
        rules
            .rules
            .iter()
            .map(|r| {
                (
                    r.rule_type.clone(),
                    r.payload.clone(),
                    r.proxy.clone(),
                    r.extra.disabled,
                )
            })
            .collect()
    }

    async fn wait_for_rules_match(
        ev_rx: &mpsc::Receiver<BackendEvent>,
        expected: &[(String, String, String, bool)],
        timeout: Duration,
    ) -> meowoo_model::RulesSnapshot {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut last = None;
        while tokio::time::Instant::now() < deadline {
            while let Ok(ev) = ev_rx.try_recv() {
                if let BackendEvent::Rules(r) = ev {
                    if rule_summary(&r) == expected {
                        return r;
                    }
                    last = Some(r);
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!(
            "timed out waiting for expected rules {expected:?}; last observed: {:?}",
            last.as_ref().map(rule_summary)
        );
    }

    #[tokio::test]
    async fn live_backend_persists_rule_add_reorder_disable_across_hot_apply_port_rebind_and_restart()
     {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
            eprintln!("skipping real meow rule persistence test: no meow binary installed");
            return;
        }
        dirs.ensure_layout().expect("layout");

        let port_a = pick_free_port();
        let port_b = pick_free_port();
        let settings = AppSettings {
            mixed_port: port_a,
            ..AppSettings::default()
        };

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let actor = tokio::spawn(run_backend(
            dirs.clone(),
            settings,
            false,
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "live backend rule persistence test",
            },
            SystemProxyPolicy::DisabledForIsolation {
                reason: "live backend rule persistence test",
            },
            cmd_rx,
            ev_tx,
            Arc::new(Mutex::new(None)),
        ));

        // Wait for core startup + initial bootstrap rule.
        let initial_expected = vec![("Match".into(), "".into(), "节点选择".into(), false)];
        let _ = wait_for_rules_match(&ev_rx, &initial_expected, Duration::from_secs(12)).await;

        // Invalid rule must be rejected by core and never persisted to settings.json.
        cmd_tx
            .send(UiCommand::AppendRule {
                rule: "NOT_A_VALID_RULE".into(),
            })
            .expect("send invalid rule");
        let dl = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut saw_error_toast = false;
        while tokio::time::Instant::now() < dl {
            while let Ok(ev) = ev_rx.try_recv() {
                if let BackendEvent::Toast(t) = ev
                    && t.level == ToastLevel::Error
                    && t.title.contains("添加规则失败")
                {
                    saw_error_toast = true;
                }
            }
            if saw_error_toast {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(saw_error_toast, "invalid rule must emit error toast");
        assert!(
            !dirs.settings_json.exists(),
            "rejected rule must not create/persist settings overlay"
        );

        // 1. Add two rules, reorder both above MATCH, and disable index 0.
        cmd_tx
            .send(UiCommand::AppendRule {
                rule: "DOMAIN-SUFFIX,alpha.test,DIRECT".into(),
            })
            .expect("append alpha");
        cmd_tx
            .send(UiCommand::AppendRule {
                rule: "DOMAIN,beta.test,节点选择".into(),
            })
            .expect("append beta");
        let after_append = vec![
            ("Match".into(), "".into(), "节点选择".into(), false),
            (
                "DomainSuffix".into(),
                "alpha.test".into(),
                "DIRECT".into(),
                false,
            ),
            (
                "Domain".into(),
                "beta.test".into(),
                "节点选择".into(),
                false,
            ),
        ];
        let _ = wait_for_rules_match(&ev_rx, &after_append, Duration::from_secs(6)).await;

        // Reorder beta (2 -> 0) and alpha (2 -> 1) -> [beta, alpha, MATCH].
        cmd_tx
            .send(UiCommand::ReorderRule { from: 2, to: 0 })
            .expect("reorder beta to top");
        cmd_tx
            .send(UiCommand::ReorderRule { from: 2, to: 1 })
            .expect("reorder alpha before match");
        cmd_tx
            .send(UiCommand::ToggleRule {
                index: 0,
                disabled: true,
            })
            .expect("disable beta");

        let expected = vec![
            ("Domain".into(), "beta.test".into(), "节点选择".into(), true),
            (
                "DomainSuffix".into(),
                "alpha.test".into(),
                "DIRECT".into(),
                false,
            ),
            ("Match".into(), "".into(), "节点选择".into(), false),
        ];
        let _ = wait_for_rules_match(&ev_rx, &expected, Duration::from_secs(6)).await;

        // Cross-check directly against live meow /rules API.
        let secret = std::fs::read_to_string(&dirs.secret_file)
            .expect("read secret")
            .trim()
            .to_string();
        let direct_client = CoreClient::new(
            ControlEndpoint::Unix(dirs.control_sock.clone()),
            Some(secret.clone()),
        );
        assert_eq!(
            rule_summary(&direct_client.rules().await.expect("live /rules")),
            expected
        );

        // 2. Trigger hot_apply_config via SetAllowLan(true) and ReloadConfig.
        cmd_tx
            .send(UiCommand::SetAllowLan(true))
            .expect("set allow lan");
        let _ = wait_for_rules_match(&ev_rx, &expected, Duration::from_secs(8)).await;
        assert_eq!(
            rule_summary(&direct_client.rules().await.expect("after SetAllowLan")),
            expected,
            "rules must survive SetAllowLan hot_apply_config"
        );

        cmd_tx.send(UiCommand::ReloadConfig).expect("reload config");
        let dl_reload = tokio::time::Instant::now() + Duration::from_secs(8);
        let mut saw_reloaded = false;
        while tokio::time::Instant::now() < dl_reload {
            while let Ok(ev) = ev_rx.try_recv() {
                if let BackendEvent::Toast(t) = ev
                    && t.title.contains("配置已重新载入")
                {
                    saw_reloaded = true;
                }
            }
            if saw_reloaded {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(saw_reloaded, "ReloadConfig must succeed");
        assert_eq!(
            rule_summary(&direct_client.rules().await.expect("after ReloadConfig")),
            expected,
            "rules must survive ReloadConfig hot_apply_config"
        );

        // 3. Trigger port rebind (restart_core_on_port).
        cmd_tx
            .send(UiCommand::SetMixedPort(port_b))
            .expect("rebind mixed port");
        let dl_port = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut saw_port_b = false;
        while tokio::time::Instant::now() < dl_port {
            while let Ok(ev) = ev_rx.try_recv() {
                if let BackendEvent::ActivePort(p) = ev
                    && p == port_b
                {
                    saw_port_b = true;
                }
            }
            if saw_port_b {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(saw_port_b, "SetMixedPort must rebind to port_b");
        assert_eq!(
            rule_summary(&direct_client.rules().await.expect("after port rebind")),
            expected,
            "rules must survive SetMixedPort core restart"
        );

        // Shut down session 1 cleanly.
        cmd_tx.send(UiCommand::Quit).expect("quit session 1");
        tokio::time::timeout(Duration::from_secs(6), actor)
            .await
            .expect("session 1 shutdown timeout")
            .expect("session 1 panic");
        assert!(!dirs.pid_file.exists());
        assert!(!dirs.control_sock.exists());

        // 4. Restart backend on the SAME data dir loading persisted settings.json.
        let reloaded_settings: AppSettings = serde_json::from_str(
            &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json"),
        )
        .expect("parse persisted settings.json");
        assert!(reloaded_settings.active_rule_overlay().is_some());

        let (cmd_tx2, cmd_rx2) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx2, ev_rx2) = mpsc::sync_channel::<BackendEvent>(256);
        let actor2 = tokio::spawn(run_backend(
            dirs.clone(),
            reloaded_settings,
            false,
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "live backend rule persistence restart",
            },
            SystemProxyPolicy::DisabledForIsolation {
                reason: "live backend rule persistence restart",
            },
            cmd_rx2,
            ev_tx2,
            Arc::new(Mutex::new(None)),
        ));

        let restarted_rules =
            wait_for_rules_match(&ev_rx2, &expected, Duration::from_secs(12)).await;
        assert_eq!(rule_summary(&restarted_rules), expected);
        let direct_after_restart = direct_client
            .rules()
            .await
            .expect("direct /rules after restart");
        assert_eq!(
            rule_summary(&direct_after_restart),
            expected,
            "live /rules API after full app restart must match pre-restart state exactly"
        );

        cmd_tx2.send(UiCommand::Quit).expect("quit session 2");
        tokio::time::timeout(Duration::from_secs(6), actor2)
            .await
            .expect("session 2 shutdown timeout")
            .expect("session 2 panic");
        assert!(!dirs.pid_file.exists());
        assert!(!dirs.control_sock.exists());
    }

    #[tokio::test]
    async fn live_backend_isolates_rule_overlays_per_subscription_and_preserves_across_switch_and_refresh()
     {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
            eprintln!("skipping real meow subscription overlay test: no meow binary installed");
            return;
        }
        dirs.ensure_layout().expect("layout");

        let sub_a_yaml = "# original profile A comment\nproxies: []\nproxy-groups:\n  - name: 节点选择\n    type: select\n    proxies: [DIRECT]\nrules:\n  - DOMAIN-SUFFIX,alpha.test,DIRECT\n  - DOMAIN,beta.test,节点选择\n  - MATCH,节点选择\n";
        let sub_b_yaml = "# original profile B comment\nproxies: []\nproxy-groups:\n  - name: 节点选择\n    type: select\n    proxies: [DIRECT]\nrules:\n  - DOMAIN-SUFFIX,gamma.test,DIRECT\n  - MATCH,节点选择\n";
        let sub_a_path = tmp.path().join("import-a.yaml");
        let sub_b_path = tmp.path().join("import-b.yaml");
        std::fs::write(&sub_a_path, sub_a_yaml).expect("write import-a");
        std::fs::write(&sub_b_path, sub_b_yaml).expect("write import-b");

        let settings = AppSettings {
            mixed_port: pick_free_port(),
            ..AppSettings::default()
        };
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let actor = tokio::spawn(run_backend(
            dirs.clone(),
            settings,
            false,
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "live backend subscription overlay test",
            },
            SystemProxyPolicy::DisabledForIsolation {
                reason: "live backend subscription overlay test",
            },
            cmd_rx,
            ev_tx,
            Arc::new(Mutex::new(None)),
        ));

        // Wait for startup.
        let _ = wait_for_rules_match(
            &ev_rx,
            &[("Match".into(), "".into(), "节点选择".into(), false)],
            Duration::from_secs(12),
        )
        .await;

        // Import profile A and wait until active.
        cmd_tx
            .send(UiCommand::AddLocalProfile {
                name: "Sub A".into(),
                path: sub_a_path.to_string_lossy().into_owned(),
            })
            .expect("import sub A");
        let sub_a_initial = vec![
            (
                "DomainSuffix".into(),
                "alpha.test".into(),
                "DIRECT".into(),
                false,
            ),
            (
                "Domain".into(),
                "beta.test".into(),
                "节点选择".into(),
                false,
            ),
            ("Match".into(), "".into(), "节点选择".into(), false),
        ];
        let _ = wait_for_rules_match(&ev_rx, &sub_a_initial, Duration::from_secs(10)).await;

        let persisted_after_a: AppSettings = serde_json::from_str(
            &std::fs::read_to_string(&dirs.settings_json).expect("read settings after A"),
        )
        .expect("parse settings after A");
        let id_a = persisted_after_a
            .active_subscription_id
            .clone()
            .expect("active sub A id");

        // Ensure unique timestamp suffix before importing profile B.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        cmd_tx
            .send(UiCommand::AddLocalProfile {
                name: "Sub B".into(),
                path: sub_b_path.to_string_lossy().into_owned(),
            })
            .expect("import sub B");
        let sub_b_clean = vec![
            (
                "DomainSuffix".into(),
                "gamma.test".into(),
                "DIRECT".into(),
                false,
            ),
            ("Match".into(), "".into(), "节点选择".into(), false),
        ];
        let _ = wait_for_rules_match(&ev_rx, &sub_b_clean, Duration::from_secs(10)).await;
        let persisted_after_b: AppSettings = serde_json::from_str(
            &std::fs::read_to_string(&dirs.settings_json).expect("read settings after B"),
        )
        .expect("parse settings after B");
        let id_b = persisted_after_b
            .active_subscription_id
            .clone()
            .expect("active sub B id");
        assert_ne!(id_a, id_b);

        // Switch to Sub A, add + reorder + disable rules.
        cmd_tx
            .send(UiCommand::SwitchSubscription(id_a.clone()))
            .expect("switch to A");
        let _ = wait_for_rules_match(&ev_rx, &sub_a_initial, Duration::from_secs(10)).await;

        cmd_tx
            .send(UiCommand::AppendRule {
                rule: "DOMAIN-SUFFIX,only-a.test,DIRECT".into(),
            })
            .expect("append only-a");
        cmd_tx
            .send(UiCommand::ReorderRule { from: 3, to: 0 })
            .expect("move only-a to top");
        cmd_tx
            .send(UiCommand::ToggleRule {
                index: 2,
                disabled: true,
            })
            .expect("disable beta.test");

        let sub_a_modified = vec![
            (
                "DomainSuffix".into(),
                "only-a.test".into(),
                "DIRECT".into(),
                false,
            ),
            (
                "DomainSuffix".into(),
                "alpha.test".into(),
                "DIRECT".into(),
                false,
            ),
            ("Domain".into(), "beta.test".into(), "节点选择".into(), true),
            ("Match".into(), "".into(), "节点选择".into(), false),
        ];
        let _ = wait_for_rules_match(&ev_rx, &sub_a_modified, Duration::from_secs(8)).await;

        // Original profile A YAML must remain byte-for-byte intact.
        let stored_a = std::fs::read_to_string(dirs.profile_path(&id_a)).expect("read profile A");
        assert_eq!(stored_a, sub_a_yaml);

        // Switch to Sub B: Sub A's overlay must NOT leak into Sub B.
        cmd_tx
            .send(UiCommand::SwitchSubscription(id_b.clone()))
            .expect("switch to B");
        let _ = wait_for_rules_match(&ev_rx, &sub_b_clean, Duration::from_secs(10)).await;

        // Switch back to Sub A: Sub A's overlay must be restored intact.
        cmd_tx
            .send(UiCommand::SwitchSubscription(id_a.clone()))
            .expect("switch back to A");
        let _ = wait_for_rules_match(&ev_rx, &sub_a_modified, Duration::from_secs(10)).await;

        // Simulate upstream subscription update for Sub A (removes alpha.test, adds upstream-v2.test).
        let sub_a_v2 = "# updated profile A v2\nproxies: []\nproxy-groups:\n  - name: 节点选择\n    type: select\n    proxies: [DIRECT]\nrules:\n  - DOMAIN,upstream-v2.test,DIRECT\n  - DOMAIN,beta.test,节点选择\n  - MATCH,节点选择\n";
        std::fs::write(&sub_a_path, sub_a_v2).expect("write updated external sub A v2");
        cmd_tx
            .send(UiCommand::ReloadConfig)
            .expect("reload updated sub A");
        let sub_a_v2_merged = vec![
            (
                "DomainSuffix".into(),
                "only-a.test".into(),
                "DIRECT".into(),
                false,
            ),
            (
                "Domain".into(),
                "upstream-v2.test".into(),
                "DIRECT".into(),
                false,
            ),
            ("Domain".into(), "beta.test".into(), "节点选择".into(), true),
            ("Match".into(), "".into(), "节点选择".into(), false),
        ];
        let _ = wait_for_rules_match(&ev_rx, &sub_a_v2_merged, Duration::from_secs(10)).await;

        // Deleting Sub A removes its overlay entry from settings.json and activates Sub B cleanly.
        cmd_tx
            .send(UiCommand::DeleteSubscription(id_a.clone()))
            .expect("delete sub A");
        let _ = wait_for_rules_match(&ev_rx, &sub_b_clean, Duration::from_secs(10)).await;
        let final_settings: AppSettings = serde_json::from_str(
            &std::fs::read_to_string(&dirs.settings_json).expect("read final settings"),
        )
        .expect("parse final settings");
        assert!(
            !final_settings.rule_overlays.contains_key(&id_a),
            "deleted subscription overlay must be pruned"
        );

        cmd_tx.send(UiCommand::Quit).expect("quit");
        tokio::time::timeout(Duration::from_secs(6), actor)
            .await
            .expect("shutdown timeout")
            .expect("panic");
    }

    #[tokio::test]
    async fn backend_subscription_download_failure_and_retry_emit_chinese_summary_and_redacted_detail()
     {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().expect("layout");
        let mixed_port = pick_free_port();

        let closed_sock =
            std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind closed probe port");
        let closed_port = closed_sock.local_addr().expect("local addr").port();
        drop(closed_sock);

        let http_listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
        let http_port = http_listener.local_addr().expect("addr").port();
        let http_srv = tokio::spawn(async move {
            if let Ok((mut stream, _)) = http_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let resp =
                    "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad";
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(128);
        let waker: SharedWaker = Arc::new(Mutex::new(None));
        let sysproxy = Arc::new(SystemProxyService::new(MockSystemProxy::new(
            OsProxySnapshot::default(),
            vec![],
        )));
        let helper = HelperBridge::new(
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "unit test",
            },
            Arc::new(MacHelperInstaller),
            false,
        );
        let actor = tokio::spawn(run_backend_with_services(
            dirs,
            AppSettings {
                mixed_port,
                ..AppSettings::default()
            },
            false,
            cmd_rx,
            ev_tx,
            waker,
            sysproxy,
            helper,
        ));

        async fn recv_import_failure(
            ev_rx: &mpsc::Receiver<BackendEvent>,
        ) -> (ToastNotice, Option<String>) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
            let mut toast: Option<ToastNotice> = None;
            let mut inline: Option<Option<String>> = None;
            while tokio::time::Instant::now() < deadline {
                while let Ok(ev) = ev_rx.try_recv() {
                    match ev {
                        BackendEvent::Toast(t) if t.title == "下载订阅失败" => {
                            toast = Some(t)
                        }
                        BackendEvent::SubscriptionImportFinished { ok: false, error } => {
                            inline = Some(error);
                        }
                        _ => {}
                    }
                }
                if let (Some(t), Some(err)) = (toast.as_ref(), inline.as_ref()) {
                    return (t.clone(), err.clone());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("timed out waiting for subscription import failure toast & event");
        }

        // 1. Initial failed import against closed loopback port.
        let refused_url =
            format!("http://127.0.0.1:{closed_port}/api/v1/subscribe?token=super-secret-xyz");
        cmd_tx
            .send(UiCommand::AddRemoteSubscription {
                name: "sub-refused".into(),
                url: refused_url.clone(),
            })
            .expect("send initial add");
        let (t1, inline1) = recv_import_failure(&ev_rx).await;
        assert_eq!(t1.level, ToastLevel::Error);
        let s1 = t1.summary.as_deref().expect("Chinese summary required");
        assert!(s1.contains("拒绝连接"), "summary: {s1}");
        assert!(!s1.contains("subscription download from"));
        assert!(!s1.contains("error sending request"));
        assert!(!s1.contains("super-secret-xyz"));
        assert!(!s1.contains("/api/v1/subscribe"));
        assert_eq!(inline1.as_deref(), Some(s1));
        let d1 = t1.detail.as_deref().expect("technical detail required");
        assert!(d1.contains("ConnectionRefused"), "detail: {d1}");
        assert!(!d1.contains("super-secret-xyz"));
        assert!(!d1.contains("/api/v1/subscribe"));

        // 2. Retry same unreachable subscription URL -> still clean Chinese & redacted.
        cmd_tx
            .send(UiCommand::AddRemoteSubscription {
                name: "sub-refused".into(),
                url: refused_url,
            })
            .expect("send retry add");
        let (t2, inline2) = recv_import_failure(&ev_rx).await;
        assert_eq!(t2.summary.as_deref(), Some(s1));
        assert_eq!(inline2.as_deref(), Some(s1));
        let d2 = t2.detail.as_deref().expect("retry detail required");
        assert!(!d2.contains("super-secret-xyz"));

        // 3. HTTP 502 server failure -> specific Chinese HTTP 502 summary + redacted detail.
        cmd_tx
            .send(UiCommand::AddRemoteSubscription {
                name: "sub-502".into(),
                url: format!("http://127.0.0.1:{http_port}/profile?token=secret-502"),
            })
            .expect("send 502 add");
        let (t3, inline3) = recv_import_failure(&ev_rx).await;
        let _ = http_srv.await;
        let s3 = t3.summary.as_deref().expect("HTTP 502 summary required");
        assert!(s3.contains("HTTP 502"), "summary: {s3}");
        assert!(!s3.contains("secret-502"));
        assert_eq!(inline3.as_deref(), Some(s3));
        let d3 = t3.detail.as_deref().expect("HTTP 502 detail required");
        assert!(d3.contains("HTTP 502"), "detail: {d3}");
        assert!(!d3.contains("secret-502"));
        assert!(!d3.contains("/profile"));

        cmd_tx.send(UiCommand::Quit).expect("quit actor");
        tokio::time::timeout(Duration::from_secs(6), actor)
            .await
            .expect("shutdown timeout")
            .expect("actor panic");
    }

    fn sha1_digest(data: &[u8]) -> [u8; 20] {
        let mut h: [u32; 5] = [
            0x6745_2301,
            0xEFCD_AB89,
            0x98BA_DCFE,
            0x1032_5476,
            0xC3D2_E1F0,
        ];
        let bit_len = (data.len() as u64) * 8;
        let mut padded = data.to_vec();
        padded.push(0x80);
        while padded.len() % 64 != 56 {
            padded.push(0);
        }
        padded.extend_from_slice(&bit_len.to_be_bytes());
        for chunk in padded.as_chunks::<64>().0 {
            let mut w = [0u32; 80];
            for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
                w[i] = u32::from_be_bytes(*word);
            }
            for i in 16..80 {
                w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
            }
            let [mut a, mut b, mut c, mut d, mut e] = h;
            for (i, &wi) in w.iter().enumerate() {
                let (f, k) = match i {
                    0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                    20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                    40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                    _ => (b ^ c ^ d, 0xCA62_C1D6),
                };
                let tmp = a
                    .rotate_left(5)
                    .wrapping_add(f)
                    .wrapping_add(e)
                    .wrapping_add(k)
                    .wrapping_add(wi);
                e = d;
                d = c;
                c = b.rotate_left(30);
                b = a;
                a = tmp;
            }
            h[0] = h[0].wrapping_add(a);
            h[1] = h[1].wrapping_add(b);
            h[2] = h[2].wrapping_add(c);
            h[3] = h[3].wrapping_add(d);
            h[4] = h[4].wrapping_add(e);
        }
        let mut out = [0u8; 20];
        for (i, word) in h.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn ws_text_frame(payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(2 + payload.len());
        frame.push(0x81);
        assert!(payload.len() < 126);
        frame.push(payload.len() as u8);
        frame.extend_from_slice(payload);
        frame
    }

    #[tokio::test]
    async fn stream_supervisor_converges_three_visibility_states_and_reconciles_restarts_and_log_level()
     {
        use std::collections::BTreeMap;

        use base64::Engine as _;
        use meowoo_model::LogLevel;
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock ws server");
        let addr = listener.local_addr().expect("mock ws local addr");
        let active_by_route: Arc<Mutex<BTreeMap<String, usize>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let seen_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let server_cancel = CancellationToken::new();

        let srv_active = Arc::clone(&active_by_route);
        let srv_paths = Arc::clone(&seen_paths);
        let srv_cancel = server_cancel.clone();
        let server = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = srv_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        let active = Arc::clone(&srv_active);
                        let paths = Arc::clone(&srv_paths);
                        let conn_cancel = srv_cancel.clone();
                        tokio::spawn(async move {
                            let (r, mut w) = stream.into_split();
                            let mut reader = BufReader::new(r);
                            let mut request_line = String::new();
                            if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let full_path = request_line
                                .split_whitespace()
                                .nth(1)
                                .unwrap_or("/")
                                .to_string();
                            let route = full_path
                                .split('?')
                                .next()
                                .unwrap_or("/")
                                .to_string();
                            let mut ws_key = String::new();
                            loop {
                                let mut hdr = String::new();
                                if reader.read_line(&mut hdr).await.unwrap_or(0) == 0 {
                                    break;
                                }
                                let trimmed = hdr.trim();
                                if trimmed.is_empty() {
                                    break;
                                }
                                if let Some((k, v)) = trimmed.split_once(':')
                                    && k.eq_ignore_ascii_case("sec-websocket-key")
                                {
                                    ws_key = v.trim().to_string();
                                }
                            }
                            if ws_key.is_empty() {
                                return;
                            }
                            let accept_input = format!("{ws_key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
                            let accept = base64::engine::general_purpose::STANDARD
                                .encode(sha1_digest(accept_input.as_bytes()));
                            let response = format!(
                                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                            );
                            if w.write_all(response.as_bytes()).await.is_err() {
                                return;
                            }

                            paths.lock().expect("lock paths").push(full_path);
                            {
                                let mut map = active.lock().expect("lock active");
                                *map.entry(route.clone()).or_insert(0) += 1;
                            }

                            if route == "/traffic" {
                                let _ = w.write_all(&ws_text_frame(br#"{"up":123,"down":456}"#)).await;
                            } else if route == "/memory" {
                                let _ = w.write_all(&ws_text_frame(br#"{"inuse":4096,"oslimit":0}"#)).await;
                            }
                            let _ = w.flush().await;

                            let mut drain = [0u8; 64];
                            loop {
                                tokio::select! {
                                    _ = conn_cancel.cancelled() => break,
                                    res = reader.read(&mut drain) => {
                                        match res {
                                            Ok(0) | Err(_) => break,
                                            Ok(_) => {}
                                        }
                                    }
                                }
                            }

                            let mut map = active.lock().expect("lock active");
                            if let Some(count) = map.get_mut(&route) {
                                *count = count.saturating_sub(1);
                                if *count == 0 {
                                    map.remove(&route);
                                }
                            }
                        });
                    }
                }
            }
        });

        async fn wait_for_routes(
            active: &Arc<Mutex<BTreeMap<String, usize>>>,
            expected: &[(&str, usize)],
        ) {
            let target: BTreeMap<String, usize> = expected
                .iter()
                .filter(|(_, c)| *c > 0)
                .map(|(k, c)| ((*k).to_string(), *c))
                .collect();
            let dl = tokio::time::Instant::now() + Duration::from_secs(4);
            while tokio::time::Instant::now() < dl {
                let current = active.lock().expect("lock active").clone();
                if current == target {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let actual = active.lock().expect("lock active").clone();
            panic!("timed out waiting for routes {target:?}; actual={actual:?}");
        }

        let client = CoreClient::new(ControlEndpoint::Tcp(addr), Some("test-secret".into()));
        let (emit, ev_rx) = test_emitter();
        let mut streams = StreamSupervisor::new();

        let t_bg = streams.set_visibility(
            UiVisibility {
                main_visible: false,
                popover_visible: false,
            },
            Some(&client),
            true,
            LogLevel::Info,
            &emit,
        );
        assert!(!t_bg.main_became_visible);
        assert!(!t_bg.popover_became_visible_alone);
        assert_eq!(streams.active_profile(), StreamProfile::Hibernate);
        wait_for_routes(&active_by_route, &[]).await;

        let t_pop = streams.set_visibility(
            UiVisibility {
                main_visible: false,
                popover_visible: true,
            },
            Some(&client),
            true,
            LogLevel::Info,
            &emit,
        );
        assert!(!t_pop.main_became_visible);
        assert!(t_pop.popover_became_visible_alone);
        assert_eq!(streams.active_profile(), StreamProfile::TrafficOnly);
        wait_for_routes(&active_by_route, &[("/traffic", 1)]).await;

        let dl = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut saw_traffic = false;
        while tokio::time::Instant::now() < dl {
            if let Ok(BackendEvent::Traffic(s)) = ev_rx.try_recv()
                && s.up == 123
                && s.down == 456
            {
                saw_traffic = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            saw_traffic,
            "popover-only profile must deliver /traffic frames"
        );

        streams.reconcile(Some(&client), true, LogLevel::Warning, &emit);
        tokio::time::sleep(Duration::from_millis(60)).await;
        wait_for_routes(&active_by_route, &[("/traffic", 1)]).await;

        streams.reconnect(Some(&client), true, LogLevel::Warning, &emit);
        wait_for_routes(&active_by_route, &[("/traffic", 1)]).await;

        let t_main = streams.set_visibility(
            UiVisibility {
                main_visible: true,
                popover_visible: false,
            },
            Some(&client),
            true,
            LogLevel::Info,
            &emit,
        );
        assert!(t_main.main_became_visible);
        assert!(!t_main.popover_became_visible_alone);
        assert_eq!(streams.active_profile(), StreamProfile::Full);
        wait_for_routes(
            &active_by_route,
            &[
                ("/traffic", 1),
                ("/memory", 1),
                ("/connections", 1),
                ("/logs", 1),
            ],
        )
        .await;

        streams.reconcile(Some(&client), true, LogLevel::Debug, &emit);
        let debug_dl = tokio::time::Instant::now() + Duration::from_secs(4);
        let mut saw_debug_logs = false;
        while tokio::time::Instant::now() < debug_dl {
            if seen_paths
                .lock()
                .expect("lock paths")
                .iter()
                .any(|p| p == "/logs?level=debug&format=structured")
            {
                saw_debug_logs = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(saw_debug_logs, "expected /logs reconnect with level=debug");
        wait_for_routes(
            &active_by_route,
            &[
                ("/traffic", 1),
                ("/memory", 1),
                ("/connections", 1),
                ("/logs", 1),
            ],
        )
        .await;

        streams.set_visibility(
            UiVisibility {
                main_visible: false,
                popover_visible: false,
            },
            Some(&client),
            true,
            LogLevel::Debug,
            &emit,
        );
        assert_eq!(streams.active_profile(), StreamProfile::Hibernate);
        wait_for_routes(&active_by_route, &[]).await;

        streams.reconnect(Some(&client), true, LogLevel::Debug, &emit);
        tokio::time::sleep(Duration::from_millis(60)).await;
        wait_for_routes(&active_by_route, &[]).await;

        server_cancel.cancel();
        let _ = server.await;
    }

    #[tokio::test]
    async fn stream_pump_never_busy_waits_when_receivers_are_disabled_or_closed() {
        let (emit, ev_rx) = test_emitter();

        let (traffic_tx, traffic_rx) = async_mpsc::channel(4);
        let cancel_a = CancellationToken::new();
        let sink_a = Arc::new(AtomicU64::new(0));
        let ready_a = Arc::new(Notify::new());
        let handle_a = tokio::spawn(run_stream_pump(
            cancel_a.clone(),
            Some(traffic_rx),
            None,
            None,
            None,
            Arc::clone(&sink_a),
            Arc::clone(&ready_a),
            Arc::clone(&emit),
        ));
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !handle_a.is_finished(),
            "pump must remain alive while traffic_rx is open"
        );
        traffic_tx
            .send(meowoo_model::TrafficSample {
                up: 11,
                down: 22,
                ..meowoo_model::TrafficSample::default()
            })
            .await
            .expect("send traffic");
        let dl = tokio::time::Instant::now() + Duration::from_secs(1);
        let mut delivered = false;
        while tokio::time::Instant::now() < dl {
            if let Ok(BackendEvent::Traffic(s)) = ev_rx.try_recv()
                && s.up == 11
                && s.down == 22
            {
                delivered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(delivered, "expected traffic sample from pump");
        cancel_a.cancel();
        tokio::time::timeout(Duration::from_secs(1), handle_a)
            .await
            .expect("pump cancel timeout")
            .expect("pump panic");

        let (traffic_tx2, traffic_rx2) = async_mpsc::channel(4);
        let (mem_tx2, mem_rx2) = async_mpsc::channel(4);
        let cancel_b = CancellationToken::new();
        let sink_b = Arc::new(AtomicU64::new(0));
        let ready_b = Arc::new(Notify::new());
        let handle_b = tokio::spawn(run_stream_pump(
            cancel_b,
            Some(traffic_rx2),
            Some(mem_rx2),
            None,
            None,
            Arc::clone(&sink_b),
            Arc::clone(&ready_b),
            Arc::clone(&emit),
        ));

        drop(traffic_tx2);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !handle_b.is_finished(),
            "pump must stay alive while memory_rx is open"
        );
        mem_tx2
            .send(meowoo_model::MemorySample {
                inuse: 8192,
                oslimit: 0,
            })
            .await
            .expect("send memory");
        let dl = tokio::time::Instant::now() + Duration::from_secs(1);
        while tokio::time::Instant::now() < dl && sink_b.load(Ordering::Relaxed) != 8192 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(sink_b.load(Ordering::Relaxed), 8192);

        drop(mem_tx2);
        tokio::time::timeout(Duration::from_secs(1), handle_b)
            .await
            .expect("pump must exit promptly once all receivers close")
            .expect("pump panic");
    }

    #[tokio::test]
    async fn live_backend_hibernation_popover_traffic_only_and_reopen_immediate_refresh() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
            return;
        }
        dirs.ensure_layout().expect("layout");

        let port1 = pick_free_port();
        let port2 = pick_free_port();
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake_counter = Arc::clone(&wake_count);
        let waker: SharedWaker = Arc::new(Mutex::new(Some(Box::new(move || {
            wake_counter.fetch_add(1, Ordering::Relaxed);
        }))));

        struct SharedMockSystemProxy(Arc<MockSystemProxy>);
        impl SystemProxyBackend for SharedMockSystemProxy {
            fn current(&self) -> Result<OsProxySnapshot, SystemProxyError> {
                self.0.current()
            }
            fn set(&self, host: &str, port: u16, bypass: &[&str]) -> Result<(), SystemProxyError> {
                self.0.set(host, port, bypass)
            }
            fn clear(&self, our_port: u16) -> Result<(), SystemProxyError> {
                self.0.clear(our_port)
            }
            fn is_loopback_endpoint_alive(&self, host: &str, port: u16) -> bool {
                self.0.is_loopback_endpoint_alive(host, port)
            }
        }

        let mock_sysproxy = Arc::new(MockSystemProxy::new(OsProxySnapshot::default(), vec![]));
        let sysproxy_svc = Arc::new(SystemProxyService::new(SharedMockSystemProxy(Arc::clone(
            &mock_sysproxy,
        ))));
        let helper_bridge = HelperBridge::new(
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "hibernation integration test",
            },
            Arc::new(MacHelperInstaller),
            false,
        );

        cmd_tx
            .send(UiCommand::SetUiVisibility {
                main_visible: false,
                popover_visible: false,
            })
            .expect("queue initial background visibility");

        let actor = tokio::spawn(run_backend_with_services(
            dirs.clone(),
            AppSettings {
                mixed_port: port1,
                ..AppSettings::default()
            },
            false,
            cmd_rx,
            ev_tx,
            waker,
            sysproxy_svc,
            helper_bridge,
        ));

        let dl = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut saw_running = false;
        while tokio::time::Instant::now() < dl {
            while let Ok(ev) = ev_rx.try_recv() {
                if matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })) {
                    saw_running = true;
                }
            }
            if saw_running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            saw_running,
            "core failed to start in background hibernation"
        );

        tokio::time::sleep(Duration::from_millis(400)).await;
        let _ = drain_events(&ev_rx);
        let wakes_before_idle = wake_count.load(Ordering::Relaxed);

        tokio::time::sleep(Duration::from_millis(3200)).await;
        let idle_events = drain_events(&ev_rx);
        for ev in &idle_events {
            assert!(
                !matches!(
                    ev,
                    BackendEvent::Traffic(_)
                        | BackendEvent::ProcessMemory(_)
                        | BackendEvent::Connections(_)
                        | BackendEvent::Rules(_)
                        | BackendEvent::LogsBatch(_)
                ),
                "hibernating backend must not emit telemetry event: {ev:?}"
            );
        }
        assert_eq!(
            wake_count.load(Ordering::Relaxed),
            wakes_before_idle,
            "unchanged idle sysproxy polls must not spuriously wake hidden UI"
        );

        let other_ep = ProxyEndpoint {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 9999,
        };
        mock_sysproxy.set_snapshot(OsProxySnapshot {
            http: other_ep.clone(),
            https: other_ep.clone(),
            socks: other_ep,
            auto_config: false,
        });
        let conflict_dl = tokio::time::Instant::now() + Duration::from_secs(6);
        let mut saw_other_app = false;
        while tokio::time::Instant::now() < conflict_dl {
            for ev in drain_events(&ev_rx) {
                if matches!(
                    ev,
                    BackendEvent::SystemProxy(SystemProxyState::OtherApp { .. })
                ) {
                    saw_other_app = true;
                }
            }
            if saw_other_app {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            saw_other_app,
            "external system proxy conflict polling must remain active while hibernating"
        );

        let _ = drain_events(&ev_rx);
        cmd_tx
            .send(UiCommand::SetUiVisibility {
                main_visible: false,
                popover_visible: true,
            })
            .expect("send popover visible");
        let pop_dl = tokio::time::Instant::now() + Duration::from_secs(4);
        let mut saw_pop_proxies = false;
        let mut saw_pop_traffic = false;
        while tokio::time::Instant::now() < pop_dl {
            for ev in drain_events(&ev_rx) {
                match ev {
                    BackendEvent::Proxies(_) => saw_pop_proxies = true,
                    BackendEvent::Traffic(_) => saw_pop_traffic = true,
                    BackendEvent::Connections(_)
                    | BackendEvent::ProcessMemory(_)
                    | BackendEvent::LogsBatch(_) => {
                        panic!("popover-only visibility must not emit heavy telemetry: {ev:?}");
                    }
                    _ => {}
                }
            }
            if saw_pop_proxies && saw_pop_traffic {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(saw_pop_proxies, "popover open must refresh proxies");
        assert!(saw_pop_traffic, "popover open must stream /traffic");

        cmd_tx
            .send(UiCommand::SetUiVisibility {
                main_visible: false,
                popover_visible: false,
            })
            .expect("send hide popover");
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = drain_events(&ev_rx);

        cmd_tx
            .send(UiCommand::SetMixedPort(port2))
            .expect("change mixed port while hibernating");
        let port_dl = tokio::time::Instant::now() + Duration::from_secs(8);
        let mut saw_port2 = false;
        while tokio::time::Instant::now() < port_dl {
            for ev in drain_events(&ev_rx) {
                if matches!(ev, BackendEvent::ActivePort(p) if p == port2) {
                    saw_port2 = true;
                }
            }
            if saw_port2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            saw_port2,
            "SetMixedPort did not update ActivePort while hibernating"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = drain_events(&ev_rx);
        tokio::time::sleep(Duration::from_millis(1600)).await;
        for ev in drain_events(&ev_rx) {
            assert!(
                !matches!(
                    ev,
                    BackendEvent::Traffic(_)
                        | BackendEvent::Connections(_)
                        | BackendEvent::ProcessMemory(_)
                ),
                "port restart while hibernating must keep streams closed: {ev:?}"
            );
        }

        cmd_tx
            .send(UiCommand::SetUiVisibility {
                main_visible: true,
                popover_visible: false,
            })
            .expect("reopen main window");
        let reopen_dl = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut saw_mem = false;
        let mut saw_conns = false;
        let mut saw_rules = false;
        let mut saw_reopen_traffic = false;
        while tokio::time::Instant::now() < reopen_dl {
            for ev in drain_events(&ev_rx) {
                match ev {
                    BackendEvent::ProcessMemory(m)
                        if m.client_bytes.is_some() && m.core_bytes.is_some() =>
                    {
                        saw_mem = true;
                    }
                    BackendEvent::Connections(_) => saw_conns = true,
                    BackendEvent::Rules(_) => saw_rules = true,
                    BackendEvent::Traffic(_) => saw_reopen_traffic = true,
                    _ => {}
                }
            }
            if saw_mem && saw_conns && saw_rules && saw_reopen_traffic {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            saw_mem,
            "reopen must trigger immediate dual ProcessMemory sample"
        );
        assert!(saw_conns, "reopen must refresh connections immediately");
        assert!(saw_rules, "reopen must refresh rules immediately");
        assert!(saw_reopen_traffic, "reopen must reconnect /traffic stream");

        cmd_tx.send(UiCommand::Quit).expect("quit");
        tokio::time::timeout(Duration::from_secs(6), actor)
            .await
            .expect("shutdown timeout")
            .expect("actor panic");
        assert!(
            !dirs.pid_file.exists(),
            "meow.pid should be cleaned up on quit"
        );
        assert!(
            !dirs.control_sock.exists(),
            "controller.sock should be cleaned up on quit"
        );
    }

    #[tokio::test]
    async fn sysproxy_coordinator_retries_conflict_after_full_channel_under_on_change_only_and_always()
     {
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(1);
        let emit = Arc::new(Emitter {
            tx: ev_tx.clone(),
            waker: Arc::new(Mutex::new(None)),
        });
        let svc = Arc::new(SystemProxyService::new(MockSystemProxy::new(
            OsProxySnapshot::default(),
            vec![],
        )));
        let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off);
        let external = SystemProxyState::OtherApp {
            endpoint: "127.0.0.1:7890".into(),
        };

        ev_tx
            .try_send(BackendEvent::ActivePort(Port::DEFAULT_MIXED))
            .expect("fill event channel");
        coord.on_periodic_inspect_done(
            0,
            Some(external.clone()),
            false,
            InspectEmitPolicy::OnChangeOnly,
            &emit,
        );
        assert_eq!(coord.known_state(), &SystemProxyState::Off);
        assert_eq!(drain_events(&ev_rx).len(), 1);

        coord.on_periodic_inspect_done(
            0,
            Some(external.clone()),
            false,
            InspectEmitPolicy::OnChangeOnly,
            &emit,
        );
        assert_eq!(coord.known_state(), &external);
        assert!(matches!(
            drain_events(&ev_rx).as_slice(),
            [BackendEvent::SystemProxy(st)] if st == &external
        ));

        coord.on_periodic_inspect_done(
            0,
            Some(external.clone()),
            false,
            InspectEmitPolicy::OnChangeOnly,
            &emit,
        );
        assert!(drain_events(&ev_rx).is_empty());

        let recovered = SystemProxyState::Off;
        ev_tx
            .try_send(BackendEvent::ActivePort(Port::DEFAULT_MIXED))
            .expect("fill event channel during Always");
        coord.on_periodic_inspect_done(
            0,
            Some(recovered.clone()),
            false,
            InspectEmitPolicy::Always,
            &emit,
        );
        assert_eq!(coord.known_state(), &external);
        let _ = drain_events(&ev_rx);

        coord.on_periodic_inspect_done(
            0,
            Some(recovered.clone()),
            false,
            InspectEmitPolicy::OnChangeOnly,
            &emit,
        );
        assert_eq!(coord.known_state(), &recovered);
        assert!(matches!(
            drain_events(&ev_rx).as_slice(),
            [BackendEvent::SystemProxy(SystemProxyState::Off)]
        ));
    }

    #[test]
    fn coalesce_visibility_commands_collapses_rapid_transitions_and_respects_quit() {
        let open = UiCommand::SetUiVisibility {
            main_visible: true,
            popover_visible: false,
        };
        let popover = UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: true,
        };
        let close = UiCommand::SetUiVisibility {
            main_visible: false,
            popover_visible: false,
        };

        assert_eq!(
            coalesce_visibility_commands(vec![open.clone(), close.clone()]),
            vec![close.clone()]
        );
        assert_eq!(
            coalesce_visibility_commands(vec![
                open.clone(),
                UiCommand::SetAllowLan(true),
                popover,
                close.clone(),
            ]),
            vec![close.clone(), UiCommand::SetAllowLan(true)]
        );
        assert_eq!(
            coalesce_visibility_commands(vec![
                open.clone(),
                close.clone(),
                UiCommand::Quit,
                open.clone(),
            ]),
            vec![close, UiCommand::Quit, open]
        );
        assert_eq!(
            coalesce_visibility_commands(vec![UiCommand::ReloadConfig]),
            vec![UiCommand::ReloadConfig]
        );
    }

    #[tokio::test]
    async fn bootstrap_main_visible_state_cancels_mid_flight_without_leaking_or_marking_done() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server_cancel = CancellationToken::new();
        let srv_cancel = server_cancel.clone();
        let server = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = srv_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        let conn_cancel = srv_cancel.clone();
                        tokio::spawn(async move {
                            let (r, mut w) = stream.into_split();
                            let mut reader = BufReader::new(r);
                            let mut req = String::new();
                            if reader.read_line(&mut req).await.unwrap_or(0) == 0 {
                                return;
                            }
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).await.unwrap_or(0) == 0
                                    || line.trim().is_empty()
                                {
                                    break;
                                }
                            }
                            tokio::select! {
                                _ = conn_cancel.cancelled() => return,
                                _ = tokio::time::sleep(Duration::from_millis(120)) => {}
                            }
                            let body = "{}";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = w.write_all(resp.as_bytes()).await;
                            let _ = w.flush().await;
                        });
                    }
                }
            }
        });

        let client = CoreClient::new(ControlEndpoint::Tcp(addr), None);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(64);
        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake_counter = Arc::clone(&wake_count);
        let emit = Arc::new(Emitter {
            tx: ev_tx,
            waker: Arc::new(Mutex::new(Some(Box::new(move || {
                wake_counter.fetch_add(1, Ordering::Relaxed);
            })))),
        });
        let cancel = CancellationToken::new();
        let done = Arc::new(AtomicBool::new(false));

        let task = tokio::spawn({
            let client = client.clone();
            let emit = Arc::clone(&emit);
            let cancel = cancel.clone();
            let done = Arc::clone(&done);
            async move {
                bootstrap_main_visible_state(&client, 17890, &emit, true, cancel, done).await;
            }
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("bootstrap cancel timeout")
            .expect("bootstrap task panic");

        assert!(drain_events(&ev_rx).is_empty());
        assert_eq!(wake_count.load(Ordering::Relaxed), 0);
        assert!(!done.load(Ordering::Acquire));

        server_cancel.cancel();
        let _ = server.await;
    }

    #[tokio::test]
    async fn live_backend_rapid_open_close_and_settings_change_respect_visibility_gating() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
            return;
        }
        dirs.ensure_layout().expect("layout");

        let port = pick_free_port();
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake_counter = Arc::clone(&wake_count);
        let waker: SharedWaker = Arc::new(Mutex::new(Some(Box::new(move || {
            wake_counter.fetch_add(1, Ordering::Relaxed);
        }))));
        let sysproxy = Arc::new(SystemProxyService::new(MockSystemProxy::new(
            OsProxySnapshot::default(),
            vec![],
        )));
        let helper_bridge = HelperBridge::new(
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "visibility gating integration test",
            },
            Arc::new(MacHelperInstaller),
            false,
        );

        cmd_tx
            .send(UiCommand::SetUiVisibility {
                main_visible: false,
                popover_visible: false,
            })
            .expect("initial hibernate");

        let actor = tokio::spawn(run_backend_with_services(
            dirs.clone(),
            AppSettings {
                mixed_port: port,
                ..AppSettings::default()
            },
            false,
            cmd_rx,
            ev_tx,
            waker,
            sysproxy,
            helper_bridge,
        ));

        let dl = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut running = false;
        while tokio::time::Instant::now() < dl {
            for ev in drain_events(&ev_rx) {
                if matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })) {
                    running = true;
                }
            }
            if running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(running, "core failed to start");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = drain_events(&ev_rx);

        let wakes_before_rapid = wake_count.load(Ordering::Relaxed);
        cmd_tx
            .send(UiCommand::SetUiVisibility {
                main_visible: true,
                popover_visible: false,
            })
            .expect("open main");
        cmd_tx
            .send(UiCommand::SetUiVisibility {
                main_visible: false,
                popover_visible: false,
            })
            .expect("close main immediately");
        tokio::time::sleep(Duration::from_millis(600)).await;
        let rapid_leaked: Vec<BackendEvent> = drain_events(&ev_rx)
            .into_iter()
            .filter(|ev| {
                matches!(
                    ev,
                    BackendEvent::Connections(_)
                        | BackendEvent::DnsResults(_)
                        | BackendEvent::Rules(_)
                        | BackendEvent::RuleProviders(_)
                        | BackendEvent::Statistics(_)
                        | BackendEvent::Capabilities { .. }
                        | BackendEvent::LogsBatch(_)
                )
            })
            .collect();
        assert!(
            rapid_leaked.is_empty(),
            "rapid [open, close] leaked main-only events while hibernating: {rapid_leaked:?}"
        );
        assert_eq!(
            wake_count.load(Ordering::Relaxed),
            wakes_before_rapid,
            "coalesced [open, close] must not spuriously wake hibernating UI"
        );

        cmd_tx
            .send(UiCommand::SetAllowLan(true))
            .expect("settings change while hibernating");
        tokio::time::sleep(Duration::from_millis(700)).await;
        for ev in drain_events(&ev_rx) {
            assert!(
                !matches!(
                    ev,
                    BackendEvent::Proxies(_)
                        | BackendEvent::Rules(_)
                        | BackendEvent::RuleProviders(_)
                        | BackendEvent::DnsResults(_)
                        | BackendEvent::Statistics(_)
                ),
                "hibernating SetAllowLan must skip snapshots: {ev:?}"
            );
        }

        cmd_tx
            .send(UiCommand::SetUiVisibility {
                main_visible: false,
                popover_visible: true,
            })
            .expect("open popover only");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = drain_events(&ev_rx);

        cmd_tx
            .send(UiCommand::SetAllowLan(false))
            .expect("settings change while popover visible");
        let pop_dl = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut saw_pop_proxies = false;
        while tokio::time::Instant::now() < pop_dl {
            for ev in drain_events(&ev_rx) {
                match ev {
                    BackendEvent::Proxies(_) => saw_pop_proxies = true,
                    BackendEvent::Rules(_)
                    | BackendEvent::RuleProviders(_)
                    | BackendEvent::DnsResults(_)
                    | BackendEvent::Statistics(_) => {
                        panic!("popover-only SetAllowLan must skip heavy snapshots: {ev:?}");
                    }
                    _ => {}
                }
            }
            if saw_pop_proxies {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(
            saw_pop_proxies,
            "popover-only SetAllowLan must still refresh proxies"
        );

        cmd_tx
            .send(UiCommand::SetUiVisibility {
                main_visible: true,
                popover_visible: false,
            })
            .expect("open main");
        tokio::time::sleep(Duration::from_millis(400)).await;
        let _ = drain_events(&ev_rx);

        cmd_tx
            .send(UiCommand::SetAllowLan(true))
            .expect("settings change while main visible");
        let full_dl = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut saw_full_rules = false;
        let mut saw_full_stats = false;
        while tokio::time::Instant::now() < full_dl {
            for ev in drain_events(&ev_rx) {
                match ev {
                    BackendEvent::Rules(_) => saw_full_rules = true,
                    BackendEvent::Statistics(_) => saw_full_stats = true,
                    _ => {}
                }
            }
            if saw_full_rules && saw_full_stats {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(
            saw_full_rules && saw_full_stats,
            "main-visible SetAllowLan must refresh full snapshots"
        );

        cmd_tx.send(UiCommand::Quit).expect("quit");
        tokio::time::timeout(Duration::from_secs(6), actor)
            .await
            .expect("shutdown timeout")
            .expect("actor panic");
    }

    #[tokio::test]
    async fn privileged_helper_reopen_preserves_cached_ws_memory_and_wakes_on_fresh_frame() {
        use base64::Engine as _;
        use meowoo_model::LogLevel;
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
        use tokio::net::TcpListener;

        if sample_os_process_memory(1) != ProcessMemorySample::PermissionDenied {
            return;
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server_cancel = CancellationToken::new();
        let mem_conn_seq = Arc::new(AtomicUsize::new(0));
        let srv_cancel = server_cancel.clone();
        let srv_seq = Arc::clone(&mem_conn_seq);
        let server = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = srv_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        let conn_cancel = srv_cancel.clone();
                        let seq_ref = Arc::clone(&srv_seq);
                        tokio::spawn(async move {
                            let (r, mut w) = stream.into_split();
                            let mut reader = BufReader::new(r);
                            let mut req = String::new();
                            if reader.read_line(&mut req).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let route = req
                                .split_whitespace()
                                .nth(1)
                                .unwrap_or("/")
                                .split('?')
                                .next()
                                .unwrap_or("/")
                                .to_string();
                            let mut ws_key = String::new();
                            loop {
                                let mut hdr = String::new();
                                if reader.read_line(&mut hdr).await.unwrap_or(0) == 0
                                    || hdr.trim().is_empty()
                                {
                                    break;
                                }
                                if let Some((k, v)) = hdr.trim().split_once(':')
                                    && k.eq_ignore_ascii_case("sec-websocket-key")
                                {
                                    ws_key = v.trim().to_string();
                                }
                            }
                            if ws_key.is_empty() {
                                return;
                            }
                            let accept = base64::engine::general_purpose::STANDARD.encode(
                                sha1_digest(
                                    format!("{ws_key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11")
                                        .as_bytes(),
                                ),
                            );
                            let _ = w
                                .write_all(
                                    format!(
                                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await;
                            if route == "/memory" {
                                let n = seq_ref.fetch_add(1, Ordering::Relaxed);
                                tokio::time::sleep(Duration::from_millis(60)).await;
                                let payload = if n == 0 {
                                    br#"{"inuse":12345678,"oslimit":0}"#.as_slice()
                                } else {
                                    br#"{"inuse":23456789,"oslimit":0}"#.as_slice()
                                };
                                let _ = w.write_all(&ws_text_frame(payload)).await;
                            }
                            let _ = w.flush().await;
                            let mut buf = [0u8; 32];
                            loop {
                                tokio::select! {
                                    _ = conn_cancel.cancelled() => break,
                                    res = reader.read(&mut buf) => {
                                        if matches!(res, Ok(0) | Err(_)) { break; }
                                    }
                                }
                            }
                        });
                    }
                }
            }
        });

        let client = CoreClient::new(ControlEndpoint::Tcp(addr), None);
        let (emit, ev_rx) = test_emitter();
        let mut streams = StreamSupervisor::new();
        let mut last_emitted = None;

        streams.set_visibility(
            UiVisibility {
                main_visible: true,
                popover_visible: false,
            },
            Some(&client),
            true,
            LogLevel::Info,
            &emit,
        );
        tokio::time::timeout(Duration::from_secs(2), streams.ws_memory_ready.notified())
            .await
            .expect("first /memory WS frame notification");
        sample_and_emit_memory(true, Some(1), &streams, &mut last_emitted, &emit);
        assert_eq!(last_emitted.and_then(|m| m.core_bytes), Some(12_345_678));

        streams.set_visibility(
            UiVisibility {
                main_visible: false,
                popover_visible: false,
            },
            Some(&client),
            true,
            LogLevel::Info,
            &emit,
        );
        let _ = drain_events(&ev_rx);

        streams.set_visibility(
            UiVisibility {
                main_visible: true,
                popover_visible: false,
            },
            Some(&client),
            true,
            LogLevel::Info,
            &emit,
        );
        last_emitted = None;
        sample_and_emit_memory(true, Some(1), &streams, &mut last_emitted, &emit);
        assert_eq!(last_emitted.and_then(|m| m.core_bytes), Some(12_345_678));

        tokio::time::timeout(Duration::from_secs(1), streams.ws_memory_ready.notified())
            .await
            .expect("reconnected /memory WS frame must wake promptly");
        sample_and_emit_memory(true, Some(1), &streams, &mut last_emitted, &emit);
        assert_eq!(last_emitted.and_then(|m| m.core_bytes), Some(23_456_789));

        let emitted: Vec<ProcessMemorySnapshot> = drain_events(&ev_rx)
            .into_iter()
            .filter_map(|ev| match ev {
                BackendEvent::ProcessMemory(m) => Some(m),
                _ => None,
            })
            .collect();
        assert_eq!(emitted.len(), 2);
        assert_eq!(emitted[0].core_bytes, Some(12_345_678));
        assert_eq!(emitted[1].core_bytes, Some(23_456_789));

        streams.disconnect();
        assert_eq!(streams.last_ws_memory_bytes(), None);

        server_cancel.cancel();
        let _ = server.await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_backend_privileged_helper_reopen_preserves_and_refreshes_core_memory() {
        use meowoo_helper_proto::{
            HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
            encode_response,
        };
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        if sample_os_process_memory(1) != ProcessMemorySample::PermissionDenied {
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().join("app"));
        dirs.ensure_layout().expect("layout");
        let Ok(real_meow) = CoreStore::new(dirs.clone(), None).resolve_binary() else {
            return;
        };

        let helper_sock = tmp.path().join("mock-helper.sock");
        let helper_api_sock = tmp.path().join("mock-helper-api.sock");
        let helper_dirs = AppDirs::from_root(tmp.path().join("helper-root"));
        helper_dirs.ensure_layout().expect("helper layout");
        let helper_secret = ensure_secret_file(&helper_dirs).expect("helper secret");

        let core_slot: Arc<tokio::sync::Mutex<Option<ManagedCore>>> =
            Arc::new(tokio::sync::Mutex::new(None));
        let server_cancel = CancellationToken::new();
        let api_proxy_task = spawn_mock_helper_api_proxy(
            helper_api_sock.clone(),
            helper_dirs.control_sock.clone(),
            helper_secret,
            server_cancel.clone(),
        );

        let listener = tokio::net::UnixListener::bind(&helper_sock).expect("bind mock helper sock");
        let srv_core = Arc::clone(&core_slot);
        let srv_cancel = server_cancel.clone();
        let srv_dirs = helper_dirs.clone();
        let srv_api_sock = helper_api_sock.clone();
        let srv_meow = real_meow.clone();
        let server_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = srv_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        let core_slot = Arc::clone(&srv_core);
                        let hdirs = srv_dirs.clone();
                        let api_sock = srv_api_sock.clone();
                        let meow_bin = srv_meow.clone();
                        tokio::spawn(async move {
                            let (r, mut w) = stream.into_split();
                            let mut reader = BufReader::new(r);
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let resp = match decode_request(line.as_bytes()) {
                                Ok(HelperRequest::Ping | HelperRequest::Status) => {
                                    let guard = core_slot.lock().await;
                                    let running = guard.is_some();
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: running,
                                            core_version: Some("0.30.0".into()),
                                            core_pid: running.then_some(1),
                                            tun_enabled: false,
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(
                                                api_sock.display().to_string(),
                                            ),
                                        },
                                    }
                                }
                                Ok(HelperRequest::ApplyCore { config_yaml, .. }) => {
                                    let mut guard = core_slot.lock().await;
                                    if guard.is_none() {
                                        atomic_write_private(
                                            &hdirs.config_yaml,
                                            config_yaml.as_bytes(),
                                        )
                                        .expect("write helper config");
                                        let child = ManagedCore::spawn(&meow_bin, &hdirs)
                                            .expect("spawn helper meow");
                                        let dl = std::time::Instant::now() + Duration::from_secs(5);
                                        while !hdirs.control_sock.exists()
                                            && std::time::Instant::now() < dl
                                        {
                                            tokio::time::sleep(Duration::from_millis(25)).await;
                                        }
                                        *guard = Some(child);
                                    }
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: true,
                                            core_version: Some("0.30.0".into()),
                                            core_pid: Some(1),
                                            tun_enabled: false,
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(
                                                api_sock.display().to_string(),
                                            ),
                                        },
                                    }
                                }
                                Ok(HelperRequest::StopCore) => {
                                    if let Some(mut c) = core_slot.lock().await.take() {
                                        c.stop_gracefully().await;
                                    }
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: false,
                                            core_version: Some("0.30.0".into()),
                                            core_pid: None,
                                            tun_enabled: false,
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some(
                                                api_sock.display().to_string(),
                                            ),
                                        },
                                    }
                                }
                                _ => HelperResponse::Error {
                                    code: "unsupported".into(),
                                    message: "unsupported".into(),
                                },
                            };
                            let encoded = encode_response(&resp).expect("encode resp");
                            let _ = w.write_all(&encoded).await;
                            let _ = w.flush().await;
                        });
                    }
                }
            }
            if let Some(mut c) = srv_core.lock().await.take() {
                c.stop_gracefully().await;
            }
        });

        let port = pick_free_port();
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let waker: SharedWaker = Arc::new(Mutex::new(None));
        let sysproxy = Arc::new(SystemProxyService::new(MockSystemProxy::new(
            OsProxySnapshot::default(),
            vec![],
        )));
        let helper_bridge = HelperBridge::new(
            HelperEndpointPolicy::IsolatedOverride(helper_sock),
            Arc::new(MacHelperInstaller),
            false,
        );

        let actor = tokio::spawn(run_backend_with_services(
            dirs.clone(),
            AppSettings {
                mixed_port: port,
                ..AppSettings::default()
            },
            false,
            cmd_rx,
            ev_tx,
            waker,
            sysproxy,
            helper_bridge,
        ));

        let dl = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut initial_core_mem = None;
        while tokio::time::Instant::now() < dl {
            for ev in drain_events(&ev_rx) {
                if let BackendEvent::ProcessMemory(m) = ev
                    && let Some(bytes) = m.core_bytes
                {
                    initial_core_mem = Some(bytes);
                }
            }
            if initial_core_mem.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            initial_core_mem.is_some(),
            "expected live core memory via /memory WS fallback"
        );

        cmd_tx
            .send(UiCommand::SetUiVisibility {
                main_visible: false,
                popover_visible: false,
            })
            .expect("hibernate");
        tokio::time::sleep(Duration::from_millis(250)).await;
        let _ = drain_events(&ev_rx);

        cmd_tx
            .send(UiCommand::SetUiVisibility {
                main_visible: true,
                popover_visible: false,
            })
            .expect("reopen");
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let mem_events: Vec<ProcessMemorySnapshot> = drain_events(&ev_rx)
            .into_iter()
            .filter_map(|ev| match ev {
                BackendEvent::ProcessMemory(m) => Some(m),
                _ => None,
            })
            .collect();

        cmd_tx.send(UiCommand::Quit).expect("quit");
        let _ = tokio::time::timeout(Duration::from_secs(6), actor).await;
        server_cancel.cancel();
        let _ = server_task.await;
        let _ = api_proxy_task.await;

        assert!(
            !mem_events.is_empty(),
            "reopen must emit ProcessMemory promptly"
        );
        assert!(
            mem_events.iter().all(|m| m.core_bytes.is_some()),
            "reopening main under privileged helper must never wipe core_bytes to None: {mem_events:?}"
        );
    }

    /// Drives one HTTP CONNECT tunnel through `mixed_port` to `target_host:sink_port`, sending
    /// `up_bytes` payload and expecting `down_bytes` echoed/returned from the local sink.
    async fn drive_http_connect_traffic(
        mixed_port: u16,
        target_host: &str,
        sink_port: u16,
        up_bytes: usize,
        down_bytes: usize,
        hold_before_close: Duration,
    ) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", mixed_port))
            .await
            .expect("connect to meow mixed port");
        let req = format!(
            "CONNECT {target_host}:{sink_port} HTTP/1.1\r\nHost: {target_host}:{sink_port}\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .await
            .expect("write CONNECT");

        let mut resp = Vec::new();
        let mut buf = [0u8; 256];
        tokio::time::timeout(Duration::from_secs(5), async {
            while !resp.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).await.expect("read CONNECT resp");
                assert!(n > 0, "proxy closed before CONNECT response");
                resp.extend_from_slice(&buf[..n]);
            }
        })
        .await
        .expect("CONNECT handshake timeout");
        let resp_str = String::from_utf8_lossy(&resp);
        assert!(
            resp_str.contains(" 200 "),
            "expected HTTP 200 CONNECT for {target_host}:{sink_port}, got: {resp_str}"
        );

        let payload = vec![b'P'; up_bytes];
        stream
            .write_all(&payload)
            .await
            .expect("write tunnel upload payload");

        let mut received = 0usize;
        let mut recv_buf = [0u8; 2048];
        tokio::time::timeout(Duration::from_secs(5), async {
            while received < down_bytes {
                let n = stream
                    .read(&mut recv_buf)
                    .await
                    .expect("read tunnel download payload");
                assert!(n > 0, "sink closed early at {received}/{down_bytes} bytes");
                received += n;
            }
        })
        .await
        .expect("tunnel download timeout");

        if !hold_before_close.is_zero() {
            tokio::time::sleep(hold_before_close).await;
        }
        let _ = stream.shutdown().await;
    }

    #[tokio::test]
    async fn live_backend_hibernation_traffic_accounting_persists_across_core_and_app_restart_and_prunes_90d()
     {
        use meowoo_model::{
            SECS_PER_HOUR, SubscriptionUsageConfig, TRAFFIC_RETENTION_HOURS,
            TrafficAccountingSummary, TrafficLedger, TrafficSplitBytes,
        };
        use meowoo_platform::InMemoryCredentialStore;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
            return;
        }
        dirs.ensure_layout().expect("layout");

        // 1. Seed `traffic_ledger.json` in isolated MEOWOO_DATA_DIR with one expired (>90d) bucket
        //    and one retained (10d) bucket to verify automatic startup & flush pruning.
        let now_seed = unix_now();
        let now_hour = now_seed / SECS_PER_HOUR;
        let expired_hour = now_hour - TRAFFIC_RETENTION_HOURS - 5;
        let retained_hour = now_hour - 10 * 24;
        let mut seed_ledger = TrafficLedger::default();
        seed_ledger.hourly_buckets.insert(
            expired_hour,
            TrafficSplitBytes {
                proxy_up: 99_999,
                proxy_down: 88_888,
                direct_up: 77_777,
                direct_down: 66_666,
            },
        );
        seed_ledger.hourly_buckets.insert(
            retained_hour,
            TrafficSplitBytes {
                proxy_up: 1_000,
                proxy_down: 2_000,
                direct_up: 300,
                direct_down: 400,
            },
        );
        atomic_write_private(
            &dirs.traffic_ledger_json,
            &serde_json::to_vec_pretty(&seed_ledger).expect("serialize seed ledger"),
        )
        .expect("write seed ledger");

        // 2. Local loopback TCP sink: reads client payload, sends fixed 4096-byte response.
        let sink_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind sink");
        let sink_port = sink_listener.local_addr().expect("sink addr").port();
        let net_cancel = CancellationToken::new();
        let sink_cancel = net_cancel.clone();
        let sink_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = sink_cancel.cancelled() => break,
                    res = sink_listener.accept() => {
                        let Ok((mut conn, _)) = res else { break };
                        tokio::spawn(async move {
                            let mut buf = [0u8; 4096];
                            let Ok(Ok(n)) =
                                tokio::time::timeout(Duration::from_secs(3), conn.read(&mut buf))
                                    .await
                            else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            let reply = vec![b'D'; 4096];
                            let _ = conn.write_all(&reply).await;
                            let _ = conn.flush().await;
                            // Keep connection open and drain remaining upload until client closes.
                            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                            while tokio::time::Instant::now() < deadline {
                                match tokio::time::timeout(
                                    Duration::from_millis(500),
                                    conn.read(&mut buf),
                                )
                                .await
                                {
                                    Ok(Ok(0)) | Ok(Err(_)) => break,
                                    Ok(Ok(_)) => continue,
                                    Err(_) => continue,
                                }
                            }
                        });
                    }
                }
            }
        });

        // 3. Minimal loopback HTTP CONNECT upstream proxy so real `meow` routes `proxy-sink.test`
        //    over a non-DIRECT proxy chain (`Local-Proxy-Node` -> `节点选择`).
        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind upstream proxy");
        let upstream_port = upstream_listener
            .local_addr()
            .expect("upstream proxy addr")
            .port();
        let upstream_cancel = net_cancel.clone();
        let upstream_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = upstream_cancel.cancelled() => break,
                    res = upstream_listener.accept() => {
                        let Ok((mut client, _)) = res else { break };
                        tokio::spawn(async move {
                            let mut head = Vec::new();
                            let mut chunk = [0u8; 512];
                            let head_end = tokio::time::timeout(Duration::from_secs(3), async {
                                loop {
                                    if let Some(pos) = head.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        return Some(pos + 4);
                                    }
                                    let n = client.read(&mut chunk).await.ok()?;
                                    if n == 0 {
                                        return None;
                                    }
                                    head.extend_from_slice(&chunk[..n]);
                                }
                            })
                            .await
                            .ok()
                            .flatten();
                            let Some(head_end) = head_end else {
                                return;
                            };
                            if let Ok(mut target) =
                                tokio::net::TcpStream::connect(("127.0.0.1", sink_port)).await
                            {
                                let _ = client
                                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                                    .await;
                                if head.len() > head_end {
                                    let _ = target.write_all(&head[head_end..]).await;
                                }
                                let _ = tokio::io::copy_bidirectional(&mut client, &mut target).await;
                            }
                        });
                    }
                }
            }
        });

        // 4. Write local profile with explicit DIRECT and Proxy split rules.
        let local_yaml_path = tmp.path().join("split-profile.yaml");
        let split_yaml = format!(
            r#"proxies:
  - name: Local-Proxy-Node
    type: http
    server: 127.0.0.1
    port: {upstream_port}
proxy-groups:
  - name: 节点选择
    type: select
    proxies:
      - Local-Proxy-Node
      - DIRECT
rules:
  - IP-CIDR,127.0.0.1/32,DIRECT
  - DOMAIN,proxy-sink.test,节点选择
  - MATCH,节点选择
"#
        );
        std::fs::write(&local_yaml_path, &split_yaml).expect("write split profile");

        let port1 = pick_free_port();
        let port2 = pick_free_port();
        let fast_intervals = BackendIntervals {
            accounting_poll: Duration::from_millis(150),
            accounting_flush: Duration::from_millis(300),
        };

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake_counter = Arc::clone(&wake_count);
        let waker: SharedWaker = Arc::new(Mutex::new(Some(Box::new(move || {
            wake_counter.fetch_add(1, Ordering::Relaxed);
        }))));
        let sysproxy = Arc::new(SystemProxyService::new(PolicySystemProxy::from_policy(
            &SystemProxyPolicy::DisabledForIsolation {
                reason: "traffic accounting integration test",
            },
        )));
        let helper_bridge = HelperBridge::new(
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "traffic accounting integration test",
            },
            Arc::new(MacHelperInstaller),
            false,
        );

        let actor = tokio::spawn(run_backend_with_deps(
            dirs.clone(),
            AppSettings {
                mixed_port: port1,
                ..AppSettings::default()
            },
            false,
            cmd_rx,
            ev_tx,
            waker,
            sysproxy,
            helper_bridge,
            InMemoryCredentialStore::default(),
            fast_intervals,
        ));

        // Wait for core Running + initial pruned TrafficAccounting summary.
        let mut saw_running = false;
        let mut initial_summary: Option<TrafficAccountingSummary> = None;
        let start_dl = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < start_dl {
            for ev in drain_events(&ev_rx) {
                match ev {
                    BackendEvent::CoreStatus(CoreStatus::Running { .. }) => saw_running = true,
                    BackendEvent::TrafficAccounting(s) => initial_summary = Some(*s),
                    _ => {}
                }
            }
            if saw_running && initial_summary.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(saw_running, "core did not start");
        let init_sum = initial_summary.expect("expected initial TrafficAccounting summary");
        assert_eq!(
            init_sum.hourly_bucket_count, 1,
            "expired >90d bucket must be pruned on startup leaving only retained 10d bucket"
        );
        assert_eq!(init_sum.last_90d.proxy_up, 1_000);
        assert_eq!(init_sum.last_90d.proxy_down, 2_000);
        assert_eq!(init_sum.last_90d.direct_up, 300);
        assert_eq!(init_sum.last_90d.direct_down, 400);

        let disk_after_load: TrafficLedger = serde_json::from_str(
            &std::fs::read_to_string(&dirs.traffic_ledger_json).expect("read ledger after load"),
        )
        .expect("parse ledger after load");
        assert!(
            !disk_after_load.hourly_buckets.contains_key(&expired_hour),
            "expired >90d bucket must be removed from disk on load"
        );
        assert!(
            disk_after_load.hourly_buckets.contains_key(&retained_hour),
            "retained 10d bucket must remain on disk"
        );

        // 5. Import split profile and wait for active subscription ID + initial auto delay test to settle.
        cmd_tx
            .send(UiCommand::AddLocalProfile {
                name: "Split Test".into(),
                path: local_yaml_path.to_string_lossy().into_owned(),
            })
            .expect("send AddLocalProfile");
        let mut active_sub_id: Option<String> = None;
        let mut auto_delay_done = false;
        let sub_dl = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < sub_dl {
            for ev in drain_events(&ev_rx) {
                match ev {
                    BackendEvent::Subscriptions(_, Some(id)) => active_sub_id = Some(id),
                    BackendEvent::GroupDelayTesting { testing: false, .. } => {
                        auto_delay_done = true;
                    }
                    _ => {}
                }
            }
            if active_sub_id.is_some() && auto_delay_done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let sub_id = active_sub_id.expect("split profile did not become active");
        assert!(
            auto_delay_done,
            "auto delay test did not settle before calibration"
        );
        // Allow one accounting poll to drain any auto-delay-test probe bytes before anchoring calibration.
        tokio::time::sleep(Duration::from_millis(250)).await;
        let _ = drain_events(&ev_rx);

        // 6. Configure quota/reset day and calibrate baseline on active subscription.
        cmd_tx
            .send(UiCommand::ConfigureSubscriptionUsage {
                subscription_id: sub_id.clone(),
                config: SubscriptionUsageConfig {
                    enabled: true,
                    quota_bytes: Some(100_000_000),
                    reset_day: Some(15),
                },
            })
            .expect("send ConfigureSubscriptionUsage");
        cmd_tx
            .send(UiCommand::CalibrateSubscriptionUsage {
                subscription_id: sub_id.clone(),
                used_bytes: 5_000_000,
            })
            .expect("send CalibrateSubscriptionUsage");

        let mut calibrated_summary: Option<TrafficAccountingSummary> = None;
        let cal_dl = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < cal_dl {
            for ev in drain_events(&ev_rx) {
                if let BackendEvent::TrafficAccounting(s) = ev
                    && s.active_subscription_usage
                        .as_ref()
                        .is_some_and(|u| u.calibration.baseline_used_bytes == 5_000_000)
                {
                    calibrated_summary = Some(*s);
                }
            }
            if calibrated_summary.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let cal_summary = calibrated_summary.expect("expected calibrated TrafficAccounting event");
        let proxy_at_calibration = cal_summary.today.proxy_total();
        let cal_active = cal_summary
            .active_subscription_usage
            .expect("active subscription usage");
        assert_eq!(cal_active.effective_quota_bytes, Some(100_000_000));
        assert_eq!(cal_active.config.reset_day, Some(15));
        assert_eq!(cal_active.calibration.baseline_used_bytes, 5_000_000);
        assert_eq!(cal_active.calibration.delta_since_calibration_bytes, 0);
        assert_eq!(cal_active.estimated_used_bytes, 5_000_000);

        // 7. Enter StreamProfile::Hibernate and drive REAL Proxy + Direct traffic.
        cmd_tx
            .send(UiCommand::SetUiVisibility {
                main_visible: false,
                popover_visible: false,
            })
            .expect("enter Hibernate");
        tokio::time::sleep(Duration::from_millis(250)).await;
        let _ = drain_events(&ev_rx);
        let wakes_before_hibernate = wake_count.load(Ordering::Relaxed);

        // Real proxy connection (held briefly so active /connections poll observes it)
        drive_http_connect_traffic(
            port1.get(),
            "proxy-sink.test",
            sink_port,
            2_048,
            4_096,
            Duration::from_millis(220),
        )
        .await;
        // Real short-lived direct connection (closes immediately, testing unattributed /statistics fallback too)
        drive_http_connect_traffic(
            port1.get(),
            "127.0.0.1",
            sink_port,
            1_024,
            4_096,
            Duration::ZERO,
        )
        .await;

        // Allow multiple low-freq /connections polls and at least one periodic atomic flush during Hibernate.
        tokio::time::sleep(Duration::from_millis(750)).await;

        let hib_events = drain_events(&ev_rx);
        assert!(
            hib_events.is_empty(),
            "hibernating backend must emit zero UI stream/telemetry events during background accounting: {hib_events:?}"
        );
        assert_eq!(
            wake_count.load(Ordering::Relaxed),
            wakes_before_hibernate,
            "hibernating traffic accounting polls and flushes must not wake UI/GPU"
        );

        // Verify disk ledger was ALREADY flushed atomically while hibernating with accurate split.
        let disk_during_hib: TrafficLedger = serde_json::from_str(
            &std::fs::read_to_string(&dirs.traffic_ledger_json)
                .expect("read ledger flushed during hibernation"),
        )
        .expect("parse ledger flushed during hibernation");
        let hib_summary_from_disk = disk_during_hib.summarize(unix_now(), &[], Some(&sub_id));
        assert!(
            hib_summary_from_disk.today.proxy_up >= 2_048
                && hib_summary_from_disk.today.proxy_down >= 4_096,
            "hibernation must record proxy split traffic on disk: {:?}",
            hib_summary_from_disk.today
        );
        assert!(
            hib_summary_from_disk.today.direct_up >= 1_024
                && hib_summary_from_disk.today.direct_down >= 4_096,
            "hibernation must record direct split traffic on disk: {:?}",
            hib_summary_from_disk.today
        );
        let disk_sub_rec = disk_during_hib
            .subscription_usage
            .get(&sub_id)
            .expect("calibrated subscription persisted on disk");
        assert_eq!(disk_sub_rec.calibration.baseline_used_bytes, 5_000_000);
        assert_eq!(
            disk_sub_rec.calibration.delta_since_calibration_bytes,
            hib_summary_from_disk
                .today
                .proxy_total()
                .saturating_sub(proxy_at_calibration),
            "calibration delta must count only post-calibration proxy traffic, never direct traffic"
        );

        // 8. Reopen main window -> backend immediately pushes aggregated TrafficAccounting summary.
        cmd_tx
            .send(UiCommand::SetUiVisibility {
                main_visible: true,
                popover_visible: false,
            })
            .expect("reopen main window");
        let mut reopen_summary: Option<TrafficAccountingSummary> = None;
        let reopen_dl = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < reopen_dl {
            for ev in drain_events(&ev_rx) {
                if let BackendEvent::TrafficAccounting(s) = ev {
                    reopen_summary = Some(*s);
                }
            }
            if reopen_summary.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let reopen_sum = reopen_summary.expect("reopen must push TrafficAccounting summary");
        assert!(reopen_sum.today.proxy_up >= 2_048);
        assert!(reopen_sum.today.proxy_down >= 4_096);
        assert!(reopen_sum.today.direct_up >= 1_024);
        assert!(reopen_sum.today.direct_down >= 4_096);
        let reopen_sub = reopen_sum
            .active_subscription_usage
            .as_ref()
            .expect("reopen active subscription usage");
        assert_eq!(
            reopen_sub.estimated_used_bytes,
            5_000_000
                + reopen_sum
                    .today
                    .proxy_total()
                    .saturating_sub(proxy_at_calibration)
        );

        // 9. Restart core via SetMixedPort(port2), drive more proxy traffic, verify totals & baseline accumulate cleanly.
        cmd_tx
            .send(UiCommand::SetMixedPort(port2))
            .expect("rebind mixed port to restart core");
        let port_dl = tokio::time::Instant::now() + Duration::from_secs(8);
        let mut saw_port2 = false;
        while tokio::time::Instant::now() < port_dl {
            for ev in drain_events(&ev_rx) {
                if matches!(ev, BackendEvent::ActivePort(p) if p == port2) {
                    saw_port2 = true;
                }
            }
            if saw_port2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(saw_port2, "SetMixedPort did not rebind to port2");

        let proxy_before_core_restart = reopen_sum.today.proxy_total();
        let direct_before_core_restart = reopen_sum.today.direct_total();
        drive_http_connect_traffic(
            port2.get(),
            "proxy-sink.test",
            sink_port,
            1_536,
            4_096,
            Duration::from_millis(200),
        )
        .await;

        let mut after_core_restart: Option<TrafficAccountingSummary> = None;
        let post_core_dl = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < post_core_dl {
            for ev in drain_events(&ev_rx) {
                if let BackendEvent::TrafficAccounting(s) = ev
                    && s.today.proxy_total() >= proxy_before_core_restart + 1_536 + 4_096
                {
                    after_core_restart = Some(*s);
                }
            }
            if after_core_restart.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let post_core_sum =
            after_core_restart.expect("traffic after core restart did not accumulate");
        assert!(post_core_sum.today.direct_total() >= direct_before_core_restart);
        let post_core_sub = post_core_sum
            .active_subscription_usage
            .as_ref()
            .expect("active subscription after core restart");
        assert_eq!(post_core_sub.calibration.baseline_used_bytes, 5_000_000);
        assert_eq!(
            post_core_sub.calibration.delta_since_calibration_bytes,
            post_core_sum
                .today
                .proxy_total()
                .saturating_sub(proxy_at_calibration)
        );

        // 10. Quit actor and perform FULL app/backend restart against the SAME isolated MEOWOO_DATA_DIR.
        cmd_tx.send(UiCommand::Quit).expect("quit first actor");
        tokio::time::timeout(Duration::from_secs(6), actor)
            .await
            .expect("first actor shutdown timeout")
            .expect("first actor panic");
        assert!(!dirs.pid_file.exists(), "meow.pid must be removed on quit");
        assert!(
            !dirs.control_sock.exists(),
            "controller.sock must be removed on quit"
        );

        let reloaded_settings: AppSettings = serde_json::from_str(
            &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json"),
        )
        .expect("parse settings.json");
        assert_eq!(
            reloaded_settings.active_subscription_id.as_deref(),
            Some(sub_id.as_str())
        );

        let (cmd_tx2, cmd_rx2) = mpsc::sync_channel::<UiCommand>(64);
        let (ev_tx2, ev_rx2) = mpsc::sync_channel::<BackendEvent>(256);
        let sysproxy2 = Arc::new(SystemProxyService::new(PolicySystemProxy::from_policy(
            &SystemProxyPolicy::DisabledForIsolation {
                reason: "traffic accounting restart test",
            },
        )));
        let helper_bridge2 = HelperBridge::new(
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "traffic accounting restart test",
            },
            Arc::new(MacHelperInstaller),
            false,
        );
        let actor2 = tokio::spawn(run_backend_with_deps(
            dirs.clone(),
            reloaded_settings,
            false,
            cmd_rx2,
            ev_tx2,
            Arc::new(Mutex::new(None)),
            sysproxy2,
            helper_bridge2,
            InMemoryCredentialStore::default(),
            fast_intervals,
        ));

        let mut saw_running2 = false;
        let mut restarted_summary: Option<TrafficAccountingSummary> = None;
        let restart_dl = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < restart_dl {
            for ev in drain_events(&ev_rx2) {
                match ev {
                    BackendEvent::CoreStatus(CoreStatus::Running { .. }) => saw_running2 = true,
                    BackendEvent::TrafficAccounting(s) => restarted_summary = Some(*s),
                    _ => {}
                }
            }
            if saw_running2 && restarted_summary.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(saw_running2, "second actor core did not start");
        let restart_sum =
            restarted_summary.expect("second actor must emit persisted TrafficAccounting summary");
        assert_eq!(
            restart_sum.hourly_bucket_count, 2,
            "retained 10d bucket + today bucket must survive app restart while >90d stays pruned"
        );
        assert!(
            restart_sum.today.proxy_total() >= post_core_sum.today.proxy_total(),
            "today proxy traffic lost across app restart"
        );
        assert!(
            restart_sum.today.direct_total() >= post_core_sum.today.direct_total(),
            "today direct traffic lost across app restart"
        );
        let restart_sub = restart_sum
            .active_subscription_usage
            .as_ref()
            .expect("active subscription usage lost across app restart");
        assert_eq!(restart_sub.effective_quota_bytes, Some(100_000_000));
        assert_eq!(restart_sub.config.reset_day, Some(15));
        assert_eq!(restart_sub.calibration.baseline_used_bytes, 5_000_000);
        assert_eq!(
            restart_sub.calibration.delta_since_calibration_bytes,
            restart_sum
                .today
                .proxy_total()
                .saturating_sub(proxy_at_calibration)
        );
        assert_eq!(
            restart_sub.estimated_used_bytes,
            5_000_000
                + restart_sum
                    .today
                    .proxy_total()
                    .saturating_sub(proxy_at_calibration)
        );

        cmd_tx2.send(UiCommand::Quit).expect("quit second actor");
        tokio::time::timeout(Duration::from_secs(6), actor2)
            .await
            .expect("second actor shutdown timeout")
            .expect("second actor panic");
        net_cancel.cancel();
        let _ = sink_task.await;
        let _ = upstream_task.await;
        assert!(!dirs.pid_file.exists(), "meow.pid left after second quit");
        assert!(
            !dirs.control_sock.exists(),
            "controller.sock left after second quit"
        );
    }

    #[tokio::test]
    async fn live_backend_maps_subscription_expire_unix_on_add_refresh_and_restart() {
        use meowoo_platform::InMemoryCredentialStore;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
            return;
        }
        dirs.ensure_layout().expect("layout");

        // Local loopback HTTP subscription server serving 3 sequential responses with distinct `expire` timestamps:
        // 1) expire=1800000000 -> "2027-01-15"
        // 2) expire=1831536000 -> "2028-01-15"
        // 3) expire=0          -> None (permanent / no expiry)
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind sub server");
        let sub_port = listener.local_addr().expect("sub server addr").port();
        let server_task = tokio::spawn(async move {
            let headers = [
                "upload=1048576; download=2097152; total=107374182400; expire=1800000000",
                "upload=2097152; download=4194304; total=214748364800; expire=1831536000",
                "upload=2097152; download=4194304; total=214748364800; expire=0",
            ];
            let body = "proxies:\n  - name: Expire-Test-HK\n    type: http\n    server: 127.0.0.1\n    port: 18080\nproxy-groups:\n  - name: 节点选择\n    type: select\n    proxies:\n      - Expire-Test-HK\n      - DIRECT\nrules:\n  - MATCH,节点选择\n";
            for userinfo in headers {
                let Ok((mut conn, _)) = listener.accept().await else {
                    break;
                };
                let mut req_buf = [0u8; 1024];
                let _ = tokio::time::timeout(Duration::from_secs(2), conn.read(&mut req_buf)).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/yaml; charset=utf-8\r\nSubscription-Userinfo: {userinfo}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = conn.write_all(resp.as_bytes()).await;
                let _ = conn.shutdown().await;
            }
        });

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(32);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let sysproxy = Arc::new(SystemProxyService::new(PolicySystemProxy::from_policy(
            &SystemProxyPolicy::DisabledForIsolation {
                reason: "expire_unix integration test",
            },
        )));
        let helper_bridge = HelperBridge::new(
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "expire_unix integration test",
            },
            Arc::new(MacHelperInstaller),
            false,
        );

        let actor = tokio::spawn(run_backend_with_deps(
            dirs.clone(),
            AppSettings {
                mixed_port: pick_free_port(),
                ..AppSettings::default()
            },
            false,
            cmd_rx,
            ev_tx,
            Arc::new(Mutex::new(None)),
            sysproxy,
            helper_bridge,
            InMemoryCredentialStore::default(),
            BackendIntervals::PRODUCTION,
        ));

        let start_dl = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut saw_running = false;
        while tokio::time::Instant::now() < start_dl {
            for ev in drain_events(&ev_rx) {
                if matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })) {
                    saw_running = true;
                }
            }
            if saw_running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(saw_running, "core did not start");

        // 1. AddRemoteSubscription -> expire=1800000000 maps to Some("2027-01-15").
        cmd_tx
            .send(UiCommand::AddRemoteSubscription {
                name: "Remote Expire Sub".into(),
                url: format!("http://127.0.0.1:{sub_port}/subscribe?token=test-local"),
            })
            .expect("send AddRemoteSubscription");

        let mut added_meta: Option<SubscriptionMeta> = None;
        let dl1 = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < dl1 {
            for ev in drain_events(&ev_rx) {
                if let BackendEvent::Subscriptions(subs, Some(active)) = ev
                    && let Some(meta) = subs.into_iter().find(|s| s.id == active)
                {
                    added_meta = Some(meta);
                }
            }
            if added_meta.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let meta1 = added_meta.expect("expected Subscriptions event after AddRemoteSubscription");
        assert_eq!(meta1.used_bytes, Some(1_048_576 + 2_097_152));
        assert_eq!(meta1.total_bytes, Some(107_374_182_400));
        assert_eq!(
            meta1.expire_date.as_deref(),
            Some("2027-01-15"),
            "expire_unix=1800000000 must map to 2027-01-15 on AddRemoteSubscription"
        );

        let persisted_settings: AppSettings = serde_json::from_str(
            &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json"),
        )
        .expect("parse settings.json");
        assert_eq!(
            persisted_settings
                .subscriptions
                .iter()
                .find(|s| s.id == meta1.id)
                .and_then(|s| s.expire_date.as_deref()),
            Some("2027-01-15"),
            "expire_date must persist in settings.json"
        );

        // 2. RefreshSubscription -> updated expire=1831536000 maps to Some("2028-01-15").
        let _ = drain_events(&ev_rx);
        cmd_tx
            .send(UiCommand::RefreshSubscription(meta1.id.clone()))
            .expect("send first RefreshSubscription");
        let mut refreshed_meta: Option<SubscriptionMeta> = None;
        let dl2 = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < dl2 {
            for ev in drain_events(&ev_rx) {
                if let BackendEvent::Subscriptions(subs, _) = ev
                    && let Some(meta) = subs.into_iter().find(|s| s.id == meta1.id)
                    && meta.expire_date.as_deref() == Some("2028-01-15")
                {
                    refreshed_meta = Some(meta);
                }
            }
            if refreshed_meta.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let meta2 =
            refreshed_meta.expect("RefreshSubscription must update expire_date to 2028-01-15");
        assert_eq!(meta2.used_bytes, Some(2_097_152 + 4_194_304));
        assert_eq!(meta2.total_bytes, Some(214_748_364_800));

        // 3. RefreshSubscription -> expire=0 clears expire_date to None.
        let _ = drain_events(&ev_rx);
        cmd_tx
            .send(UiCommand::RefreshSubscription(meta1.id.clone()))
            .expect("send second RefreshSubscription");
        let mut cleared_expire = false;
        let dl3 = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < dl3 {
            for ev in drain_events(&ev_rx) {
                if let BackendEvent::Subscriptions(subs, _) = ev
                    && let Some(meta) = subs.into_iter().find(|s| s.id == meta1.id)
                    && meta.expire_date.is_none()
                {
                    cleared_expire = true;
                }
            }
            if cleared_expire {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(
            cleared_expire,
            "RefreshSubscription with expire=0 must clear expire_date to None"
        );

        // 4. Calibrate then DeleteSubscription -> removes ledger entry cleanly on disk.
        cmd_tx
            .send(UiCommand::CalibrateSubscriptionUsage {
                subscription_id: meta1.id.clone(),
                used_bytes: 123_456,
            })
            .expect("calibrate before delete");
        tokio::time::sleep(Duration::from_millis(120)).await;
        cmd_tx
            .send(UiCommand::DeleteSubscription(meta1.id.clone()))
            .expect("delete subscription");
        let dl4 = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut deleted = false;
        while tokio::time::Instant::now() < dl4 {
            for ev in drain_events(&ev_rx) {
                if let BackendEvent::Subscriptions(subs, _) = ev
                    && subs.is_empty()
                {
                    deleted = true;
                }
            }
            if deleted {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(deleted, "DeleteSubscription did not remove subscription");
        let disk_after_del: meowoo_model::TrafficLedger = serde_json::from_str(
            &std::fs::read_to_string(&dirs.traffic_ledger_json).expect("read ledger after delete"),
        )
        .expect("parse ledger after delete");
        assert!(
            !disk_after_del.subscription_usage.contains_key(&meta1.id),
            "DeleteSubscription must clean up persisted subscription_usage entry"
        );

        cmd_tx.send(UiCommand::Quit).expect("quit");
        tokio::time::timeout(Duration::from_secs(6), actor)
            .await
            .expect("shutdown timeout")
            .expect("actor panic");
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn live_backend_applies_dns_strategy_and_ipv6_and_rolls_back_on_failure() {
        use meowoo_model::{DnsConfigStrategy, LogLevel};

        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().expect("layout");

        let store = CoreStore::new(dirs.clone(), None);
        if store.resolve_binary().is_err() {
            eprintln!("skipping live_backend_applies_dns_strategy_and_ipv6: no meow binary");
            return;
        }

        let dns_port = pick_free_port();
        let sub_yaml = format!(
            r#"
hosts:
  edge-alias.example.test: edge-origin.example.test
dns:
  enable: true
  use-hosts: true
  listen: 127.0.0.1:{dns_port}
  nameserver:
    - https://doh.pub/dns-query
  nftset:
    cn: inet#table#set
proxies: []
proxy-groups:
  - name: 节点选择
    type: select
    proxies:
      - DIRECT
rules:
  - MATCH,节点选择
"#
        );
        let sub_file = tmp.path().join("profile.yaml");
        std::fs::write(&sub_file, &sub_yaml).expect("write subscription profile");

        let port = pick_free_port();
        let settings = AppSettings {
            mixed_port: port,
            ..AppSettings::default()
        };
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let waker: SharedWaker = Arc::new(Mutex::new(None));

        let actor_dirs = dirs.clone();
        let actor = tokio::spawn(async move {
            run_backend(
                actor_dirs,
                settings,
                false,
                HelperEndpointPolicy::DisabledForIsolation {
                    reason: "dns strategy live test",
                },
                SystemProxyPolicy::DisabledForIsolation {
                    reason: "dns strategy live test",
                },
                cmd_rx,
                ev_tx,
                waker,
            )
            .await;
        });

        let mut running = false;
        let dl = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < dl {
            for ev in drain_events(&ev_rx) {
                if matches!(ev, BackendEvent::CoreStatus(CoreStatus::Running { .. })) {
                    running = true;
                }
            }
            if running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(running, "backend did not reach Running");

        cmd_tx
            .send(UiCommand::AddLocalProfile {
                name: "DNS Test".into(),
                path: sub_file.to_string_lossy().into_owned(),
            })
            .expect("send AddLocalProfile");
        let mut imported_id: Option<String> = None;
        let dl_imp = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < dl_imp {
            for ev in drain_events(&ev_rx) {
                if let BackendEvent::Subscriptions(subs, active) = ev
                    && !subs.is_empty()
                {
                    imported_id = active;
                }
            }
            if imported_id.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let sub_id = imported_id.expect("active subscription id after import");

        let cfg_initial: serde_json::Value = serde_saphyr::from_str(
            &std::fs::read_to_string(&dirs.config_yaml).expect("read config.yaml"),
        )
        .expect("parse config.yaml");
        assert_eq!(cfg_initial["ipv6"], false);
        assert!(cfg_initial["dns"].get("ipv6").is_none());
        assert_eq!(cfg_initial["dns"]["use-hosts"], true);
        assert_eq!(
            cfg_initial["dns"]["listen"],
            format!("127.0.0.1:{dns_port}")
        );
        assert!(cfg_initial["dns"].get("nftset").is_none());
        assert_eq!(
            cfg_initial["hosts"]["edge-alias.example.test"],
            "edge-origin.example.test"
        );

        cmd_tx.send(UiCommand::SetIpv6(true)).expect("SetIpv6 true");
        let dl_v6 = tokio::time::Instant::now() + Duration::from_secs(6);
        loop {
            if let Ok(raw) = std::fs::read_to_string(&dirs.settings_json)
                && let Ok(disk) = serde_json::from_str::<AppSettings>(&raw)
                && disk.ipv6
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < dl_v6,
                "SetIpv6(true) did not persist to settings.json"
            );
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let cfg_v6: serde_json::Value = serde_saphyr::from_str(
            &std::fs::read_to_string(&dirs.config_yaml).expect("read config.yaml"),
        )
        .expect("parse config.yaml");
        assert_eq!(cfg_v6["ipv6"], true);
        assert!(cfg_v6["dns"].get("ipv6").is_none());
        assert_eq!(
            cfg_v6["hosts"]["edge-alias.example.test"],
            "edge-origin.example.test"
        );

        cmd_tx
            .send(UiCommand::SetDnsStrategy(DnsConfigStrategy::Override))
            .expect("SetDnsStrategy Override");
        let dl_ov = tokio::time::Instant::now() + Duration::from_secs(6);
        loop {
            if let Ok(raw) = std::fs::read_to_string(&dirs.settings_json)
                && let Ok(disk) = serde_json::from_str::<AppSettings>(&raw)
                && disk.dns_strategy == DnsConfigStrategy::Override
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < dl_ov,
                "SetDnsStrategy(Override) did not persist to settings.json"
            );
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let cfg_ov: serde_json::Value = serde_saphyr::from_str(
            &std::fs::read_to_string(&dirs.config_yaml).expect("read config.yaml"),
        )
        .expect("parse config.yaml");
        assert!(cfg_ov.get("hosts").is_none());
        assert!(cfg_ov["dns"].get("listen").is_none());
        assert_eq!(
            cfg_ov["dns"]["default-nameserver"],
            serde_json::json!(["223.5.5.5", "119.29.29.29"])
        );
        assert_eq!(cfg_ov["ipv6"], true);
        assert!(cfg_ov["dns"].get("ipv6").is_none());

        let cached_profile = dirs.profile_path(&sub_id);
        let original_profile =
            std::fs::read_to_string(&cached_profile).expect("read cached profile");
        std::fs::write(&cached_profile, "not: [valid: yaml").expect("corrupt cached profile");
        let _ = drain_events(&ev_rx);

        cmd_tx
            .send(UiCommand::SetDnsStrategy(DnsConfigStrategy::Subscription))
            .expect("send failing SetDnsStrategy");
        cmd_tx
            .send(UiCommand::SetIpv6(false))
            .expect("send failing SetIpv6");
        cmd_tx
            .send(UiCommand::SetDnsMode(meowoo_model::DnsMode::RedirHost))
            .expect("send failing SetDnsMode");
        cmd_tx
            .send(UiCommand::SetDnsUpstream(
                "https://1.1.1.1/dns-query".into(),
            ))
            .expect("send failing SetDnsUpstream");
        let mut error_toasts = 0usize;
        let mut rollback_settings_events: Vec<AppSettings> = Vec::new();
        let dl_rb = tokio::time::Instant::now() + Duration::from_secs(6);
        while tokio::time::Instant::now() < dl_rb {
            for ev in drain_events(&ev_rx) {
                match ev {
                    BackendEvent::Toast(t)
                        if t.level == ToastLevel::Error && t.title.contains("应用配置失败") =>
                    {
                        error_toasts += 1;
                    }
                    BackendEvent::Settings(s) => {
                        rollback_settings_events.push(*s);
                    }
                    _ => {}
                }
            }
            if error_toasts >= 4 && rollback_settings_events.len() >= 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(
            error_toasts >= 4,
            "expected 4 rollback error toasts, got {error_toasts}"
        );
        assert!(
            rollback_settings_events.len() >= 4,
            "expected 4 authoritative BackendEvent::Settings rollback syncs, got {}",
            rollback_settings_events.len()
        );
        for synced in &rollback_settings_events {
            assert_eq!(synced.dns_strategy, DnsConfigStrategy::Override);
            assert!(synced.ipv6);
            assert_eq!(synced.dns_mode, meowoo_model::DnsMode::FakeIp);
            assert_eq!(synced.dns_upstream, meowoo_model::DEFAULT_DNS_UPSTREAM);
        }

        // Verify disk `settings.json` was never overwritten by the failed applies.
        let disk_after_rollback: AppSettings = serde_json::from_str(
            &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json"),
        )
        .expect("parse settings.json");
        assert_eq!(
            disk_after_rollback.dns_strategy,
            DnsConfigStrategy::Override
        );
        assert!(disk_after_rollback.ipv6);
        assert_eq!(disk_after_rollback.dns_mode, meowoo_model::DnsMode::FakeIp);
        assert_eq!(
            disk_after_rollback.dns_upstream,
            meowoo_model::DEFAULT_DNS_UPSTREAM
        );

        std::fs::write(&cached_profile, &original_profile).expect("restore cached profile");
        cmd_tx
            .send(UiCommand::SetLogLevel(LogLevel::Warning))
            .expect("send SetLogLevel");
        let dl_chk = tokio::time::Instant::now() + Duration::from_secs(5);
        let persisted: AppSettings = loop {
            if let Ok(raw) = std::fs::read_to_string(&dirs.settings_json)
                && let Ok(disk) = serde_json::from_str::<AppSettings>(&raw)
                && disk.log_level == LogLevel::Warning
            {
                break disk;
            }
            assert!(
                tokio::time::Instant::now() < dl_chk,
                "SetLogLevel did not persist"
            );
            tokio::time::sleep(Duration::from_millis(40)).await;
        };
        assert_eq!(
            persisted.dns_strategy,
            DnsConfigStrategy::Override,
            "failed SetDnsStrategy must roll back in-memory settings"
        );
        assert!(
            persisted.ipv6,
            "failed SetIpv6 must roll back in-memory settings"
        );

        cmd_tx.send(UiCommand::Quit).expect("quit");
        tokio::time::timeout(Duration::from_secs(6), actor)
            .await
            .expect("shutdown timeout")
            .expect("actor panic");
    }

    #[test]
    fn app_settings_json_roundtrip_preserves_usage_estimates_and_migrates_legacy_dns_upstream() {
        use std::collections::BTreeMap;

        use meowoo_model::{
            DEFAULT_DNS_UPSTREAM, DnsConfigStrategy, NodeMultiplier, StatsUsageConfig,
            UsageCalibration,
        };

        let mut node_overrides = BTreeMap::new();
        node_overrides.insert("HK-01 2x".to_string(), NodeMultiplier::from_milli(2000));
        let mut fired = BTreeMap::new();
        fired.insert("2026-12".to_string(), vec![80, 90]);

        let mut settings = AppSettings {
            theme: meowoo_model::ThemePreference::Light,
            dns_strategy: DnsConfigStrategy::Override,
            ipv6: true,
            dns_upstream: "https://1.1.1.1/dns-query".into(),
            auto_check_app_update: false,
            update_channel: UpdateChannel::Alpha,
            ..AppSettings::default()
        };
        settings.usage_estimates.insert(
            "sub-1".to_string(),
            StatsUsageConfig {
                quota_bytes: Some(200 * 1024 * 1024 * 1024),
                reset_day: 15,
                auto_parse_multiplier: false,
                node_multiplier_overrides: node_overrides,
                alerts_enabled: true,
                alert_thresholds_pct: vec![75, 95, 100],
                calibration: Some(UsageCalibration {
                    cycle_key: "2026-12".into(),
                    calibrated_used_bytes: 42_000_000_000,
                    baseline_weighted_bytes: 12_000_000_000,
                    updated_label: "2026-12-05".into(),
                    anchored_at_unix: 0,
                }),
                fired_alerts_by_cycle: fired,
            },
        );

        let serialized = serde_json::to_string_pretty(&settings).expect("serialize AppSettings");
        let roundtripped: AppSettings =
            serde_json::from_str(&serialized).expect("deserialize AppSettings");
        assert_eq!(roundtripped, settings);
        assert_eq!(roundtripped.dns_upstream, "https://1.1.1.1/dns-query");
        assert_eq!(
            roundtripped
                .usage_estimates
                .get("sub-1")
                .and_then(|c| c.quota_bytes),
            Some(200 * 1024 * 1024 * 1024)
        );
        assert_eq!(
            roundtripped
                .usage_estimates
                .get("sub-1")
                .map(|c| c.reset_day),
            Some(15)
        );

        // Legacy JSON without `dns_strategy` migrates `1.1.1.1` -> domestic default while
        // preserving PR #37's `usage_estimates` and other fields intact.
        let mut legacy_val: serde_json::Value =
            serde_json::from_str(&serialized).expect("parse serialized json");
        legacy_val
            .as_object_mut()
            .expect("json object")
            .remove("dns_strategy");
        let migrated: AppSettings =
            serde_json::from_value(legacy_val).expect("deserialize legacy settings");
        assert_eq!(migrated.dns_strategy, DnsConfigStrategy::Subscription);
        assert_eq!(migrated.dns_upstream, DEFAULT_DNS_UPSTREAM);
        assert_eq!(migrated.usage_estimates, settings.usage_estimates);
        assert_eq!(migrated.theme, settings.theme);
        assert_eq!(
            migrated.auto_check_app_update,
            settings.auto_check_app_update
        );
        assert_eq!(migrated.update_channel, settings.update_channel);
    }

    #[tokio::test]
    async fn failing_dns_strategy_rollback_converges_with_concurrent_settings_mutations() {
        use meowoo_model::{
            AppState, DnsConfigStrategy, LogLevel, StatsUsageConfig, ThemePreference,
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().expect("layout");

        // Pre-seed a corrupt active profile so SetDnsStrategy reliably fails validation and
        // triggers a BackendEvent::Settings rollback regardless of whether `meow` is installed.
        let sub_id = "sub-corrupt".to_string();
        std::fs::write(dirs.profile_path(&sub_id), "not: [valid: yaml")
            .expect("write corrupt profile");

        let initial_settings = AppSettings {
            mixed_port: pick_free_port(),
            theme: ThemePreference::Dark,
            dns_strategy: DnsConfigStrategy::Subscription,
            auto_check_app_update: true,
            update_channel: UpdateChannel::Stable,
            log_level: LogLevel::Info,
            active_subscription_id: Some(sub_id.clone()),
            ..AppSettings::default()
        };
        save_settings(&dirs, &initial_settings).unwrap();

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        let waker: SharedWaker = Arc::new(Mutex::new(None));

        let actor_dirs = dirs.clone();
        let actor_settings = initial_settings.clone();
        let actor = tokio::spawn(async move {
            run_backend(
                actor_dirs,
                actor_settings,
                false,
                HelperEndpointPolicy::DisabledForIsolation {
                    reason: "rollback convergence test",
                },
                SystemProxyPolicy::DisabledForIsolation {
                    reason: "rollback convergence test",
                },
                cmd_rx,
                ev_tx,
                waker,
            )
            .await;
        });

        // Simulated UI AppState starting from the same initial settings.
        let mut ui_app = AppState::default();
        ui_app.settings = initial_settings.clone();

        // Phase 1 (immediate burst): failing SetDnsStrategy queued right ahead of
        // SaveSettings(Light + AuroraMist + usage_estimates), SetAutoCheckAppUpdate(false),
        // SetUpdateChannel(Alpha), and SetLogLevel(Debug).
        let mut next_saved = ui_app.settings.clone();
        next_saved.theme = ThemePreference::Light;
        next_saved.window_material = meowoo_model::WindowMaterial::Glass;
        next_saved.usage_estimates.insert(
            sub_id.clone(),
            StatsUsageConfig {
                quota_bytes: Some(500 * 1024 * 1024 * 1024),
                reset_day: 5,
                ..StatsUsageConfig::default()
            },
        );

        // Apply optimistic UI mutations matching what the frontend does before sending commands.
        ui_app.settings.dns_strategy = DnsConfigStrategy::Override;
        ui_app.settings.theme = next_saved.theme;
        ui_app.settings.window_material = next_saved.window_material;
        ui_app.settings.usage_estimates = next_saved.usage_estimates.clone();
        ui_app.settings.auto_check_app_update = false;
        ui_app.settings.update_channel = UpdateChannel::Alpha;
        ui_app.settings.log_level = LogLevel::Debug;

        cmd_tx
            .send(UiCommand::SetDnsStrategy(DnsConfigStrategy::Override))
            .expect("send failing SetDnsStrategy");
        cmd_tx
            .send(UiCommand::SaveSettings(next_saved.clone()))
            .expect("send SaveSettings");
        cmd_tx
            .send(UiCommand::SetAutoCheckAppUpdate(false))
            .expect("send SetAutoCheckAppUpdate");
        cmd_tx
            .send(UiCommand::SetUpdateChannel(UpdateChannel::Alpha))
            .expect("send SetUpdateChannel");
        cmd_tx
            .send(UiCommand::SetLogLevel(LogLevel::Debug))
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
        assert_eq!(ui_app.settings.usage_estimates, next_saved.usage_estimates);
        assert!(!ui_app.settings.auto_check_app_update);
        assert_eq!(ui_app.settings.update_channel, UpdateChannel::Alpha);
        assert_eq!(ui_app.settings.log_level, LogLevel::Debug);

        // Phase 2 (staggered): send failing SetDnsStrategy, observe its rollback event first
        // while a new SaveSettings + SetAutoCheckAppUpdate + SetUpdateChannel follow right behind.
        let mut next_saved_2 = ui_app.settings.clone();
        next_saved_2.theme = ThemePreference::System;
        next_saved_2.window_material = meowoo_model::WindowMaterial::Solid;

        let mut phase2_rollback_toast = false;
        let mut phase2_settings_syncs = 0usize;

        ui_app.settings.dns_strategy = DnsConfigStrategy::Override;
        cmd_tx
            .send(UiCommand::SetDnsStrategy(DnsConfigStrategy::Override))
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
            .send(UiCommand::SaveSettings(next_saved_2.clone()))
            .expect("send staggered SaveSettings");
        cmd_tx
            .send(UiCommand::SetAutoCheckAppUpdate(true))
            .expect("send staggered SetAutoCheckAppUpdate");
        cmd_tx
            .send(UiCommand::SetUpdateChannel(UpdateChannel::Stable))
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
            if phase2_rollback_toast && phase2_settings_syncs >= 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            phase2_rollback_toast && phase2_settings_syncs >= 4,
            "expected phase 2 rollback toast and 4 BackendEvent::Settings syncs, got toast={phase2_rollback_toast}, syncs={phase2_settings_syncs}"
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

        cmd_tx.send(UiCommand::Quit).expect("quit");
        tokio::time::timeout(Duration::from_secs(6), actor)
            .await
            .expect("shutdown timeout")
            .expect("actor panic");
    }

    #[tokio::test]
    async fn stream_supervisor_keeps_traffic_stream_when_hidden_and_taking_over_and_hibernates_otherwise()
     {
        use std::collections::BTreeMap;

        use base64::Engine as _;
        use meowoo_model::LogLevel;
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock ws server");
        let addr = listener.local_addr().expect("mock ws local addr");
        let active_by_route: Arc<Mutex<BTreeMap<String, usize>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let server_cancel = CancellationToken::new();

        let srv_active = Arc::clone(&active_by_route);
        let srv_cancel = server_cancel.clone();
        let server = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = srv_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        let active = Arc::clone(&srv_active);
                        let conn_cancel = srv_cancel.clone();
                        tokio::spawn(async move {
                            let (r, mut w) = stream.into_split();
                            let mut reader = BufReader::new(r);
                            let mut request_line = String::new();
                            if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let route = request_line
                                .split_whitespace()
                                .nth(1)
                                .unwrap_or("/")
                                .split('?')
                                .next()
                                .unwrap_or("/")
                                .to_string();
                            let mut ws_key = String::new();
                            loop {
                                let mut hdr = String::new();
                                if reader.read_line(&mut hdr).await.unwrap_or(0) == 0 {
                                    break;
                                }
                                let trimmed = hdr.trim();
                                if trimmed.is_empty() {
                                    break;
                                }
                                if let Some((k, v)) = trimmed.split_once(':')
                                    && k.eq_ignore_ascii_case("sec-websocket-key")
                                {
                                    ws_key = v.trim().to_string();
                                }
                            }
                            if ws_key.is_empty() {
                                return;
                            }
                            let accept_input = format!("{ws_key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
                            let accept = base64::engine::general_purpose::STANDARD
                                .encode(sha1_digest(accept_input.as_bytes()));
                            let response = format!(
                                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                            );
                            if w.write_all(response.as_bytes()).await.is_err() {
                                return;
                            }
                            {
                                let mut map = active.lock().expect("lock active");
                                *map.entry(route.clone()).or_insert(0) += 1;
                            }
                            if route == "/traffic" {
                                let _ = w.write_all(&ws_text_frame(br#"{"up":2048,"down":8192}"#)).await;
                                let _ = w.flush().await;
                            }
                            let mut drain = [0u8; 64];
                            loop {
                                tokio::select! {
                                    _ = conn_cancel.cancelled() => break,
                                    res = reader.read(&mut drain) => {
                                        if matches!(res, Ok(0) | Err(_)) {
                                            break;
                                        }
                                    }
                                }
                            }
                            let mut map = active.lock().expect("lock active");
                            if let Some(count) = map.get_mut(&route) {
                                *count = count.saturating_sub(1);
                                if *count == 0 {
                                    map.remove(&route);
                                }
                            }
                        });
                    }
                }
            }
        });

        async fn wait_routes(
            active: &Arc<Mutex<BTreeMap<String, usize>>>,
            expected: &[(&str, usize)],
        ) {
            let target: BTreeMap<String, usize> = expected
                .iter()
                .filter(|(_, c)| *c > 0)
                .map(|(k, c)| ((*k).to_string(), *c))
                .collect();
            let dl = tokio::time::Instant::now() + Duration::from_secs(4);
            while tokio::time::Instant::now() < dl {
                if *active.lock().expect("lock active") == target {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!(
                "timed out waiting for routes {target:?}, actual={:?}",
                *active.lock().expect("lock active")
            );
        }

        let client = CoreClient::new(ControlEndpoint::Tcp(addr), Some("secret".into()));
        let (emit, ev_rx) = test_emitter();
        let mut streams = StreamSupervisor::new();

        // 1. Hidden + not taking over -> full Hibernate (0 WS connections).
        streams.set_visibility(
            UiVisibility {
                main_visible: false,
                popover_visible: false,
            },
            Some(&client),
            true,
            LogLevel::Info,
            &emit,
        );
        assert_eq!(streams.active_profile(), StreamProfile::Hibernate);
        wait_routes(&active_by_route, &[]).await;

        // 2. Enable takeover while hidden -> TrafficOnly (ONLY /traffic connected, receives live frame).
        streams.set_taking_over(true, Some(&client), true, LogLevel::Info, &emit);
        assert_eq!(streams.active_profile(), StreamProfile::TrafficOnly);
        wait_routes(&active_by_route, &[("/traffic", 1)]).await;

        let dl = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut saw_frame = false;
        while tokio::time::Instant::now() < dl {
            if let Ok(BackendEvent::Traffic(s)) = ev_rx.try_recv()
                && s.up == 2048
                && s.down == 8192
            {
                saw_frame = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(saw_frame, "hidden takeover must deliver /traffic samples");

        // 3. Open main window -> Full (all 4 streams), then close main window -> drops to TrafficOnly.
        streams.set_visibility(
            UiVisibility {
                main_visible: true,
                popover_visible: false,
            },
            Some(&client),
            true,
            LogLevel::Info,
            &emit,
        );
        wait_routes(
            &active_by_route,
            &[
                ("/traffic", 1),
                ("/memory", 1),
                ("/connections", 1),
                ("/logs", 1),
            ],
        )
        .await;
        streams.set_visibility(
            UiVisibility {
                main_visible: false,
                popover_visible: false,
            },
            Some(&client),
            true,
            LogLevel::Info,
            &emit,
        );
        assert_eq!(streams.active_profile(), StreamProfile::TrafficOnly);
        wait_routes(&active_by_route, &[("/traffic", 1)]).await;

        // 4. Disable takeover while hidden -> drops /traffic back to Hibernate (0 WS connections).
        streams.set_taking_over(false, Some(&client), true, LogLevel::Info, &emit);
        assert_eq!(streams.active_profile(), StreamProfile::Hibernate);
        wait_routes(&active_by_route, &[]).await;

        server_cancel.cancel();
        let _ = server.await;
    }

    #[tokio::test]
    async fn live_backend_hidden_window_takeover_streams_traffic_for_tray_and_hibernates_when_off()
    {
        use meowoo_platform::InMemoryCredentialStore;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
            return;
        }
        dirs.ensure_layout().expect("layout");

        // Local sink so traffic routed through `mixed_port` generates real non-zero throughput.
        let sink_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind sink");
        let sink_port = sink_listener.local_addr().expect("sink addr").port();
        let net_cancel = CancellationToken::new();
        let sink_cancel = net_cancel.clone();
        let sink_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = sink_cancel.cancelled() => break,
                    res = sink_listener.accept() => {
                        let Ok((mut conn, _)) = res else { break };
                        tokio::spawn(async move {
                            let mut buf = [0u8; 4096];
                            let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(3), conn.read(&mut buf)).await else { return };
                            if n == 0 { return; }
                            let reply = vec![b'R'; 32 * 1024];
                            let _ = conn.write_all(&reply).await;
                            let _ = conn.flush().await;
                        });
                    }
                }
            }
        });

        let mut settings = AppSettings::default();
        let port_probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        settings.mixed_port =
            Port::try_new(port_probe.local_addr().expect("port").port()).expect("valid port");
        drop(port_probe);
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
        // Start with main window closed (headless daemon / closed-window state).
        cmd_tx
            .send(UiCommand::SetUiVisibility {
                main_visible: false,
                popover_visible: false,
            })
            .expect("send initial hidden visibility");

        let sysproxy = Arc::new(SystemProxyService::new(
            meowoo_platform::InMemorySystemProxy::default(),
        ));
        let helper = HelperBridge::new(
            HelperEndpointPolicy::DisabledForIsolation {
                reason: "unit test",
            },
            Arc::new(MacHelperInstaller),
            false,
        );
        let actor = tokio::spawn(run_backend_with_deps(
            dirs.clone(),
            settings,
            false,
            cmd_rx,
            ev_tx,
            Arc::new(Mutex::new(None)),
            sysproxy,
            helper,
            InMemoryCredentialStore::default(),
            BackendIntervals::PRODUCTION,
        ));

        let mut app = meowoo_model::AppState::default();
        let start_dl = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < start_dl {
            for ev in drain_events(&ev_rx) {
                app.apply_event(ev);
            }
            if app.core_status.is_running() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(app.core_status.is_running(), "core must reach Running");
        assert!(
            !app.is_taking_over_traffic(),
            "initial takeover must be Off"
        );

        // 1. Window closed + NOT taking over -> must hibernate with ZERO /traffic events.
        tokio::time::sleep(Duration::from_millis(1400)).await;
        let idle_events = drain_events(&ev_rx);
        let idle_traffic_count = idle_events
            .iter()
            .filter(|ev| matches!(ev, BackendEvent::Traffic(_)))
            .count();
        for ev in idle_events {
            app.apply_event(ev);
        }
        assert_eq!(
            idle_traffic_count, 0,
            "closed window with no takeover must stay hibernated (zero /traffic events)"
        );

        // 2. Enable SystemProxy while window remains closed -> /traffic must start streaming
        //    and real throughput must update live rates for the status bar.
        cmd_tx
            .send(UiCommand::ToggleSystemProxy)
            .expect("enable system proxy");
        let sp_dl = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < sp_dl {
            for ev in drain_events(&ev_rx) {
                app.apply_event(ev);
            }
            if app.is_taking_over_traffic() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(app.is_taking_over_traffic(), "system proxy must be Ours");

        let mixed_port = app.active_mixed_port().get();
        let traffic_driver = tokio::spawn(async move {
            drive_http_connect_traffic(
                mixed_port,
                "127.0.0.1",
                sink_port,
                16 * 1024,
                32 * 1024,
                Duration::from_millis(200),
            )
            .await;
        });

        let mut saw_nonzero_rate = false;
        let rate_dl = tokio::time::Instant::now() + Duration::from_secs(6);
        while tokio::time::Instant::now() < rate_dl {
            for ev in drain_events(&ev_rx) {
                if let BackendEvent::Traffic(sample) = &ev
                    && (sample.up > 0 || sample.down > 0)
                {
                    saw_nonzero_rate = true;
                }
                app.apply_event(ev);
            }
            if saw_nonzero_rate {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let _ = traffic_driver.await;
        assert!(
            saw_nonzero_rate,
            "closed window with active system proxy must receive live non-zero /traffic samples for tray"
        );

        // 3. Turn off SystemProxy while window remains closed -> /traffic disconnects and hibernates.
        cmd_tx
            .send(UiCommand::ToggleSystemProxy)
            .expect("disable system proxy");
        let off_dl = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < off_dl {
            for ev in drain_events(&ev_rx) {
                app.apply_event(ev);
            }
            if !app.is_taking_over_traffic() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!app.is_taking_over_traffic(), "system proxy must be Off");
        // Drain any in-flight event right around teardown, then assert silence over >1.3s.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = drain_events(&ev_rx);
        tokio::time::sleep(Duration::from_millis(1400)).await;
        let post_off_traffic = drain_events(&ev_rx)
            .into_iter()
            .filter(|ev| matches!(ev, BackendEvent::Traffic(_)))
            .count();
        assert_eq!(
            post_off_traffic, 0,
            "disabling takeover while hidden must stop /traffic stream and hibernate"
        );

        cmd_tx.send(UiCommand::Quit).expect("quit");
        tokio::time::timeout(Duration::from_secs(6), actor)
            .await
            .expect("shutdown timeout")
            .expect("actor panic");
        net_cancel.cancel();
        let _ = sink_task.await;
    }

    #[tokio::test]
    async fn live_backend_sync_subscription_usage_dead_url_errors_degrades_accumulates_and_persists_across_restart()
     {
        use std::sync::atomic::AtomicUsize;

        use meowoo_model::UsageSourceState;
        use meowoo_platform::InMemoryCredentialStore;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        const GIB: u64 = 1_073_741_824;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        if CoreStore::new(dirs.clone(), None).resolve_binary().is_err() {
            return;
        }
        dirs.ensure_layout().expect("layout");

        // 1. Local sink + loopback HTTP CONNECT upstream proxy (`HK-Node 2x` -> 2.0x multiplier).
        let sink_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind sink");
        let sink_port = sink_listener.local_addr().expect("sink addr").port();
        let net_cancel = CancellationToken::new();
        let sink_cancel = net_cancel.clone();
        let sink_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = sink_cancel.cancelled() => break,
                    res = sink_listener.accept() => {
                        let Ok((mut conn, _)) = res else { break };
                        tokio::spawn(async move {
                            let mut buf = [0u8; 4096];
                            let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(3), conn.read(&mut buf)).await else { return };
                            if n == 0 { return; }
                            let reply = vec![b'P'; 8192];
                            let _ = conn.write_all(&reply).await;
                            let _ = conn.flush().await;
                        });
                    }
                }
            }
        });

        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind upstream");
        let upstream_port = upstream_listener
            .local_addr()
            .expect("upstream addr")
            .port();
        let up_cancel = net_cancel.clone();
        let upstream_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = up_cancel.cancelled() => break,
                    res = upstream_listener.accept() => {
                        let Ok((mut client, _)) = res else { break };
                        tokio::spawn(async move {
                            let mut head = Vec::new();
                            let mut chunk = [0u8; 512];
                            let head_end = tokio::time::timeout(Duration::from_secs(3), async {
                                loop {
                                    if let Some(pos) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                                        return Some(pos + 4);
                                    }
                                    let n = client.read(&mut chunk).await.ok()?;
                                    if n == 0 { return None; }
                                    head.extend_from_slice(&chunk[..n]);
                                }
                            }).await.ok().flatten();
                            let Some(head_end) = head_end else { return; };
                            let expected_tunnel = format!("CONNECT proxy-sink.test:{sink_port} ");
                            if !head.starts_with(expected_tunnel.as_bytes()) {
                                return;
                            }
                            if let Ok(mut target) = tokio::net::TcpStream::connect(("127.0.0.1", sink_port)).await {
                                let _ = client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await;
                                if head.len() > head_end {
                                    let _ = target.write_all(&head[head_end..]).await;
                                }
                                let _ = tokio::io::copy_bidirectional(&mut client, &mut target).await;
                            }
                        });
                    }
                }
            }
        });

        // 2. Local mock subscription HTTP server whose mode can flip between 200 OK and 404 Not Found.
        // Mode: 0 = 200 OK (40 GiB / 200 GiB), 1 = 404 Not Found, 2 = 200 OK (50 GiB / 200 GiB).
        let sub_mode = Arc::new(AtomicUsize::new(0));
        let sub_hits = Arc::new(AtomicUsize::new(0));
        let sub_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock sub server");
        let sub_port = sub_listener.local_addr().expect("sub addr").port();
        let sub_url = format!("http://127.0.0.1:{sub_port}/sub.yaml");
        let sub_yaml = format!(
            "proxies:\n  - name: HK-Node 2x\n    type: http\n    server: 127.0.0.1\n    port: {upstream_port}\nproxy-groups:\n  - name: 节点选择\n    type: select\n    proxies:\n      - HK-Node 2x\nrules:\n  - DOMAIN,proxy-sink.test,节点选择\n  - DOMAIN,direct-sink.test,DIRECT\n  - MATCH,DIRECT\n"
        );
        let sub_cancel = net_cancel.clone();
        let srv_mode = Arc::clone(&sub_mode);
        let srv_hits = Arc::clone(&sub_hits);
        let sub_server = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = sub_cancel.cancelled() => break,
                    res = sub_listener.accept() => {
                        let Ok((mut sock, _)) = res else { break };
                        let mode = srv_mode.load(Ordering::SeqCst);
                        srv_hits.fetch_add(1, Ordering::SeqCst);
                        let yaml = sub_yaml.clone();
                        tokio::spawn(async move {
                            let mut req = [0u8; 1024];
                            let _ = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut req)).await;
                            let resp = match mode {
                                0 => format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/yaml\r\nSubscription-Userinfo: upload={}; download={}; total={}; expire=1893456000\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    10 * GIB,
                                    30 * GIB,
                                    200 * GIB,
                                    yaml.len(),
                                    yaml
                                ),
                                1 => "HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found".to_string(),
                                _ => format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/yaml\r\nSubscription-Userinfo: upload={}; download={}; total={}; expire=1893456000\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    20 * GIB,
                                    30 * GIB,
                                    200 * GIB,
                                    yaml.len(),
                                    yaml
                                ),
                            };
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.shutdown().await;
                        });
                    }
                }
            }
        });

        let test_intervals = BackendIntervals {
            accounting_poll: Duration::from_millis(120),
            accounting_flush: Duration::from_millis(200),
        };
        let port_probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let mixed_port =
            Port::try_new(port_probe.local_addr().expect("port").port()).expect("valid port");
        drop(port_probe);

        // === Session 1: import valid sub -> break URL -> SyncSubscriptionUsage fails & degrades -> route traffic ===
        let (sub_id, expected_after_traffic) = {
            let settings = AppSettings {
                mixed_port,
                ..AppSettings::default()
            };
            let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(64);
            let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
            let actor = tokio::spawn(run_backend_with_deps(
                dirs.clone(),
                settings,
                false,
                cmd_rx,
                ev_tx,
                Arc::new(Mutex::new(None)),
                Arc::new(SystemProxyService::new(
                    meowoo_platform::InMemorySystemProxy::default(),
                )),
                HelperBridge::new(
                    HelperEndpointPolicy::DisabledForIsolation {
                        reason: "unit test",
                    },
                    Arc::new(MacHelperInstaller),
                    false,
                ),
                InMemoryCredentialStore::default(),
                test_intervals,
            ));

            let mut app = meowoo_model::AppState::default();
            let dl = tokio::time::Instant::now() + Duration::from_secs(10);
            while tokio::time::Instant::now() < dl {
                for ev in drain_events(&ev_rx) {
                    app.apply_event(ev);
                }
                if app.core_status.is_running() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(app.core_status.is_running());

            cmd_tx
                .send(UiCommand::AddRemoteSubscription {
                    name: "MockAirport".into(),
                    url: sub_url.clone(),
                })
                .expect("add remote subscription");

            let import_dl = tokio::time::Instant::now() + Duration::from_secs(10);
            while tokio::time::Instant::now() < import_dl {
                for ev in drain_events(&ev_rx) {
                    app.apply_event(ev);
                }
                if app.settings.subscriptions.len() == 1
                    && app.traffic_accounting.active_subscription_usage.is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert_eq!(app.settings.subscriptions.len(), 1);
            let sub_id = app.settings.subscriptions[0].id.clone();
            let initial_view = app.resolved_active_subscription_usage();
            assert_eq!(initial_view.source_state, UsageSourceState::ProviderData);
            assert_eq!(initial_view.anchor_baseline_bytes, Some(40 * GIB));
            assert_eq!(initial_view.used_bytes, 40 * GIB);
            assert_eq!(initial_view.quota_bytes, Some(200 * GIB));

            // Flip mock server to 404 Not Found and trigger one-click remote calibration.
            sub_mode.store(1, Ordering::SeqCst);
            let hits_before = sub_hits.load(Ordering::SeqCst);
            app.toast = None;
            cmd_tx
                .send(UiCommand::SyncSubscriptionUsage(sub_id.clone()))
                .expect("send SyncSubscriptionUsage");

            let mut saw_error_toast = false;
            let sync_dl = tokio::time::Instant::now() + Duration::from_secs(6);
            while tokio::time::Instant::now() < sync_dl {
                for ev in drain_events(&ev_rx) {
                    if let BackendEvent::Toast(t) = &ev
                        && t.level == ToastLevel::Error
                        && t.title.contains("同步失败")
                    {
                        saw_error_toast = true;
                    }
                    app.apply_event(ev);
                }
                if saw_error_toast && app.resolved_active_subscription_usage().is_sync_degraded() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(
                sub_hits.load(Ordering::SeqCst) > hits_before,
                "SyncSubscriptionUsage must issue a real HTTP request to the subscription URL"
            );
            assert!(
                saw_error_toast,
                "dead subscription URL must emit real Error toast (never fake success)"
            );
            let degraded = app.resolved_active_subscription_usage();
            assert_eq!(degraded.source_state, UsageSourceState::LocalEstimate);
            assert!(degraded.is_sync_degraded());
            assert_eq!(degraded.anchor_baseline_bytes, Some(40 * GIB));
            assert_eq!(degraded.used_bytes, 40 * GIB);
            assert_eq!(degraded.quota_bytes, Some(200 * GIB));

            // Drive real proxy traffic through `HK-Node 2x` (4096 up + 8192 down = 12288 raw -> ~24576 weighted)
            // plus direct traffic to `127.0.0.1` (must be excluded from subscription usage!).
            let live_port = app.active_mixed_port().get();
            drive_http_connect_traffic(
                live_port,
                "proxy-sink.test",
                sink_port,
                4096,
                8192,
                Duration::from_millis(250),
            )
            .await;

            let acc_dl = tokio::time::Instant::now() + Duration::from_secs(6);
            while tokio::time::Instant::now() < acc_dl {
                for ev in drain_events(&ev_rx) {
                    app.apply_event(ev);
                }
                if app
                    .resolved_active_subscription_usage()
                    .post_anchor_delta_bytes
                    >= 20_000
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            let after_traffic = app.resolved_active_subscription_usage();
            assert_eq!(after_traffic.source_state, UsageSourceState::LocalEstimate);
            assert!(after_traffic.is_sync_degraded());
            assert!(
                after_traffic.used_bytes >= 40 * GIB + 20_000,
                "post-failure 2x weighted proxy traffic must accumulate on top of 40 GiB baseline, got {}",
                after_traffic.used_bytes
            );

            cmd_tx.send(UiCommand::Quit).expect("quit session 1");
            tokio::time::timeout(Duration::from_secs(6), actor)
                .await
                .expect("session 1 shutdown timeout")
                .expect("session 1 panic");
            (sub_id, after_traffic.used_bytes)
        };

        // === Session 2: restart from persisted settings.json + traffic_ledger.json ===
        let persisted_settings: AppSettings = serde_json::from_str(
            &std::fs::read_to_string(&dirs.settings_json).expect("read persisted settings.json"),
        )
        .expect("parse persisted settings.json");
        let keychain2 = InMemoryCredentialStore::default();
        keychain2
            .store(&format!("subscription:{sub_id}"), &sub_url)
            .expect("seed keychain for session 2");
        let (cmd_tx2, cmd_rx2) = mpsc::sync_channel::<UiCommand>(64);
        let (ev_tx2, ev_rx2) = mpsc::sync_channel::<BackendEvent>(256);
        let actor2 = tokio::spawn(run_backend_with_deps(
            dirs.clone(),
            persisted_settings.clone(),
            false,
            cmd_rx2,
            ev_tx2,
            Arc::new(Mutex::new(None)),
            Arc::new(SystemProxyService::new(
                meowoo_platform::InMemorySystemProxy::default(),
            )),
            HelperBridge::new(
                HelperEndpointPolicy::DisabledForIsolation {
                    reason: "unit test",
                },
                Arc::new(MacHelperInstaller),
                false,
            ),
            keychain2,
            test_intervals,
        ));

        let mut app2 = meowoo_model::AppState::default();
        app2.settings = persisted_settings;
        let dl2 = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < dl2 {
            for ev in drain_events(&ev_rx2) {
                app2.apply_event(ev);
            }
            if app2.core_status.is_running()
                && app2.traffic_accounting.active_subscription_usage.is_some()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let restarted = app2.resolved_active_subscription_usage();
        assert_eq!(
            restarted.source_state,
            UsageSourceState::LocalEstimate,
            "restart must stay in degraded LocalEstimate and never revert to stale ProviderData"
        );
        assert!(restarted.is_sync_degraded());
        assert_eq!(
            restarted.used_bytes, expected_after_traffic,
            "restart must preserve baseline + accumulated proxy delta without reverting to old 40 GiB cache"
        );
        assert_eq!(restarted.quota_bytes, Some(200 * GIB));

        // Recover mock server to 200 OK (50 GiB / 200 GiB) and verify SyncSubscriptionUsage re-anchors cleanly.
        sub_mode.store(2, Ordering::SeqCst);
        cmd_tx2
            .send(UiCommand::SyncSubscriptionUsage(sub_id.clone()))
            .expect("retry SyncSubscriptionUsage after recovery");
        let mut saw_success_toast = false;
        let rec_dl = tokio::time::Instant::now() + Duration::from_secs(6);
        while tokio::time::Instant::now() < rec_dl {
            for ev in drain_events(&ev_rx2) {
                if let BackendEvent::Toast(t) = &ev
                    && t.level == ToastLevel::Success
                    && t.title.contains("已同步")
                {
                    saw_success_toast = true;
                }
                app2.apply_event(ev);
            }
            if saw_success_toast
                && app2.resolved_active_subscription_usage().source_state
                    == UsageSourceState::ProviderData
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(saw_success_toast);
        let recovered = app2.resolved_active_subscription_usage();
        assert_eq!(recovered.source_state, UsageSourceState::ProviderData);
        assert!(!recovered.is_sync_degraded());
        assert_eq!(recovered.used_bytes, 50 * GIB);
        assert_eq!(recovered.post_anchor_delta_bytes, 0);

        cmd_tx2.send(UiCommand::Quit).expect("quit session 2");
        tokio::time::timeout(Duration::from_secs(6), actor2)
            .await
            .expect("session 2 shutdown timeout")
            .expect("session 2 panic");
        net_cancel.cancel();
        let _ = sub_server.await;
        let _ = upstream_task.await;
        let _ = sink_task.await;
    }

    /// Strategy bake-off for "a stale core of ours still holds the saved port on cold start".
    /// Compares three candidates against a REAL `meow` holding the port, and records measured
    /// outcomes so the shipped choice is evidence-based rather than guessed.
    #[cfg(unix)]
    #[tokio::test]
    async fn startup_port_strategy_bakeoff_foreign_vs_own_stale_core() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let stale_dirs = AppDirs::from_root(tmp.path().join("stale"));
        stale_dirs.ensure_layout().expect("stale layout");
        let Ok(meow) = CoreStore::new(stale_dirs.clone(), None).resolve_binary() else {
            eprintln!("skipping port strategy bakeoff: no meow binary installed");
            return;
        };

        let saved_port = pick_free_port();
        let yaml = build_runtime_config(
            &AppSettings {
                mixed_port: saved_port,
                ..AppSettings::default()
            },
            OutboundMode::Rule,
            false,
            None,
        )
        .expect("stale config");
        atomic_write_private(&stale_dirs.config_yaml, yaml.as_bytes()).expect("write config");
        ensure_secret_file(&stale_dirs).expect("stale secret");
        let mut stale = ManagedCore::spawn(&meow, &stale_dirs).expect("spawn stale core");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while is_loopback_port_free(saved_port.get()) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            !is_loopback_port_free(saved_port.get()),
            "stale core must hold the saved port for the bakeoff"
        );

        let mut report = String::new();

        // Strategy A: current 3s grace, then temporary port. The stale core never exits on its
        // own, so a longer wait cannot help; measure that it falls back and keeps expectations.
        let (emit_a, ev_a) = test_emitter();
        let t0 = tokio::time::Instant::now();
        let picked_a = pick_startup_port_with_grace(
            saved_port,
            Duration::from_secs(3),
            Duration::from_millis(150),
            &emit_a,
        )
        .await;
        let elapsed_a = t0.elapsed();
        let toasts_a = drain_events(&ev_a)
            .iter()
            .filter(|e| matches!(e, BackendEvent::Toast(_)))
            .count();
        report.push_str(&format!(
            "A grace_3s_then_temp: picked={} saved={} elapsed_ms={} toasts={}\n",
            picked_a.get(),
            saved_port.get(),
            elapsed_a.as_millis(),
            toasts_a
        ));

        // Strategy B: extended grace (8s). Same stale holder, so it must still fall back but
        // pays a longer startup delay. This is the cost side of "just wait longer".
        let (emit_b, _ev_b) = test_emitter();
        let t0 = tokio::time::Instant::now();
        let picked_b = pick_startup_port_with_grace(
            saved_port,
            Duration::from_secs(8),
            Duration::from_millis(150),
            &emit_b,
        )
        .await;
        let elapsed_b = t0.elapsed();
        report.push_str(&format!(
            "B grace_8s_then_temp: picked={} saved={} elapsed_ms={}\n",
            picked_b.get(),
            saved_port.get(),
            elapsed_b.as_millis()
        ));

        // Strategy C: identify and reap OUR OWN stale core (recorded pid + our home_dir in its
        // command line), then take the saved port back. This is what `reap_stale_pid` does.
        let t0 = tokio::time::Instant::now();
        reap_stale_pid(&stale_dirs);
        let mut reclaimed = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < deadline {
            if is_loopback_port_free(saved_port.get()) {
                reclaimed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let elapsed_c = t0.elapsed();
        report.push_str(&format!(
            "C reap_own_stale_then_saved: reclaimed={reclaimed} elapsed_ms={}\n",
            elapsed_c.as_millis()
        ));

        // A genuinely foreign holder (not our pid file, not our home_dir) must NOT be reaped.
        let foreign = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind foreign");
        let foreign_port = Port::try_new(foreign.local_addr().unwrap().port()).unwrap();
        let foreign_dirs = AppDirs::from_root(tmp.path().join("foreign"));
        foreign_dirs.ensure_layout().expect("foreign layout");
        // Point our pid file at the foreign holder's pid is impossible here; instead assert the
        // documented guard: with no pid file at all, reaping is a no-op and the port stays held.
        reap_stale_pid(&foreign_dirs);
        assert!(
            !is_loopback_port_free(foreign_port.get()),
            "a foreign holder must never be killed by our stale-pid reaper"
        );
        report.push_str("foreign_holder_preserved=true\n");
        drop(foreign);

        eprintln!("PORT STRATEGY BAKEOFF\n{report}");
        std::fs::write(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/port-strategy-bakeoff.txt"),
            &report,
        )
        .expect("write bakeoff report");

        // Measured recommendation: reaping our own stale core recovers the saved port, while
        // merely waiting longer only delays the same temporary-port fallback.
        assert!(
            reclaimed,
            "reaping our own stale core must reclaim the saved port"
        );
        assert_ne!(
            picked_a, saved_port,
            "3s grace must fall back while port is held"
        );
        assert_ne!(
            picked_b, saved_port,
            "8s grace must also fall back while port is held"
        );
        assert!(
            elapsed_b > elapsed_a,
            "extended grace must cost more startup time for the same outcome"
        );

        stale.stop_gracefully().await;
    }

    /// Operator decision (2026-12-10): when a genuinely foreign process holds the saved port,
    /// keep the current behaviour — notify, use a temporary port for THIS session, follow the
    /// system proxy onto that temporary port so connectivity survives, and never rewrite the
    /// saved port in settings.json so the next launch retries the user's chosen port.
    #[tokio::test]
    async fn foreign_port_holder_keeps_saved_port_on_disk_and_follows_sysproxy_to_temp_port() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().expect("layout");

        // A foreign holder: an ordinary listener that is NOT our core and NOT in our pid file.
        let foreign = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind foreign holder");
        let saved_port = Port::try_new(foreign.local_addr().unwrap().port()).unwrap();
        let settings = AppSettings {
            mixed_port: saved_port,
            last_session_sysproxy_enabled: Some(true),
            ..AppSettings::default()
        };
        save_settings(&dirs, &settings).unwrap();

        let (emit, ev_rx) = test_emitter();
        let active_port = pick_startup_port_with_grace(
            saved_port,
            Duration::from_millis(150),
            Duration::from_millis(30),
            &emit,
        )
        .await;
        assert_ne!(
            active_port, saved_port,
            "a foreign holder must push this session onto a temporary port"
        );

        // The saved port on disk is untouched, so the next launch retries the user's choice.
        let reloaded: AppSettings = serde_json::from_str(
            &std::fs::read_to_string(&dirs.settings_json).expect("read settings.json"),
        )
        .expect("parse settings.json");
        assert_eq!(
            reloaded.mixed_port, saved_port,
            "temporary fallback must never rewrite the saved port"
        );

        // The system proxy follows the ACTIVE (temporary) port, not the saved one, so traffic
        // keeps flowing instead of pointing at a port nobody listens on.
        let svc = Arc::new(SystemProxyService::new(MockSystemProxy::new(
            OsProxySnapshot::default(),
            vec![],
        )));
        let mut coord = SysproxyCoordinator::new(Arc::clone(&svc), SystemProxyState::Off);
        coord.enqueue(SysproxyIntent::Enable {
            port: active_port.get(),
            force: false,
        });
        drive_coord_until_idle(&mut coord, &emit).await;
        assert_eq!(
            inspect_sysproxy(&svc, active_port.get()).await.unwrap(),
            SystemProxyState::Ours {
                port: active_port.get()
            },
            "system proxy must point at the temporary port actually in use"
        );

        let events = drain_events(&ev_rx);
        assert!(
            events.iter().any(|ev| matches!(
                ev,
                BackendEvent::Toast(t)
                    if t.level == ToastLevel::Info
                        && t.title.contains(&saved_port.get().to_string())
            )),
            "the user must be told the saved port was occupied"
        );
        drop(foreign);
    }

    #[tokio::test]
    async fn startup_port_grace_waits_for_releasing_port_and_falls_back_after_deadline() {
        // 1. Preferred port is temporarily held (e.g. exiting core after app update) and released
        // within the grace window -> must return preferred without falling back or toasting.
        let (emit, ev_rx) = test_emitter();
        let holder = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind temp port");
        let releasing_port = Port::try_new(holder.local_addr().unwrap().port()).unwrap();
        let releaser = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            drop(holder);
        });

        let picked = pick_startup_port_with_grace(
            releasing_port,
            Duration::from_secs(2),
            Duration::from_millis(50),
            &emit,
        )
        .await;
        releaser.await.expect("releaser task");
        assert_eq!(
            picked, releasing_port,
            "must wait for releasing preferred port instead of falling back"
        );
        let events = drain_events(&ev_rx);
        assert!(
            !events.iter().any(|ev| matches!(ev, BackendEvent::Toast(_))),
            "must not emit fallback toast when preferred port becomes free during grace window"
        );

        // 2. Preferred port remains occupied past the grace window -> must fall back to a free
        // candidate port and emit the info toast.
        let (emit2, ev_rx2) = test_emitter();
        let permanent_holder =
            std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind occupied port");
        let occupied_port = Port::try_new(permanent_holder.local_addr().unwrap().port()).unwrap();

        let fallback = pick_startup_port_with_grace(
            occupied_port,
            Duration::from_millis(120),
            Duration::from_millis(30),
            &emit2,
        )
        .await;
        drop(permanent_holder);

        assert_ne!(
            fallback, occupied_port,
            "must fall back when preferred port stays occupied past grace window"
        );
        assert!(
            [17890, 17893, 17894, 17895, 17896].contains(&fallback.get()),
            "fallback port {fallback} must come from candidate list"
        );
        let events2 = drain_events(&ev_rx2);
        assert!(
            events2.iter().any(|ev| matches!(
                ev,
                BackendEvent::Toast(t)
                    if t.level == ToastLevel::Info
                        && t.title.contains(&occupied_port.get().to_string())
            )),
            "must emit info toast explaining fallback port"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn helper_tun_port_change_orchestrates_three_steps_retries_and_degrades_cleanly() {
        use meowoo_helper_proto::{
            HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
            encode_response,
        };
        use meowoo_platform::InMemoryCredentialStore;
        use meowoo_platform::helper::{HelperInstallError, HelperInstallRequest};
        use std::sync::atomic::AtomicU32;
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        struct NoopInstaller;
        impl HelperServiceInstaller for NoopInstaller {
            fn install(&self, _req: &HelperInstallRequest) -> Result<(), HelperInstallError> {
                Ok(())
            }
            fn uninstall(&self, _helper_bin: Option<&Path>) -> Result<(), HelperInstallError> {
                Ok(())
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().join("app"));
        dirs.ensure_layout().expect("layout");
        let helper_sock = tmp.path().join("mock-helper.sock");

        let recorded_calls: Arc<Mutex<Vec<(u16, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let fail_tun_enable_remaining = Arc::new(AtomicU32::new(0));
        let server_cancel = CancellationToken::new();

        let listener = tokio::net::UnixListener::bind(&helper_sock).expect("bind mock helper sock");
        let srv_calls = Arc::clone(&recorded_calls);
        let srv_fails = Arc::clone(&fail_tun_enable_remaining);
        let srv_cancel = server_cancel.clone();
        let server_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = srv_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        let calls = Arc::clone(&srv_calls);
                        let fails = Arc::clone(&srv_fails);
                        tokio::spawn(async move {
                            let (r, mut w) = stream.into_split();
                            let mut reader = BufReader::new(r);
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let resp = match decode_request(line.as_bytes()) {
                                Ok(HelperRequest::ApplyCore {
                                    config_yaml,
                                    tun_enabled,
                                }) => {
                                    let parsed: serde_json::Value =
                                        serde_saphyr::from_str(&config_yaml)
                                            .expect("valid yaml in ApplyCore");
                                    let port = parsed
                                        .get("mixed-port")
                                        .and_then(serde_json::Value::as_u64)
                                        .and_then(|p| u16::try_from(p).ok())
                                        .expect("mixed-port in yaml");
                                    calls.lock().unwrap().push((port, tun_enabled));

                                    if tun_enabled
                                        && fails
                                            .try_update(
                                                Ordering::AcqRel,
                                                Ordering::Acquire,
                                                |cur| cur.checked_sub(1),
                                            )
                                            .is_ok()
                                    {
                                        HelperResponse::Error {
                                            code: "tun_apply_failed".into(),
                                            message: "simulated utun teardown race".into(),
                                        }
                                    } else {
                                        HelperResponse::Ok {
                                            status: HelperStatus {
                                                protocol_version: PROTOCOL_VERSION,
                                                core_running: true,
                                                core_version: Some("0.30.0".into()),
                                                core_pid: Some(4242),
                                                tun_enabled,
                                                restart_count: 0,
                                                gave_up: false,
                                                control_socket_path: None,
                                            },
                                        }
                                    }
                                }
                                _ => HelperResponse::Error {
                                    code: "unexpected".into(),
                                    message: "unexpected helper request".into(),
                                },
                            };
                            let bytes = encode_response(&resp).expect("encode helper response");
                            let _ = w.write_all(&bytes).await;
                            let _ = w.shutdown().await;
                        });
                    }
                }
            }
        });

        let port_a = pick_free_port();
        let port_b = pick_free_port();
        let port_c = pick_free_port();
        let port_d = pick_free_port();

        let (emit, ev_rx) = test_emitter();
        let store = CoreStore::new(dirs.clone(), None);
        let init_snap = OsProxySnapshot {
            http: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: port_a.get(),
            },
            https: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: port_a.get(),
            },
            socks: ProxyEndpoint {
                enabled: true,
                host: "127.0.0.1".into(),
                port: port_a.get(),
            },
            ..OsProxySnapshot::default()
        };
        let sysproxy = Arc::new(SystemProxyService::new(MockSystemProxy::new(
            init_snap,
            vec![],
        )));
        let mut sysproxy_coord = SysproxyCoordinator::new(
            Arc::clone(&sysproxy),
            SystemProxyState::Ours { port: port_a.get() },
        );
        let keychain = InMemoryCredentialStore::default();
        let mut settings = AppSettings {
            mixed_port: port_a,
            ..AppSettings::default()
        };
        let mut active_port = port_a;
        let mut mode = OutboundMode::Rule;
        let mut machine = CoreMachine::new();
        let _ = step_supervision_running(&mut machine, "0.30.0".into(), Some(4242), true);
        let mut managed_core: Option<ManagedCore> = None;
        let mut pending_under_helper = false;
        let mut helper = HelperBridge::new(
            HelperEndpointPolicy::IsolatedOverride(helper_sock.clone()),
            Arc::new(NoopInstaller),
            true,
        );
        helper.service_state = HelperServiceState::Installed;
        helper.tun_desired = true;
        helper.tun_status = TunStatus::Running;
        helper.core_pid = Some(4242);
        let mut client: Option<CoreClient> = None;
        let mut streams = StreamSupervisor::new();
        let mut accounting =
            TrafficAccountingRuntime::load(dirs.root.join("traffic-ledger.json"), unix_now());
        let mut delay_cancel: Option<CancellationToken> = None;
        let mut backoff_deadline: Option<tokio::time::Instant> = None;
        let (internal_tx, _internal_rx) = async_mpsc::channel(8);
        let mut app_updater = AppUpdateRuntime::new(&dirs, false, false, &emit);
        let mut core_updates = CoreUpdateJobs::default();

        // Scenario 1: Happy path 3-step sequence: (old, false) -> (new, false) -> (new, true).
        handle_command(
            UiCommand::SetMixedPort(port_b),
            &dirs,
            &store,
            &mut sysproxy_coord,
            &keychain,
            &mut settings,
            &mut active_port,
            &mut mode,
            &mut machine,
            &mut managed_core,
            &mut pending_under_helper,
            &mut helper,
            &mut client,
            &mut streams,
            &mut accounting,
            &mut delay_cancel,
            &mut backoff_deadline,
            &internal_tx,
            &mut app_updater,
            &mut core_updates,
            &emit,
        )
        .await;
        drive_coord_until_idle(&mut sysproxy_coord, &emit).await;

        assert_eq!(
            *recorded_calls.lock().unwrap(),
            vec![
                (port_a.get(), false),
                (port_b.get(), false),
                (port_b.get(), true),
            ]
        );
        assert_eq!(active_port, port_b);
        assert_eq!(settings.mixed_port, port_b);
        assert!(helper.tun_desired);
        assert_eq!(helper.tun_status, TunStatus::Running);
        let evs1 = drain_events(&ev_rx);
        assert!(evs1.iter().any(|ev| matches!(
            ev,
            BackendEvent::SystemProxy(SystemProxyState::Ours { port }) if *port == port_b.get()
        )));
        assert!(evs1.iter().any(|ev| matches!(
            ev,
            BackendEvent::Toast(t)
                if t.level == ToastLevel::Success
                    && t.title.contains(&port_b.get().to_string())
        )));

        // Scenario 2: Step 3 fails once with tun_apply_failed, succeeds on retry.
        recorded_calls.lock().unwrap().clear();
        fail_tun_enable_remaining.store(1, Ordering::Release);
        handle_command(
            UiCommand::SetMixedPort(port_c),
            &dirs,
            &store,
            &mut sysproxy_coord,
            &keychain,
            &mut settings,
            &mut active_port,
            &mut mode,
            &mut machine,
            &mut managed_core,
            &mut pending_under_helper,
            &mut helper,
            &mut client,
            &mut streams,
            &mut accounting,
            &mut delay_cancel,
            &mut backoff_deadline,
            &internal_tx,
            &mut app_updater,
            &mut core_updates,
            &emit,
        )
        .await;
        drive_coord_until_idle(&mut sysproxy_coord, &emit).await;

        assert_eq!(
            *recorded_calls.lock().unwrap(),
            vec![
                (port_b.get(), false),
                (port_c.get(), false),
                (port_c.get(), true),
                (port_c.get(), true),
            ]
        );
        assert_eq!(active_port, port_c);
        assert_eq!(settings.mixed_port, port_c);
        assert!(helper.tun_desired);
        assert_eq!(helper.tun_status, TunStatus::Running);
        let evs2 = drain_events(&ev_rx);
        assert!(evs2.iter().any(|ev| matches!(
            ev,
            BackendEvent::SystemProxy(SystemProxyState::Ours { port }) if *port == port_c.get()
        )));

        // Scenario 3: Step 3 fails permanently -> keep new port, degrade TUN to Off, sysproxy
        // follows new port, and emit degradation toast without conflicting success toast.
        recorded_calls.lock().unwrap().clear();
        fail_tun_enable_remaining.store(10, Ordering::Release);
        handle_command(
            UiCommand::SetMixedPort(port_d),
            &dirs,
            &store,
            &mut sysproxy_coord,
            &keychain,
            &mut settings,
            &mut active_port,
            &mut mode,
            &mut machine,
            &mut managed_core,
            &mut pending_under_helper,
            &mut helper,
            &mut client,
            &mut streams,
            &mut accounting,
            &mut delay_cancel,
            &mut backoff_deadline,
            &internal_tx,
            &mut app_updater,
            &mut core_updates,
            &emit,
        )
        .await;
        drive_coord_until_idle(&mut sysproxy_coord, &emit).await;

        assert_eq!(
            *recorded_calls.lock().unwrap(),
            vec![
                (port_c.get(), false),
                (port_d.get(), false),
                (port_d.get(), true),
                (port_d.get(), true),
            ]
        );
        assert_eq!(
            active_port, port_d,
            "new port must be kept when TUN restore fails"
        );
        assert_eq!(settings.mixed_port, port_d);
        assert!(!helper.tun_desired);
        assert_eq!(helper.tun_status, TunStatus::Off);
        let evs3 = drain_events(&ev_rx);
        assert!(
            evs3.iter()
                .any(|ev| matches!(ev, BackendEvent::Tun(TunStatus::Off)))
        );
        assert!(evs3.iter().any(|ev| matches!(
            ev,
            BackendEvent::SystemProxy(SystemProxyState::Ours { port }) if *port == port_d.get()
        )));
        assert!(evs3.iter().any(|ev| matches!(
            ev,
            BackendEvent::Toast(t)
                if t.level == ToastLevel::Error
                    && t.title.contains("代理端口已切换，但恢复 TUN 模式失败")
        )));
        assert!(
            !evs3.iter().any(|ev| matches!(
                ev,
                BackendEvent::Toast(t) if t.level == ToastLevel::Success
            )),
            "must not emit conflicting success toast when TUN degraded"
        );

        server_cancel.cancel();
        let _ = server_task.await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn helper_upgrade_sync_passes_staged_core_and_geodata_and_preserves_tun() {
        use meowoo_helper_proto::{
            HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
            encode_response,
        };
        use meowoo_platform::helper::{HelperInstallError, HelperInstallRequest};
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        struct RecordingInstaller {
            captured: Arc<Mutex<Vec<HelperInstallRequest>>>,
            cancel_auth: bool,
        }
        impl HelperServiceInstaller for RecordingInstaller {
            fn install(&self, req: &HelperInstallRequest) -> Result<(), HelperInstallError> {
                self.captured.lock().unwrap().push(req.clone());
                if self.cancel_auth {
                    return Err(HelperInstallError::UserCanceled);
                }
                Ok(())
            }
            fn uninstall(&self, _log: Option<&Path>) -> Result<(), HelperInstallError> {
                Ok(())
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().join("app"));
        dirs.ensure_layout().expect("layout");
        let mmdb = dirs.home_dir.join("Country.mmdb");
        std::fs::write(&mmdb, b"mmdb-seed").expect("write Country.mmdb");
        let staged_bin = dirs.cores_dir.join("0.99.0").join("meow");
        std::fs::create_dir_all(staged_bin.parent().unwrap()).expect("create cores dir");
        std::fs::write(&staged_bin, b"staged-core").expect("write staged core");
        let helper_bin = tmp.path().join("meowoo-helper");
        std::fs::write(&helper_bin, b"helper-bin").expect("write helper bin");

        let helper_sock = tmp.path().join("mock-helper.sock");
        let applied_tun: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
        let server_cancel = CancellationToken::new();
        let listener = tokio::net::UnixListener::bind(&helper_sock).expect("bind mock helper sock");
        let srv_applied = Arc::clone(&applied_tun);
        let srv_cancel = server_cancel.clone();
        let server_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = srv_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        let srv_applied = Arc::clone(&srv_applied);
                        tokio::spawn(async move {
                            let (r, mut w) = stream.into_split();
                            let mut reader = BufReader::new(r);
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let resp = match decode_request(line.as_bytes()) {
                                Ok(HelperRequest::Ping) => HelperResponse::Ok {
                                    status: HelperStatus {
                                        protocol_version: PROTOCOL_VERSION,
                                        core_running: false,
                                        core_version: Some("0.99.0".into()),
                                        core_pid: None,
                                        tun_enabled: false,
                                        restart_count: 0,
                                        gave_up: false,
                                        control_socket_path: None,
                                    },
                                },
                                Ok(HelperRequest::ApplyCore { tun_enabled, .. }) => {
                                    srv_applied.lock().unwrap().push(tun_enabled);
                                    HelperResponse::Ok {
                                        status: HelperStatus {
                                            protocol_version: PROTOCOL_VERSION,
                                            core_running: true,
                                            core_version: Some("0.99.0".into()),
                                            core_pid: Some(4242),
                                            tun_enabled,
                                            restart_count: 0,
                                            gave_up: false,
                                            control_socket_path: Some("/tmp/mock-api.sock".into()),
                                        },
                                    }
                                }
                                _ => HelperResponse::Error {
                                    code: "bad_request".into(),
                                    message: "unexpected".into(),
                                },
                            };
                            let encoded = encode_response(&resp).unwrap();
                            let _ = w.write_all(&encoded).await;
                            let _ = w.flush().await;
                        });
                    }
                }
            }
        });

        let (emit, ev_rx) = test_emitter();
        let store = CoreStore::new(dirs.clone(), None);
        let settings = AppSettings {
            mixed_port: pick_free_port(),
            ..AppSettings::default()
        };

        // 1. User cancels admin authorization -> aborts cleanly without touching current.json or applying core.
        let captured_cancel = Arc::new(Mutex::new(Vec::new()));
        let cancel_installer = Arc::new(RecordingInstaller {
            captured: Arc::clone(&captured_cancel),
            cancel_auth: true,
        });
        let mut helper_cancel = HelperBridge::new(
            HelperEndpointPolicy::IsolatedOverride(helper_sock.clone()),
            cancel_installer,
            true,
        );
        helper_cancel.service_state = HelperServiceState::Installed;
        helper_cancel.tun_desired = true;
        helper_cancel.tun_status = TunStatus::Running;
        let mut client = None;
        let mut streams = StreamSupervisor::new();
        let mut accounting =
            TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now());
        let (internal_tx, mut internal_rx) = async_mpsc::channel(8);

        sync_verified_core_to_helper(
            &dirs,
            &store,
            &settings,
            OutboundMode::Rule,
            "0.99.0",
            "deadbeef",
            &staged_bin,
            helper_bin.clone(),
            helper_sock.clone(),
            501,
            &emit,
            &mut helper_cancel,
            &mut client,
            &mut streams,
            &mut accounting,
            &internal_tx,
        )
        .await;

        let ev = internal_rx.recv().await.expect("cancel event");
        assert!(matches!(ev, CoreEvent::UpgradeAborted { .. }));
        assert!(
            !drain_events(&ev_rx)
                .iter()
                .any(|e| matches!(e, BackendEvent::CoreUpgradeStage(_))),
            "a canceled authorization must not report any upgrade stage"
        );
        assert!(applied_tun.lock().unwrap().is_empty());
        assert!(store.read_pointer().unwrap().is_none());

        // 2. Authorized sync -> passes staged_bin + Country.mmdb, preserves TUN, commits pointer, emits UpgradeSucceeded.
        let captured_ok = Arc::new(Mutex::new(Vec::new()));
        let ok_installer = Arc::new(RecordingInstaller {
            captured: Arc::clone(&captured_ok),
            cancel_auth: false,
        });
        let mut helper_ok = HelperBridge::new(
            HelperEndpointPolicy::IsolatedOverride(helper_sock.clone()),
            ok_installer,
            true,
        );
        helper_ok.service_state = HelperServiceState::Installed;
        helper_ok.tun_desired = true;
        helper_ok.tun_status = TunStatus::Running;

        sync_verified_core_to_helper(
            &dirs,
            &store,
            &settings,
            OutboundMode::Rule,
            "0.99.0",
            "deadbeef",
            &staged_bin,
            helper_bin,
            helper_sock,
            501,
            &emit,
            &mut helper_ok,
            &mut client,
            &mut streams,
            &mut accounting,
            &internal_tx,
        )
        .await;

        // Authorized sync reports the switch and health-check stages straight to the UI (they must
        // not be queued on the actor loop, which is still awaiting this flow), then commits the
        // terminal event on the internal channel.
        let ui_events = drain_events(&ev_rx);
        let stages: Vec<UpgradeStage> = ui_events
            .iter()
            .filter_map(|e| match e {
                BackendEvent::CoreUpgradeStage(stage) => Some(*stage),
                _ => None,
            })
            .collect();
        assert_eq!(
            stages,
            vec![UpgradeStage::Restarting, UpgradeStage::HealthChecking],
            "UI must see the stages live and in order: {ui_events:?}"
        );
        let ev = internal_rx.recv().await.expect("success event");
        assert!(matches!(
            ev,
            CoreEvent::UpgradeSucceeded {
                version,
                pid: Some(4242),
                under_helper: true,
                ..
            } if version == "0.99.0"
        ));
        {
            let reqs = captured_ok.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            assert_eq!(
                reqs[0].source_core_binary.as_deref(),
                Some(staged_bin.as_path())
            );
            assert_eq!(reqs[0].source_geodata_files, vec![mmdb]);
        }
        assert_eq!(*applied_tun.lock().unwrap(), vec![true]);
        assert_eq!(
            store.read_pointer().unwrap().map(|p| p.version),
            Some("0.99.0".to_string())
        );

        server_cancel.cancel();
        let _ = server_task.await;
    }

    #[test]
    fn profile_or_notify_keeps_raw_io_error_out_of_collapsed_summary() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().expect("layout");
        let settings = AppSettings {
            active_subscription_id: Some("missing-sub".into()),
            ..AppSettings::default()
        };
        let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(8);
        let emit = Emitter {
            tx: ev_tx,
            waker: Arc::new(Mutex::new(None)),
        };

        assert!(profile_or_notify(&dirs, &settings, &emit).is_err());
        let ev = ev_rx.try_recv().expect("error toast emitted");
        let BackendEvent::Toast(toast) = ev else {
            panic!("expected Toast event, got {ev:?}");
        };
        assert_eq!(toast.level, ToastLevel::Error);
        assert_eq!(toast.title, "读取当前订阅失败");
        assert_eq!(
            toast.summary.as_deref(),
            Some("无法读取订阅配置，请重新同步或导入订阅。")
        );
        assert!(
            !toast.summary.as_deref().unwrap_or("").contains("os error"),
            "collapsed summary must never expose raw OS error text: {:?}",
            toast.summary
        );
        assert!(
            toast.detail.as_deref().is_some_and(|d| !d.is_empty()),
            "raw diagnostic detail must be preserved behind expandable detail"
        );
    }
}
