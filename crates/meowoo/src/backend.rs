//! Tokio backend actor: drives `CoreMachine`, manages live `meow` core process,
//! coalesces 4 WebSocket streams, executes user commands, and guarantees clean shutdown order.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(test)]
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::error_format::{FormattedError, format_io_error, format_text_error};
use crate::helper_bridge::{
    HELPER_PROBE_TIMEOUT, HELPER_STARTUP_WAIT_TIMEOUT, HelperAction, HelperBridge, HelperOpError,
};
use crate::traffic_accounting::{ACCOUNTING_RPC_TIMEOUT, TrafficAccountingRuntime};
use meowoo_core_client::{ClientError, ControlEndpoint, CoreClient, StreamHandle};
use meowoo_core_manager::paths::{AppDirs, atomic_write_private, if_present};
use meowoo_core_manager::process::{
    ManagedCore, ensure_secret_file, health_check, reap_stale_pid, validate_config,
    validate_version,
};
use meowoo_core_manager::{
    CoreStore, ReleaseClient, SubscriptionFetcher, SystemHostsFingerprint,
    build_runtime_config_with_system_hosts, config_gen::RuleSource,
    load_system_hosts_with_fingerprint, read_system_hosts_from_path,
    resolve_runtime_rules_with_system_hosts, system_hosts_fingerprint,
};
use meowoo_model::format::{format_bytes, format_unix_date_utc, redact_subscription_url};
use meowoo_model::{
    AppSettings, AppUpdateEffect, AppUpdateEvent, AppUpdateFailureStage, AppUpdateMachine,
    AppVersion, BackendEvent, CoreEffect, CoreEvent, CoreMachine, CoreSession, CoreStatus,
    CoreUpdateInfo, CoreVersion, HelperServiceState, LiveRuleSlot, LogEntry, OutboundMode, Port,
    ProcessMemorySnapshot, RulePlacement, SubscriptionKind, SubscriptionMeta,
    SubscriptionSourceInputKind, SystemHostsSnapshot, SystemProxyState, SystemProxyTakeoverPrompt,
    ToastLevel, ToastNotice, TunStatus, UiCommand, UpdateChannel, UpdateRestore, UpgradeStage,
    merge_effective_system_proxy_bypass, validate_system_proxy_bypass_entries,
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
    HelperServiceInstaller, MacHelperInstaller, current_effective_uid,
};
use meowoo_platform::{
    CredentialStore, EnableSystemProxyOutcome, LoginItemError, PlatformKeychain, PolicySystemProxy,
    ProcessMemorySample, SystemProxyBackend, SystemProxyError, SystemProxyPolicy,
    SystemProxyService, current_process_memory_bytes, login_item, lookup_exit_ip, open_directory,
    open_external_url, reveal_in_file_manager, sample_process_memory as sample_os_process_memory,
};
use tokio::sync::{Notify, mpsc as async_mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

mod app_update;
mod core_update;
mod helper;
mod network;
mod proxy;
mod queries;
mod settings;
mod streams;
mod subscription_commands;
mod subscriptions;
mod supervisor;
mod sysproxy;
mod usage;
mod usage_alerts;

use app_update::{AppUpdateInternalMsg::Event as AppEvent, *};
use core_update::*;
use helper::*;
use proxy::*;
use queries::QueryJobs;
pub(crate) use settings::migrate_rule_placements;
use settings::*;
use streams::*;
use subscriptions::*;
use supervisor::*;
use sysproxy::*;
use usage_alerts::UsageRefresh;

type BackendError = Box<dyn std::error::Error + Send + Sync>;
type BackendResult<T> = Result<T, BackendError>;

const DELAY_TEST_URL: &str = "https://www.gstatic.com/generate_204";
const DELAY_TIMEOUT_MS: u16 = 5000;
const MEMORY_POLL_INTERVAL: Duration = Duration::from_millis(2500);
const SNAPSHOT_POLL_INTERVAL: Duration = Duration::from_secs(4);
const SYSPROXY_POLL_INTERVAL: Duration = Duration::from_secs(4);
const HELPER_SUPERVISE_INTERVAL: Duration = Duration::from_secs(2);
const CHILD_SUPERVISE_INTERVAL: Duration = Duration::from_secs(1);
const APP_UPDATE_INITIAL_CHECK_DELAY: Duration = Duration::from_secs(10);
const APP_UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);

#[derive(Clone, Copy, Debug)]
struct BackendIntervals {
    /// Low-frequency background `/connections` poll interval kept active even in `StreamProfile::Hibernate`.
    accounting_poll: Duration,
    /// Periodic expiry check and atomic flush for `traffic_ledger.json`.
    accounting_flush: Duration,
    system_hosts_poll: Duration,
}

impl BackendIntervals {
    const PRODUCTION: Self = Self {
        accounting_poll: Duration::from_secs(10),
        accounting_flush: Duration::from_secs(60),
        system_hosts_poll: Duration::from_secs(4),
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
    pub tray_usage: Option<crate::traffic_accounting::TrayUsage>,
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

trait BackendServices {
    type Proxy: SystemProxyBackend + 'static;
    type Installer: HelperServiceInstaller + 'static;
    type Keychain: CredentialStore + 'static;
}

impl<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> BackendServices for BackendDeps<B, H, K>
{
    type Proxy = B;
    type Installer = H;
    type Keychain = K;
}

type BackendRuntime<B, H, K> = Runtime<BackendDeps<B, H, K>>;

struct Runtime<S: BackendServices> {
    dirs: AppDirs,
    store: CoreStore,
    sysproxy_coord: SysproxyCoordinator<S::Proxy>,
    system_hosts_path: PathBuf,
    system_hosts: SystemHostsSnapshot,
    system_hosts_fingerprint: Option<SystemHostsFingerprint>,
    keychain: Arc<S::Keychain>,
    settings: AppSettings,
    active_port: Port,
    mode: OutboundMode,
    machine: CoreMachine,
    managed_core: Option<ManagedCore>,
    pending_core: SpawnedCoreMeta,
    helper: HelperBridge<S::Installer>,
    client: Option<CoreClient>,
    streams: StreamSupervisor,
    accounting: TrafficAccountingRuntime,
    delay_test: Option<ActiveDelayTest>,
    backoff_deadline: Option<tokio::time::Instant>,
    internal_tx: async_mpsc::Sender<CoreEvent>,
    app_updater: AppUpdateRuntime,
    core_updates: CoreUpdateJobs,
    subscriptions: SubscriptionJobs,
    queries: QueryJobs,
    shutdown: CancellationToken,
    emit: Arc<Emitter>,
}

pub(crate) enum EventSink {
    Pump(meowoo::ipc::events::EventSender),
    #[cfg(test)]
    Probe(mpsc::SyncSender<BackendEvent>),
}

#[cfg(test)]
impl From<mpsc::SyncSender<BackendEvent>> for EventSink {
    fn from(tx: mpsc::SyncSender<BackendEvent>) -> Self {
        Self::Probe(tx)
    }
}

struct Emitter {
    tx: EventSink,
    waker: Option<SharedWaker>,
}

impl Emitter {
    fn new(tx: impl Into<EventSink>, mut waker: SharedWaker) -> Self {
        // A shared or weak handle can still install a callback after launch.
        let unused = Arc::get_mut(&mut waker)
            .is_some_and(|slot| slot.get_mut().is_ok_and(|callback| callback.is_none()));
        Self {
            tx: tx.into(),
            waker: (!unused).then_some(waker),
        }
    }

    fn send(&self, ev: BackendEvent) {
        self.deliver(ev, true);
    }

    fn try_send(&self, ev: BackendEvent) -> bool {
        self.deliver(ev, false)
    }

    fn deliver(&self, ev: BackendEvent, wait: bool) -> bool {
        let sent = match &self.tx {
            EventSink::Pump(tx) if wait => tx.send(ev),
            EventSink::Pump(tx) => tx.try_send(ev).unwrap_or(false),
            #[cfg(test)]
            EventSink::Probe(tx) => tx.try_send(ev).is_ok(),
        };
        if sent
            && let Some(waker) = &self.waker
            && let Ok(guard) = waker.lock()
            && let Some(wake) = guard.as_ref()
        {
            wake();
        }
        sent
    }

    fn toast(&self, level: ToastLevel, title: impl Into<String>, summary: Option<String>) {
        self.send(BackendEvent::Toast(ToastNotice::new(
            level, title, summary, None,
        )));
    }

    fn formatted(
        &self,
        level: ToastLevel,
        title: impl Into<String>,
        error: impl Into<FormattedError>,
    ) {
        let err = error.into();
        self.send(BackendEvent::Toast(ToastNotice::new(
            level,
            title,
            Some(err.summary),
            err.detail,
        )));
    }

    fn error(&self, title: impl Into<String>, error: impl Into<FormattedError>) {
        self.formatted(ToastLevel::Error, title, error);
    }

    fn command_ok(&self, title: &str, result: Result<(), ClientError>) -> bool {
        result.inspect_err(|err| self.error(title, err)).is_ok()
    }

    fn explain(&self, title: impl Into<String>, fallback: &str, detail: &str) {
        self.error(title, format_text_error(fallback, detail));
    }

    fn snapshot<T>(&self, value: Option<T>, event: fn(T) -> BackendEvent) -> bool {
        let Some(value) = value else { return false };
        self.send(event(value));
        true
    }

    fn success(&self, title: impl Into<String>) {
        self.toast(ToastLevel::Success, title, None);
    }

    fn info(&self, title: impl Into<String>) {
        self.toast(ToastLevel::Info, title, None);
    }

    fn warn(&self, title: impl Into<String>) {
        self.toast(ToastLevel::Warning, title, None);
    }
}

pub async fn run_backend_with_launch(
    launch: BackendLaunch,
    cmd_rx: async_mpsc::Receiver<UiCommand>,
    ev_tx: impl Into<EventSink>,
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
        launch.tray_usage,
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
    cmd_rx: async_mpsc::Receiver<UiCommand>,
    ev_tx: mpsc::SyncSender<BackendEvent>,
    waker: SharedWaker,
) {
    let isolated_hosts = deps.dirs.root.join("system-hosts.isolated");
    run_backend_with_deps_and_hosts(deps, isolated_hosts, false, None, cmd_rx, ev_tx, waker).await;
}

async fn run_backend_with_deps_and_hosts<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
>(
    deps: BackendDeps<B, H, K>,
    system_hosts_path: PathBuf,
    after_app_update: bool,
    tray_usage: Option<crate::traffic_accounting::TrayUsage>,
    cmd_rx: async_mpsc::Receiver<UiCommand>,
    ev_tx: impl Into<EventSink>,
    waker: SharedWaker,
) {
    let BackendDeps {
        dirs,
        mut settings,
        sysproxy,
        mut helper,
        shutdown,
        ..
    } = deps;
    let emit = Arc::new(Emitter::new(ev_tx, waker));
    emit.send(BackendEvent::ConfigPath(
        dirs.config_yaml.to_string_lossy().into_owned(),
    ));

    let bundled = detect_bundled_core();
    let store = CoreStore::new(dirs.clone(), bundled);
    let mut accounting = TrafficAccountingRuntime::load_for_settings(
        dirs.traffic_ledger_json.clone(),
        unix_now(),
        &settings,
    );
    accounting.tray_usage = tray_usage;
    accounting.seed_subscription_anchors_from_settings(&settings, unix_now());

    // Probe helper daemon first (isolated dev/headless/test runs skip production socket cleanly)
    // so an already-running helper-managed `meow` holding `settings.mixed_port` (e.g. after GUI
    // SIGKILL) is not misdiagnosed as a foreign port conflict.
    helper.probe().await;
    helper.publish(&emit);

    if helper.tun_status.is_active() {
        LAST_TUN.save(&mut settings, &dirs, &emit, true);
    } else if settings.last_session_tun_enabled == Some(true) {
        helper.tun_desired = true;
    }

    let saved = settings.mixed_port;
    let (checkpoint, resumed, inherited) = if after_app_update {
        let checkpoint = UpdateSession::take(&dirs);
        let resumed = find_update_core(&dirs, &mut helper, &emit).await;
        (checkpoint, resumed, None)
    } else {
        (None, None, helper.inherited_config(saved, &emit).await)
    };
    let pending = checkpoint.as_ref().filter(|s| s.process_exists());
    let active_port = resumed
        .as_ref()
        .map(|session| session.port)
        .or_else(|| pending.map(|session| session.port))
        .unwrap_or(saved);
    let inherited_helper_mode = inherited
        .as_ref()
        .map(|cfg| OutboundMode::parse_lenient(&cfg.mode));
    let under_helper = helper.should_supervise_under_helper();
    let waiting_for_port = if after_app_update {
        resumed.is_none()
            && (pending.is_some() || !startup_port_available(active_port, under_helper).await)
    } else if inherited
        .as_ref()
        .is_some_and(|cfg| cfg.mixed_port == saved.get())
    {
        false
    } else {
        reap_stale_pid(&dirs).await;
        !wait_for_port(saved, Duration::from_secs(3), Duration::from_millis(150)).await
            && !startup_port_available(saved, under_helper).await
    };
    if waiting_for_port
        && inherited.is_some()
        && let Some(status) = helper.running_status().await
        && status.core_pid == helper.core_pid
        && let Some(client) = helper.client()
    {
        helper.stop_core(client, &emit).await;
    }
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
        LAST_MODE.save(&mut settings, &dirs, &emit, mode);
    }
    emit.mode_config(&settings, active_port, initial_mode);

    let mut app_updater = AppUpdateRuntime::new(
        &dirs,
        deps.allow_auto_app_update,
        settings.auto_check_app_update,
        &emit,
    );
    if after_app_update {
        app_updater.set_auto_check(settings.auto_check_app_update);
    }
    app_updater.on_before_handoff = deps.on_before_app_update_handoff;

    let (system_hosts, system_hosts_fingerprint) =
        load_system_hosts_with_fingerprint(&system_hosts_path);
    emit.send(BackendEvent::SystemHostsRuleCount(
        system_hosts.routing_domains.len(),
    ));
    let initial_effective_bypass = merge_effective_system_proxy_bypass(
        &settings.system_proxy_bypass,
        &system_hosts.routing_domains,
    );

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
        LAST_PROXY.save(&mut settings, &dirs, &emit, true);
        if !after_app_update {
            sysproxy_coord.sync_effective_bypass_if_ours(active_port.get());
        }
    }

    let mut streams = StreamSupervisor::with_shutdown(shutdown.clone());
    streams.taking_over = inherited_sysproxy || helper.tun_status.is_active();

    let commands = streams.command_bridge(cmd_rx);
    let (internal_tx, internal_rx) = async_mpsc::channel::<CoreEvent>(32);

    let mut rt = BackendRuntime::<B, H, K> {
        dirs,
        store,
        sysproxy_coord,
        system_hosts_path,
        system_hosts,
        system_hosts_fingerprint,
        keychain: deps.keychain,
        settings,
        active_port,
        mode: initial_mode,
        machine: CoreMachine::new(),
        managed_core: None,
        pending_core: Default::default(),
        helper,
        client: None,
        streams,
        accounting,
        delay_test: None,
        backoff_deadline: None,
        internal_tx,
        app_updater,
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        queries: QueryJobs::default(),
        shutdown,
        emit,
    };

    let recovery = if waiting_for_port {
        let state = if pending.is_some() {
            UpdateRestore::Reconnecting
        } else {
            UpdateRestore::WaitingForPort
        };
        rt.emit.send(BackendEvent::UpdateRestore(state));
        Recovery::Waiting(if after_app_update {
            Startup::Update(checkpoint)
        } else {
            Startup::Cold
        })
    } else {
        rt.start_or_attach(resumed, checkpoint).await;
        if after_app_update {
            Recovery::Restoring
        } else {
            Recovery::Idle
        }
    };
    rt.refresh_usage(UsageRefresh::Sample);
    rt.run_actor(commands, internal_rx, deps.intervals, recovery)
        .await;
}

enum ActorExit {
    Quit,
    HandedOff,
}

enum Startup {
    Cold,
    Update(Option<UpdateSession>),
}

enum Recovery {
    Idle,
    Waiting(Startup),
    Restoring,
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

struct TemporaryFile(PathBuf);

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl TemporaryFile {
    async fn process<T: Send + 'static>(
        self,
        work: impl FnOnce(&Path) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        tokio::task::spawn_blocking(move || work(self.path()))
            .await
            .map_err(|e| e.to_string())?
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

fn spawn_cancellable(shutdown: CancellationToken, work: impl Future<Output = ()> + Send + 'static) {
    tokio::spawn(async move {
        tokio::select! {
            _ = shutdown.cancelled() => {},
            () = work => {},
        }
    });
}

fn spawn_reply<T: Send + 'static>(
    tx: &async_mpsc::Sender<T>,
    task: impl Future<Output = Option<T>> + Send + 'static,
) {
    let tx = tx.clone();
    tokio::spawn(async move {
        if let Some(message) = task.await {
            let _ = tx.send(message).await;
        }
    });
}

async fn cancel_first<T>(token: &CancellationToken, fut: impl Future<Output = T>) -> Option<T> {
    tokio::select! {
        biased;
        _ = token.cancelled() => None,
        res = fut => Some(res),
    }
}

// A superseded probe must not publish even if cancellation raced its final poll.
async fn while_current<T>(token: &CancellationToken, fut: impl Future<Output = T>) -> Option<T> {
    cancel_first(token, fut)
        .await
        .filter(|_| !token.is_cancelled())
}

fn joined_id<T>(result: &Result<(tokio::task::Id, T), tokio::task::JoinError>) -> tokio::task::Id {
    result
        .as_ref()
        .map_or_else(tokio::task::JoinError::id, |(id, _)| *id)
}

fn live_client<'a>(
    machine: &CoreMachine,
    client: &'a Option<CoreClient>,
) -> Option<&'a CoreClient> {
    client.as_ref().filter(|_| machine.has_live_core())
}

impl<S: BackendServices> Runtime<S> {
    async fn start_or_attach(
        &mut self,
        session: Option<ResumedCore>,
        checkpoint: Option<UpdateSession>,
    ) {
        if let Some(session) = session {
            self.attach_update_core(session, checkpoint).await;
        } else {
            self.handle_core_event(CoreEvent::StartRequested).await;
        }
    }

    async fn retry_attachment(&mut self, recovery: &mut Recovery) {
        let (session, checkpoint) = match recovery {
            Recovery::Waiting(Startup::Cold) => {
                let session = if let Some(status) = self.helper.running_status().await
                    && status.core_pid.is_some()
                {
                    resume_helper_core(
                        &mut self.helper,
                        &self.emit,
                        &status,
                        Some(self.active_port),
                    )
                    .await
                } else {
                    None
                };
                (session, None)
            }
            Recovery::Waiting(Startup::Update(checkpoint)) => {
                let session = find_update_core(&self.dirs, &mut self.helper, &self.emit).await;
                if session.is_none()
                    && checkpoint
                        .as_ref()
                        .is_some_and(UpdateSession::process_exists)
                {
                    return;
                }
                (session, checkpoint.take())
            }
            _ => return,
        };
        let under_helper = self.helper.should_supervise_under_helper();
        if session.is_none() && !startup_port_available(self.active_port, under_helper).await {
            if checkpoint.is_some() {
                self.emit
                    .send(BackendEvent::UpdateRestore(UpdateRestore::WaitingForPort));
            }
            return;
        }
        self.begin_restore(recovery);
        self.start_or_attach(session, checkpoint).await;
    }

    fn begin_restore(&self, recovery: &mut Recovery) {
        *recovery = Recovery::Restoring;
        self.emit
            .send(BackendEvent::UpdateRestore(UpdateRestore::Restoring));
    }

    async fn dispatch_batch(
        &mut self,
        batch: impl Iterator<Item = UiCommand>,
        recovery: &mut Recovery,
        login: &mut LoginTasks,
        memory_ticker: &mut tokio::time::Interval,
        snapshot_ticker: &mut tokio::time::Interval,
    ) -> Option<ActorExit> {
        use UiCommand::*;
        let mut sample = false;
        for cmd in batch {
            match cmd {
                Quit => return Some(ActorExit::Quit),
                InstallHelper | UninstallHelper if self.core_updating() => {
                    self.emit.info("请等待内核更新完成后再管理特权助手");
                    continue;
                }
                SetMixedPort(port) if matches!(recovery, Recovery::Waiting(_)) => {
                    if matches!(recovery, Recovery::Waiting(Startup::Update(Some(session))) if session.process_exists())
                    {
                        self.emit.info("正在连接原内核，请稍后再修改端口");
                    } else if !is_loopback_port_free(port.get()) {
                        self.emit.warn(format!("端口 {port} 仍被占用"));
                    } else if self.set_field(|s| &mut s.mixed_port, port) {
                        self.begin_restore(recovery);
                        self.active_port = port;
                        self.emit.send(BackendEvent::ActivePort(port));
                        self.start_or_attach(None, None).await;
                        continue;
                    }
                    self.emit.send(BackendEvent::ActivePort(self.active_port));
                    continue;
                }
                ToggleTun
                | ToggleSystemProxy
                | InstallHelper
                | UninstallHelper
                | CheckCoreUpdate
                | StartCoreUpgrade { .. }
                | RestartToApplyAppUpdate
                    if !matches!(recovery, Recovery::Idle) =>
                {
                    self.emit.info("正在恢复代理，请稍后再试");
                    continue;
                }
                RestartToApplyAppUpdate => {
                    if self
                        .step_app_update(AppEvent(AppUpdateEvent::RestartToUpdateRequested))
                        .await
                    {
                        return Some(ActorExit::HandedOff);
                    }
                    continue;
                }
                SetLaunchAtLogin(enabled) => {
                    login.set(enabled);
                    continue;
                }
                SetUiVisibility { main_visible, .. } => {
                    if main_visible && !self.streams.is_main_visible() && login.tasks.is_empty() {
                        let saved = self.settings.launch_at_login;
                        login
                            .tasks
                            .spawn_blocking(move || login_item::launch_at_login(saved));
                    }
                }
                _ => {
                    sample |= self.streams.is_main_visible();
                    if !matches!(cmd, RefreshExit | DiagnoseSite { .. }) {
                        self.streams.cancel_bootstrap();
                    }
                }
            }
            let visible = self.streams.is_main_visible();
            self.handle_command(cmd).await;
            self.reconcile_queries();
            self.sync_streams_taking_over();
            if !visible && self.streams.is_main_visible() {
                self.streams.last_emitted_memory = None;
                sample = true;
                memory_ticker.reset();
                snapshot_ticker.reset();
            }
        }
        if sample {
            self.sample_visible_memory();
        }
        None
    }

    async fn run_actor(
        mut self,
        mut commands: async_mpsc::Receiver<UiCommand>,
        mut internal_rx: async_mpsc::Receiver<CoreEvent>,
        intervals: BackendIntervals,
        mut recovery: Recovery,
    ) {
        self.sample_visible_memory();
        let mut memory_ticker = delayed_interval(MEMORY_POLL_INTERVAL);
        let mut snapshot_ticker = delayed_interval(SNAPSHOT_POLL_INTERVAL);
        let mut sysproxy_ticker = delayed_interval(SYSPROXY_POLL_INTERVAL);
        let mut system_hosts_ticker = delayed_interval(intervals.system_hosts_poll);
        let mut helper_supervise_ticker = delayed_interval(HELPER_SUPERVISE_INTERVAL);
        let mut child_supervise_ticker = delayed_interval(CHILD_SUPERVISE_INTERVAL);
        let mut port_retry = delayed_interval(Duration::from_secs(1));
        let mut accounting_poll_ticker = delayed_interval(intervals.accounting_poll);
        let mut accounting_flush_ticker = delayed_interval(intervals.accounting_flush);
        let mut login = LoginTasks::start(self.settings.launch_at_login);

        let exit = loop {
            if self.shutdown.is_cancelled() {
                break ActorExit::Quit;
            }
            self.reconcile_queries();
            self.sysproxy_coord
                .reconcile_core(&self.machine.status, self.active_port.get(), &self.emit)
                .await;
            let visible = self.streams.is_main_visible();
            let live = self.machine.has_live_core();
            let running = self.machine.status.is_running();
            if matches!(recovery, Recovery::Restoring)
                && (matches!(self.machine.status, CoreStatus::GaveUp { .. })
                    || (running
                        && (self.sysproxy_coord.known_state().is_ours()
                            || !self.sysproxy_coord.is_busy())))
                && self
                    .emit
                    .try_send(BackendEvent::UpdateRestore(UpdateRestore::Idle))
            {
                recovery = Recovery::Idle;
            }
            tokio::select! {
                _ = self.shutdown.cancelled() => break ActorExit::Quit,
                maybe_cmd = commands.recv() => {
                    let Some(first_cmd) = maybe_cmd else { break ActorExit::Quit };
                    let batch = command_batch(first_cmd, &mut commands, visible).await;

                    if let Some(exit) = self.dispatch_batch(
                        batch, &mut recovery, &mut login, &mut memory_ticker, &mut snapshot_ticker,
                    ).await {
                        break exit;
                    }
                }
                Some(result) = login.tasks.join_next(), if !login.tasks.is_empty() => {
                    self.finish_login_item(&mut login, result);
                }
                reply = self.queries.next() => self.complete_query(reply),
                Some(result) = self.subscriptions.tasks.join_next_with_id(),
                    if !self.subscriptions.tasks.is_empty() => {
                    if let Some(download) = self.subscriptions.complete(result, &self.emit) {
                        self.streams.cancel_bootstrap();
                        self.finish_subscription(download).await;
                    }
                }
                Some(result) = self.core_updates.checks.join_next(),
                    if !self.core_updates.checks.is_empty() => {
                    self.finish_core_check(result);
                }
                Some(result) = self.core_updates.downloads.join_next(),
                    if !self.core_updates.downloads.is_empty() => {
                    self.handle_core_upgrade_download_result(result).await;
                }
                Some(done) = self.sysproxy_coord.writes.join_next(),
                    if !self.sysproxy_coord.writes.is_empty() => {
                    self.sysproxy_coord
                        .finish_task(done, &mut self.settings, &self.dirs, &self.emit);
                    self.sync_streams_taking_over();
                }
                Some(Ok((started_gen, observed))) = self.sysproxy_coord.inspections.join_next(),
                    if !self.sysproxy_coord.inspections.is_empty() => {
                    let policy = if self.streams.is_hibernating() {
                        InspectEmitPolicy::OnChangeOnly
                    } else {
                        InspectEmitPolicy::Always
                    };
                    self.sysproxy_coord.on_periodic_inspect_done(
                        started_gen,
                        observed,
                        !commands.is_empty(),
                        policy,
                        &self.emit,
                    );
                    self.sync_streams_taking_over();
                }
                _ = sleep_until_opt(self.app_updater.next_auto_check) => {
                    self.app_updater.set_auto_check(self.settings.auto_check_app_update);
                    if self.settings.auto_check_app_update {
                        let check = AppUpdateEvent::CheckRequested { manual: false };
                        self.step_app_update(AppEvent(check)).await;
                    }
                }
                _ = sleep_until_opt(self.backoff_deadline) => {
                    self.backoff_deadline = None;
                    self.step_core(CoreEvent::BackoffElapsed).await;
                    self.sample_visible_memory();
                }
                _ = child_supervise_ticker.tick(), if self.managed_core.is_some() => {
                    if self.reap_exited_user_core().await {
                        self.sample_visible_memory();
                    }
                }
                _ = port_retry.tick(), if matches!(recovery, Recovery::Waiting(_)) => {
                    self.retry_attachment(&mut recovery).await;
                }
                _ = helper_supervise_ticker.tick(),
                    if core_is_under_helper(&self.machine) && !self.helper.busy() => {
                    if let Some(exit_reason) = supervise_helper_core(&mut self.helper, &self.emit).await {
                        self.handle_helper_core_exit(exit_reason).await;
                        self.sample_visible_memory();
                    }
                }
                _ = self.streams.ws_memory_ready.notified(), if visible => {
                    self.sample_visible_memory();
                }
                _ = memory_ticker.tick(), if visible => {
                    let _ = self.reap_exited_user_core().await;
                    self.sample_visible_memory();
                }
                _ = snapshot_ticker.tick(), if visible && live => {
                    if let Some(c) = self.client.as_ref() {
                        self.streams.poll_snapshots(c);
                    }
                }
                Some(Ok(events)) = self.streams.snapshots.join_next(),
                    if !self.streams.snapshots.is_empty() => {
                    if visible && live {
                        events.publish(&self.emit, false);
                    }
                }
                _ = accounting_poll_ticker.tick(), if live || visible => {
                    self.poll_usage();
                }
                _ = accounting_flush_ticker.tick() => {
                    let _ = self.accounting.flush_if_dirty(unix_now());
                    if !live && !visible {
                        self.refresh_usage(UsageRefresh::Sample);
                    }
                }
                _ = sysproxy_ticker.tick(), if running => {
                    if commands.is_empty() {
                        self.sysproxy_coord
                            .request_periodic_inspect(self.active_port.get());
                    }
                }
                _ = system_hosts_ticker.tick(), if running => {
                    if commands.is_empty() {
                        self.reload_config(network::Reload::HostsChanged).await;
                    }
                }
                Some(ev) = internal_rx.recv() => {
                    self.handle_core_event(ev).await;
                    self.sample_visible_memory();
                }
                (action, result) = self.helper.next(), if self.helper.busy() => {
                    self.handle_helper_async_msg(action, result).await;
                    self.persist_tun();
                    self.sync_streams_taking_over();
                    self.sample_visible_memory();
                }
                Some(msg) = self.app_updater.rx.recv() => {
                    if self.step_app_update(msg).await {
                        break ActorExit::HandedOff;
                    }
                }
            }
        };

        self.shutdown.cancel();
        while let Some(result) = login.tasks.join_next().await {
            self.finish_login_item(&mut login, result);
        }
        self.queries.shutdown().await;
        self.streams.cancel_bootstrap();
        self.subscriptions.tasks.abort_all();
        self.core_updates.checks.abort_all();
        self.core_updates.downloads.abort_all();
        let should_stop = matches!(exit, ActorExit::Quit)
            && match recovery {
                Recovery::Waiting(Startup::Cold) => false,
                Recovery::Waiting(Startup::Update(checkpoint)) => {
                    self.confirm_update_owner_for_quit(checkpoint.as_ref())
                        .await
                }
                _ => true,
            };
        if should_stop {
            // Strict §7.3 teardown order: sample & flush traffic ledger -> restore system proxy -> drop streams -> stop core -> exit.
            self.teardown_core_and_proxy().await;
        }
        self.accounting.save_rollback_snapshot();
        crate::rollback_preferences::save(&self.dirs);
    }

    fn sample_visible_memory(&mut self) {
        if self.streams.is_main_visible() {
            sample_and_emit_memory(
                self.machine.has_live_core(),
                active_core_pid(self.managed_core.as_ref(), &self.helper),
                &mut self.streams,
                &self.emit,
            );
        }
    }

    fn persist_tun(&mut self) {
        LAST_TUN.save(
            &mut self.settings,
            &self.dirs,
            &self.emit,
            self.helper.wants_tun(),
        );
    }

    fn core_updating(&self) -> bool {
        matches!(
            self.machine.status,
            CoreStatus::Upgrading { .. } | CoreStatus::RollingBack { .. }
        )
    }

    async fn send_core_event(&self, event: CoreEvent) {
        let _ = self.internal_tx.send(event).await;
    }

    fn publish_core_status(&self) {
        self.emit
            .send(BackendEvent::CoreStatus(self.machine.status.clone()));
    }

    fn advance_core(&mut self, event: CoreEvent) -> Vec<CoreEffect> {
        let effects = self.machine.step(event);
        self.publish_core_status();
        effects
    }

    async fn step_core(&mut self, event: CoreEvent) {
        let effects = self.advance_core(event);
        self.execute_effects(effects).await;
    }

    fn render_config(
        &self,
        settings: &AppSettings,
        profile: Option<&str>,
        tun: bool,
    ) -> Result<String, meowoo_core_manager::ConfigGenError> {
        build_runtime_config_with_system_hosts(
            settings,
            self.mode,
            tun,
            profile,
            &self.system_hosts,
        )
    }

    fn render_active(
        &self,
        profile: Option<&str>,
        tun: bool,
    ) -> Result<String, meowoo_core_manager::ConfigGenError> {
        self.render_config(
            &settings_for_port(&self.settings, self.active_port),
            profile,
            tun,
        )
    }

    async fn stop_managed_core(&mut self) {
        if let Some(mut core) = self.managed_core.take() {
            core.stop_gracefully().await;
        }
    }

    async fn finalize_usage(&mut self) {
        self.accounting
            .finalize_before_core_stop(self.client.as_ref(), self.mode, &self.settings, unix_now())
            .await;
    }

    async fn disconnect_for_restart(&mut self) {
        self.finalize_usage().await;
        self.streams.disconnect();
    }

    fn sync_streams_taking_over(&mut self) {
        let active =
            self.sysproxy_coord.known_state().is_ours() || self.helper.tun_status.is_active();
        if active != self.streams.taking_over {
            self.update_streams(StreamChange::Takeover(active));
        }
    }

    fn live_client(&self) -> Option<&CoreClient> {
        live_client(&self.machine, &self.client)
    }

    async fn drain_live_usage(&mut self, timeout: Duration) -> bool {
        let Some(client) = live_client(&self.machine, &self.client) else {
            return true;
        };
        self.accounting
            .sample_interval(client, self.mode, &self.settings, unix_now(), timeout)
            .await
            .is_some()
    }

    async fn sample_usage(&mut self, reason: UsageRefresh) {
        self.drain_live_usage(ACCOUNTING_RPC_TIMEOUT).await;
        self.refresh_usage(reason);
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

    fn update_streams(&mut self, change: StreamChange) -> VisibilityTransition {
        let client = live_client(&self.machine, &self.client);
        self.streams
            .update(change, client, self.settings.log_level, &self.emit)
    }

    pub(super) async fn handle_core_event(&mut self, ev: CoreEvent) {
        if let CoreEvent::UpgradeStageChanged(stage) = ev {
            self.advance_upgrade_stage(stage);
            return;
        }
        use CoreEvent::*;
        let completed = matches!(ev, UpgradeSucceeded(..))
            && matches!(self.machine.status, CoreStatus::Upgrading { .. });
        let channel = match ev {
            UpgradeSucceeded(..)
            | UpgradeFailed { .. }
            | UpgradeAborted { .. }
            | UpgradeCanceled
            | StopRequested => self.core_updates.pending_upgrade_channel.take(),
            _ => None,
        };
        let fx = self.advance_core(ev);
        if completed
            && channel == Some(self.settings.update_channel)
            && let CoreStatus::Running { version, .. } = &self.machine.status
        {
            let compatibility = CoreVersion::parse_api_version(version)
                .map_or(meowoo_model::CompatibilityStatus::UnverifiedHigher, |v| {
                    v.compatibility()
                });
            self.emit
                .send(BackendEvent::CoreUpdateChecked(CoreUpdateInfo {
                    latest_version: version.clone(),
                    channel: self.settings.update_channel,
                    compatibility,
                    is_newer: false,
                }));
        }
        self.execute_effects(fx).await;
        self.update_streams(StreamChange::Reconcile);
    }

    fn invalidate_route(&mut self, selection_complete: bool) {
        self.streams.cancel_probes();
        self.emit
            .send(BackendEvent::RouteChanged { selection_complete });
    }

    fn refresh_exit(&mut self) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let request = NEXT.fetch_add(1, Ordering::Relaxed);
        let shutdown = self.streams.begin_exit_probe();
        let port = self.client.as_ref().map(|_| self.active_port.get());
        let emit = self.emit.clone();
        emit.send(BackendEvent::ExitChecking(request));
        tokio::spawn(async move {
            let query = async { lookup_exit_ip(port?).await };
            let Some(exit) = cancel_first(&shutdown, query).await else {
                return;
            };
            let (ip, location, country) = exit
                .map(|info| (Some(info.ip), info.location_label, info.country_code))
                .unwrap_or_default();
            emit.send(BackendEvent::ExitIp {
                request,
                checked_at: unix_now(),
                ip,
                location,
                country,
            });
        });
    }

    async fn close_connection(&self, id: Option<&str>) {
        let Some(c) = &self.client else { return };
        let (result, title) = match id {
            Some(id) => (c.close_connection(id).await, "断开连接失败"),
            None => (c.close_all_connections().await, "断开全部连接失败"),
        };
        if self.emit.command_ok(title, result) {
            self.emit
                .snapshot(c.connections().await.ok(), BackendEvent::Connections);
        }
    }

    async fn handle_command(&mut self, cmd: UiCommand) {
        use UiCommand::*;
        match cmd {
            SetMode(next_mode) => self.set_mode(next_mode).await,
            ToggleSystemProxy | ForceTakeoverSystemProxy => {
                let running = self.machine.status.is_running();
                let port = self.active_port.get();
                // Persist intent immediately in case the user quits before the OS write settles.
                let intended = if matches!(cmd, ForceTakeoverSystemProxy) {
                    if !running {
                        return self.emit.warn("请等待内核运行后再接管系统代理");
                    }
                    self.sysproxy_coord.request_force_takeover(port);
                    true
                } else {
                    self.sysproxy_coord
                        .toggle_for_core(running, port, &self.emit)
                };
                LAST_PROXY.save(&mut self.settings, &self.dirs, &self.emit, intended);
            }
            ToggleTun => {
                self.handle_toggle_tun().await;
                self.persist_tun();
            }
            InstallHelper => self.handle_install_helper().await,
            UninstallHelper => {
                self.handle_uninstall_helper();
                self.persist_tun();
            }
            SelectProxy {
                subscription_id,
                group,
                node,
            } => self.select_proxy(subscription_id, group, node).await,
            SetDialerProxy {
                subscription_id,
                exit,
                front,
            } => self.set_dialer_proxy(subscription_id, exit, front).await,
            TestChainDelay {
                subscription_id,
                exit,
            } => self.test_delay(subscription_id, exit, DelayTestOrigin::Chain),
            TestGroupDelay {
                subscription_id,
                group,
            } => self.test_delay(subscription_id, group, DelayTestOrigin::Manual),
            CloseConnection(id) => self.close_connection(Some(&id)).await,
            CloseConnections(ids) => {
                if let Some(client) = self.client.clone() {
                    spawn_cancellable(
                        self.shutdown.clone(),
                        close_connections(client, ids, self.emit.clone()),
                    );
                }
            }
            CloseAllConnections => self.close_connection(None).await,
            ToggleRule {
                revision,
                index,
                disabled,
            } => {
                self.edit_rule(RuleEdit::Toggle { index, disabled }, Some(revision))
                    .await;
            }
            ReorderRule { revision, from, to } => {
                self.edit_rule(RuleEdit::Move { from, to }, Some(revision))
                    .await;
            }
            AppendRule {
                request_id,
                subscription_id,
                rule,
            } => {
                self.append_rule(request_id, subscription_id, &rule).await;
            }
            RefreshRuleProvider(name) => self.refresh_providers(Some(name)),
            RefreshAllRuleProviders => self.refresh_providers(None),
            SetDomainHistory(enabled) => {
                if !self
                    .accounting
                    .set_domain_history(
                        enabled,
                        self.client.as_ref(),
                        self.mode,
                        &self.settings,
                        unix_now(),
                    )
                    .await
                {
                    self.emit.toast(
                        ToastLevel::Warning,
                        if enabled {
                            "无法保存设置，未开启域名历史"
                        } else {
                            "已停止记录，磁盘上的域名历史尚未清除"
                        },
                        Some("请检查数据目录权限与剩余空间，应用会重试写入。".into()),
                    );
                }
                self.refresh_usage(UsageRefresh::Snapshot);
            }
            RefreshExit => self.refresh_exit(),
            DiagnoseSite { request, domain } => {
                let token = self.streams.begin_site_probe();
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
                let work = diagnose_site(client, self.active_port.get(), result);
                spawn_cancellable(token, async move {
                    emit.send(BackendEvent::SiteDiagnosis(work.await));
                });
            }
            QueryDns(domain) => {
                if self.streams.is_main_visible()
                    && let Some(client) = self.live_client().cloned()
                {
                    self.queries.dns(client, domain);
                }
            }
            FlushDnsCache | FlushFakeIp => {
                self.queries.cancel_dns();
                let Some(c) = &self.client else { return };
                let (failure, success, result) = if matches!(cmd, FlushDnsCache) {
                    (
                        "清空 DNS 缓存失败",
                        "已清空 DNS 缓存",
                        c.flush_dns_cache().await,
                    )
                } else {
                    (
                        "清空 Fake-IP 失败",
                        "已清空 Fake-IP 缓存",
                        c.flush_fakeip_cache().await,
                    )
                };
                if self.emit.command_ok(failure, result) {
                    self.emit.snapshot(
                        c.dns_results(None, 256).await.ok(),
                        BackendEvent::DnsResults,
                    );
                    self.emit.success(success);
                }
            }
            SetMixedPort(new_port) => self.set_mixed_port(new_port).await,
            SetSystemProxyBypass(raw_entries) => self.set_system_proxy_bypass(raw_entries),
            SetAllowLan(v) => self.edit_network(true, |s| s.allow_lan = v).await,
            SetDnsStrategy(v) => self.edit_network(false, |s| s.dns_strategy = v).await,
            SetIpv6(v) => self.edit_network(false, |s| s.ipv6 = v).await,
            SetDnsMode(v) => self.edit_network(false, |s| s.dns_mode = v).await,
            SetDnsUpstream(v) => self.edit_network(false, |s| s.dns_upstream = v).await,
            SetLogLevel(level) => self.set_log_level(level).await,
            SetShowMenuBarRates(enabled) => {
                self.set_field(|s| &mut s.show_menu_bar_rates, enabled);
            }
            SetAutoCheckAppUpdate(enabled) => self.set_auto_check_app_update(enabled),
            CheckAppUpdate => {
                self.step_app_update(AppEvent(AppUpdateEvent::CheckRequested { manual: true }))
                    .await;
            }
            RestartToApplyAppUpdate => {}
            OpenAppReleasePage(url) => {
                if matches!(
                    self.app_updater.machine.status,
                    meowoo_model::AppUpdateStatus::ManualDownloadRequired { .. }
                ) {
                    self.step_app_update(AppEvent(AppUpdateEvent::OpenManualDownloadRequested))
                        .await;
                } else {
                    self.open_release_page(&url);
                }
            }
            SetUpdateChannel(ch) => self.set_update_channel(ch).await,
            CheckCoreUpdate => self.check_core_update(),
            StartCoreUpgrade { version, channel } => self.start_core_upgrade(version, channel),
            ReloadConfig => self.reload_config(network::Reload::Manual).await,
            PreviewSubscription { request_id, source } => {
                self.preview_subscription(request_id, source).await
            }
            ConfirmSubscription {
                request_id,
                name,
                activate,
            } => {
                self.confirm_import(request_id, &name, activate).await;
            }
            DiscardSubscriptionPreview(id) => self.subscriptions.discard_preview(Some(id)),
            AddRemoteSubscription { name, url } => {
                self.start_import(SubscriptionSourceInputKind::RemoteUrl, url, name, None)
                    .await;
            }
            AddLocalProfile { name, path } => {
                self.start_import(SubscriptionSourceInputKind::LocalPath, path, name, None)
                    .await;
            }
            AddProxyLinks { name, content } => {
                self.start_import(SubscriptionSourceInputKind::ProxyLinks, content, name, None)
                    .await;
            }
            SwitchSubscription(id) => self.switch_subscription(id).await,
            RefreshSubscription(id) => self.refresh_subscription(id).await,
            LoadSubscriptionSource(id) => self.load_subscription_source(id).await,
            EditSubscription { id, name, source } => self.edit_subscription(id, name, source).await,
            DeleteSubscription(id) => self.delete_subscription(id).await,
            SaveUsagePreferences {
                request_id,
                subscription_id,
                preferences,
            } => self.save_usage_preferences(request_id, subscription_id, preferences),
            CalibrateSubscriptionUsage {
                subscription_id,
                used_bytes,
            } => self.calibrate_usage(subscription_id, used_bytes).await,
            SyncSubscriptionUsage {
                request_id,
                subscription_id,
            } => self.sync_usage(request_id, subscription_id).await,
            RetryCore => self.step_core(CoreEvent::RetryRequested).await,
            OpenLogFolder => open_directory(&self.dirs.logs_dir),
            RevealConfigFile => reveal_in_file_manager(&self.dirs.config_yaml),
            SetPrivacyMode(enabled) => self.set_privacy_mode(enabled),
            SetTheme(theme) => {
                self.set_field(|s| &mut s.theme, theme);
            }
            SetWindowMaterial(material) => {
                self.set_field(|s| &mut s.window_material, material);
            }
            SetManualExitCheck(manual) => {
                if self.set_field(|s| &mut s.manual_exit_check, manual) && manual {
                    self.streams.exit_probe = None;
                }
            }
            SetProxyGroupOrder {
                subscription_id,
                order,
            } => {
                self.edit_active_preferences(subscription_id, |s| s.set_proxy_group_order(order));
            }
            ToggleFavoriteNode {
                subscription_id,
                node,
            } => {
                self.edit_active_preferences(subscription_id, |s| s.toggle_favorite_node(&node));
            }
            SetUiVisibility {
                main_visible,
                popover_visible,
            } => {
                self.set_visibility(UiVisibility {
                    main_visible,
                    popover_visible,
                })
                .await;
            }
            WindowPage(_) | SetLaunchAtLogin(_) | Quit => {}
        }
    }
}

fn settings_for_port(
    settings: &AppSettings,
    active_port: Port,
) -> std::borrow::Cow<'_, AppSettings> {
    let mut effective = std::borrow::Cow::Borrowed(settings);
    if settings.mixed_port != active_port {
        effective.to_mut().mixed_port = active_port;
    }
    effective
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
        emit.error("部分连接已结束或断开失败", &e);
    }
    emit.snapshot(client.connections().await.ok(), BackendEvent::Connections);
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

fn sample_process_memory(
    core_running: bool,
    core_pid: Option<u32>,
    ws_fallback_bytes: Option<u64>,
) -> ProcessMemorySnapshot {
    let client_bytes = current_process_memory_bytes();
    // An exited PID cannot use a stale WebSocket sample. A privileged core may deny inspection.
    let core_bytes = match core_pid
        .filter(|_| core_running)
        .map(sample_os_process_memory)
    {
        Some(ProcessMemorySample::Bytes(bytes)) => Some(bytes),
        Some(ProcessMemorySample::Unavailable) => None,
        _ => ws_fallback_bytes.filter(|&bytes| core_running && bytes > 0),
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
    let sent = *last_emitted != Some(next) && emit.try_send(BackendEvent::ProcessMemory(next));
    if sent {
        *last_emitted = Some(next);
    }
    sent
}

fn sample_and_emit_memory(
    core_running: bool,
    core_pid: Option<u32>,
    streams: &mut StreamSupervisor,
    emit: &Emitter,
) {
    let snapshot = sample_process_memory(core_running, core_pid, streams.last_ws_memory_bytes());
    emit_memory_if_changed(&mut streams.last_emitted_memory, snapshot, emit);
}

async fn wait_for_port(preferred: Port, grace: Duration, poll_interval: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + grace;
    while !is_loopback_port_free(preferred.get()) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return false;
        }
        tokio::time::sleep(poll_interval.min(remaining)).await;
    }
    true
}

async fn startup_port_available(port: Port, under_helper: bool) -> bool {
    use std::io::ErrorKind::{AddrInUse, ConnectionRefused, PermissionDenied};
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port.get()));
    let Err(err) = std::net::TcpListener::bind(address) else {
        return true;
    };
    if !under_helper || !matches!(err.kind(), AddrInUse | PermissionDenied) {
        return false;
    }
    // A user-mode bind can fail while the privileged listener is already gone.
    let probe = tokio::net::TcpStream::connect(address);
    let result = tokio::time::timeout(Duration::from_millis(200), probe).await;
    matches!(result, Ok(Err(err)) if err.kind() == ConnectionRefused)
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

#[cfg(test)]
mod event_delivery_tests {
    use super::*;

    #[test]
    fn a_shared_empty_waker_can_be_registered_late_and_only_wakes_on_delivery() {
        let (tx, rx) = mpsc::sync_channel(1);
        let waker = SharedWaker::default();
        let weak = Arc::downgrade(&waker);
        let emit = Emitter::new(tx, waker);
        let calls = Arc::new(AtomicU64::new(0));
        let count = calls.clone();
        let slot = weak.upgrade().unwrap();
        *slot.lock().unwrap() = Some(Box::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
        }));
        let event = BackendEvent::CoreUpdateChecking(true);
        emit.send(event.clone());
        assert!(!emit.try_send(event.clone()));
        assert_eq!(rx.recv().unwrap(), event);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        *slot.lock().unwrap() = None;
        assert!(emit.try_send(event));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn paused_pump_retains_ordered_subscription_results_through_log_flood() {
        let (tx, mut rx) = meowoo::ipc::events::channel(256);
        let emit = Emitter::new(EventSink::Pump(tx), Default::default());
        assert!(emit.waker.is_none());
        let result = |request_id| BackendEvent::SubscriptionImportResult {
            request_id,
            result: Ok("plan".into()),
        };
        for id in [1, 2] {
            for _ in 0..256 {
                emit.send(BackendEvent::LogsBatch(vec![]));
            }
            emit.send(result(id));
        }
        drop(emit);
        let results: Vec<_> = std::iter::from_fn(|| rx.blocking_recv())
            .filter(|event| !matches!(event, BackendEvent::LogsBatch(_)))
            .collect();
        assert_eq!(results, [result(1), result(2)]);
    }
}
