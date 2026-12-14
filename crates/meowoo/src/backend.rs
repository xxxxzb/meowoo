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
    SubscriptionKind, SubscriptionMeta, SubscriptionSourceInputKind, SystemProxyState,
    SystemProxyTakeoverPrompt, ToastLevel, ToastNotice, TunStatus, UiCommand, UpdateChannel,
    UpgradeStage, classify_subscription_source,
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

mod app_update;
mod core_update;
mod helper;
mod settings;
mod streams;
mod subscriptions;
mod supervisor;
mod sysproxy;

use app_update::*;
use core_update::*;
use helper::*;
use settings::*;
use streams::*;
use subscriptions::*;
use supervisor::*;
use sysproxy::*;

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

/// Async hook invoked right before `RestartToApplyAppUpdate` tears down and spawns the detached
/// `--apply-app-update` helper, allowing the resident daemon to broadcast `IpcMessage::Shutdown`
/// over `ui.sock` and wait for active `meowoo-window` processes to exit cleanly.
pub type ResumeWindows = Box<dyn FnOnce() + Send>;
pub type BeforeAppUpdateHandoff = Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ResumeWindows> + Send>>
        + Send
        + Sync,
>;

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
    let mut subscriptions = SubscriptionJobs::default();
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
    sysproxy_coord.restore_when_ready = settings.last_session_sysproxy_enabled == Some(true)
        || sysproxy_coord.known_state().is_ours();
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
    let shutdown = subscriptions.shutdown.clone();
    for cmd in initial_cmds {
        if matches!(cmd, UiCommand::Quit) {
            shutdown.cancel();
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
                    shutdown.cancel();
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
            machine.has_live_core(),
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
        sysproxy_coord
            .reconcile_core(&machine.status, active_port.get(), &emit)
            .await;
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
                    if !is_visibility_cmd {
                        streams.cancel_bootstrap();
                    }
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
                        &mut subscriptions,
                        &emit,
                    ).await;
                    sync_streams_taking_over(
                        &mut streams,
                        &sysproxy_coord,
                        &helper,
                        client.as_ref(),
                        &machine,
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
                        machine.has_live_core(),
                        active_core_pid(managed_core.as_ref(), &helper),
                        &streams,
                        &mut last_emitted_memory,
                        &emit,
                    );
                }
            }
            Some(result) = subscriptions.tasks.join_next_with_id() => {
                if let Some(download) = subscriptions.complete(result, &emit) {
                    streams.cancel_bootstrap();
                    finish_subscription(
                        download, &dirs, &store, &keychain, &mut settings, active_port, mode,
                        &machine, &mut helper, &client, &streams, &mut accounting,
                        &mut delay_cancel, &emit,
                    ).await;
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
                handle_core_upgrade_download_result(
                    result,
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
            }
            Some(done) = sysproxy_coord.done_rx.recv() => {
                sysproxy_coord.finish_task(done, &mut settings, &dirs, &emit);
                sync_streams_taking_over(
                    &mut streams,
                    &sysproxy_coord,
                    &helper,
                    client.as_ref(),
                    &machine,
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
                sync_streams_taking_over(
                    &mut streams,
                    &sysproxy_coord,
                    &helper,
                    client.as_ref(),
                    &machine,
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
                        machine.has_live_core(),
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
                        machine.has_live_core(),
                        active_core_pid(managed_core.as_ref(), &helper),
                        &streams,
                        &mut last_emitted_memory,
                        &emit,
                    );
                }
            }
            _ = helper_supervise_ticker.tick(), if (machine.status.is_under_helper() || machine.is_pre_swap_under_helper()) && !helper.op_in_flight => {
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
                            machine.has_live_core(),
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
                    machine.has_live_core(),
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
                    machine.has_live_core(),
                    active_core_pid(managed_core.as_ref(), &helper),
                    &streams,
                    &mut last_emitted_memory,
                    &emit,
                );
            }
            _ = snapshot_ticker.tick(), if streams.is_main_visible() && machine.has_live_core() => {
                if let Some(c) = client.as_ref() {
                    streams.poll_snapshots(c);
                }
            }
            Some(result) = streams.snapshots.join_next() => {
                if let Ok(events) = result && streams.is_main_visible() && machine.has_live_core() {
                    for event in events {
                        emit.send(event);
                    }
                }
            }
            _ = accounting_poll_ticker.tick(), if machine.has_live_core() => {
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
                streams.reconcile(
                    client.as_ref(),
                    machine.has_live_core(),
                    settings.log_level,
                    &emit,
                );
                if streams.is_main_visible() {
                    sample_and_emit_memory(
                        machine.has_live_core(),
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
                sync_streams_taking_over(
                    &mut streams,
                    &sysproxy_coord,
                    &helper,
                    client.as_ref(),
                    &machine,
                    settings.log_level,
                    &emit,
                );
                if streams.is_main_visible() {
                    sample_and_emit_memory(
                        machine.has_live_core(),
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

    streams.cancel_bootstrap();
    drop(subscriptions);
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

fn sync_streams_taking_over<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
>(
    streams: &mut StreamSupervisor,
    sysproxy_coord: &SysproxyCoordinator<B>,
    helper: &HelperBridge<H>,
    client: Option<&CoreClient>,
    machine: &CoreMachine,
    log_level: meowoo_model::LogLevel,
    emit: &Arc<Emitter>,
) {
    streams.set_taking_over(
        sysproxy_coord.known_state().is_ours() || helper.tun_status.is_active(),
        client,
        machine.has_live_core(),
        log_level,
        emit,
    );
}

#[allow(clippy::too_many_arguments)]
async fn handle_core_upgrade_download_result<H: HelperServiceInstaller + 'static>(
    result: Result<Result<PreparedCore, String>, tokio::task::JoinError>,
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
    let prepared = result
        .map_err(|err| err.to_string())
        .and_then(|result| result);
    match prepared {
        Ok(prepared)
            if prepared.channel == settings.update_channel
                && matches!(machine.status, CoreStatus::Upgrading { .. }) =>
        {
            let eff = effective_settings(settings, active_port);
            run_upgrade_flow(
                dirs,
                store,
                &eff,
                mode,
                prepared,
                emit,
                machine,
                managed_core,
                helper,
                client,
                streams,
                accounting,
                internal_tx,
            )
            .await;
        }
        result => {
            let reason = result
                .err()
                .unwrap_or_else(|| "内核或更新通道已改变，请重新检查更新".into());
            let fx = machine.step(CoreEvent::UpgradeAborted {
                reason: reason.clone(),
            });
            emit.send(BackendEvent::CoreStatus(machine.status.clone()));
            if fx.is_empty() {
                emit.toast_formatted_error(
                    "内核升级未执行",
                    format_text_error("内核升级准备失败，请展开详情查看原因。", &reason),
                );
            } else {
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
            }
            streams.reconcile(
                client.as_ref(),
                machine.has_live_core(),
                settings.log_level,
                emit,
            );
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
    subscriptions: &mut SubscriptionJobs,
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
            let intended = sysproxy_coord.toggle_for_core(
                machine.status.is_running(),
                active_port.get(),
                emit,
            );
            persist_session_proxy_expectation_value(settings, intended, dirs, emit);
        }
        UiCommand::ForceTakeoverSystemProxy => {
            if !machine.status.is_running() {
                emit.toast(ToastLevel::Warning, "请等待内核运行后再接管系统代理", None);
                return;
            }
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
            if !machine.status.is_running() {
                emit.send(BackendEvent::Settings(Box::new(settings.clone())));
                emit.toast(ToastLevel::Warning, "请等待内核运行后再切换端口", None);
                return;
            }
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
                    let proxy_updated = sysproxy_coord
                        .settle_for_port_change(old_port.get(), new_port.get(), emit)
                        .await;
                    if let Some(c) = client.as_ref() {
                        if let Ok(cfg) = c.configs().await {
                            emit.send(BackendEvent::Config(cfg));
                        }
                        let _ =
                            refresh_snapshots_for_visibility(c, streams.visibility(), emit).await;
                    }
                    if saved && proxy_updated && !outcome.tun_degraded {
                        emit.toast(
                            ToastLevel::Success,
                            format!("代理端口已切换为 {}", new_port.get()),
                            None,
                        );
                    }
                }
                Err(err) => {
                    emit.send(BackendEvent::Settings(Box::new(settings.clone())));
                    let summary = if client.is_none() {
                        sysproxy_coord.suspend(old_port.get(), emit).await;
                        let effects = machine.step(CoreEvent::ProcessExited {
                            code: None,
                            reason: err.clone(),
                        });
                        emit.send(BackendEvent::CoreStatus(machine.status.clone()));
                        execute_effects(
                            effects,
                            dirs,
                            store,
                            &effective_settings(settings, old_port),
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
                        "原端口恢复失败，正在重试启动内核。"
                    } else {
                        "未能切换端口，请检查配置和端口占用。"
                    };
                    emit.toast_formatted_error(
                        "修改代理端口失败",
                        format_text_error(summary, &err),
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
                    streams.reconcile(Some(c), machine.has_live_core(), level, emit);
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
                    let fx = machine.step(CoreEvent::UpgradeCanceled);
                    emit.send(BackendEvent::CoreStatus(machine.status.clone()));
                    if !fx.is_empty() {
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
                    streams.reconcile(
                        client.as_ref(),
                        machine.has_live_core(),
                        settings.log_level,
                        emit,
                    );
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
            let effects = machine.step(CoreEvent::UpgradeRequested {
                target_version: version.clone(),
            });
            if !matches!(effects.as_slice(), [CoreEffect::RunUpgrade { .. }]) {
                emit.toast(ToastLevel::Warning, "请等待内核运行后再升级", None);
                return;
            }
            emit.send(BackendEvent::CoreStatus(machine.status.clone()));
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
                internal_tx.clone(),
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
            subscriptions.start(SubscriptionRequest::Import, async move {
                let result = fetcher.fetch(&url).await;
                Download::Import { name, url, result }
            });
        }
        UiCommand::AddLocalProfile { name, path } => {
            let add_ctx = ProfileValidationCtx {
                dirs,
                store,
                settings,
                active_port: *active_port,
                mode: *mode,
                overlay: None,
                emit,
            };
            let (src, file_name, normalized, node_count) =
                match read_and_validate_local_profile(&path, add_ctx, "本地配置校验失败（未保存）")
                    .await
                {
                    Ok(v) => v,
                    Err(inline_err) => {
                        emit.send(BackendEvent::SubscriptionImportFinished {
                            ok: false,
                            error: Some(inline_err),
                        });
                        return;
                    }
                };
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
            if commit_new_subscription(
                meta,
                true,
                accounting,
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
            .await
            {
                subscriptions.preserve_selection();
            }
            emit_traffic_accounting(accounting, streams.is_main_visible(), false, settings, emit);
        }
        UiCommand::AddProxyLinks { name, content } => {
            let add_ctx = ProfileValidationCtx {
                dirs,
                store,
                settings,
                active_port: *active_port,
                mode: *mode,
                overlay: None,
                emit,
            };
            let (normalized, node_count) = match parse_and_validate_proxy_links(
                &content,
                add_ctx,
                "节点配置校验失败（未保存）",
            )
            .await
            {
                Ok(v) => v,
                Err(inline_err) => {
                    emit.send(BackendEvent::SubscriptionImportFinished {
                        ok: false,
                        error: Some(inline_err),
                    });
                    return;
                }
            };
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
            if commit_new_subscription(
                meta,
                true,
                accounting,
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
            .await
            {
                subscriptions.preserve_selection();
            }
            emit_traffic_accounting(accounting, streams.is_main_visible(), false, settings, emit);
        }
        UiCommand::SwitchSubscription(id) => {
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
            let mut next = settings.clone();
            next.active_subscription_id = Some(id);
            if apply_settings_change_inner(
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
                Some((accounting, settings)),
            )
            .await
            .is_some()
            {
                *settings = next;
                subscriptions.preserve_selection();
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
            subscriptions.cancel_refresh(&id);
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
            subscriptions.start(SubscriptionRequest::Refresh(id.clone()), async move {
                let result = fetcher.fetch(&url).await;
                Download::Refresh { id, result }
            });
        }
        UiCommand::LoadSubscriptionSource(id) => {
            let source = match settings.subscriptions.iter().find(|s| s.id == id) {
                Some(sub) if sub.kind == SubscriptionKind::Remote => {
                    match keychain.load(&format!("subscription:{id}")) {
                        Ok(url) => url,
                        Err(e) => {
                            emit.toast_formatted_error(
                                "读取系统钥匙串失败",
                                format_keychain_error(&e),
                            );
                            None
                        }
                    }
                }
                Some(sub) if sub.kind == SubscriptionKind::LocalFile => {
                    read_local_profile_source(dirs, &id).map(|p| p.to_string_lossy().into_owned())
                }
                _ => None,
            };
            emit.send(BackendEvent::SubscriptionSourceLoaded { id, source });
        }
        UiCommand::EditSubscription { id, name, source } => {
            let Some(existing) = settings.subscriptions.iter().find(|s| s.id == id).cloned() else {
                emit.toast(ToastLevel::Error, "未找到对应订阅", None);
                emit.send(BackendEvent::SubscriptionEditFinished {
                    id,
                    ok: false,
                    error: Some("未找到对应订阅".into()),
                });
                return;
            };
            let new_name = name.trim().to_string();
            if new_name.is_empty() {
                emit.toast(ToastLevel::Error, "请输入订阅名称", None);
                emit.send(BackendEvent::SubscriptionEditFinished {
                    id,
                    ok: false,
                    error: Some("请输入订阅名称".into()),
                });
                return;
            }
            let new_source = source
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

            subscriptions.cancel_edit(&id, emit);

            let Some(src) = new_source else {
                if existing.name == new_name {
                    emit.send(BackendEvent::SubscriptionEditFinished {
                        id,
                        ok: true,
                        error: None,
                    });
                    return;
                }
                if edit_settings(dirs, settings, emit, |next| {
                    if let Some(sub) = next.subscriptions.iter_mut().find(|s| s.id == id) {
                        sub.name = new_name.clone();
                    }
                }) {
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
                    emit.send(BackendEvent::SubscriptionEditFinished {
                        id,
                        ok: true,
                        error: None,
                    });
                    emit.toast(ToastLevel::Success, "已更新订阅名称", None);
                } else {
                    emit.send(BackendEvent::SubscriptionEditFinished {
                        id,
                        ok: false,
                        error: Some("保存设置失败".into()),
                    });
                }
                return;
            };

            subscriptions.cancel_refresh(&id);
            subscriptions.cancel_usage(&id);

            let prev_was_remote = existing.kind == SubscriptionKind::Remote;
            let overlay = settings.rule_overlay_for(Some(&id)).cloned();
            let edit_ctx = ProfileValidationCtx {
                dirs,
                store,
                settings,
                active_port: *active_port,
                mode: *mode,
                overlay: overlay.as_ref(),
                emit,
            };
            match classify_subscription_source(&src) {
                SubscriptionSourceInputKind::RemoteUrl => {
                    let fetcher = match SubscriptionFetcher::new() {
                        Ok(f) => f,
                        Err(e) => {
                            let formatted = format_config_gen_error(&e);
                            let inline_err = formatted.summary.clone();
                            emit.toast_formatted_error("初始化下载器失败", formatted);
                            emit.send(BackendEvent::SubscriptionEditFinished {
                                id,
                                ok: false,
                                error: Some(inline_err),
                            });
                            return;
                        }
                    };
                    subscriptions.start(SubscriptionRequest::Edit(id.clone()), async move {
                        let result = fetcher.fetch(&src).await;
                        Download::Edit {
                            id,
                            name: new_name,
                            url: src,
                            result,
                        }
                    });
                }
                SubscriptionSourceInputKind::ProxyLinks => {
                    let (normalized, node_count) = match parse_and_validate_proxy_links(
                        &src,
                        edit_ctx,
                        "节点配置校验失败（已保留原订阅）",
                    )
                    .await
                    {
                        Ok(v) => v,
                        Err(inline_err) => {
                            emit.send(BackendEvent::SubscriptionEditFinished {
                                id,
                                ok: false,
                                error: Some(inline_err),
                            });
                            return;
                        }
                    };
                    if machine.has_live_core()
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
                    let mut next = settings.clone();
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
                    if !commit_profile_refresh(
                        &id,
                        &normalized,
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
                        emit.send(BackendEvent::SubscriptionEditFinished {
                            id,
                            ok: false,
                            error: Some("保存或应用订阅配置失败".into()),
                        });
                        return;
                    }
                    if prev_was_remote {
                        remove_import_credential(keychain, &id, emit);
                    }
                    let _ = std::fs::remove_file(dirs.profile_source_path(&id));
                    accounting.reset_subscription_calibration(&id, unix_now());
                    emit_traffic_accounting(
                        accounting,
                        streams.is_main_visible(),
                        true,
                        settings,
                        emit,
                    );
                    emit.send(BackendEvent::SubscriptionEditFinished {
                        id,
                        ok: true,
                        error: None,
                    });
                    emit.toast(ToastLevel::Success, "订阅已更新", None);
                }
                SubscriptionSourceInputKind::LocalPath => {
                    let (src_path, file_name, normalized, node_count) =
                        match read_and_validate_local_profile(
                            &src,
                            edit_ctx,
                            "本地配置校验失败（已保留原订阅）",
                        )
                        .await
                        {
                            Ok(v) => v,
                            Err(inline_err) => {
                                emit.send(BackendEvent::SubscriptionEditFinished {
                                    id,
                                    ok: false,
                                    error: Some(inline_err),
                                });
                                return;
                            }
                        };
                    if machine.has_live_core()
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
                    let prev_local_source = read_local_profile_source(dirs, &id);
                    if let Err(e) = write_local_profile_source(dirs, &id, &src_path) {
                        let formatted = format_io_error("记录本地源文件路径", &e);
                        let inline_err = formatted.summary.clone();
                        emit.toast_formatted_error("记录本地源文件路径失败", formatted);
                        emit.send(BackendEvent::SubscriptionEditFinished {
                            id,
                            ok: false,
                            error: Some(inline_err),
                        });
                        return;
                    }
                    let mut next = settings.clone();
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
                    if !commit_profile_refresh(
                        &id,
                        &normalized,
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
                        match prev_local_source {
                            Some(prev_path) => {
                                let _ = write_local_profile_source(dirs, &id, &prev_path);
                            }
                            None => {
                                let _ = std::fs::remove_file(dirs.profile_source_path(&id));
                            }
                        }
                        emit.send(BackendEvent::SubscriptionEditFinished {
                            id,
                            ok: false,
                            error: Some("保存或应用订阅配置失败".into()),
                        });
                        return;
                    }
                    if prev_was_remote {
                        remove_import_credential(keychain, &id, emit);
                    }
                    accounting.reset_subscription_calibration(&id, unix_now());
                    emit_traffic_accounting(
                        accounting,
                        streams.is_main_visible(),
                        true,
                        settings,
                        emit,
                    );
                    emit.send(BackendEvent::SubscriptionEditFinished {
                        id,
                        ok: true,
                        error: None,
                    });
                    emit.toast(ToastLevel::Success, "订阅已更新", None);
                }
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
                apply_settings_change_inner(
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
                    Some((accounting, settings)),
                )
                .await
                .is_some()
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
            if was_active {
                subscriptions.preserve_selection();
            }
            subscriptions.cancel_edit(&id, emit);
            subscriptions.cancel_refresh(&id);
            subscriptions.cancel_usage(&id);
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
            if machine.has_live_core()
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
            subscriptions.cancel_usage(sub_id);
            accounting.calibrate_subscription(sub_id, used_bytes, now);
            emit_traffic_accounting(accounting, true, true, settings, emit);
        }
        UiCommand::SyncSubscriptionUsage(id) => {
            let sub_id = id.trim().to_string();
            if sub_id.is_empty() {
                emit.toast(ToastLevel::Error, "无效的订阅标识", None);
                return;
            }
            let Some(sub_kind) = settings
                .subscriptions
                .iter()
                .find(|s| s.id == sub_id)
                .map(|sub| sub.kind)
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

            subscriptions.cancel_usage(&sub_id);
            // Drain pending /connections delta first so pre-sync traffic is attributed cleanly.
            if machine.has_live_core()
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

            subscriptions.start(SubscriptionRequest::Usage(sub_id.clone()), async move {
                let result = fetcher.fetch_userinfo(&url).await;
                Download::Usage { id: sub_id, result }
            });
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
            let core_live = machine.has_live_core();
            let transition = streams.set_visibility(
                UiVisibility {
                    main_visible,
                    popover_visible,
                },
                client.as_ref(),
                core_live,
                settings.log_level,
                emit,
            );
            if transition.main_became_visible {
                if core_live && let Some(c) = client.clone() {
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
                && core_live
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
