//! Resident Meowoo daemon executable: supervises the `meow` proxy core, hosts the native
//! macOS `Accessory` menu bar (`meowoo-tray`), serves `ui.sock` IPC for on-demand `meowoo-window`
//! processes, and enforces single-instance activation with zero `rune` or `meowoo-ui` linkage.

#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
compile_error!(
    "Meowoo only supports Apple Silicon macOS (aarch64-apple-darwin); Intel Mac (x86_64) is not supported."
);

mod backend;
mod error_format;
mod helper_bridge;
mod log_file;
mod rollback_preferences;
mod traffic_accounting;

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::Duration;

use meowoo::ipc::{
    GenerationalOpenMainWindowHandler, IpcServerConfig, IpcServerHandle, SingleInstanceOutcome,
    acquire_single_instance, spawn_ipc_server_with_open_generation,
};
use meowoo_core_manager::SYSTEM_HOSTS_PATH;
use meowoo_core_manager::paths::AppDirs;
use meowoo_model::{AppSettings, AppState, AppUpdateStatus, BackendEvent, Page, Port, UiCommand};
use meowoo_platform::helper::resolve_helper_endpoint_from_env;
use meowoo_platform::resolve_system_proxy_policy_from_env;
use meowoo_tray::{
    NativeTrayEvent, StatusBarPresentation, StatusBarRateSmoother, TraySelection, dispatch_to_main,
    run_accessory_app_loop, stop_accessory_app_loop,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

const WINDOW_BIN_NAME: &str = "meowoo-window";
const WINDOW_EXIT_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Default, PartialEq, Eq)]
struct DaemonCli {
    background: bool,
    page: Option<Page>,
}

fn launch_window(
    background: bool,
    requested: Option<Page>,
    resume: Option<&str>,
) -> (bool, Option<Page>) {
    let hidden = background || (requested.is_none() && resume == Some("background"));
    (
        hidden,
        requested.or_else(|| resume.and_then(Page::from_scene_name)),
    )
}

fn parse_page(raw: &str) -> Option<Page> {
    Page::from_scene_name(raw)
}

fn parse_cli_args<I, S>(args: I) -> DaemonCli
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let raw: Vec<String> = args
        .into_iter()
        .map(|s| s.as_ref().to_string_lossy().into_owned())
        .collect();
    let mut cli = DaemonCli::default();
    let mut i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "--background" | "--no-window" => {
                cli.background = true;
                i += 1;
            }
            "--page" => {
                if let Some(val) = raw.get(i + 1) {
                    cli.page = parse_page(val);
                    i += 2;
                    continue;
                }
                i += 1;
            }
            other => {
                if let Some(val) = other.strip_prefix("--page=") {
                    cli.page = parse_page(val);
                }
                i += 1;
            }
        }
    }
    cli
}

fn env_truthy(val: Option<&OsStr>) -> bool {
    val.is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn init_tracing(logs_dir: Option<&Path>) {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "meowoo=info,meowoo_core_manager=info,meowoo_core_client=info".into());
    if let Some(dir) = logs_dir {
        match log_file::RotatingLogWriter::new(dir) {
            Ok(file_writer) => {
                let _ = tracing_subscriber::registry()
                    .with(env_filter)
                    .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
                    .with(
                        tracing_subscriber::fmt::layer()
                            .with_ansi(false)
                            .with_writer(file_writer),
                    )
                    .try_init();
                return;
            }
            Err(err) => {
                eprintln!(
                    "meowoo: failed to initialize app log file in {}: {err}",
                    dir.display()
                );
            }
        }
    }
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .try_init();
}

fn resolve_app_dirs(env_data_dir: Option<&OsStr>) -> AppDirs {
    if let Some(dir) = env_data_dir
        && !dir.is_empty()
    {
        return AppDirs::from_root(PathBuf::from(dir));
    }
    AppDirs::default_platform()
}

fn resolve_window_binary() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("MEOWOO_WINDOW_BIN")
        && !explicit.is_empty()
    {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    let current_exe = std::env::current_exe().ok()?;
    let sibling = current_exe.parent()?.join(WINDOW_BIN_NAME);
    sibling.is_file().then_some(sibling)
}

fn load_settings_with_env(
    dirs: &AppDirs,
    dev_mode: bool,
    env_mixed_port: Option<&OsStr>,
) -> AppSettings {
    let mut settings = if let Ok(raw) = std::fs::read_to_string(&dirs.settings_json)
        && let Ok(mut parsed) = serde_json::from_str::<AppSettings>(&raw)
    {
        rollback_preferences::restore(dirs, &raw, &mut parsed);
        backend::migrate_rule_placements(dirs, &mut parsed);
        parsed
    } else {
        rollback_preferences::discard(dirs);
        let mut defaults = AppSettings::default();
        if dev_mode {
            defaults.mixed_port = Port::DEV_MIXED;
        }
        defaults
    };
    if let Some(port) = env_mixed_port
        .and_then(|v| v.to_str())
        .and_then(|s| s.parse::<u16>().ok())
        .and_then(|p| Port::try_new(p).ok())
    {
        settings.mixed_port = port;
    }
    settings
}

fn event_affects_tray(event: &BackendEvent, taking_over: bool) -> bool {
    match event {
        BackendEvent::CoreStatus(_)
        | BackendEvent::CoreUpgradeStage(_)
        | BackendEvent::ActivePort(_)
        | BackendEvent::SystemProxy(_)
        | BackendEvent::SystemProxyTakeoverRequired(_)
        | BackendEvent::Tun(_)
        | BackendEvent::HelperService(_)
        | BackendEvent::Config(_)
        | BackendEvent::Proxies(_)
        | BackendEvent::Rules(_)
        | BackendEvent::GroupDelayTesting { .. }
        | BackendEvent::Subscriptions(_, _)
        | BackendEvent::TrafficAccounting(_)
        | BackendEvent::PrivacyMode { .. }
        | BackendEvent::RouteChanged { .. }
        | BackendEvent::ExitChecking(_)
        | BackendEvent::ExitIp { .. }
        | BackendEvent::AppUpdateStatus(_)
        | BackendEvent::UpdateRestore(_)
        | BackendEvent::Settings(_) => true,
        BackendEvent::Traffic(_) => taking_over,
        _ => false,
    }
}

fn tray_selection_command(selection: TraySelection) -> UiCommand {
    match selection {
        TraySelection::SwitchSubscription(id) => UiCommand::SwitchSubscription(id),
        TraySelection::SelectProxy {
            subscription_id,
            group,
            node,
        } => UiCommand::SelectProxy {
            subscription_id,
            group,
            node,
        },
    }
}

/// Manages on-demand `meowoo-window` child processes spawned by the resident daemon, ensuring
/// every exited window is reaped immediately (zero zombies) and cleanly waited on during shutdown.
struct WindowProcessManager {
    active_pids: Mutex<HashSet<u32>>,
    notify: tokio::sync::Notify,
    spawning_disabled: AtomicBool,
}

impl WindowProcessManager {
    fn new() -> Self {
        Self {
            active_pids: Mutex::new(HashSet::new()),
            notify: tokio::sync::Notify::new(),
            spawning_disabled: AtomicBool::new(false),
        }
    }

    fn disable_spawning(&self) {
        self.spawning_disabled.store(true, Ordering::Release);
    }

    fn suspend_for_handoff(
        self: &Arc<Self>,
        server: Arc<IpcServerHandle>,
    ) -> backend::ResumeWindows {
        self.disable_spawning();
        let page = server.update_window_page();
        let manager = Arc::clone(self);
        backend::ResumeWindows {
            page,
            on_failure: Box::new(move || {
                manager.spawning_disabled.store(false, Ordering::Release);
                server.cancel_pending_open();
                if let Some(page) = page {
                    let _ = server.request_open_main_window(Some(page));
                }
            }),
        }
    }

    fn spawn_window(
        self: &Arc<Self>,
        rt_handle: &tokio::runtime::Handle,
        socket_path: &Path,
        page: Option<Page>,
        generation: u64,
        ipc_server: &Arc<IpcServerHandle>,
    ) {
        if self.spawning_disabled.load(Ordering::Acquire) {
            let _ = ipc_server.cancel_pending_open_generation(generation);
            return;
        }
        let Some(window_bin) = resolve_window_binary() else {
            warn!("meowoo-window sibling binary not found; cannot open main window");
            let _ = ipc_server.cancel_pending_open_generation(generation);
            return;
        };

        let mut cmd = tokio::process::Command::new(&window_bin);
        cmd.arg("--socket").arg(socket_path);
        if let Some(p) = page {
            cmd.arg("--page").arg(p.scene_name());
        }
        cmd.stdin(Stdio::null());

        let mgr = Arc::clone(self);
        let server = Arc::clone(ipc_server);
        rt_handle.spawn(async move {
            let mut child = match cmd.spawn() {
                Ok(child) => child,
                Err(err) => {
                    warn!(
                        bin = %window_bin.display(),
                        error = %err,
                        "failed to spawn meowoo-window"
                    );
                    let _ = server.cancel_pending_open_generation(generation);
                    return;
                }
            };
            let pid = child.id();
            if let Some(pid) = pid
                && let Ok(mut guard) = mgr.active_pids.lock()
            {
                guard.insert(pid);
            }
            info!(pid = ?pid, bin = %window_bin.display(), "spawned meowoo-window");

            let status = child.wait().await;
            if let Some(pid) = pid
                && let Ok(mut guard) = mgr.active_pids.lock()
            {
                guard.remove(&pid);
            }
            mgr.notify.notify_waiters();
            let _ = server.cancel_pending_open_generation(generation);
            info!(pid = ?pid, status = ?status, "meowoo-window exited");
        });
    }

    fn active_pids_snapshot(&self) -> Vec<u32> {
        self.active_pids
            .lock()
            .map(|guard| guard.iter().copied().collect())
            .unwrap_or_default()
    }

    async fn wait_all_exited(&self, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // Register waiter BEFORE checking `active_pids` so a concurrent exit cannot lose the wakeup.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active_pids_snapshot().is_empty() {
                return;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let _ = tokio::time::timeout(deadline - now, notified).await;
        }
        // Best-effort SIGTERM fallback if a window process failed to exit after IPC Shutdown.
        for pid in self.active_pids_snapshot() {
            let _ = tokio::process::Command::new("/bin/kill")
                .args(["-TERM", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
        let grace_deadline = tokio::time::Instant::now() + Duration::from_millis(400);
        while !self.active_pids_snapshot().is_empty()
            && tokio::time::Instant::now() < grace_deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

struct TraySyncCoalescer {
    enabled: bool,
    pending: Mutex<Option<TrayRefresh>>,
}

#[derive(Default)]
struct TrayRefresh {
    menu: bool,
    force_checks: bool,
    presentation: Option<StatusBarPresentation>,
}

impl TraySyncCoalescer {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            pending: Mutex::new(None),
        }
    }

    fn schedule(
        self: &Arc<Self>,
        server: &Arc<IpcServerHandle>,
        presentation: Option<StatusBarPresentation>,
        force_checks: bool,
    ) {
        self.enqueue(
            server,
            TrayRefresh {
                menu: true,
                force_checks,
                presentation,
            },
        );
    }

    fn queue(&self, refresh: TrayRefresh) -> bool {
        let Ok(mut guard) = self.pending.lock() else {
            return false;
        };
        let scheduled = guard.is_some();
        let pending = guard.get_or_insert_with(TrayRefresh::default);
        pending.menu |= refresh.menu;
        pending.force_checks |= refresh.force_checks;
        if refresh.presentation.is_some() {
            pending.presentation = refresh.presentation;
        }
        !scheduled
    }

    fn enqueue(self: &Arc<Self>, server: &Arc<IpcServerHandle>, refresh: TrayRefresh) {
        if !self.enabled || !self.queue(refresh) {
            return;
        }
        let coalescer = Arc::clone(self);
        let server = Arc::clone(server);
        dispatch_to_main(move || {
            let Some(refresh) = coalescer
                .pending
                .lock()
                .ok()
                .and_then(|mut pending| pending.take())
            else {
                return;
            };
            let menu = refresh.menu.then(|| server.tray_menu_snapshot()).flatten();
            let presentation = refresh.presentation.unwrap_or_else(|| {
                let (active, upload, download) = server.tray_traffic_snapshot();
                StatusBarPresentation::from_rates(active, upload, download)
            });
            meowoo_tray::sync_snapshot(menu, &presentation, refresh.force_checks);
        });
    }
}

fn main() {
    // Detached `--apply-app-update` helper mode must run before single-instance locking or AppKit init.
    if let Some(exit_code) = meowoo_platform::app_update::run_apply_helper_if_requested() {
        std::process::exit(exit_code);
    }

    let cli = parse_cli_args(std::env::args_os().skip(1));
    let env_data_dir = std::env::var_os("MEOWOO_DATA_DIR");
    let no_window = cli.background || env_truthy(std::env::var_os("MEOWOO_NO_WINDOW").as_deref());
    let no_tray = env_truthy(std::env::var_os("MEOWOO_NO_TRAY").as_deref());

    let dirs = resolve_app_dirs(env_data_dir.as_deref());
    let single_instance_guard = match acquire_single_instance(&dirs.root, cli.page) {
        Ok(SingleInstanceOutcome::Acquired(guard)) => guard,
        Ok(SingleInstanceOutcome::NotifiedExisting) => {
            init_tracing(None);
            info!("another Meowoo instance is already running; forwarded OpenMainWindow");
            return;
        }
        Err(err) => {
            init_tracing(None);
            error!(error = %err, "failed to acquire Meowoo single-instance lock");
            eprintln!("meowoo: single-instance lock error: {err}");
            std::process::exit(1);
        }
    };

    if let Err(err) = dirs.ensure_layout() {
        eprintln!(
            "meowoo: failed to initialize app data directory {}: {err}",
            dirs.root.display()
        );
        std::process::exit(1);
    }
    init_tracing(Some(&dirs.logs_dir));

    let dev_mode = std::env::var_os("MEOWOO_DEV").is_some();
    let settings = load_settings_with_env(
        &dirs,
        dev_mode,
        std::env::var_os("MEOWOO_MIXED_PORT").as_deref(),
    );
    let after_app_update = backend::has_pending_app_handoff(&dirs)
        || [
            meowoo_platform::app_update::ENV_UPDATE_READY_FILE,
            meowoo_platform::app_update::ENV_UPDATE_ROLLED_BACK,
        ]
        .iter()
        .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()));
    let resume_window = after_app_update
        .then(|| std::env::var(meowoo_platform::app_update::ENV_UPDATE_WINDOW).ok())
        .flatten();
    let (no_window, initial_page) = launch_window(no_window, cli.page, resume_window.as_deref());
    let mut initial_state = AppState::default();
    initial_state.focus_app_update =
        !no_window && cli.page.is_none() && initial_page == Some(Page::Settings);
    initial_state.mode = settings.effective_outbound_mode();
    initial_state.port_draft = settings.mixed_port.to_string();
    initial_state.settings = settings.clone();
    if after_app_update {
        initial_state.update_restore = meowoo_model::UpdateRestore::Restoring;
    }
    initial_state.config_path_display = dirs.config_yaml.to_string_lossy().into_owned();

    let isolated_data_dir = env_data_dir.as_deref().is_some_and(|d| !d.is_empty());
    let helper_policy = resolve_helper_endpoint_from_env(false, isolated_data_dir);
    let sysproxy_policy = resolve_system_proxy_policy_from_env(false);

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<UiCommand>(128);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    // Start backend in Hibernate stream profile until a `meowoo-window` connects and opens.
    let _ = cmd_tx.try_send(UiCommand::SetUiVisibility {
        main_visible: false,
        popover_visible: false,
    });

    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<Arc<IpcServerHandle>, String>>(1);
    let (backend_done_tx, backend_done_rx) = mpsc::sync_channel::<()>(1);

    let tray_coalescer = Arc::new(TraySyncCoalescer::new(!no_tray));
    let tray_for_backend = Arc::clone(&tray_coalescer);
    let cmd_tx_backend = cmd_tx.clone();
    let initial_for_server = initial_state;
    let allow_auto_app_update = !isolated_data_dir;

    let backend_thread = std::thread::Builder::new()
        .name("meowoo-backend-rt".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_name("meowoo-backend")
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let _ = ready_tx.send(Err(format!("failed to create tokio runtime: {err}")));
                    let _ = backend_done_tx.try_send(());
                    return;
                }
            };

            let shutdown_token = CancellationToken::new();
            let pump_handle = rt.block_on(async move {
                let window_mgr = Arc::new(WindowProcessManager::new());
                let rt_handle = tokio::runtime::Handle::current();
                let ipc_slot: Arc<Mutex<Weak<IpcServerHandle>>> = Arc::new(Mutex::new(Weak::new()));

                let open_handler: GenerationalOpenMainWindowHandler = {
                    let window_mgr = Arc::clone(&window_mgr);
                    let rt_handle = rt_handle.clone();
                    let ipc_slot = Arc::clone(&ipc_slot);
                    Arc::new(move |page, generation| {
                        let server = ipc_slot.lock().ok().and_then(|g| g.upgrade());
                        if let Some(server) = server {
                            let sock = server.socket_path().to_path_buf();
                            window_mgr.spawn_window(&rt_handle, &sock, page, generation, &server);
                        }
                    })
                };

                let ipc_server = match spawn_ipc_server_with_open_generation(
                    IpcServerConfig::for_data_dir(&dirs.root),
                    initial_for_server,
                    cmd_tx_backend.clone(),
                    Some(open_handler),
                ) {
                    Ok(handle) => Arc::new(handle),
                    Err(err) => {
                        let _ = ready_tx.send(Err(format!("failed to bind ui.sock: {err}")));
                        return None;
                    }
                };
                if let Ok(mut guard) = ipc_slot.lock() {
                    *guard = Arc::downgrade(&ipc_server);
                }
                {
                    let tray_on_disconnect = Arc::clone(&tray_for_backend);
                    let server_weak = Arc::downgrade(&ipc_server);
                    ipc_server.set_on_last_ui_disconnected(Arc::new(move || {
                        if let Some(server) = server_weak.upgrade() {
                            tray_on_disconnect.schedule(&server, None, false);
                        }
                    }));
                }

                // Acknowledge self-update readiness only once the single-instance lock AND `ui.sock`
                // server are live and ready to accept connections.
                match meowoo_platform::app_update::acknowledge_update_ready_from_env() {
                    Ok(true) => ipc_server.confirm_app_update(),
                    Ok(false) => {}
                    Err(err) => warn!(error = %err, "failed to acknowledge app update readiness"),
                }

                let _ = ready_tx.send(Ok(Arc::clone(&ipc_server)));

                // Pump backend events into the authoritative IPC snapshot & coalesced native tray sync.
                let pump_server = Arc::clone(&ipc_server);
                let pump_tray = Arc::clone(&tray_for_backend);
                let pump_handle = match std::thread::Builder::new()
                    .name("meowoo-ipc-event-pump".into())
                    .spawn(move || {
                        let mut rate_smoother = StatusBarRateSmoother::default();
                        let mut last_traffic_presentation: Option<StatusBarPresentation> = None;
                        while let Ok(event) = ev_rx.recv() {
                            let is_takeover_prompt =
                                matches!(event, BackendEvent::SystemProxyTakeoverRequired(_));
                            let is_traffic = matches!(event, BackendEvent::Traffic(_));
                            let (was_taking_over, _, _) = pump_server.tray_traffic_snapshot();
                            let affects_tray = event_affects_tray(&event, was_taking_over);
                            pump_server.publish_event(event);
                            let (now_taking_over, up_bps, down_bps) =
                                pump_server.tray_traffic_snapshot();
                            if is_traffic {
                                let next_presentation = rate_smoother.on_traffic_tick(
                                    now_taking_over,
                                    up_bps,
                                    down_bps,
                                );
                                // Skip main-queue dispatch & AppState clone whenever the smoothed
                                // status-bar presentation did not change.
                                if now_taking_over
                                    && last_traffic_presentation.as_ref()
                                        != Some(&next_presentation)
                                {
                                    last_traffic_presentation = Some(next_presentation.clone());
                                    pump_tray.enqueue(&pump_server, TrayRefresh {presentation:Some(next_presentation), ..Default::default()});
                                }
                            } else if affects_tray || was_taking_over != now_taking_over {
                                let next_presentation = rate_smoother.sync_non_traffic(
                                    now_taking_over,
                                    up_bps,
                                    down_bps,
                                );
                                last_traffic_presentation = Some(next_presentation.clone());
                                pump_tray.schedule(&pump_server, Some(next_presentation), false);
                            }
                            if is_takeover_prompt && pump_server.connected_ui_count() == 0 {
                                let _ = pump_server.request_open_main_window(Some(Page::Settings));
                            }
                        }
                    }) {
                    Ok(handle) => Some(handle),
                    Err(err) => {
                        warn!(error = %err, "failed to spawn backend event pump thread");
                        None
                    }
                };

                // Graceful Unix signal handling (`SIGTERM` / `SIGINT`).
                let sig_cmd_tx = cmd_tx_backend.clone();
                let signal_task = tokio::spawn(async move {
                    #[cfg(unix)]
                    {
                        use tokio::signal::unix::{SignalKind, signal};
                        let mut sigterm = signal(SignalKind::terminate()).ok();
                        let mut sigint = signal(SignalKind::interrupt()).ok();
                        tokio::select! {
                            _ = async {
                                if let Some(s) = sigterm.as_mut() {
                                    s.recv().await;
                                } else {
                                    std::future::pending::<()>().await;
                                }
                            } => {
                                info!("received SIGTERM; initiating graceful Meowoo shutdown");
                            }
                            _ = async {
                                if let Some(s) = sigint.as_mut() {
                                    s.recv().await;
                                } else {
                                    std::future::pending::<()>().await;
                                }
                            } => {
                                info!("received SIGINT; initiating graceful Meowoo shutdown");
                            }
                        }
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = sig_cmd_tx.send(UiCommand::Quit);
                        })
                        .await;
                    }
                });

                // Open the initial on-demand window unless launched with `--background` / `MEOWOO_NO_WINDOW=1`.
                if !no_window {
                    let _ = ipc_server.request_open_main_window(initial_page);
                }

                // Pre-handoff hook for self-update: prevent new window spawns, send `Shutdown`
                // over `ui.sock`, and wait for active `meowoo-window` processes to exit BEFORE replacing `Meowoo.app`.
                let before_update_hook: backend::BeforeAppUpdateHandoff = {
                    let server = Arc::clone(&ipc_server);
                    let window_mgr = Arc::clone(&window_mgr);
                    Arc::new(move || {
                        let server = Arc::clone(&server);
                        let window_mgr = Arc::clone(&window_mgr);
                        Box::pin(async move {
                            let resume = window_mgr.suspend_for_handoff(Arc::clone(&server));
                            let notified = server
                                .shutdown_ui_clients(
                                    "applying app update",
                                    WINDOW_EXIT_WAIT_TIMEOUT,
                                )
                                .await;
                            info!(
                                notified,
                                "shut down active meowoo-window clients via ui.sock before app update"
                            );
                            window_mgr.wait_all_exited(WINDOW_EXIT_WAIT_TIMEOUT).await;
                            resume
                        })
                    })
                };

                let waker_slot: backend::SharedWaker = Arc::new(Mutex::new(None));
                backend::run_backend_with_launch(
                    backend::BackendLaunch {
                        tray_usage: if no_tray {None} else {
                            let server=Arc::downgrade(&ipc_server);
                            Some(Box::new(move |summary|{
                                if let Some(server)=server.upgrade() {
                                    server.update_background_usage(summary);
                                    tray_for_backend.schedule(&server,None,false);
                                }
                            }))
                        },
                        after_app_update,
                        dirs,
                        settings,
                        allow_auto_app_update,
                        helper_policy,
                        sysproxy_policy,
                        system_hosts_path: PathBuf::from(SYSTEM_HOSTS_PATH),
                        on_before_app_update_handoff: Some(before_update_hook),
                        shutdown: shutdown_token.clone(),
                    },
                    cmd_rx,
                    ev_tx,
                    waker_slot,
                )
                .await;

                shutdown_token.cancel();
                window_mgr.disable_spawning();
                signal_task.abort();
                let _ = ipc_server
                    .shutdown_ui_clients("meowoo shutting down", Duration::from_secs(1))
                    .await;
                ipc_server.shutdown().await;
                window_mgr.wait_all_exited(WINDOW_EXIT_WAIT_TIMEOUT).await;
                pump_handle
            });

            rt.shutdown_timeout(Duration::from_secs(2));
            if let Some(handle) = pump_handle {
                let _ = handle.join();
            }
            if !no_tray {
                stop_accessory_app_loop();
            }
            let _ = backend_done_tx.try_send(());
        });

    let backend_thread = match backend_thread {
        Ok(handle) => handle,
        Err(err) => {
            error!(error = %err, "failed to spawn meowoo backend runtime thread");
            eprintln!("meowoo: failed to spawn backend runtime thread: {err}");
            drop(single_instance_guard);
            std::process::exit(1);
        }
    };

    let ipc_server = match ready_rx.recv() {
        Ok(Ok(server)) => server,
        Ok(Err(reason)) => {
            error!(reason, "meowoo startup failed");
            eprintln!("meowoo: {reason}");
            let _ = backend_thread.join();
            drop(single_instance_guard);
            std::process::exit(1);
        }
        Err(_) => {
            error!("meowoo backend thread exited before startup completed");
            let _ = backend_thread.join();
            drop(single_instance_guard);
            std::process::exit(1);
        }
    };

    if no_tray {
        let _ = backend_done_rx.recv();
    } else {
        let tray_server = Arc::clone(&ipc_server);
        let tray_cmd_tx = cmd_tx.clone();
        let tray_sync = Arc::clone(&tray_coalescer);

        run_accessory_app_loop(move || {
            meowoo_tray::install(&tray_server.state_snapshot(), move |ev| match ev {
                NativeTrayEvent::LeftClickDown(_) | NativeTrayEvent::RightClickDown => {}
                NativeTrayEvent::ToggleSystemProxy => {
                    let _ = tray_cmd_tx.try_send(UiCommand::ToggleSystemProxy);
                    tray_sync.schedule(&tray_server, None, true);
                }
                NativeTrayEvent::ToggleTun => {
                    let snap = tray_server.state_snapshot();
                    if !snap.tun_status.is_busy() && !snap.helper_service.is_busy() {
                        let _ = tray_cmd_tx.try_send(UiCommand::ToggleTun);
                    }
                    tray_sync.schedule(&tray_server, None, true);
                }
                NativeTrayEvent::SetMode(mode) => {
                    let _ = tray_cmd_tx.try_send(UiCommand::SetMode(mode));
                    tray_sync.schedule(&tray_server, None, true);
                }
                NativeTrayEvent::Select(target) => {
                    let _ = tray_cmd_tx.try_send(tray_selection_command(target));
                    tray_sync.schedule(&tray_server, None, true);
                }
                NativeTrayEvent::Copy(kind) => {
                    if let Some(port) = tray_server
                        .tray_menu_snapshot()
                        .and_then(|m| m.quick.copy_port)
                        && !meowoo_tray::copy_proxy(kind, port)
                    {
                        warn!("failed to copy local proxy settings to the pasteboard");
                    }
                }
                NativeTrayEvent::RefreshExit => {
                    if tray_server
                        .tray_menu_snapshot()
                        .is_some_and(|m| m.quick.check_enabled)
                    {
                        let _ = tray_cmd_tx.try_send(UiCommand::RefreshExit);
                    }
                }
                NativeTrayEvent::AppUpdateAction => match tray_server.state_snapshot().app_update {
                    AppUpdateStatus::ReadyToRestart { .. } => {
                        let _ = tray_cmd_tx.try_send(UiCommand::RestartToApplyAppUpdate);
                    }
                    AppUpdateStatus::ManualDownloadRequired { release_url, .. } => {
                        let _ = tray_cmd_tx.try_send(UiCommand::OpenAppReleasePage(release_url));
                    }
                    _ => {
                        let _ = tray_server.request_open_main_window(Some(Page::Settings));
                        let _ = tray_cmd_tx.try_send(UiCommand::CheckAppUpdate);
                    }
                },
                NativeTrayEvent::OpenMain => {
                    let _ = tray_server.request_open_main_window(None);
                }
                NativeTrayEvent::Quit => {
                    let _ = tray_cmd_tx.try_send(UiCommand::Quit);
                }
            });
        });

        meowoo_tray::teardown();
    }

    let _ = cmd_tx.send(UiCommand::Quit);
    let _ = backend_thread.join();
    drop(single_instance_guard);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relaunch_restores_the_window_unless_overridden() {
        assert_eq!(launch_window(false, None, None), (false, None));
        assert_eq!(launch_window(false, None, Some("background")), (true, None));
        assert_eq!(
            launch_window(false, None, Some("logs")),
            (false, Some(Page::Logs))
        );
        assert_eq!(
            launch_window(false, Some(Page::Dns), Some("background")),
            (false, Some(Page::Dns))
        );
        assert_eq!(
            launch_window(true, None, Some("settings")),
            (true, Some(Page::Settings))
        );
    }

    #[test]
    fn tray_selections_send_the_original_ids_instead_of_display_labels() {
        assert_eq!(
            tray_selection_command(TraySelection::SwitchSubscription("sub-2".into())),
            UiCommand::SwitchSubscription("sub-2".into())
        );
        let name = "东京 & 香港 · 01";
        assert_eq!(
            tray_selection_command(TraySelection::SelectProxy {
                subscription_id: Some("sub-2".into()),
                group: "GLOBAL".into(),
                node: name.into(),
            }),
            UiCommand::SelectProxy {
                subscription_id: Some("sub-2".into()),
                group: "GLOBAL".into(),
                node: name.into(),
            }
        );
    }

    #[test]
    fn tray_updates_usage_exit_and_subscription_even_without_traffic_takeover() {
        for event in [
            BackendEvent::Subscriptions(Vec::new(), None),
            BackendEvent::Rules(Default::default()),
            BackendEvent::TrafficAccounting(Box::default()),
            BackendEvent::ExitChecking(1),
            BackendEvent::ExitIp {
                request: 1,
                checked_at: 1,
                country: None,
                ip: Some("203.0.113.23".into()),
                location: None,
            },
            BackendEvent::GroupDelayTesting {
                group: "GLOBAL".into(),
                testing: true,
            },
            BackendEvent::ActivePort(Port::DEV_MIXED),
            BackendEvent::Settings(Box::default()),
        ] {
            assert!(event_affects_tray(&event, false), "{event:?}");
        }
        assert!(!event_affects_tray(
            &BackendEvent::Connections(Default::default()),
            true
        ));
        assert!(!event_affects_tray(
            &BackendEvent::Traffic(Default::default()),
            false
        ));
    }

    #[test]
    fn rate_refresh_skips_menu_work_and_preserves_queued_checks() {
        let coalescer = TraySyncCoalescer::new(true);
        let rate = || TrayRefresh {
            presentation: Some(StatusBarPresentation::Inactive),
            ..Default::default()
        };
        assert!(coalescer.queue(rate()));
        assert!(!coalescer.pending.lock().unwrap().take().unwrap().menu);
        assert!(coalescer.queue(TrayRefresh {
            menu: true,
            force_checks: true,
            presentation: None
        }));
        assert!(!coalescer.queue(rate()));
        let pending = coalescer.pending.lock().unwrap().take().unwrap();
        assert!(pending.menu && pending.force_checks && pending.presentation.is_some());
    }

    #[tokio::test]
    async fn failed_handoff_allows_window_requests_again() {
        let temp = tempfile::tempdir().unwrap();
        let (commands, _receiver) = mpsc::sync_channel(4);
        let manager = Arc::new(WindowProcessManager::new());
        let observer = Arc::clone(&manager);
        let (opened, received) = mpsc::channel();
        let server = Arc::new(
            meowoo::ipc::spawn_ipc_server(
                IpcServerConfig::for_data_dir(temp.path()),
                AppState::default(),
                commands,
                Some(Arc::new(move |page| {
                    if !observer.spawning_disabled.load(Ordering::Acquire) {
                        opened.send(page).unwrap();
                    }
                })),
            )
            .unwrap(),
        );
        let resume = manager.suspend_for_handoff(Arc::clone(&server));
        let _ = server.request_open_main_window(None);
        assert!(received.try_recv().is_err());
        assert_eq!(resume.page, None);
        (resume.on_failure)();
        let _ = server.request_open_main_window(Some(Page::Settings));
        assert_eq!(received.try_recv().unwrap(), Some(Page::Settings));
        server.shutdown().await;
    }

    #[test]
    fn cli_parses_background_and_page_flags() {
        assert_eq!(parse_cli_args::<[&str; 0], _>([]), DaemonCli::default());
        assert_eq!(
            parse_cli_args(["--background", "--page", "settings"]),
            DaemonCli {
                background: true,
                page: Some(Page::Settings),
            }
        );
        assert_eq!(
            parse_cli_args(["--no-window", "--page=proxies"]),
            DaemonCli {
                background: true,
                page: Some(Page::Proxies),
            }
        );
    }

    #[test]
    fn rule_rollback_migrates_existing_settings_before_environment_overrides() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(temp.path().to_owned());
        dirs.ensure_layout().unwrap();
        let user = "DOMAIN,office.test,DIRECT";
        let raw = serde_json::json!({
            "mixed_port": 17890, "active_subscription_id": "office",
            "subscriptions": [{"id":"office","name":"Office"}],
            "rule_overlays": {"office":{
                "added_rules": [user],
                "moves": [{"rule":{"rule":user},"placement":{"kind":"before_first_fallback"}}],
                "disabled_rules":[{"rule":"MATCH,A"}]
            }}
        });
        std::fs::write(&dirs.settings_json, raw.to_string()).unwrap();
        std::fs::write(
            dirs.profile_path("office"),
            "rules:\n  - FINAL,skip\n  - MATCH,A\n  - MATCH,B\n",
        )
        .unwrap();
        let current = load_settings_with_env(&dirs, false, Some(OsStr::new("18999")));
        assert_eq!(current.mixed_port.get(), 18999);
        let mut saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&dirs.settings_json).unwrap()).unwrap();
        assert_eq!(saved["mixed_port"], 17890);
        assert_eq!(saved["subscriptions"][0]["name"], "Office");
        let mv = &mut saved["rule_overlays"]["office"]["moves"][0];
        assert_eq!(
            mv["placement"],
            serde_json::json!({"kind":"before","anchor":{"rule":"MATCH,B"}})
        );
        mv.as_object_mut().unwrap().remove("follow_fallback");
        let old: AppSettings = serde_json::from_value(saved).unwrap();
        let previous = meowoo_model::rule_overlay::apply_legacy_meow_rule_overlay(
            &["MATCH,A".into(), "MATCH,B".into()],
            old.active_rule_overlay(),
        );
        assert_eq!(previous.raw_rules(), ["MATCH,A", user, "MATCH,B"]);
        assert!(previous.entries[0].disabled);
        let loaded = load_settings_with_env(&dirs, false, None);
        let changed = meowoo_model::rule_overlay::apply_meow_rule_overlay(
            &["MATCH,C".into(), "MATCH,B".into()],
            loaded.active_rule_overlay(),
        );
        assert_eq!(changed.raw_rules(), [user, "MATCH,C", "MATCH,B"]);
    }

    #[test]
    fn rule_rollback_retries_missing_profile_and_recovers_stable_occurrences() {
        use meowoo_model::rule_overlay::apply_meow_rule_overlay;
        use meowoo_model::{RuleOverlay, RuleRef};

        let temp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(temp.path().to_owned());
        dirs.ensure_layout().unwrap();
        let user = "DOMAIN,x.test,REJECT";
        let raw = serde_json::json!({
            "subscriptions": [{"id":"office", "name":"Office"}],
            "rule_overlays": {"office":{
                "added_rules": [user],
                "moves": [{"rule":{"rule":user, "occurrence":1},
                           "placement":{"kind":"before_first_fallback"}}],
                "disabled_rules":[{"rule":user}]
            }}
        });
        std::fs::write(&dirs.settings_json, raw.to_string()).unwrap();
        let saved_overlay = || {
            let saved: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&dirs.settings_json).unwrap()).unwrap();
            saved["rule_overlays"]["office"].clone()
        };
        for yaml in [None, Some("rules: [")] {
            if let Some(yaml) = yaml {
                std::fs::write(dirs.profile_path("office"), yaml).unwrap();
            }
            load_settings_with_env(&dirs, false, None);
            let wire = saved_overlay();
            let mv = &wire["moves"][0];
            assert_eq!(mv["placement"]["kind"], "before");
            assert_eq!(mv["placement"]["anchor"], mv["rule"]);
            let pending: RuleOverlay = serde_json::from_value(wire).unwrap();
            assert!(pending.needs_fallback_migration());
        }

        std::fs::write(dirs.profile_path("office"), "rules:\n  - MATCH,DIRECT\n").unwrap();
        load_settings_with_env(&dirs, false, None);
        let mut wire = saved_overlay();
        let restored: RuleOverlay = serde_json::from_value(wire.clone()).unwrap();
        assert!(!restored.needs_fallback_migration());
        assert_eq!(restored.moves[0].rule, RuleRef::new(user, 1));
        assert_eq!(restored.disabled_rules, [RuleRef::new(user, 0)]);
        assert_eq!(
            wire["moves"][0]["placement"]["anchor"]["rule"],
            "MATCH,DIRECT"
        );
        wire.as_object_mut().unwrap().remove("stable_occurrences");
        wire["moves"][0]
            .as_object_mut()
            .unwrap()
            .remove("follow_fallback");
        let old: RuleOverlay = serde_json::from_value(wire).unwrap();
        let base = ["MATCH,DIRECT".to_owned()];
        let resolved = apply_meow_rule_overlay(&base, Some(&old));
        assert_eq!(resolved.raw_rules(), [user, "MATCH,DIRECT"]);
        assert!(!resolved.has_disabled());
    }

    #[test]
    fn rule_rollback_remaps_duplicate_moves_anchors_and_disabled_references() {
        use meowoo_model::rule_overlay::{apply_legacy_meow_rule_overlay, apply_meow_rule_overlay};
        use meowoo_model::{ResolvedRules, RuleOverlay, RulePlacement, RuleRef};

        let user = "DOMAIN,x.test,REJECT";
        let marker = "DOMAIN,marker.test,DIRECT";
        let base = [
            marker.to_owned(),
            "MATCH,DIRECT".into(),
            user.into(),
            user.into(),
            user.into(),
        ];
        let mut overlay = RuleOverlay::default();
        overlay.insert_user_rule(user, &base[..3]);
        overlay.insert_user_rule(user, &base[..2]);
        overlay.set_disabled(RuleRef::new(user, 0), true);
        overlay.set_disabled(RuleRef::new(user, 2), true);
        overlay.record_move(RuleRef::new(user, 2), RulePlacement::Top, &base);
        overlay.record_move(
            RuleRef::new(marker, 0),
            RulePlacement::After {
                anchor: RuleRef::new(user, 1),
            },
            &base,
        );
        overlay.record_move(
            RuleRef::new(user, 0),
            RulePlacement::Before {
                anchor: RuleRef::new(user, 3),
            },
            &base,
        );
        let rows = |rules: ResolvedRules| {
            rules
                .entries
                .into_iter()
                .map(|e| (e.raw, e.disabled))
                .collect::<Vec<_>>()
        };
        for count in [0, 3, 1, 2] {
            let profile = &base[..2 + count];
            overlay.refresh_fallback_anchors(profile);
            let expected = rows(apply_meow_rule_overlay(profile, Some(&overlay)));
            let mut wire = serde_json::to_value(&overlay).unwrap();
            assert_eq!(
                serde_json::from_value::<RuleOverlay>(wire.clone()).unwrap(),
                overlay
            );
            wire.as_object_mut().unwrap().remove("stable_occurrences");
            for mv in wire["moves"].as_array_mut().unwrap() {
                mv.as_object_mut().unwrap().remove("follow_fallback");
            }
            let old: RuleOverlay = serde_json::from_value(wire).unwrap();
            assert_eq!(old.moves[0].rule, RuleRef::new(user, count));
            assert_eq!(old.moves[1].rule, RuleRef::new(user, count + 1));
            assert_eq!(
                rows(apply_legacy_meow_rule_overlay(profile, Some(&old))),
                expected
            );
            assert_eq!(rows(apply_meow_rule_overlay(profile, Some(&old))), expected);
        }
    }

    #[test]
    fn rule_rollback_saves_concrete_anchors_and_preserves_manual_moves() {
        use meowoo_model::rule_overlay::{apply_legacy_meow_rule_overlay, apply_meow_rule_overlay};
        use meowoo_model::{RuleOverlay, RulePlacement, RuleRef};

        let user = "DOMAIN,example.test,DIRECT";
        let mut overlay = RuleOverlay::default();
        let mut base = vec!["DOMAIN,other.test,REJECT".to_owned()];
        overlay.insert_user_rule(user, &base);
        for step in 0..4 {
            match step {
                1 => base.push("MATCH,A".into()),
                2 => base[1] = "MATCH,B".into(),
                3 => overlay.record_move(RuleRef::new(user, 0), RulePlacement::Top, &base),
                _ => {}
            }
            overlay.refresh_fallback_anchors(&base);
            let mut wire = serde_json::to_value(&overlay).unwrap();
            assert_eq!(
                serde_json::from_value::<RuleOverlay>(wire.clone()).unwrap(),
                overlay
            );
            for mv in wire["moves"].as_array_mut().unwrap() {
                assert!(matches!(
                    mv["placement"]["kind"].as_str(),
                    Some("before" | "after" | "top")
                ));
                mv.as_object_mut().unwrap().remove("follow_fallback");
            }
            let legacy = serde_json::from_value::<RuleOverlay>(wire).unwrap();
            assert_eq!(
                apply_legacy_meow_rule_overlay(&base, Some(&legacy)),
                apply_meow_rule_overlay(&base, Some(&overlay))
            );
        }
    }

    #[test]
    fn env_overrides_data_dir_and_mixed_port_safely() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dirs = resolve_app_dirs(Some(tmp.path().as_os_str()));
        assert_eq!(dirs.root, tmp.path());

        let settings = load_settings_with_env(&dirs, false, Some(OsStr::new("18999")));
        assert_eq!(settings.mixed_port.get(), 18999);

        // Privileged port (< 1024) is ignored and falls back safely.
        let fallback = load_settings_with_env(&dirs, true, Some(OsStr::new("80")));
        assert_eq!(fallback.mixed_port, Port::DEV_MIXED);
    }

    #[test]
    fn verify_meowoo_live_e2e_checks_actual_pid_and_control_sock_names() {
        let dirs = AppDirs::from_root(PathBuf::from("/tmp/meowoo-check"));
        let pid_name = dirs
            .pid_file
            .file_name()
            .and_then(OsStr::to_str)
            .expect("pid filename");
        let sock_name = dirs
            .control_sock
            .file_name()
            .and_then(OsStr::to_str)
            .expect("control socket filename");

        let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates dir")
            .parent()
            .expect("workspace root")
            .join(".agents/skills/verify-meowoo/scripts/verify-meowoo.sh");
        let script = std::fs::read_to_string(&script_path).expect("read verify-meowoo.sh");

        let expected_pid = format!("${{data_dir}}/{pid_name}");
        let expected_sock = format!("${{data_dir}}/{sock_name}");
        assert!(
            script.contains(&expected_pid),
            "verify-meowoo.sh must check stale pid file '{expected_pid}'"
        );
        assert!(
            script.contains(&expected_sock),
            "verify-meowoo.sh must check stale socket '{expected_sock}'"
        );
        assert!(
            !script.contains("control.sock"),
            "verify-meowoo.sh still references stale name 'control.sock'"
        );
    }

    #[test]
    fn verify_meowoo_resident_audit_checks_linkage_zero_window_residual_and_footprint_cap() {
        let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates dir")
            .parent()
            .expect("workspace root")
            .join(".agents/skills/verify-meowoo/scripts/verify-meowoo.sh");
        let script = std::fs::read_to_string(&script_path).expect("read verify-meowoo.sh");

        for required in [
            "resident-audit)",
            "cmd_resident_audit()",
            "otool -L",
            "Metal|QuartzCore|AVFoundation|IOSurface",
            "max_footprint_mb=\"20\"",
            "limit_mb * 1_000_000",
            "trap cleanup_resident_daemon EXIT INT TERM",
            "subprocess.check_output([\"ps\", \"-eo\", \"pid=,args=\"]",
            "proc_pid_rusage",
            "residual_windows",
            "sock_mode",
        ] {
            assert!(
                script.contains(required),
                "verify-meowoo.sh resident-audit must enforce '{required}'"
            );
        }
        assert!(
            !script.contains("ps -eo pid=,args= | uv run python -"),
            "verify-meowoo.sh must not pipe ps into `python - <<'PY'` (heredoc overrides stdin)"
        );
    }
}
