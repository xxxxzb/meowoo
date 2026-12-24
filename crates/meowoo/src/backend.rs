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
use meowoo_core_manager::paths::{AppDirs, atomic_write_private};
use meowoo_core_manager::process::{
    ManagedCore, ensure_secret_file, health_check, reap_stale_pid, validate_config,
    validate_version,
};
use meowoo_core_manager::{
    CoreStore, ReleaseClient, SubscriptionFetcher, SystemHostsFingerprint,
    build_runtime_config_with_overlay_and_system_hosts, build_runtime_config_with_system_hosts,
    extract_base_rules, load_system_hosts_with_fingerprint, normalize_profile_content,
    read_system_hosts_from_path, resolve_runtime_rules_with_system_hosts, system_hosts_fingerprint,
};
use meowoo_model::format::{format_bytes, format_unix_date_utc, redact_subscription_url};
use meowoo_model::{
    AppSettings, AppUpdateEffect, AppUpdateEvent, AppUpdateFailureStage, AppUpdateMachine,
    AppVersion, BackendEvent, CoreEffect, CoreEvent, CoreMachine, CoreStatus, CoreUpdateInfo,
    CoreVersion, HelperServiceState, LiveRuleSlot, LogEntry, OutboundMode, Port,
    ProcessMemorySnapshot, RulePlacement, SubscriptionKind, SubscriptionMeta,
    SubscriptionSourceInputKind, SystemHostsSnapshot, SystemProxyState, SystemProxyTakeoverPrompt,
    ToastLevel, ToastNotice, TunStatus, UiCommand, UpdateChannel, UpdateRestore, UpgradeStage,
    classify_subscription_source, merge_effective_system_proxy_bypass,
    validate_system_proxy_bypass_entries,
};
use meowoo_platform::app_update::{
    AppUpdateClient, ArchiveExpectation, DEFAULT_APP_UPDATE_MANIFEST_URL,
    EMBEDDED_UPDATE_PUBLIC_KEY, ENV_UPDATE_ROLLED_BACK, InstallEnvEvaluation, LaunchModeArg,
    ProxyRoute, ROLLBACK_NOTICE_FILENAME, RollbackNotice, UrlPolicy, ValidatedRelease,
    cleanup_stale_update_artifacts, consume_rollback_notice, current_macos_arch,
    default_codesign_policy, detect_current_install_env, prepare_same_volume_handoff,
    verify_and_unpack_app_bundle,
};
use meowoo_platform::helper::{
    HelperClient, HelperClientError, HelperEndpointPolicy, HelperInstallError,
    HelperInstallRequest, HelperServiceInstaller, MacHelperInstaller, collect_seed_geodata_files,
    current_effective_uid, locate_helper_binary,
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

mod app_update;
mod core_update;
mod helper;
mod settings;
mod streams;
mod subscriptions;
mod supervisor;
mod sysproxy;
mod usage_alerts;

use app_update::*;
use core_update::*;
use helper::*;
use settings::*;
use streams::*;
use subscriptions::*;
use supervisor::*;
use sysproxy::*;
use usage_alerts::UsageRefresh;

const DELAY_TEST_URL: &str = "https://www.gstatic.com/generate_204";
const DELAY_TIMEOUT_MS: u16 = 5000;
const MEMORY_POLL_INTERVAL: Duration = Duration::from_millis(2500);
const SNAPSHOT_POLL_INTERVAL: Duration = Duration::from_secs(4);
const SYSPROXY_POLL_INTERVAL: Duration = Duration::from_secs(4);
const SYSTEM_HOSTS_POLL_INTERVAL: Duration = Duration::from_secs(4);
const HELPER_SUPERVISE_INTERVAL: Duration = Duration::from_secs(2);
const CHILD_SUPERVISE_INTERVAL: Duration = Duration::from_secs(1);
/// Low-frequency background `/connections` poll interval kept active even in `StreamProfile::Hibernate`.
const ACCOUNTING_POLL_INTERVAL: Duration = Duration::from_secs(10);
/// Periodic atomic flush interval for `traffic_ledger.json` when dirty.
const ACCOUNTING_FLUSH_INTERVAL: Duration = Duration::from_secs(60);
const APP_UPDATE_INITIAL_CHECK_DELAY: Duration = Duration::from_secs(10);
const APP_UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);
const RULE_PROVIDER_REFRESH_CONCURRENCY: usize = 4;

#[derive(Clone, Copy, Debug)]
struct BackendIntervals {
    accounting_poll: Duration,
    accounting_flush: Duration,
    system_hosts_poll: Duration,
}

impl BackendIntervals {
    const PRODUCTION: Self = Self {
        accounting_poll: ACCOUNTING_POLL_INTERVAL,
        accounting_flush: ACCOUNTING_FLUSH_INTERVAL,
        system_hosts_poll: SYSTEM_HOSTS_POLL_INTERVAL,
    };
}

/// Async hook invoked right before `RestartToApplyAppUpdate` spawns the detached
/// `--apply-app-update` helper, allowing the resident daemon to broadcast `IpcMessage::Shutdown`
/// over `ui.sock` and wait for active `meowoo-window` processes to exit cleanly.
pub struct ResumeWindows {
    pub page: Option<meowoo_model::Page>,
    pub on_failure: Box<dyn FnOnce() + Send>,
}
pub type BeforeAppUpdateHandoff = Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ResumeWindows> + Send>>
        + Send
        + Sync,
>;

pub type SharedWaker = Arc<Mutex<Option<Box<dyn Fn() + Send + Sync>>>>;

pub(crate) fn has_pending_app_handoff(dirs: &AppDirs) -> bool {
    UpdateSession::pending(dirs)
}

/// Production launch configuration for [`run_backend_with_launch`].
pub struct BackendLaunch {
    pub after_app_update: bool,
    pub dirs: AppDirs,
    pub settings: AppSettings,
    pub allow_auto_app_update: bool,
    pub helper_policy: HelperEndpointPolicy,
    pub sysproxy_policy: SystemProxyPolicy,
    pub system_hosts_path: PathBuf,
    pub on_before_app_update_handoff: Option<BeforeAppUpdateHandoff>,
    pub shutdown: CancellationToken,
}

struct BackendDeps<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> {
    dirs: AppDirs,
    settings: AppSettings,
    allow_auto_app_update: bool,
    sysproxy: Arc<SystemProxyService<B>>,
    helper: HelperBridge<H>,
    keychain: Arc<K>,
    intervals: BackendIntervals,
    on_before_app_update_handoff: Option<BeforeAppUpdateHandoff>,
    shutdown: CancellationToken,
}

struct BackendRuntime<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> {
    dirs: AppDirs,
    store: CoreStore,
    sysproxy_coord: SysproxyCoordinator<B>,
    system_hosts_path: PathBuf,
    system_hosts: SystemHostsSnapshot,
    system_hosts_fingerprint: Option<SystemHostsFingerprint>,
    keychain: Arc<K>,
    settings: AppSettings,
    active_port: Port,
    mode: OutboundMode,
    machine: CoreMachine,
    managed_core: Option<ManagedCore>,
    pending_under_helper: bool,
    pending_core_version: Option<CoreVersion>,
    helper: HelperBridge<H>,
    client: Option<CoreClient>,
    streams: StreamSupervisor,
    accounting: TrafficAccountingRuntime,
    delay_test: Option<ActiveDelayTest>,
    backoff_deadline: Option<tokio::time::Instant>,
    internal_tx: async_mpsc::Sender<CoreEvent>,
    app_updater: AppUpdateRuntime,
    core_updates: CoreUpdateJobs,
    subscriptions: SubscriptionJobs,
    rule_provider_refresh: Option<CancellationToken>,
    shutdown: CancellationToken,
    emit: Arc<Emitter>,
}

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

pub async fn run_backend_with_launch(
    launch: BackendLaunch,
    cmd_rx: mpsc::Receiver<UiCommand>,
    ev_tx: mpsc::SyncSender<BackendEvent>,
    waker: SharedWaker,
) {
    if let SystemProxyPolicy::DisabledForIsolation { reason } = &launch.sysproxy_policy {
        info!(reason, "system proxy isolated with in-memory backend");
    }
    let sysproxy = Arc::new(SystemProxyService::new(PolicySystemProxy::from_policy(
        &launch.sysproxy_policy,
    )));
    let helper = HelperBridge::new(launch.helper_policy, Arc::new(MacHelperInstaller), false);
    run_backend_with_deps_and_hosts(
        BackendDeps {
            dirs: launch.dirs,
            settings: launch.settings,
            allow_auto_app_update: launch.allow_auto_app_update,
            sysproxy,
            helper,
            keychain: Arc::new(PlatformKeychain),
            intervals: BackendIntervals::PRODUCTION,
            on_before_app_update_handoff: launch.on_before_app_update_handoff,
            shutdown: launch.shutdown,
        },
        launch.system_hosts_path,
        launch.after_app_update,
        cmd_rx,
        ev_tx,
        waker,
    )
    .await;
}

#[cfg(test)]
async fn run_backend_with_deps<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
>(
    deps: BackendDeps<B, H, K>,
    cmd_rx: mpsc::Receiver<UiCommand>,
    ev_tx: mpsc::SyncSender<BackendEvent>,
    waker: SharedWaker,
) {
    let isolated_hosts = deps.dirs.root.join("system-hosts.isolated");
    run_backend_with_deps_and_hosts(deps, isolated_hosts, false, cmd_rx, ev_tx, waker).await;
}

async fn run_backend_with_deps_and_hosts<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
>(
    deps: BackendDeps<B, H, K>,
    system_hosts_path: PathBuf,
    after_app_update: bool,
    cmd_rx: mpsc::Receiver<UiCommand>,
    ev_tx: mpsc::SyncSender<BackendEvent>,
    waker: SharedWaker,
) {
    let BackendDeps {
        dirs,
        mut settings,
        allow_auto_app_update,
        sysproxy,
        mut helper,
        keychain,
        intervals,
        on_before_app_update_handoff,
        shutdown,
    } = deps;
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

    if helper.tun_status.is_active() && settings.last_session_tun_enabled != Some(true) {
        persist_session_tun_expectation(&mut settings, &helper, &dirs, &emit);
    } else if settings.last_session_tun_enabled == Some(true) && !helper.tun_status.is_active() {
        helper.tun_desired = true;
    }

    let mut helper_already_owns_saved_port = false;
    let mut checkpoint = after_app_update
        .then(|| UpdateSession::take(&dirs))
        .flatten();
    let resumed = if after_app_update {
        find_update_core(&dirs, &mut helper, &emit).await
    } else {
        None
    };
    let mut inherited_helper_mode = None;
    if !after_app_update
        && helper.should_supervise_under_helper()
        && helper.core_pid.is_some()
        && let Some(hc) = helper.client()
        && let Ok(st) = hc
            .clone()
            .with_timeout(Duration::from_secs(2))
            .status()
            .await
        && st.core_running
    {
        match make_helper_core_client(&st) {
            Ok(c) => match c.with_timeout(Duration::from_secs(2)).configs().await {
                Ok(cfg) => {
                    inherited_helper_mode = Some(OutboundMode::parse_lenient(&cfg.mode));
                    if cfg.mixed_port == settings.mixed_port.get() {
                        helper_already_owns_saved_port = true;
                    }
                }
                Err(err) => {
                    if !is_loopback_port_free(settings.mixed_port.get()) {
                        warn!(
                            error = %err,
                            port = settings.mixed_port.get(),
                            "helper core running but unresponsive on startup; stopping stale helper core before port selection"
                        );
                        let _ = hc.with_timeout(Duration::from_secs(8)).stop_core().await;
                        helper.core_pid = None;
                        if helper.tun_status.is_active() {
                            helper.tun_status = TunStatus::Off;
                            emit.send(BackendEvent::Tun(TunStatus::Off));
                        }
                    }
                }
            },
            Err(err) => {
                if !is_loopback_port_free(settings.mixed_port.get()) {
                    warn!(
                        error = %err,
                        port = settings.mixed_port.get(),
                        "helper core control endpoint unavailable on startup; stopping stale helper core before port selection"
                    );
                    let _ = hc.with_timeout(Duration::from_secs(8)).stop_core().await;
                    helper.core_pid = None;
                    if helper.tun_status.is_active() {
                        helper.tun_status = TunStatus::Off;
                        emit.send(BackendEvent::Tun(TunStatus::Off));
                    }
                }
            }
        }
    }

    if !after_app_update && !helper_already_owns_saved_port {
        reap_stale_pid(&dirs).await;
    }

    // Never collide with another proxy already holding the saved mixed port on startup,
    // and never overwrite `settings.mixed_port` with a temporary fallback port.
    let active_port = if let Some(session) = &resumed {
        session.port
    } else if let Some(previous) = checkpoint.as_ref().filter(|s| s.process_exists()) {
        previous.port
    } else if after_app_update || helper_already_owns_saved_port {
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

    let initial_mode = resumed
        .as_ref()
        .map(|session| session.mode)
        .or(settings.last_session_outbound_mode)
        .or(inherited_helper_mode)
        .unwrap_or(OutboundMode::Rule);
    if settings.last_session_outbound_mode.is_none()
        && let Some(mode) = inherited_helper_mode
        && mode != OutboundMode::Rule
    {
        persist_session_outbound_mode(&mut settings, mode, &dirs, &emit);
    }
    emit.send(BackendEvent::Config(meowoo_model::CoreConfigSnapshot {
        mixed_port: active_port.get(),
        allow_lan: settings.allow_lan,
        mode: initial_mode.as_api_str().to_string(),
        log_level: settings.log_level.as_api_str().to_string(),
        ..meowoo_model::CoreConfigSnapshot::default()
    }));

    let mut app_updater = AppUpdateRuntime::new(
        &dirs,
        allow_auto_app_update,
        settings.auto_check_app_update,
        &emit,
    );
    if after_app_update {
        app_updater.set_auto_check(settings.auto_check_app_update);
    }
    app_updater.on_before_handoff = on_before_app_update_handoff;

    let (system_hosts, system_hosts_fingerprint) =
        load_system_hosts_with_fingerprint(&system_hosts_path);
    emit.send(BackendEvent::SystemHostsRuleCount(
        system_hosts.routing_domains.len(),
    ));
    let initial_effective_bypass = merge_effective_system_proxy_bypass(
        &settings.system_proxy_bypass,
        &system_hosts.routing_domains,
    );

    let awaiting_core = checkpoint
        .as_ref()
        .is_some_and(UpdateSession::process_exists);
    let mut waiting_for_port = after_app_update
        && resumed.is_none()
        && (awaiting_core
            || !update_port_available(active_port, helper.should_supervise_under_helper()).await);
    let initial_sysproxy_state = if !waiting_for_port
        && let Ok(state) = inspect_sysproxy(&sysproxy, active_port.get()).await
    {
        emit.send(BackendEvent::SystemProxy(state.clone()));
        state
    } else {
        SystemProxyState::Off
    };
    let mut sysproxy_coord = SysproxyCoordinator::new(sysproxy, initial_sysproxy_state)
        .with_effective_bypass(initial_effective_bypass);
    let inherited_sysproxy = sysproxy_coord.known_state().is_ours();
    sysproxy_coord.restore_when_ready =
        settings.last_session_sysproxy_enabled == Some(true) || inherited_sysproxy;
    if inherited_sysproxy {
        if settings.last_session_sysproxy_enabled != Some(true) {
            persist_session_proxy_expectation_value(&mut settings, true, &dirs, &emit);
        }
        if !after_app_update {
            sysproxy_coord.sync_effective_bypass_if_ours(active_port.get());
        }
    }

    let mut streams = StreamSupervisor::with_shutdown(shutdown.clone());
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
    let bridge_shutdown = shutdown.clone();
    for cmd in initial_cmds {
        if matches!(cmd, UiCommand::Quit) {
            bridge_shutdown.cancel();
        }
        if async_cmd_tx.try_send(cmd).is_err() {
            break;
        }
    }
    if let Err(err) = std::thread::Builder::new()
        .name("meowoo-cmd-bridge".into())
        .spawn(move || {
            while let Ok(cmd) = cmd_rx.recv() {
                let is_quit = matches!(cmd, UiCommand::Quit);
                if is_quit {
                    bridge_shutdown.cancel();
                }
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

    let mut rt = BackendRuntime {
        dirs,
        store,
        sysproxy_coord,
        system_hosts_path,
        system_hosts,
        system_hosts_fingerprint,
        keychain,
        settings,
        active_port,
        mode: initial_mode,
        machine: CoreMachine::new(),
        managed_core: None,
        pending_under_helper: false,
        pending_core_version: None,
        helper,
        client: None,
        streams,
        accounting,
        delay_test: None,
        backoff_deadline: None,
        internal_tx,
        app_updater,
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::with_shutdown(shutdown.clone()),
        rule_provider_refresh: None,
        shutdown,
        emit,
    };

    let mut last_emitted_memory: Option<ProcessMemorySnapshot> = None;
    let mut handed_off = false;
    let mut restoring = after_app_update;
    if let Some(session) = resumed {
        rt.attach_update_core(session, checkpoint.take()).await;
    } else if waiting_for_port {
        rt.emit.send(BackendEvent::UpdateRestore(if awaiting_core {
            UpdateRestore::Reconnecting
        } else {
            UpdateRestore::WaitingForPort
        }));
    } else {
        rt.handle_core_event(CoreEvent::StartRequested).await;
    }
    rt.refresh_usage(UsageRefresh::Sample);
    if rt.streams.is_main_visible() {
        sample_and_emit_memory(
            rt.machine.has_live_core(),
            active_core_pid(rt.managed_core.as_ref(), &rt.helper),
            &rt.streams,
            &mut last_emitted_memory,
            &rt.emit,
        );
    }

    let mut memory_ticker = delayed_interval(MEMORY_POLL_INTERVAL);
    let mut snapshot_ticker = delayed_interval(SNAPSHOT_POLL_INTERVAL);
    let mut sysproxy_ticker = delayed_interval(SYSPROXY_POLL_INTERVAL);
    let mut system_hosts_ticker = delayed_interval(intervals.system_hosts_poll);
    let mut helper_supervise_ticker = delayed_interval(HELPER_SUPERVISE_INTERVAL);
    let mut child_supervise_ticker = delayed_interval(CHILD_SUPERVISE_INTERVAL);
    let mut port_retry = delayed_interval(Duration::from_secs(1));
    let mut accounting_poll_ticker = delayed_interval(intervals.accounting_poll);
    let mut accounting_flush_ticker = delayed_interval(intervals.accounting_flush);

    loop {
        if rt.shutdown.is_cancelled() {
            break;
        }
        rt.sysproxy_coord
            .reconcile_core(&rt.machine.status, rt.active_port.get(), &rt.emit)
            .await;
        if restoring
            && (matches!(rt.machine.status, CoreStatus::GaveUp { .. })
                || (rt.machine.status.is_running()
                    && (rt.sysproxy_coord.known_state().is_ours() || !rt.sysproxy_coord.is_busy())))
            && rt
                .emit
                .try_send(BackendEvent::UpdateRestore(UpdateRestore::Idle))
        {
            restoring = false;
        }
        tokio::select! {
            _ = rt.shutdown.cancelled() => {
                break;
            }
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
                    if matches!(cmd, UiCommand::InstallHelper | UiCommand::UninstallHelper)
                        && matches!(rt.machine.status, CoreStatus::Upgrading { .. } | CoreStatus::RollingBack { .. }) {
                        rt.emit.toast(ToastLevel::Info, "请等待内核更新完成后再管理特权助手", None);
                        continue;
                    }
                    if waiting_for_port && let UiCommand::SetMixedPort(port) = cmd {
                        if checkpoint.as_ref().is_some_and(UpdateSession::process_exists) {
                            rt.emit.toast(ToastLevel::Info, "正在连接原内核，请稍后再修改端口", None);
                        } else if !is_loopback_port_free(port.get()) {
                            rt.emit.toast(ToastLevel::Warning, format!("端口 {port} 仍被占用"), None);
                        } else if edit_settings(&rt.dirs, &mut rt.settings, &rt.emit, |s| s.mixed_port = port) {
                            rt.active_port = port;
                            rt.emit.send(BackendEvent::ActivePort(port));
                            port_retry.reset_immediately();
                        }
                        continue;
                    }
                    if restoring && matches!(cmd, UiCommand::ToggleTun | UiCommand::ToggleSystemProxy
                        | UiCommand::InstallHelper | UiCommand::UninstallHelper
                        | UiCommand::StartCoreUpgrade { .. } | UiCommand::RestartToApplyAppUpdate) {
                        rt.emit.toast(ToastLevel::Info, "正在恢复代理，请稍后再试", None);
                        continue;
                    }
                    if matches!(cmd, UiCommand::RestartToApplyAppUpdate) {
                        if rt
                            .step_app_update(AppUpdateEvent::RestartToUpdateRequested)
                            .await
                        {
                            handed_off = true;
                            should_quit = true;
                            break;
                        }
                        continue;
                    }
                    let was_main_visible = rt.streams.is_main_visible();
                    let is_visibility_cmd = matches!(cmd, UiCommand::SetUiVisibility { .. });
                    if !is_visibility_cmd && !matches!(cmd, UiCommand::RefreshExit | UiCommand::DiagnoseSite { .. }) {
                        rt.streams.cancel_bootstrap();
                    }
                    rt.handle_command(cmd).await;
                    rt.sync_streams_taking_over();
                    if is_visibility_cmd {
                        if !was_main_visible && rt.streams.is_main_visible() {
                            force_memory_sample = true;
                            memory_ticker.reset();
                            snapshot_ticker.reset();
                        }
                    } else if rt.streams.is_main_visible() {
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
                if should_sample_memory && rt.streams.is_main_visible() {
                    sample_and_emit_memory(
                        rt.machine.has_live_core(),
                        active_core_pid(rt.managed_core.as_ref(), &rt.helper),
                        &rt.streams,
                        &mut last_emitted_memory,
                        &rt.emit,
                    );
                }
            }
            Some(result) = rt.subscriptions.tasks.join_next_with_id() => {
                if let Some(download) = rt.subscriptions.complete(result, &rt.emit) {
                    rt.streams.cancel_bootstrap();
                    rt.finish_subscription(download).await;
                    rt.refresh_usage(UsageRefresh::AfterSync);
                }
            }
            Some(result) = rt.core_updates.checks.join_next() => {
                match result {
                    Ok(Ok(info)) if info.channel == rt.settings.update_channel => {
                        rt.emit.send(BackendEvent::CoreUpdateChecked(info));
                    }
                    other => {
                        rt.emit.send(BackendEvent::CoreUpdateChecking(false));
                        match other {
                            Ok(Err(err)) => rt.emit.toast_formatted_error(
                                "检查内核更新失败",
                                format_release_error(&err),
                            ),
                            Err(err) => rt.emit.toast_formatted_error(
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
            Some(result) = rt.core_updates.downloads.join_next() => {
                rt.handle_core_upgrade_download_result(result).await;
            }
            Some(done) = rt.sysproxy_coord.done_rx.recv() => {
                rt.sysproxy_coord
                    .finish_task(done, &mut rt.settings, &rt.dirs, &rt.emit);
                rt.sync_streams_taking_over();
            }
            Some((started_gen, observed)) = rt.sysproxy_coord.inspect_rx.recv() => {
                let policy = if rt.streams.is_hibernating() {
                    InspectEmitPolicy::OnChangeOnly
                } else {
                    InspectEmitPolicy::Always
                };
                rt.sysproxy_coord.on_periodic_inspect_done(
                    started_gen,
                    observed,
                    !async_cmd_rx.is_empty(),
                    policy,
                    &rt.emit,
                );
                rt.sync_streams_taking_over();
            }
            _ = sleep_until_opt(rt.app_updater.next_auto_check), if rt.app_updater.next_auto_check.is_some() => {
                rt.app_updater.set_auto_check(rt.settings.auto_check_app_update);
                if rt.settings.auto_check_app_update {
                    let _ = rt
                        .step_app_update(AppUpdateEvent::CheckRequested { manual: false })
                        .await;
                }
            }
            _ = sleep_until_opt(rt.backoff_deadline), if rt.backoff_deadline.is_some() => {
                rt.backoff_deadline = None;
                let fx = rt.machine.step(CoreEvent::BackoffElapsed);
                rt.emit
                    .send(BackendEvent::CoreStatus(rt.machine.status.clone()));
                rt.execute_effects(fx).await;
                if rt.streams.is_main_visible() {
                    sample_and_emit_memory(
                        rt.machine.has_live_core(),
                        active_core_pid(rt.managed_core.as_ref(), &rt.helper),
                        &rt.streams,
                        &mut last_emitted_memory,
                        &rt.emit,
                    );
                }
            }
            _ = child_supervise_ticker.tick(), if rt.managed_core.is_some() => {
                if rt.reap_exited_user_core().await && rt.streams.is_main_visible() {
                    sample_and_emit_memory(
                        rt.machine.has_live_core(),
                        active_core_pid(rt.managed_core.as_ref(), &rt.helper),
                        &rt.streams,
                        &mut last_emitted_memory,
                        &rt.emit,
                    );
                }
            }
            _ = port_retry.tick(), if waiting_for_port => {
                if let Some(session) = find_update_core(&rt.dirs, &mut rt.helper, &rt.emit).await {
                    waiting_for_port = false;
                    rt.emit.send(BackendEvent::UpdateRestore(UpdateRestore::Restoring));
                    rt.attach_update_core(session, checkpoint.take()).await;
                } else if checkpoint.as_ref().is_some_and(UpdateSession::process_exists) {
                    continue;
                } else if update_port_available(rt.active_port, rt.helper.should_supervise_under_helper()).await {
                    waiting_for_port = false;
                    rt.emit.send(BackendEvent::UpdateRestore(UpdateRestore::Restoring));
                    rt.handle_core_event(CoreEvent::StartRequested).await;
                } else if checkpoint.take().is_some() {
                    rt.emit.send(BackendEvent::UpdateRestore(UpdateRestore::WaitingForPort));
                }
            }
            _ = helper_supervise_ticker.tick(), if (rt.machine.status.is_under_helper() || rt.machine.is_pre_swap_under_helper()) && !rt.helper.op_in_flight => {
                if let Some(exit_reason) = supervise_helper_core(&mut rt.helper, &rt.emit).await {
                    rt.handle_helper_core_exit(exit_reason).await;
                    if rt.streams.is_main_visible() {
                        sample_and_emit_memory(
                            rt.machine.has_live_core(),
                            active_core_pid(rt.managed_core.as_ref(), &rt.helper),
                            &rt.streams,
                            &mut last_emitted_memory,
                            &rt.emit,
                        );
                    }
                }
            }
            _ = rt.streams.ws_memory_ready.notified(), if rt.streams.visibility.main_visible => {
                sample_and_emit_memory(
                    rt.machine.has_live_core(),
                    active_core_pid(rt.managed_core.as_ref(), &rt.helper),
                    &rt.streams,
                    &mut last_emitted_memory,
                    &rt.emit,
                );
            }
            _ = memory_ticker.tick(), if rt.streams.visibility.main_visible => {
                let _ = rt.reap_exited_user_core().await;
                sample_and_emit_memory(
                    rt.machine.has_live_core(),
                    active_core_pid(rt.managed_core.as_ref(), &rt.helper),
                    &rt.streams,
                    &mut last_emitted_memory,
                    &rt.emit,
                );
            }
            _ = snapshot_ticker.tick(), if rt.streams.visibility.main_visible && rt.machine.has_live_core() => {
                if let Some(c) = rt.client.as_ref() {
                    rt.streams.poll_snapshots(c);
                }
            }
            Some(result) = rt.streams.snapshots.join_next() => {
                if let Ok(events) = result && rt.streams.is_main_visible() && rt.machine.has_live_core() {
                    for event in events {
                        rt.emit.send(event);
                    }
                }
            }
            _ = accounting_poll_ticker.tick(), if rt.machine.has_live_core() || rt.streams.is_main_visible() => {
                if rt.machine.has_live_core() && let Some(c) = rt.client.as_ref() {
                    let now = unix_now();
                    let _ = rt
                        .accounting
                        .sample_from_client(
                            c,
                            rt.mode,
                            &rt.settings,
                            now,
                            ACCOUNTING_RPC_TIMEOUT,
                        )
                        .await;
                }
                rt.refresh_usage(UsageRefresh::Sample);
            }
            _ = accounting_flush_ticker.tick(), if rt.accounting.is_dirty() => {
                let _ = rt.accounting.flush_if_dirty(unix_now());
            }
            _ = sysproxy_ticker.tick(), if rt.machine.status.is_running() => {
                if async_cmd_rx.is_empty() {
                    rt.sysproxy_coord
                        .request_periodic_inspect(rt.active_port.get());
                }
            }
            _ = system_hosts_ticker.tick(), if rt.machine.status.is_running() => {
                if async_cmd_rx.is_empty() {
                    rt.sync_system_hosts_if_changed().await;
                }
            }
            Some(ev) = internal_rx.recv() => {
                rt.handle_core_event(ev).await;
                if rt.streams.is_main_visible() {
                    sample_and_emit_memory(
                        rt.machine.has_live_core(),
                        active_core_pid(rt.managed_core.as_ref(), &rt.helper),
                        &rt.streams,
                        &mut last_emitted_memory,
                        &rt.emit,
                    );
                }
            }
            Some(helper_msg) = rt.helper.rx.recv() => {
                rt.handle_helper_async_msg(helper_msg).await;
                persist_session_tun_expectation(&mut rt.settings, &rt.helper, &rt.dirs, &rt.emit);
                rt.sync_streams_taking_over();
                if rt.streams.is_main_visible() {
                    sample_and_emit_memory(
                        rt.machine.has_live_core(),
                        active_core_pid(rt.managed_core.as_ref(), &rt.helper),
                        &rt.streams,
                        &mut last_emitted_memory,
                        &rt.emit,
                    );
                }
            }
            Some(msg) = rt.app_updater.rx.recv() => {
                let quit_for_update = rt.handle_app_update_internal(msg).await;
                if quit_for_update {
                    handed_off = true;
                    break;
                }
            }
        }
    }

    rt.shutdown.cancel();
    rt.streams.cancel_bootstrap();
    if let Some(cancel) = rt.rule_provider_refresh.take() {
        cancel.cancel();
    }
    rt.subscriptions.tasks.abort_all();
    rt.core_updates.checks.abort_all();
    rt.core_updates.downloads.abort_all();
    if !handed_off
        && (!waiting_for_port || rt.confirm_update_owner_for_quit(checkpoint.as_ref()).await)
    {
        // Strict §7.3 teardown order: sample & flush traffic ledger -> restore system proxy -> drop streams -> stop core -> exit.
        rt.teardown_core_and_proxy().await;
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

impl<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> BackendRuntime<B, H, K>
{
    fn effective_sysproxy_bypass(&self) -> Vec<String> {
        merge_effective_system_proxy_bypass(
            &self.settings.system_proxy_bypass,
            &self.system_hosts.routing_domains,
        )
    }

    fn reload_system_hosts_from_disk(&mut self) {
        let (next_hosts, next_fp) = load_system_hosts_with_fingerprint(&self.system_hosts_path);
        self.system_hosts = next_hosts;
        self.system_hosts_fingerprint = next_fp;
    }

    async fn sync_system_hosts_if_changed(&mut self) {
        let next_fp = system_hosts_fingerprint(&self.system_hosts_path);
        if next_fp == self.system_hosts_fingerprint {
            return;
        }
        let next_hosts = if next_fp.is_some() {
            read_system_hosts_from_path(&self.system_hosts_path)
        } else {
            SystemHostsSnapshot::default()
        };
        if next_hosts == self.system_hosts {
            self.system_hosts_fingerprint = next_fp;
            return;
        }
        let prev_hosts = std::mem::replace(&mut self.system_hosts, next_hosts);
        if let Err(err) = self.hot_apply_system_hosts_update().await {
            warn!(error = %err, "failed to hot-apply updated /etc/hosts config");
            self.system_hosts = prev_hosts;
            return;
        }
        self.system_hosts_fingerprint = next_fp;
        self.emit.send(BackendEvent::SystemHostsRuleCount(
            self.system_hosts.routing_domains.len(),
        ));
        let effective = self.effective_sysproxy_bypass();
        let _ = self.sysproxy_coord.update_effective_bypass(
            effective,
            self.active_port.get(),
            UpdateBypassOrigin::SystemHostsSync,
        );
    }

    fn sync_streams_taking_over(&mut self) {
        self.streams.set_taking_over(
            self.sysproxy_coord.known_state().is_ours() || self.helper.tun_status.is_active(),
            self.client.as_ref(),
            self.machine.has_live_core(),
            self.settings.log_level,
            &self.emit,
        );
    }

    fn refresh_usage(&mut self, reason: UsageRefresh) {
        usage_alerts::refresh(
            &self.dirs,
            &mut self.settings,
            &mut self.accounting,
            self.streams.is_main_visible(),
            reason,
            &self.emit,
            usage_alerts::notify,
        );
    }

    pub(super) async fn handle_core_event(&mut self, ev: CoreEvent) {
        if let CoreEvent::UpgradeStageChanged(stage) = ev {
            self.advance_upgrade_stage(stage);
            return;
        }
        let completed_upgrade = matches!(
            (&self.machine.status, &ev),
            (
                CoreStatus::Upgrading { .. },
                CoreEvent::UpgradeSucceeded { .. }
            )
        );
        let clear_pending_upgrade = matches!(
            ev,
            CoreEvent::UpgradeSucceeded { .. }
                | CoreEvent::UpgradeFailed { .. }
                | CoreEvent::UpgradeAborted { .. }
                | CoreEvent::UpgradeCanceled
                | CoreEvent::StopRequested
        );
        let fx = self.machine.step(ev);
        self.emit
            .send(BackendEvent::CoreStatus(self.machine.status.clone()));
        if clear_pending_upgrade {
            let pending_channel = self.core_updates.pending_upgrade_channel.take();
            if completed_upgrade
                && let CoreStatus::Running { version, .. } = &self.machine.status
                && let Some(upgrade_channel) = pending_channel
                && upgrade_channel == self.settings.update_channel
            {
                let compatibility = CoreVersion::parse_api_version(version)
                    .map_or(meowoo_model::CompatibilityStatus::UnverifiedHigher, |v| {
                        v.compatibility()
                    });
                self.emit
                    .send(BackendEvent::CoreUpdateChecked(CoreUpdateInfo {
                        latest_version: version.clone(),
                        channel: upgrade_channel,
                        compatibility,
                        is_newer: false,
                    }));
            }
        }
        self.execute_effects(fx).await;
        self.streams.reconcile(
            self.client.as_ref(),
            self.machine.has_live_core(),
            self.settings.log_level,
            &self.emit,
        );
    }

    async fn handle_core_upgrade_download_result(
        &mut self,
        result: Result<Result<PreparedCore, String>, tokio::task::JoinError>,
    ) {
        let prepared = result
            .map_err(|err| err.to_string())
            .and_then(|result| result);
        match prepared {
            Ok(prepared)
                if prepared.channel == self.settings.update_channel
                    && matches!(self.machine.status, CoreStatus::Upgrading { .. }) =>
            {
                self.run_upgrade_flow(prepared).await;
            }
            result => {
                self.core_updates.pending_upgrade_channel = None;
                let reason = result
                    .err()
                    .unwrap_or_else(|| "内核或更新通道已改变，请重新检查更新".into());
                let fx = self.machine.step(CoreEvent::UpgradeAborted {
                    reason: reason.clone(),
                });
                self.emit
                    .send(BackendEvent::CoreStatus(self.machine.status.clone()));
                if fx.is_empty() {
                    self.emit.toast_formatted_error(
                        "内核升级未执行",
                        format_text_error("内核升级准备失败，请展开详情查看原因。", &reason),
                    );
                } else {
                    self.execute_effects(fx).await;
                }
                self.streams.reconcile(
                    self.client.as_ref(),
                    self.machine.has_live_core(),
                    self.settings.log_level,
                    &self.emit,
                );
            }
        }
    }

    async fn handle_command(&mut self, cmd: UiCommand) {
        match cmd {
            UiCommand::SetMode(next_mode) => {
                if let Some(c) = self.client.as_ref() {
                    if let Err(e) = c.set_mode(next_mode).await {
                        self.emit
                            .toast_formatted_error("切换出站模式失败", format_client_error(&e));
                        if let Ok(cfg) = c.configs().await {
                            self.emit.send(BackendEvent::Config(cfg));
                        }
                    } else {
                        self.mode = next_mode;
                        persist_session_outbound_mode(
                            &mut self.settings,
                            next_mode,
                            &self.dirs,
                            &self.emit,
                        );
                        if let Ok(cfg) = c.configs().await {
                            self.emit.send(BackendEvent::Config(cfg));
                        } else {
                            self.emit.send(BackendEvent::Config(
                                meowoo_model::CoreConfigSnapshot {
                                    mixed_port: self.active_port.get(),
                                    allow_lan: self.settings.allow_lan,
                                    mode: next_mode.as_api_str().to_string(),
                                    log_level: self.settings.log_level.as_api_str().to_string(),
                                    ..meowoo_model::CoreConfigSnapshot::default()
                                },
                            ));
                        }
                    }
                } else {
                    self.mode = next_mode;
                    persist_session_outbound_mode(
                        &mut self.settings,
                        next_mode,
                        &self.dirs,
                        &self.emit,
                    );
                    self.emit
                        .send(BackendEvent::Config(meowoo_model::CoreConfigSnapshot {
                            mixed_port: self.active_port.get(),
                            allow_lan: self.settings.allow_lan,
                            mode: next_mode.as_api_str().to_string(),
                            log_level: self.settings.log_level.as_api_str().to_string(),
                            ..meowoo_model::CoreConfigSnapshot::default()
                        }));
                }
            }
            UiCommand::ToggleSystemProxy => {
                // Persist the intended state immediately: quitting before the OS write settles would
                // otherwise leave a stale expectation on disk and flip the proxy back on at launch.
                let intended = self.sysproxy_coord.toggle_for_core(
                    self.machine.status.is_running(),
                    self.active_port.get(),
                    &self.emit,
                );
                persist_session_proxy_expectation_value(
                    &mut self.settings,
                    intended,
                    &self.dirs,
                    &self.emit,
                );
            }
            UiCommand::ForceTakeoverSystemProxy => {
                if !self.machine.status.is_running() {
                    self.emit
                        .toast(ToastLevel::Warning, "请等待内核运行后再接管系统代理", None);
                    return;
                }
                self.sysproxy_coord
                    .request_force_takeover(self.active_port.get());
                persist_session_proxy_expectation_value(
                    &mut self.settings,
                    true,
                    &self.dirs,
                    &self.emit,
                );
            }
            UiCommand::ToggleTun => {
                self.handle_toggle_tun().await;
                persist_session_tun_expectation(
                    &mut self.settings,
                    &self.helper,
                    &self.dirs,
                    &self.emit,
                );
            }
            UiCommand::InstallHelper => {
                self.handle_install_helper().await;
            }
            UiCommand::UninstallHelper => {
                self.handle_uninstall_helper();
                persist_session_tun_expectation(
                    &mut self.settings,
                    &self.helper,
                    &self.dirs,
                    &self.emit,
                );
            }
            UiCommand::SelectProxy { group, node } => {
                if let Some(c) = self.client.as_ref() {
                    ActiveDelayTest::cancel_chain(&mut self.delay_test, &self.emit);
                    if let Err(e) = c.select_proxy(&group, &node).await {
                        self.emit
                            .toast_formatted_error("切换节点失败", format_client_error(&e));
                        if let Ok(p) = c.proxies().await {
                            self.emit.send(BackendEvent::Proxies(p));
                        }
                    } else {
                        if let Ok(p) = c.proxies().await {
                            if p.proxies.get(&node).is_some_and(|n| n.is_leaf_node())
                                && self.settings.recent_nodes().first() != Some(&node)
                            {
                                edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                                    next.record_recent_node(&node);
                                });
                            }
                            self.emit.send(BackendEvent::Proxies(p));
                        }
                    }
                }
            }
            UiCommand::SetDialerProxy {
                subscription_id,
                exit,
                front,
            } => {
                if self.settings.active_subscription_id.as_ref() != Some(&subscription_id) {
                    self.emit
                        .toast(ToastLevel::Warning, "订阅已切换，请重新选择节点", None);
                    return;
                }
                let mut candidate = self.settings.clone();
                if let Some(front) = front {
                    let current = match &self.client {
                        Some(core) => core.proxies().await.ok(),
                        None => None,
                    };
                    let valid = current.as_ref().is_some_and(|snapshot| {
                        snapshot
                            .proxies
                            .get(&exit)
                            .is_some_and(|n| n.is_chain_candidate(false))
                            && snapshot
                                .proxies
                                .get(&front)
                                .is_some_and(|n| n.is_chain_candidate(true))
                    });
                    if !valid {
                        self.emit
                            .toast(ToastLevel::Warning, "节点不可用，请刷新后重新选择", None);
                        return;
                    }
                    if exit == front || front.trim().is_empty() {
                        self.emit.toast(
                            ToastLevel::Warning,
                            "请选择不同的前置代理和出口节点",
                            None,
                        );
                        return;
                    }
                    candidate
                        .dialer_overrides
                        .entry(subscription_id)
                        .or_default()
                        .insert(exit, front);
                } else if let Some(map) = candidate.dialer_overrides.get_mut(&subscription_id) {
                    map.remove(&exit);
                    if map.is_empty() {
                        candidate.dialer_overrides.remove(&subscription_id);
                    }
                }
                if self
                    .apply_settings_change(&candidate, self.streams.visibility())
                    .await
                {
                    self.settings = candidate;
                    self.emit.toast(ToastLevel::Success, "链式代理已更新", None);
                }
            }
            UiCommand::TestChainDelay { exit } => {
                spawn_group_delay_test(
                    self.client.as_ref(),
                    &mut self.delay_test,
                    &self.shutdown,
                    &self.emit,
                    exit,
                    DelayTestOrigin::Chain,
                );
            }
            UiCommand::TestGroupDelay { group } => {
                spawn_group_delay_test(
                    self.client.as_ref(),
                    &mut self.delay_test,
                    &self.shutdown,
                    &self.emit,
                    group,
                    DelayTestOrigin::Manual,
                );
            }
            UiCommand::CloseConnection(id) => {
                if let Some(c) = self.client.as_ref() {
                    if let Err(e) = c.close_connection(&id).await {
                        self.emit
                            .toast_formatted_error("断开连接失败", format_client_error(&e));
                    } else if let Ok(snap) = c.connections().await {
                        self.emit.send(BackendEvent::Connections(snap));
                    }
                }
            }
            UiCommand::CloseConnections(ids) => {
                if let Some(client) = self.client.clone() {
                    let emit = self.emit.clone();
                    let shutdown = self.shutdown.clone();
                    tokio::spawn(async move {
                        tokio::select! {
                            _=shutdown.cancelled()=>{},
                            ()=close_connections(client,ids,emit)=>{},
                        }
                    });
                }
            }
            UiCommand::CloseAllConnections => {
                if let Some(c) = self.client.as_ref() {
                    if let Err(e) = c.close_all_connections().await {
                        self.emit
                            .toast_formatted_error("断开全部连接失败", format_client_error(&e));
                    } else if let Ok(snap) = c.connections().await {
                        self.emit.send(BackendEvent::Connections(snap));
                    }
                }
            }
            UiCommand::ToggleRule { index, disabled } => {
                if let Some(c) = self.client.clone() {
                    let Ok(active_sub_yaml) =
                        profile_or_notify(&self.dirs, &self.settings, &self.emit)
                    else {
                        return;
                    };
                    let resolved_before = resolve_runtime_rules_with_system_hosts(
                        active_sub_yaml.as_deref(),
                        self.settings.active_rule_overlay(),
                        &self.system_hosts,
                    )
                    .ok();
                    let live_before = c.rules().await.ok();
                    let target_slot = resolved_before.as_ref().and_then(|res| {
                        res.slot_at(live_before.as_ref().map(|s| s.rules.as_slice()), index)
                    });
                    if matches!(target_slot, Some(LiveRuleSlot::SystemHostsPrefix)) {
                        self.emit.toast(
                            ToastLevel::Info,
                            "系统 /etc/hosts 规则默认置顶直连，不支持停用",
                            None,
                        );
                        if let Some(r) = live_before {
                            self.emit.send(BackendEvent::Rules(r));
                        } else if let Ok(r) = c.rules().await {
                            self.emit.send(BackendEvent::Rules(r));
                        }
                        return;
                    }
                    let target_ref = match target_slot {
                        Some(LiveRuleSlot::Managed(rule_ref)) => Some(rule_ref),
                        _ => None,
                    };
                    if let Err(e) = c.set_rule_disabled(index, disabled).await {
                        self.emit
                            .toast_formatted_error("更新规则状态失败", format_client_error(&e));
                    } else if let Some(rule_ref) = target_ref {
                        edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                            let scope_id = next.active_subscription_id.clone();
                            next.active_rule_overlay_mut()
                                .set_disabled(rule_ref, disabled);
                            next.prune_empty_rule_overlay(scope_id.as_deref());
                        });
                    }
                    if let Ok(r) = c.rules().await {
                        self.emit.send(BackendEvent::Rules(r));
                    }
                }
            }
            UiCommand::ReorderRule { from, to } => {
                if let Some(c) = self.client.clone() {
                    let Ok(active_sub_yaml) =
                        profile_or_notify(&self.dirs, &self.settings, &self.emit)
                    else {
                        return;
                    };
                    let base_rules = extract_base_rules(active_sub_yaml.as_deref()).ok();
                    let resolved_before = resolve_runtime_rules_with_system_hosts(
                        active_sub_yaml.as_deref(),
                        self.settings.active_rule_overlay(),
                        &self.system_hosts,
                    )
                    .ok();
                    let live_before = c.rules().await.ok();
                    let live_slice = live_before.as_ref().map(|s| s.rules.as_slice());
                    let moved_slot = resolved_before
                        .as_ref()
                        .and_then(|res| res.slot_at(live_slice, from));
                    let target_slot = resolved_before
                        .as_ref()
                        .and_then(|res| res.slot_at(live_slice, to));
                    if matches!(moved_slot, Some(LiveRuleSlot::SystemHostsPrefix))
                        || matches!(target_slot, Some(LiveRuleSlot::SystemHostsPrefix))
                    {
                        self.emit.toast(
                            ToastLevel::Info,
                            "系统 /etc/hosts 规则默认置顶直连，无法调整到其上方",
                            None,
                        );
                        if let Some(r) = live_before {
                            self.emit.send(BackendEvent::Rules(r));
                        } else if let Ok(r) = c.rules().await {
                            self.emit.send(BackendEvent::Rules(r));
                        }
                        return;
                    }
                    let moved_ref = match moved_slot {
                        Some(LiveRuleSlot::Managed(rule_ref)) => Some(rule_ref),
                        _ => None,
                    };
                    let target_ref = match target_slot {
                        Some(LiveRuleSlot::Managed(rule_ref)) => Some(rule_ref),
                        _ => None,
                    };
                    let first_managed = resolved_before
                        .as_ref()
                        .and_then(|res| res.first_managed_live_index(live_slice));
                    if let Err(e) = c.reorder_rule(from, to).await {
                        self.emit
                            .toast_formatted_error("调整规则顺序失败", format_client_error(&e));
                    } else if from != to
                        && let (Some(base), Some(moved)) = (base_rules, moved_ref)
                    {
                        let placement = if from > to && first_managed == Some(to) {
                            Some(RulePlacement::Top)
                        } else if from > to {
                            target_ref.map(|anchor| RulePlacement::Before { anchor })
                        } else {
                            target_ref.map(|anchor| RulePlacement::After { anchor })
                        };
                        if let Some(placement) = placement {
                            let saved =
                                edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                                    let scope_id = next.active_subscription_id.clone();
                                    next.active_rule_overlay_mut()
                                        .record_move(moved, placement, &base);
                                    next.prune_empty_rule_overlay(scope_id.as_deref());
                                });
                            if saved {
                                self.sync_runtime_config_on_disk();
                            }
                        }
                    }
                    if let Ok(r) = c.rules().await {
                        self.emit.send(BackendEvent::Rules(r));
                    }
                }
            }
            UiCommand::AppendRule { rule } => {
                let index = self.add_user_rule(rule.trim()).await;
                self.emit.send(BackendEvent::RuleSaved { rule, index });
            }
            UiCommand::RefreshRuleProvider(name) => {
                if let Some(c) = self.client.as_ref() {
                    if let Err(e) = c.refresh_rule_provider(&name).await {
                        self.emit
                            .toast_formatted_error("更新规则集失败", format_client_error(&e));
                    } else {
                        if let Ok(rp) = c.rule_providers().await {
                            self.emit.send(BackendEvent::RuleProviders(rp));
                        }
                        self.emit
                            .toast(ToastLevel::Success, format!("规则集 {name} 已更新"), None);
                    }
                }
            }
            UiCommand::RefreshAllRuleProviders => {
                if let Some(c) = self.client.clone() {
                    if let Some(prev) = self.rule_provider_refresh.take() {
                        prev.cancel();
                    }
                    let cancel = self.shutdown.child_token();
                    self.rule_provider_refresh = Some(cancel.clone());
                    let emit_c = Arc::clone(&self.emit);
                    tokio::spawn(async move {
                        refresh_all_rule_providers_concurrent(c, cancel, emit_c).await;
                    });
                }
            }
            UiCommand::RefreshExit => {
                let token = self.shutdown.child_token();
                if let Some(old) = self.streams.exit_probe.replace(token.clone()) {
                    old.cancel();
                }
                spawn_exit_ip_refresh(
                    self.active_port.get(),
                    token,
                    &self.emit,
                    self.client.is_some(),
                );
            }
            UiCommand::DiagnoseSite { request, domain } => {
                let token = self.shutdown.child_token();
                if let Some(old) = self.streams.site_probe.replace(token.clone()) {
                    old.cancel();
                }
                let result = meowoo_model::diagnosis::SiteDiagnosis {
                    request,
                    domain,
                    ..Default::default()
                };
                let Some(client) = self.client.clone() else {
                    self.emit.send(BackendEvent::SiteDiagnosis(result));
                    return;
                };
                let emit = self.emit.clone();
                let port = self.active_port.get();
                tokio::spawn(async move {
                    tokio::select! {
                        _=token.cancelled()=>{},
                        done=diagnose_site(client,port,result)=>emit.send(BackendEvent::SiteDiagnosis(done)),
                    }
                });
            }
            UiCommand::QueryDns(domain) => {
                if let Some(c) = self.client.as_ref() {
                    match c.dns_query(&domain).await {
                        Ok(ans) => {
                            self.emit.send(BackendEvent::DnsQueryAnswer(ans));
                            if let Ok(list) = c.dns_results(None, 256).await {
                                self.emit.send(BackendEvent::DnsResults(list));
                            }
                        }
                        Err(e) => {
                            self.emit
                                .toast_formatted_error("DNS 解析失败", format_client_error(&e));
                        }
                    }
                }
            }
            UiCommand::FlushDnsCache => {
                if let Some(c) = self.client.as_ref() {
                    if let Err(e) = c.flush_dns_cache().await {
                        self.emit
                            .toast_formatted_error("清空 DNS 缓存失败", format_client_error(&e));
                    } else {
                        if let Ok(list) = c.dns_results(None, 256).await {
                            self.emit.send(BackendEvent::DnsResults(list));
                        }
                        self.emit
                            .toast(ToastLevel::Success, "已清空 DNS 缓存", None);
                    }
                }
            }
            UiCommand::FlushFakeIp => {
                if let Some(c) = self.client.as_ref() {
                    if let Err(e) = c.flush_fakeip_cache().await {
                        self.emit
                            .toast_formatted_error("清空 Fake-IP 失败", format_client_error(&e));
                    } else {
                        if let Ok(list) = c.dns_results(None, 256).await {
                            self.emit.send(BackendEvent::DnsResults(list));
                        }
                        self.emit
                            .toast(ToastLevel::Success, "已清空 Fake-IP 缓存", None);
                    }
                }
            }
            UiCommand::SetMixedPort(new_port) => {
                let old_port = self.active_port;
                if !self.machine.status.is_running() {
                    self.emit
                        .send(BackendEvent::Settings(Box::new(self.settings.clone())));
                    self.emit
                        .toast(ToastLevel::Warning, "请等待内核运行后再切换端口", None);
                    return;
                }
                if new_port == old_port {
                    edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                        next.mixed_port = new_port;
                    });
                    return;
                }
                if !is_loopback_port_free(new_port.get()) {
                    self.emit
                        .send(BackendEvent::Settings(Box::new(self.settings.clone())));
                    self.emit.toast(
                        ToastLevel::Error,
                        format!("端口 {} 已被占用", new_port.get()),
                        None,
                    );
                    if let Some(c) = self.client.as_ref()
                        && let Ok(cfg) = c.configs().await
                    {
                        self.emit.send(BackendEvent::Config(cfg));
                    }
                    return;
                }

                // `meow 0.30.0` does not rebind mixed-port on PUT /configs; restart core safely and verify dial.
                match self.restart_core_on_port(new_port, old_port).await {
                    Ok(outcome) => {
                        self.active_port = new_port;
                        let saved =
                            edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                                next.mixed_port = new_port;
                            });
                        self.emit.send(BackendEvent::ActivePort(new_port));
                        let proxy_updated = self
                            .sysproxy_coord
                            .settle_for_port_change(old_port.get(), new_port.get(), &self.emit)
                            .await;
                        if let Some(c) = self.client.as_ref() {
                            if let Ok(cfg) = c.configs().await {
                                self.emit.send(BackendEvent::Config(cfg));
                            }
                            let _ = refresh_snapshots_for_visibility(
                                c,
                                self.streams.visibility(),
                                &self.emit,
                            )
                            .await;
                        }
                        if saved && proxy_updated && !outcome.tun_degraded {
                            self.emit.toast(
                                ToastLevel::Success,
                                format!("代理端口已切换为 {}", new_port.get()),
                                None,
                            );
                        }
                    }
                    Err(err) => {
                        self.emit
                            .send(BackendEvent::Settings(Box::new(self.settings.clone())));
                        let summary = if self.client.is_none() {
                            self.sysproxy_coord
                                .suspend(old_port.get(), &self.emit)
                                .await;
                            let effects = self.machine.step(CoreEvent::ProcessExited {
                                code: None,
                                reason: err.clone(),
                            });
                            self.emit
                                .send(BackendEvent::CoreStatus(self.machine.status.clone()));
                            self.execute_effects(effects).await;
                            "原端口恢复失败，正在重试启动内核。"
                        } else {
                            "未能切换端口，请检查配置和端口占用。"
                        };
                        self.emit.toast_formatted_error(
                            "修改代理端口失败",
                            format_text_error(summary, &err),
                        );
                        if let Some(c) = self.client.as_ref()
                            && let Ok(cfg) = c.configs().await
                        {
                            self.emit.send(BackendEvent::Config(cfg));
                        }
                    }
                }
            }
            UiCommand::SetAllowLan(v) => {
                let mut next = self.settings.clone();
                next.allow_lan = v;
                if self
                    .apply_settings_change(&next, self.streams.visibility())
                    .await
                {
                    self.settings = next;
                } else {
                    self.emit
                        .send(BackendEvent::Settings(Box::new(self.settings.clone())));
                    if let Some(c) = self.client.as_ref()
                        && let Ok(cfg) = c.configs().await
                    {
                        self.emit.send(BackendEvent::Config(cfg));
                    }
                }
            }
            UiCommand::SetSystemProxyBypass(raw_entries) => {
                let normalized = match validate_system_proxy_bypass_entries(&raw_entries) {
                    Ok(valid) => valid,
                    Err(err) => {
                        self.emit
                            .send(BackendEvent::Settings(Box::new(self.settings.clone())));
                        self.emit.toast_formatted_error(
                            "系统代理绕过列表格式无效",
                            format_text_error(&err.user_summary_zh(), &err.to_string()),
                        );
                        return;
                    }
                };
                if !edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                    next.system_proxy_bypass = normalized;
                }) {
                    return;
                }
                let effective = self.effective_sysproxy_bypass();
                let applied_async = self.sysproxy_coord.update_effective_bypass(
                    effective,
                    self.active_port.get(),
                    UpdateBypassOrigin::User,
                );
                if !applied_async {
                    if self.sysproxy_coord.latest_expected_enabled() {
                        self.emit
                            .toast(ToastLevel::Success, "系统代理绕过列表已是最新", None);
                    } else {
                        self.emit.toast(
                            ToastLevel::Success,
                            "已保存系统代理绕过列表",
                            Some("开启系统代理后生效。".into()),
                        );
                    }
                }
            }
            UiCommand::SetDnsStrategy(strategy) => {
                let mut next = self.settings.clone();
                next.dns_strategy = strategy;
                if self
                    .apply_settings_change(&next, self.streams.visibility())
                    .await
                {
                    self.settings = next;
                } else {
                    self.emit
                        .send(BackendEvent::Settings(Box::new(self.settings.clone())));
                }
            }
            UiCommand::SetIpv6(enabled) => {
                let mut next = self.settings.clone();
                next.ipv6 = enabled;
                if self
                    .apply_settings_change(&next, self.streams.visibility())
                    .await
                {
                    self.settings = next;
                } else {
                    self.emit
                        .send(BackendEvent::Settings(Box::new(self.settings.clone())));
                }
            }
            UiCommand::SetDnsMode(m) => {
                let mut next = self.settings.clone();
                next.dns_mode = m;
                if self
                    .apply_settings_change(&next, self.streams.visibility())
                    .await
                {
                    self.settings = next;
                } else {
                    self.emit
                        .send(BackendEvent::Settings(Box::new(self.settings.clone())));
                }
            }
            UiCommand::SetDnsUpstream(up) => {
                let mut next = self.settings.clone();
                next.dns_upstream = up;
                if self
                    .apply_settings_change(&next, self.streams.visibility())
                    .await
                {
                    self.settings = next;
                } else {
                    self.emit
                        .send(BackendEvent::Settings(Box::new(self.settings.clone())));
                }
            }
            UiCommand::SetLogLevel(level) => {
                if !edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                    next.log_level = level;
                }) {
                    return;
                }
                if let Some(c) = self.client.as_ref() {
                    if let Err(e) = c.set_log_level(level).await {
                        self.emit
                            .toast_formatted_error("切换日志级别失败", format_client_error(&e));
                    } else {
                        self.streams.reconcile(
                            Some(c),
                            self.machine.has_live_core(),
                            level,
                            &self.emit,
                        );
                    }
                }
            }
            UiCommand::SetLaunchAtLogin(enabled) => match set_launch_at_login(enabled) {
                Ok(()) => {
                    edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                        next.launch_at_login = enabled;
                    });
                }
                Err(e) => {
                    self.emit
                        .send(BackendEvent::Settings(Box::new(self.settings.clone())));
                    let formatted = format_login_item_error(&e);
                    self.emit.toast_with_detail(
                        ToastLevel::Info,
                        "无法修改登录项",
                        Some(formatted.summary),
                        formatted.detail,
                    );
                }
            },
            UiCommand::SetAutoCheckAppUpdate(enabled) => {
                if edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                    next.auto_check_app_update = enabled;
                }) {
                    self.app_updater.set_auto_check(enabled);
                }
            }
            UiCommand::CheckAppUpdate => {
                let _ = self
                    .step_app_update(AppUpdateEvent::CheckRequested { manual: true })
                    .await;
            }
            UiCommand::RestartToApplyAppUpdate => {}
            UiCommand::OpenAppReleasePage(url) => {
                if matches!(
                    self.app_updater.machine.status,
                    meowoo_model::AppUpdateStatus::ManualDownloadRequired { .. }
                ) {
                    let _ = self
                        .step_app_update(AppUpdateEvent::OpenManualDownloadRequested)
                        .await;
                } else if let Err(err) = open_external_url(&url) {
                    self.emit.toast_formatted_error(
                        "无法打开发布页",
                        format_text_error("无法调用系统浏览器打开发布页面，请手动访问。", &err),
                    );
                }
            }
            UiCommand::SetUpdateChannel(ch) => {
                if ch != self.settings.update_channel
                    && edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                        next.update_channel = ch;
                    })
                {
                    self.core_updates.checks = tokio::task::JoinSet::new();
                    self.core_updates.pending_upgrade_channel = None;
                    self.emit.send(BackendEvent::CoreUpdateChecking(false));
                    if !self.core_updates.downloads.is_empty() {
                        self.core_updates.downloads.shutdown().await;
                        self.handle_core_event(CoreEvent::UpgradeCanceled).await;
                        self.emit
                            .toast(ToastLevel::Info, "更新通道已切换，已取消原通道升级", None);
                    }
                }
            }
            UiCommand::CheckCoreUpdate => {
                if !self.core_updates.checks.is_empty() || !self.core_updates.downloads.is_empty() {
                    return;
                }
                let cur = self
                    .machine
                    .status
                    .running_version()
                    .unwrap_or("0.30.0")
                    .to_string();
                let ch = self.settings.update_channel;
                let port = self.active_port.get();
                let store = self.store.clone();
                let under_helper = self.machine.status.is_under_helper();
                self.emit.send(BackendEvent::CoreUpdateChecking(true));
                self.core_updates.checks.spawn(async move {
                    let active_sha = resolve_active_core_sha256(&store, &cur, under_helper).await;
                    ReleaseClient::new(Some(port))?
                        .check_update(&cur, active_sha.as_deref(), ch)
                        .await
                });
            }
            UiCommand::StartCoreUpgrade { version, channel } => {
                if self.helper.op_in_flight
                    || matches!(
                        self.app_updater.machine.status,
                        meowoo_model::AppUpdateStatus::Installing { .. }
                    )
                {
                    self.emit.toast(
                        ToastLevel::Info,
                        "请等待应用和特权助手就绪后再升级内核",
                        None,
                    );
                    return;
                }
                if channel != self.settings.update_channel {
                    self.emit
                        .toast(ToastLevel::Warning, "更新通道已改变，请重新检查更新", None);
                    return;
                }
                if !self.core_updates.downloads.is_empty() || !self.core_updates.checks.is_empty() {
                    return;
                }
                let effects = self.machine.step(CoreEvent::UpgradeRequested {
                    target_version: version.clone(),
                });
                if !matches!(effects.as_slice(), [CoreEffect::RunUpgrade { .. }]) {
                    self.emit
                        .toast(ToastLevel::Warning, "请等待内核运行后再升级", None);
                    return;
                }
                self.emit
                    .send(BackendEvent::CoreStatus(self.machine.status.clone()));
                self.core_updates.pending_upgrade_channel = None;
                self.core_updates.downloads.spawn(prepare_core_update(
                    self.store.clone(),
                    self.active_port.get(),
                    channel,
                    version,
                    self.shutdown.clone(),
                    Arc::clone(&self.emit),
                    self.internal_tx.clone(),
                ));
            }
            UiCommand::ReloadConfig => {
                let prev_hosts = self.system_hosts.clone();
                let prev_fp = self.system_hosts_fingerprint;
                self.reload_system_hosts_from_disk();
                let active_local_sync_id =
                    self.settings
                        .active_subscription_id
                        .as_deref()
                        .and_then(|active_id| {
                            self.settings.subscriptions.iter().find(|s| {
                                s.id == active_id && s.kind == SubscriptionKind::LocalFile
                            })
                        })
                        .filter(|sub| {
                            sub.has_local_source
                                || read_local_profile_source(&self.dirs, &sub.id).is_some()
                        })
                        .map(|sub| sub.id.clone());

                let reloaded = if let Some(sub_id) = active_local_sync_id {
                    self.sync_local_profile_from_source(&sub_id, LocalSyncTrigger::ReloadConfig)
                        .await
                } else {
                    let candidate = self.settings.clone();
                    if self
                        .apply_settings_change(&candidate, self.streams.visibility())
                        .await
                    {
                        self.emit.toast(ToastLevel::Success, "配置已重新载入", None);
                        true
                    } else {
                        false
                    }
                };
                if reloaded {
                    self.emit.send(BackendEvent::SystemHostsRuleCount(
                        self.system_hosts.routing_domains.len(),
                    ));
                    let effective = self.effective_sysproxy_bypass();
                    let _ = self.sysproxy_coord.update_effective_bypass(
                        effective,
                        self.active_port.get(),
                        UpdateBypassOrigin::SystemHostsSync,
                    );
                } else {
                    self.system_hosts = prev_hosts;
                    self.system_hosts_fingerprint = prev_fp;
                }
            }
            UiCommand::AddRemoteSubscription { name, url } => {
                let fetcher = match SubscriptionFetcher::new() {
                    Ok(f) => f,
                    Err(e) => {
                        let formatted = format_config_gen_error(&e);
                        let inline_err = formatted.summary.clone();
                        self.emit
                            .toast_formatted_error("初始化下载器失败", formatted);
                        self.emit.send(BackendEvent::SubscriptionImportFinished {
                            ok: false,
                            error: Some(inline_err),
                        });
                        return;
                    }
                };
                self.subscriptions
                    .start(SubscriptionRequest::Import, async move {
                        let result = fetcher.fetch(&url).await;
                        Download::Import { name, url, result }
                    });
            }
            UiCommand::AddLocalProfile { name, path } => {
                let (src, file_name, normalized, node_count) = match self
                    .read_and_validate_local_profile(&path, None, "本地配置校验失败（未保存）")
                    .await
                {
                    Ok(v) => v,
                    Err(inline_err) => {
                        self.emit.send(BackendEvent::SubscriptionImportFinished {
                            ok: false,
                            error: Some(inline_err),
                        });
                        return;
                    }
                };
                let id = next_subscription_id("local", &self.settings.subscriptions);
                let profile_path = self.dirs.profile_path(&id);
                if let Err(e) = atomic_write_private(&profile_path, normalized.as_bytes()) {
                    let formatted = format_io_error("保存本地配置文件", &e);
                    let inline_err = formatted.summary.clone();
                    self.emit
                        .toast_formatted_error("保存本地配置失败", formatted);
                    self.emit.send(BackendEvent::SubscriptionImportFinished {
                        ok: false,
                        error: Some(inline_err),
                    });
                    return;
                }
                if let Err(e) = write_local_profile_source(&self.dirs, &id, &src) {
                    let _ = std::fs::remove_file(&profile_path);
                    let formatted = format_io_error("记录本地源文件路径", &e);
                    let inline_err = formatted.summary.clone();
                    self.emit
                        .toast_formatted_error("记录本地源文件路径失败", formatted);
                    self.emit.send(BackendEvent::SubscriptionImportFinished {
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
                if self.commit_new_subscription(meta, true).await {
                    self.subscriptions.preserve_selection();
                }
                emit_traffic_accounting(
                    &mut self.accounting,
                    self.streams.is_main_visible(),
                    false,
                    &self.settings,
                    &self.emit,
                );
            }
            UiCommand::AddProxyLinks { name, content } => {
                let (normalized, node_count) = match self
                    .parse_and_validate_proxy_links(&content, None, "节点配置校验失败（未保存）")
                    .await
                {
                    Ok(v) => v,
                    Err(inline_err) => {
                        self.emit.send(BackendEvent::SubscriptionImportFinished {
                            ok: false,
                            error: Some(inline_err),
                        });
                        return;
                    }
                };
                let id = next_subscription_id("links", &self.settings.subscriptions);
                let profile_path = self.dirs.profile_path(&id);
                if let Err(e) = atomic_write_private(&profile_path, normalized.as_bytes()) {
                    let formatted = format_io_error("保存节点配置", &e);
                    let inline_err = formatted.summary.clone();
                    self.emit
                        .toast_formatted_error("保存节点配置失败", formatted);
                    self.emit.send(BackendEvent::SubscriptionImportFinished {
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
                if self.commit_new_subscription(meta, true).await {
                    self.subscriptions.preserve_selection();
                }
                emit_traffic_accounting(
                    &mut self.accounting,
                    self.streams.is_main_visible(),
                    false,
                    &self.settings,
                    &self.emit,
                );
            }
            UiCommand::SwitchSubscription(id) => {
                let prev_active = self.settings.active_subscription_id.clone();
                let candidate = read_profile(&self.dirs, &id);
                let validation = match candidate {
                    Ok(yaml) => {
                        validate_candidate_profile(
                            &self.dirs,
                            &self.store,
                            &self.settings,
                            self.active_port,
                            self.mode,
                            &yaml,
                            Some(&id),
                            &self.system_hosts,
                        )
                        .await
                    }
                    Err(reason) => Err(reason),
                };
                if let Err(err) = validation {
                    let sanitized = sanitize_validation_error(&err, &self.dirs);
                    self.emit.toast_formatted_error(
                        "切换订阅失败（配置无效）",
                        format_text_error("目标订阅配置校验未通过，已保留当前订阅。", &sanitized),
                    );
                    self.emit.send(BackendEvent::Subscriptions(
                        self.settings.subscriptions.clone(),
                        prev_active,
                    ));
                    return;
                }
                let mut next = self.settings.clone();
                next.active_subscription_id = Some(id);
                if self
                    .apply_settings_change_inner(&next, self.streams.visibility(), true)
                    .await
                    .is_some()
                {
                    self.settings = next;
                    self.subscriptions.preserve_selection();
                    self.emit.send(BackendEvent::Subscriptions(
                        self.settings.subscriptions.clone(),
                        self.settings.active_subscription_id.clone(),
                    ));
                    emit_traffic_accounting(
                        &mut self.accounting,
                        self.streams.is_main_visible(),
                        false,
                        &self.settings,
                        &self.emit,
                    );
                    self.emit.toast(ToastLevel::Success, "已切换订阅", None);
                } else {
                    self.emit.send(BackendEvent::Subscriptions(
                        self.settings.subscriptions.clone(),
                        prev_active,
                    ));
                }
            }
            UiCommand::RefreshSubscription(id) => {
                let Some(kind) = self
                    .settings
                    .subscriptions
                    .iter()
                    .find(|s| s.id == id)
                    .map(|s| s.kind)
                else {
                    self.emit.toast(ToastLevel::Error, "未找到对应订阅", None);
                    return;
                };
                if kind == SubscriptionKind::LocalFile {
                    self.sync_local_profile_from_source(&id, LocalSyncTrigger::RefreshCard)
                        .await;
                    return;
                }
                self.subscriptions.cancel_refresh(&id);
                let url = match meowoo_platform::keychain::load_async(
                    Arc::clone(&self.keychain),
                    format!("subscription:{id}"),
                )
                .await
                {
                    Ok(Some(url)) => url,
                    Ok(None) => {
                        self.emit
                            .toast(ToastLevel::Error, "钥匙串中未找到该订阅链接", None);
                        return;
                    }
                    Err(e) => {
                        self.emit
                            .toast_formatted_error("读取系统钥匙串失败", format_keychain_error(&e));
                        return;
                    }
                };
                let fetcher = match SubscriptionFetcher::new() {
                    Ok(f) => f,
                    Err(e) => {
                        self.emit
                            .toast_formatted_error("更新订阅失败", format_config_gen_error(&e));
                        return;
                    }
                };
                self.subscriptions
                    .start(SubscriptionRequest::Refresh(id.clone()), async move {
                        let result = fetcher.fetch(&url).await;
                        Download::Refresh { id, result }
                    });
            }
            UiCommand::LoadSubscriptionSource(id) => {
                let source = match self.settings.subscriptions.iter().find(|s| s.id == id) {
                    Some(sub) if sub.kind == SubscriptionKind::Remote => {
                        match meowoo_platform::keychain::load_async(
                            Arc::clone(&self.keychain),
                            format!("subscription:{id}"),
                        )
                        .await
                        {
                            Ok(url) => url,
                            Err(e) => {
                                self.emit.toast_formatted_error(
                                    "读取系统钥匙串失败",
                                    format_keychain_error(&e),
                                );
                                None
                            }
                        }
                    }
                    Some(sub) if sub.kind == SubscriptionKind::LocalFile => {
                        read_local_profile_source(&self.dirs, &id)
                            .map(|p| p.to_string_lossy().into_owned())
                    }
                    _ => None,
                };
                self.emit
                    .send(BackendEvent::SubscriptionSourceLoaded { id, source });
            }
            UiCommand::EditSubscription { id, name, source } => {
                let Some(existing) = self
                    .settings
                    .subscriptions
                    .iter()
                    .find(|s| s.id == id)
                    .cloned()
                else {
                    self.emit.toast(ToastLevel::Error, "未找到对应订阅", None);
                    self.emit.send(BackendEvent::SubscriptionEditFinished {
                        id,
                        ok: false,
                        error: Some("未找到对应订阅".into()),
                    });
                    return;
                };
                let new_name = name.trim().to_string();
                if new_name.is_empty() {
                    self.emit.toast(ToastLevel::Error, "请输入订阅名称", None);
                    self.emit.send(BackendEvent::SubscriptionEditFinished {
                        id,
                        ok: false,
                        error: Some("请输入订阅名称".into()),
                    });
                    return;
                }
                let new_source = source
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());

                self.subscriptions.cancel_edit(&id, &self.emit);

                let Some(src) = new_source else {
                    if existing.name == new_name {
                        self.emit.send(BackendEvent::SubscriptionEditFinished {
                            id,
                            ok: true,
                            error: None,
                        });
                        return;
                    }
                    if edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                        if let Some(sub) = next.subscriptions.iter_mut().find(|s| s.id == id) {
                            sub.name = new_name.clone();
                        }
                    }) {
                        self.emit.send(BackendEvent::Subscriptions(
                            self.settings.subscriptions.clone(),
                            self.settings.active_subscription_id.clone(),
                        ));
                        emit_traffic_accounting(
                            &mut self.accounting,
                            self.streams.is_main_visible(),
                            false,
                            &self.settings,
                            &self.emit,
                        );
                        self.emit.send(BackendEvent::SubscriptionEditFinished {
                            id,
                            ok: true,
                            error: None,
                        });
                        self.emit.toast(ToastLevel::Success, "已更新订阅名称", None);
                    } else {
                        self.emit.send(BackendEvent::SubscriptionEditFinished {
                            id,
                            ok: false,
                            error: Some("保存设置失败".into()),
                        });
                    }
                    return;
                };

                self.subscriptions.cancel_refresh(&id);
                self.subscriptions.cancel_usage(&id);

                let prev_was_remote = existing.kind == SubscriptionKind::Remote;
                match classify_subscription_source(&src) {
                    SubscriptionSourceInputKind::RemoteUrl => {
                        let fetcher = match SubscriptionFetcher::new() {
                            Ok(f) => f,
                            Err(e) => {
                                let formatted = format_config_gen_error(&e);
                                let inline_err = formatted.summary.clone();
                                self.emit
                                    .toast_formatted_error("初始化下载器失败", formatted);
                                self.emit.send(BackendEvent::SubscriptionEditFinished {
                                    id,
                                    ok: false,
                                    error: Some(inline_err),
                                });
                                return;
                            }
                        };
                        self.subscriptions.start(
                            SubscriptionRequest::Edit(id.clone()),
                            async move {
                                let result = fetcher.fetch(&src).await;
                                Download::Edit {
                                    id,
                                    name: new_name,
                                    url: src,
                                    result,
                                }
                            },
                        );
                    }
                    SubscriptionSourceInputKind::ProxyLinks => {
                        let (normalized, node_count) = match self
                            .parse_and_validate_proxy_links(
                                &src,
                                Some(&id),
                                "节点配置校验失败（已保留原订阅）",
                            )
                            .await
                        {
                            Ok(v) => v,
                            Err(inline_err) => {
                                self.emit.send(BackendEvent::SubscriptionEditFinished {
                                    id,
                                    ok: false,
                                    error: Some(inline_err),
                                });
                                return;
                            }
                        };
                        if self.machine.has_live_core()
                            && let Some(c) = self.client.as_ref()
                        {
                            let _ = self
                                .accounting
                                .sample_from_client(
                                    c,
                                    self.mode,
                                    &self.settings,
                                    unix_now(),
                                    ACCOUNTING_RPC_TIMEOUT,
                                )
                                .await;
                        }
                        let mut next = self.settings.clone();
                        let Some(sub) = next.subscriptions.iter_mut().find(|s| s.id == id) else {
                            return;
                        };
                        sub.name = new_name;
                        sub.kind = SubscriptionKind::LocalFile;
                        sub.source_label = format!("{node_count} 个导入节点");
                        sub.has_local_source = false;
                        sub.node_count = node_count;
                        sub.used_bytes = None;
                        sub.total_bytes = None;
                        sub.expire_date = None;
                        sub.userinfo_synced_at_unix = None;
                        sub.usage_sync_error = None;
                        sub.mark_updated("刚刚更新", unix_now());
                        if let Some(cfg) = next.usage_estimates.get_mut(&id) {
                            cfg.calibration = None;
                        }
                        if !self.commit_profile_refresh(&id, &normalized, next).await {
                            self.emit.send(BackendEvent::SubscriptionEditFinished {
                                id,
                                ok: false,
                                error: Some("保存或应用订阅配置失败".into()),
                            });
                            return;
                        }
                        if prev_was_remote {
                            remove_import_credential(&self.keychain, &id, &self.emit).await;
                        }
                        let _ = std::fs::remove_file(self.dirs.profile_source_path(&id));
                        self.accounting
                            .reset_subscription_calibration(&id, unix_now());
                        emit_traffic_accounting(
                            &mut self.accounting,
                            self.streams.is_main_visible(),
                            true,
                            &self.settings,
                            &self.emit,
                        );
                        self.emit.send(BackendEvent::SubscriptionEditFinished {
                            id,
                            ok: true,
                            error: None,
                        });
                        self.emit.toast(ToastLevel::Success, "订阅已更新", None);
                    }
                    SubscriptionSourceInputKind::LocalPath => {
                        let (src_path, file_name, normalized, node_count) = match self
                            .read_and_validate_local_profile(
                                &src,
                                Some(&id),
                                "本地配置校验失败（已保留原订阅）",
                            )
                            .await
                        {
                            Ok(v) => v,
                            Err(inline_err) => {
                                self.emit.send(BackendEvent::SubscriptionEditFinished {
                                    id,
                                    ok: false,
                                    error: Some(inline_err),
                                });
                                return;
                            }
                        };
                        if self.machine.has_live_core()
                            && let Some(c) = self.client.as_ref()
                        {
                            let _ = self
                                .accounting
                                .sample_from_client(
                                    c,
                                    self.mode,
                                    &self.settings,
                                    unix_now(),
                                    ACCOUNTING_RPC_TIMEOUT,
                                )
                                .await;
                        }
                        let prev_local_source = read_local_profile_source(&self.dirs, &id);
                        if let Err(e) = write_local_profile_source(&self.dirs, &id, &src_path) {
                            let formatted = format_io_error("记录本地源文件路径", &e);
                            let inline_err = formatted.summary.clone();
                            self.emit
                                .toast_formatted_error("记录本地源文件路径失败", formatted);
                            self.emit.send(BackendEvent::SubscriptionEditFinished {
                                id,
                                ok: false,
                                error: Some(inline_err),
                            });
                            return;
                        }
                        let mut next = self.settings.clone();
                        let Some(sub) = next.subscriptions.iter_mut().find(|s| s.id == id) else {
                            return;
                        };
                        sub.name = new_name;
                        sub.kind = SubscriptionKind::LocalFile;
                        sub.source_label = file_name;
                        sub.has_local_source = true;
                        sub.node_count = node_count;
                        sub.used_bytes = None;
                        sub.total_bytes = None;
                        sub.expire_date = None;
                        sub.userinfo_synced_at_unix = None;
                        sub.usage_sync_error = None;
                        sub.mark_updated("刚刚同步", unix_now());
                        if let Some(cfg) = next.usage_estimates.get_mut(&id) {
                            cfg.calibration = None;
                        }
                        if !self.commit_profile_refresh(&id, &normalized, next).await {
                            match prev_local_source {
                                Some(prev_path) => {
                                    let _ = write_local_profile_source(&self.dirs, &id, &prev_path);
                                }
                                None => {
                                    let _ =
                                        std::fs::remove_file(self.dirs.profile_source_path(&id));
                                }
                            }
                            self.emit.send(BackendEvent::SubscriptionEditFinished {
                                id,
                                ok: false,
                                error: Some("保存或应用订阅配置失败".into()),
                            });
                            return;
                        }
                        if prev_was_remote {
                            remove_import_credential(&self.keychain, &id, &self.emit).await;
                        }
                        self.accounting
                            .reset_subscription_calibration(&id, unix_now());
                        emit_traffic_accounting(
                            &mut self.accounting,
                            self.streams.is_main_visible(),
                            true,
                            &self.settings,
                            &self.emit,
                        );
                        self.emit.send(BackendEvent::SubscriptionEditFinished {
                            id,
                            ok: true,
                            error: None,
                        });
                        self.emit.toast(ToastLevel::Success, "订阅已更新", None);
                    }
                }
            }
            UiCommand::DeleteSubscription(id) => {
                let Some(sub) = self.settings.subscriptions.iter().find(|sub| sub.id == id) else {
                    self.emit
                        .send(BackendEvent::Settings(Box::new(self.settings.clone())));
                    return;
                };
                let remote = sub.kind == SubscriptionKind::Remote;
                let was_active =
                    self.settings.active_subscription_id.as_deref() == Some(id.as_str());
                let mut next = self.settings.clone();
                next.subscriptions.retain(|s| s.id != id);
                next.remove_subscription_state(&id);
                let committed = if was_active {
                    next.active_subscription_id = next.subscriptions.first().map(|s| s.id.clone());
                    self.apply_settings_change_inner(&next, self.streams.visibility(), true)
                        .await
                        .is_some()
                } else {
                    save_or_notify(&self.dirs, &next, &self.emit)
                };
                if !committed {
                    self.emit
                        .send(BackendEvent::Settings(Box::new(self.settings.clone())));
                    self.emit.send(BackendEvent::Subscriptions(
                        self.settings.subscriptions.clone(),
                        self.settings.active_subscription_id.clone(),
                    ));
                    return;
                }
                self.settings = next;
                if !was_active {
                    self.emit
                        .send(BackendEvent::Settings(Box::new(self.settings.clone())));
                }
                if was_active {
                    self.subscriptions.preserve_selection();
                }
                self.subscriptions.cancel_edit(&id, &self.emit);
                self.subscriptions.cancel_refresh(&id);
                self.subscriptions.cancel_usage(&id);
                self.accounting.remove_subscription(&id, unix_now());
                let mut cleanup_failed = remote
                    && meowoo_platform::keychain::delete_async(
                        Arc::clone(&self.keychain),
                        format!("subscription:{id}"),
                    )
                    .await
                    .is_err();
                for path in [
                    self.dirs.profile_path(&id),
                    self.dirs.profile_source_path(&id),
                ] {
                    if let Err(err) = std::fs::remove_file(path) {
                        cleanup_failed |= err.kind() != std::io::ErrorKind::NotFound;
                    }
                }
                self.emit.send(BackendEvent::Subscriptions(
                    self.settings.subscriptions.clone(),
                    self.settings.active_subscription_id.clone(),
                ));
                emit_traffic_accounting(
                    &mut self.accounting,
                    self.streams.is_main_visible(),
                    false,
                    &self.settings,
                    &self.emit,
                );
                if cleanup_failed {
                    self.emit.toast(
                        ToastLevel::Warning,
                        "订阅已移除，部分本地文件或钥匙串记录未能清理",
                        None,
                    );
                } else {
                    self.emit.toast(ToastLevel::Success, "已删除订阅", None);
                }
            }
            UiCommand::ConfigureSubscriptionUsage {
                subscription_id,
                config,
            } => {
                let sub_id = subscription_id.trim();
                if sub_id.is_empty() {
                    self.emit.toast(ToastLevel::Error, "无效的订阅标识", None);
                    return;
                }
                self.accounting
                    .configure_subscription(sub_id, config, unix_now());
                self.refresh_usage(UsageRefresh::Snapshot);
            }
            UiCommand::CalibrateSubscriptionUsage {
                subscription_id,
                used_bytes,
            } => {
                let sub_id = subscription_id.trim();
                if sub_id.is_empty() {
                    self.emit.toast(ToastLevel::Error, "无效的订阅标识", None);
                    return;
                }
                // Drain any pending /connections delta before anchoring calibration so traffic that
                // occurred prior to calibration is never attributed to `delta_since_calibration_bytes`.
                if self.machine.has_live_core()
                    && let Some(c) = self.client.as_ref()
                {
                    let _ = self
                        .accounting
                        .sample_from_client(
                            c,
                            self.mode,
                            &self.settings,
                            unix_now(),
                            ACCOUNTING_RPC_TIMEOUT,
                        )
                        .await;
                }
                let now = unix_now();
                if self
                    .settings
                    .usage_estimates
                    .get(sub_id)
                    .is_some_and(|cfg| cfg.calibration.is_some())
                    && !edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                        if let Some(cfg) = next.usage_estimates.get_mut(sub_id) {
                            cfg.calibration = None;
                        }
                    })
                {
                    return;
                }
                self.subscriptions.cancel_usage(sub_id);
                self.accounting
                    .calibrate_subscription(sub_id, used_bytes, now);
                self.refresh_usage(UsageRefresh::Snapshot);
            }
            UiCommand::SyncSubscriptionUsage(id) => {
                let sub_id = id.trim().to_string();
                if sub_id.is_empty() {
                    self.emit.toast(ToastLevel::Error, "无效的订阅标识", None);
                    return;
                }
                let Some(sub_kind) = self
                    .settings
                    .subscriptions
                    .iter()
                    .find(|s| s.id == sub_id)
                    .map(|sub| sub.kind)
                else {
                    self.emit.toast(ToastLevel::Error, "未找到对应订阅", None);
                    return;
                };
                if sub_kind != SubscriptionKind::Remote {
                    self.emit.toast(
                        ToastLevel::Error,
                        "本地配置不支持远端流量同步",
                        Some("请在输入框填写当前已用 GB 后手动校准。".into()),
                    );
                    return;
                }

                self.subscriptions.cancel_usage(&sub_id);
                // Drain pending /connections delta first so pre-sync traffic is attributed cleanly.
                if self.machine.has_live_core()
                    && let Some(c) = self.client.as_ref()
                {
                    let _ = self
                        .accounting
                        .sample_from_client(
                            c,
                            self.mode,
                            &self.settings,
                            unix_now(),
                            ACCOUNTING_RPC_TIMEOUT,
                        )
                        .await;
                }
                let now = unix_now();

                let url = match meowoo_platform::keychain::load_async(
                    Arc::clone(&self.keychain),
                    format!("subscription:{sub_id}"),
                )
                .await
                {
                    Ok(Some(url)) => url,
                    Ok(None) => {
                        if !degrade_subscription_usage_to_local(
                            &sub_id,
                            "未找到订阅链接",
                            &mut self.settings,
                            &mut self.accounting,
                            now,
                            &self.dirs,
                            &self.emit,
                        ) {
                            return;
                        }
                        self.emit.toast(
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
                            &mut self.settings,
                            &mut self.accounting,
                            now,
                            &self.dirs,
                            &self.emit,
                        ) {
                            return;
                        }
                        self.emit.toast_formatted_error(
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
                            &mut self.settings,
                            &mut self.accounting,
                            now,
                            &self.dirs,
                            &self.emit,
                        ) {
                            return;
                        }
                        self.emit
                            .toast_formatted_error("订阅用量同步失败，已转为本地估算", formatted);
                        return;
                    }
                };

                self.subscriptions
                    .start(SubscriptionRequest::Usage(sub_id.clone()), async move {
                        let result = fetcher.fetch_userinfo(&url).await;
                        Download::Usage { id: sub_id, result }
                    });
            }
            UiCommand::RetryCore => {
                let fx = self.machine.step(CoreEvent::RetryRequested);
                self.emit
                    .send(BackendEvent::CoreStatus(self.machine.status.clone()));
                self.execute_effects(fx).await;
            }
            UiCommand::OpenLogFolder => open_directory(&self.dirs.logs_dir),
            UiCommand::RevealConfigFile => reveal_in_file_manager(&self.dirs.config_yaml),
            UiCommand::SaveSettings(next) => {
                if next.manual_exit_check
                    && !self.settings.manual_exit_check
                    && let Some(token) = self.streams.exit_probe.take()
                {
                    token.cancel();
                }
                edit_settings(&self.dirs, &mut self.settings, &self.emit, |new| {
                    new.theme = next.theme;
                    new.privacy_mode = next.privacy_mode;
                    new.manual_exit_check = next.manual_exit_check;
                    new.window_material = next.window_material;
                    usage_alerts::apply_preferences(new, next.usage_estimates);
                    new.proxy_group_orders = next.proxy_group_orders;
                    new.node_favorites = next.node_favorites;
                    new.prune_orphaned_subscription_state();
                });
            }
            UiCommand::SetUiVisibility {
                main_visible,
                popover_visible,
            } => {
                let core_live = self.machine.has_live_core();
                let transition = self.streams.set_visibility(
                    UiVisibility {
                        main_visible,
                        popover_visible,
                    },
                    self.client.as_ref(),
                    core_live,
                    self.settings.log_level,
                    &self.emit,
                );
                if transition.main_became_visible {
                    if core_live && let Some(c) = self.client.clone() {
                        let _ = self
                            .accounting
                            .sample_from_client(
                                &c,
                                self.mode,
                                &self.settings,
                                unix_now(),
                                ACCOUNTING_RPC_TIMEOUT,
                            )
                            .await;
                        let need_initial_probes =
                            !self.streams.full_bootstrap_done.load(Ordering::Acquire);
                        let cancel = self.streams.begin_bootstrap();
                        let done = Arc::clone(&self.streams.full_bootstrap_done);
                        let emit_c = Arc::clone(&self.emit);
                        tokio::spawn(async move {
                            bootstrap_main_visible_state(
                                &c,
                                &emit_c,
                                need_initial_probes,
                                cancel,
                                done,
                            )
                            .await;
                        });
                    }
                    self.refresh_usage(UsageRefresh::Snapshot);
                } else if transition.popover_became_visible_alone
                    && core_live
                    && let Some(c) = self.client.clone()
                {
                    let emit_c = Arc::clone(&self.emit);
                    let shutdown = self.shutdown.clone();
                    tokio::spawn(async move {
                        let res = tokio::select! {
                            biased;
                            _ = shutdown.cancelled() => return,
                            res = c.proxies() => res,
                        };
                        if let Ok(proxies) = res {
                            emit_c.send(BackendEvent::Proxies(proxies));
                        }
                    });
                }
            }
            UiCommand::WindowPage(_) | UiCommand::Quit => {}
        }
    }
}

async fn refresh_all_rule_providers_concurrent(
    client: CoreClient,
    cancel: CancellationToken,
    emit: Arc<Emitter>,
) {
    let rp = match tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        res = client.rule_providers() => res,
    } {
        Ok(rp) => rp,
        Err(e) => {
            emit.toast_formatted_error("读取规则集失败", format_client_error(&e));
            return;
        }
    };

    let total = rp.providers.len();
    let sem = Arc::new(tokio::sync::Semaphore::new(
        RULE_PROVIDER_REFRESH_CONCURRENCY,
    ));
    let mut set: tokio::task::JoinSet<Option<String>> = tokio::task::JoinSet::new();
    for name in rp.providers.into_keys() {
        let c = client.clone();
        let sem = Arc::clone(&sem);
        let cancel_c = cancel.clone();
        set.spawn(async move {
            let permit = tokio::select! {
                biased;
                _ = cancel_c.cancelled() => return None,
                permit = sem.acquire_owned() => permit.ok()?,
            };
            let res = tokio::select! {
                biased;
                _ = cancel_c.cancelled() => {
                    drop(permit);
                    return None;
                }
                res = c.refresh_rule_provider(&name) => res,
            };
            drop(permit);
            res.err().map(|e| format!("{name}: {e}"))
        });
    }

    let mut failed = Vec::new();
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                set.abort_all();
                return;
            }
            maybe_res = set.join_next() => {
                match maybe_res {
                    Some(Ok(Some(err))) => failed.push(err),
                    Some(Ok(None)) => {}
                    Some(Err(join_err)) => failed.push(join_err.to_string()),
                    None => break,
                }
            }
        }
    }

    if cancel.is_cancelled() {
        return;
    }
    if let Ok(updated) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        res = client.rule_providers() => res,
    } {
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

fn effective_settings(settings: &AppSettings, active_port: Port) -> AppSettings {
    let mut eff = settings.clone();
    eff.mixed_port = active_port;
    eff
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

fn persist_session_outbound_mode(
    settings: &mut AppSettings,
    mode: OutboundMode,
    dirs: &AppDirs,
    emit: &Emitter,
) {
    let desired = Some(mode);
    if settings.last_session_outbound_mode != desired {
        let previous = settings.last_session_outbound_mode;
        settings.last_session_outbound_mode = desired;
        if !save_or_notify(dirs, settings, emit) {
            settings.last_session_outbound_mode = previous;
        }
    }
}

async fn close_connections(client: CoreClient, ids: Vec<String>, emit: Arc<Emitter>) {
    let mut tasks = tokio::task::JoinSet::new();
    let mut failed = None;
    let mut ids = ids.into_iter().filter(|id| !id.is_empty());
    loop {
        while tasks.len() < 8 {
            let Some(id) = ids.next() else { break };
            let c = client.clone();
            tasks.spawn(async move { c.close_connection(&id).await });
        }
        match tasks.join_next().await {
            None => break,
            Some(Ok(Err(e))) => failed = Some(e),
            _ => {}
        }
    }
    if let Some(e) = failed {
        emit.toast_formatted_error("部分连接已结束或断开失败", format_client_error(&e));
    }
    if let Ok(snapshot) = client.connections().await {
        emit.send(BackendEvent::Connections(snapshot));
    }
}

async fn diagnose_site(
    client: CoreClient,
    port: u16,
    mut report: meowoo_model::diagnosis::SiteDiagnosis,
) -> meowoo_model::diagnosis::SiteDiagnosis {
    use meowoo_model::diagnosis::hostname;
    let Some(host) = hostname(&report.domain) else {
        return report;
    };
    let before = tokio::time::timeout(Duration::from_millis(500), client.connections())
        .await
        .ok()
        .and_then(Result::ok);
    let check = async {
        let started = std::time::Instant::now();
        let result = meowoo_platform::exit_ip::check_site(port, &host).await;
        (result, started.elapsed().as_millis() as u64)
    };
    let probe = async {
        tokio::join!(
            check,
            tokio::time::timeout(Duration::from_secs(5), client.dns_query(&host))
        )
    };
    tokio::pin!(probe);
    let observe = async {
        let before = before?;
        let known: std::collections::HashSet<_> =
            before.connections.into_iter().map(|c| c.id).collect();
        for _ in 0..12 {
            tokio::time::sleep(Duration::from_millis(75)).await;
            let snapshot = client.connections().await.ok()?;
            if let Some(conn) = snapshot.connections.into_iter().find(|c| {
                !known.contains(&c.id)
                    && c.metadata.display_host().eq_ignore_ascii_case(&host)
                    && c.metadata.destination_port == 443
            }) {
                return Some(conn);
            }
        }
        None
    };
    let ((result, elapsed), dns) = tokio::select! {
        completed=&mut probe=>completed,
        hit=observe=>{
            if let Some(conn)=hit {
                report.rule=Some(conn.display_rule());
                report.chains=conn.chains;
            }
            probe.await
        }
    };
    report.result = result;
    report.elapsed_ms = elapsed;
    report.dns = dns.ok().and_then(Result::ok);
    report
}

fn spawn_exit_ip_refresh(
    port: u16,
    shutdown: CancellationToken,
    emit: &Arc<Emitter>,
    running: bool,
) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let request = NEXT.fetch_add(1, Ordering::Relaxed);
    emit.send(BackendEvent::ExitChecking(request));
    let emit_c = Arc::clone(emit);
    tokio::spawn(async move {
        let exit = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return,
            exit = async {if running {lookup_exit_ip(port).await} else {None}} => exit,
        };
        let (ip, location, country) = exit
            .map(|info| (Some(info.ip), info.location_label, info.country_code))
            .unwrap_or_default();
        emit_c.send(BackendEvent::ExitIp {
            request,
            checked_at: unix_now(),
            ip,
            location,
            country,
        });
    });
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
mod tests;
