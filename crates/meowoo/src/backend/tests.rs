#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashSet;
use std::sync::atomic::AtomicUsize;

use super::*;
use meowoo_core_manager::extract_base_rules;
use meowoo_model::{CoreStatus, PAC_AUTO_CONFIG_ENDPOINT, SystemProxyConflictKind};
use meowoo_platform::{OsProxySnapshot, ProxyEndpoint};

mod core_download;
mod core_version;
mod dns_rollback;
mod helper_upgrade;
mod live_backend_accounting;
mod live_backend_chain;
mod live_backend_dns;
mod live_backend_edit;
mod live_backend_handoff;
mod live_backend_helper;
mod live_backend_isolation;
mod live_backend_profiles;
mod live_backend_rules;
mod live_backend_runtime;
mod live_backend_session;
pub(super) mod live_backend_update_rules;
mod live_backend_visibility;
mod profiles;
mod proxy_selection;
mod recovery;
mod rule_reload;
mod settings_persistence;
mod startup_ports;
mod startup_recovery;
mod stream_supervision;
mod subscription_import;
mod system_hosts;
mod system_proxy;
mod traffic_accounting;
mod visibility;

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

fn usage_request(id: &str) -> SubscriptionRequest {
    let (emit, _events) = test_emitter();
    SubscriptionRequest::Usage(usage::SyncReceipt::new(&emit, 1, id.to_owned()))
}

fn test_emitter() -> (Arc<Emitter>, mpsc::Receiver<BackendEvent>) {
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(64);
    let waker: SharedWaker = Arc::new(Mutex::new(None));
    (
        Arc::new(Emitter {
            tx: ev_tx.into(),
            waker: Some(waker),
        }),
        ev_rx,
    )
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
    credentials: &Arc<meowoo_platform::InMemoryCredentialStore>,
    jobs: &mut CoreUpdateJobs,
    emit: &Arc<Emitter>,
) {
    dispatch_isolated_with_client(cmd, dirs, settings, credentials, jobs, emit, None).await;
}

async fn dispatch_isolated_with_client(
    cmd: UiCommand,
    dirs: &AppDirs,
    settings: &mut AppSettings,
    credentials: &Arc<meowoo_platform::InMemoryCredentialStore>,
    jobs: &mut CoreUpdateJobs,
    emit: &Arc<Emitter>,
    client: Option<CoreClient>,
) {
    let mut rt = isolated_runtime(dirs, settings, credentials, emit);
    rt.client = client;
    rt.core_updates = std::mem::take(jobs);
    rt.handle_command(cmd).await;
    while let Some(result) = rt.subscriptions.tasks.join_next_with_id().await {
        if let Some(download) = rt.subscriptions.complete(result, &rt.emit) {
            rt.finish_subscription(download).await;
        }
    }
    *settings = rt.settings;
    *jobs = rt.core_updates;
}

pub(super) fn validated_runtime() -> (
    tempfile::TempDir,
    BackendRuntime<
        meowoo_platform::InMemorySystemProxy,
        MacHelperInstaller,
        meowoo_platform::InMemoryCredentialStore,
    >,
    mpsc::Receiver<BackendEvent>,
) {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().join("app"));
    dirs.ensure_layout().unwrap();
    let validator = temp.path().join("validate");
    std::fs::write(
        &validator,
        "#!/bin/sh\ntest \"$1\" = -t && test -s \"$6\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&validator, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (emit, events) = test_emitter();
    let mut rt = isolated_runtime(&dirs, &AppSettings::default(), &Default::default(), &emit);
    rt.store = CoreStore::new(dirs, Some(validator));
    (temp, rt, events)
}

fn isolated_runtime(
    dirs: &AppDirs,
    settings: &AppSettings,
    credentials: &Arc<meowoo_platform::InMemoryCredentialStore>,
    emit: &Arc<Emitter>,
) -> BackendRuntime<
    meowoo_platform::InMemorySystemProxy,
    MacHelperInstaller,
    meowoo_platform::InMemoryCredentialStore,
> {
    let shutdown = CancellationToken::new();
    let mut machine = CoreMachine::new();
    let _ = step_supervision_running(&mut machine, "0.30.0".into(), Some(1), false);
    let (tx, _rx) = async_mpsc::channel(8);
    let service = Arc::new(SystemProxyService::new(
        meowoo_platform::InMemorySystemProxy::new(),
    ));
    BackendRuntime {
        dirs: dirs.clone(),
        store: CoreStore::new(dirs.clone(), None),
        sysproxy_coord: SysproxyCoordinator::new(service, SystemProxyState::Off),
        system_hosts_path: dirs.root.join("system-hosts.isolated"),
        system_hosts: SystemHostsSnapshot::default(),
        system_hosts_fingerprint: None,
        keychain: Arc::clone(credentials),
        settings: settings.clone(),
        active_port: settings.mixed_port,
        mode: OutboundMode::Rule,
        machine,
        managed_core: None,
        pending_core: Default::default(),
        helper: isolated_helper(),
        client: None,
        streams: StreamSupervisor::with_shutdown(shutdown.clone()),
        accounting: TrafficAccountingRuntime::load(dirs.traffic_ledger_json.clone(), unix_now()),
        delay_test: None,
        backoff_deadline: None,
        internal_tx: tx,
        app_updater: AppUpdateRuntime::new(dirs, false, false, emit),
        core_updates: CoreUpdateJobs::default(),
        subscriptions: SubscriptionJobs::default(),
        queries: QueryJobs::default(),
        shutdown,
        emit: Arc::clone(emit),
    }
}

async fn drive_coord_until_idle<B: SystemProxyBackend + 'static>(
    coord: &mut SysproxyCoordinator<B>,
    emit: &Emitter,
) {
    while coord.is_busy() {
        let done = tokio::time::timeout(Duration::from_secs(3), coord.writes.join_next())
            .await
            .expect("sysproxy task timed out")
            .expect("sysproxy done channel closed");
        coord.on_task_done(done, emit);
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
    // Allocate from a dedicated non-ephemeral range (below macOS's 49152..=65535 ephemeral pool)
    // using a process-wide atomic cursor seeded by PID so concurrent tests never collide with each
    // other or with OS ephemeral client sockets.
    use std::sync::atomic::AtomicU16;
    const BASE: u16 = 24000;
    const SPAN: u16 = 20000;
    static NEXT: AtomicU16 = AtomicU16::new(0);

    let seed = std::process::id().wrapping_mul(131) % u32::from(SPAN);
    for _ in 0..SPAN {
        let step = u32::from(NEXT.fetch_add(1, Ordering::Relaxed));
        if let Ok(offset) = u16::try_from((seed + step) % u32::from(SPAN)) {
            let candidate = BASE + offset;
            if let Ok(sock) = std::net::TcpListener::bind(("127.0.0.1", candidate)) {
                drop(sock);
                return Port::try_new(candidate).expect("test port >= 1024");
            }
        }
    }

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
        let proxy = PolicySystemProxy::from_policy(&SystemProxyPolicy::Production);
        assert!(
            proxy.uses_host_os(),
            "SystemProxyPolicy::Production must select the host macOS proxy backend"
        );
        let svc = SystemProxyService::new(proxy);
        let _ = svc
            .inspect(port)
            .expect("read-only production inspect via /usr/sbin/scutil");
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
    assert!(
        !PolicySystemProxy::from_policy(&sysproxy_policy).uses_host_os(),
        "expected isolated PolicySystemProxy for mode '{mode}'"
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

    let (cmd_tx, cmd_rx) = async_mpsc::channel::<UiCommand>(32);
    let (ev_tx, ev_rx) = mpsc::sync_channel::<BackendEvent>(256);
    let waker: SharedWaker = Arc::new(Mutex::new(None));

    let actor = tokio::spawn(run_backend_with_launch(
        BackendLaunch {
            tray_usage: None,
            after_app_update: false,
            dirs: dirs.clone(),
            settings,
            allow_auto_app_update: false,
            helper_policy: HelperEndpointPolicy::DisabledForIsolation {
                reason: "sentinel isolation test",
            },
            sysproxy_policy,
            system_hosts_path: dirs.root.join("isolated-etc-hosts"),
            on_before_app_update_handoff: None,
            shutdown: CancellationToken::new(),
        },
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
            .try_send(UiCommand::ToggleSystemProxy)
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
                .try_send(UiCommand::SetMixedPort(port_b))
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
                .try_send(UiCommand::SetMixedPort(target_port))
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

    cmd_tx.try_send(UiCommand::Quit).expect("send quit");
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

async fn wait_edited_revision(
    rx: &mpsc::Receiver<BackendEvent>,
    subscription: Option<&str>,
    matches: impl Fn(&[meowoo_model::RuleEntry]) -> bool,
) -> u64 {
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            while let Ok(ev) = rx.try_recv() {
                if let BackendEvent::Rules(snapshot) = ev
                    && matches(&snapshot.rules)
                {
                    return snapshot.edit_revision(subscription);
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for edited rules")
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

struct MockControlWsServer {
    addr: std::net::SocketAddr,
    active_by_route: Arc<Mutex<std::collections::BTreeMap<String, usize>>>,
    seen_paths: Arc<Mutex<Vec<String>>>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl MockControlWsServer {
    async fn spawn() -> Self {
        use std::collections::BTreeMap;

        use base64::Engine as _;
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock ws server");
        let addr = listener.local_addr().expect("mock ws local addr");
        let active_by_route: Arc<Mutex<BTreeMap<String, usize>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let seen_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let cancel = CancellationToken::new();

        let srv_active = Arc::clone(&active_by_route);
        let srv_paths = Arc::clone(&seen_paths);
        let srv_cancel = cancel.clone();
        let task = tokio::spawn(async move {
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
                            let mut parts = request_line.split_whitespace();
                            let method = parts.next().unwrap_or("GET").to_string();
                            let full_path = parts.next().unwrap_or("/").to_string();
                            let route = full_path.split('?').next().unwrap_or("/").to_string();
                            let mut ws_key = String::new();
                            let mut content_len: usize = 0;
                            loop {
                                let mut hdr = String::new();
                                if reader.read_line(&mut hdr).await.unwrap_or(0) == 0 {
                                    break;
                                }
                                let trimmed = hdr.trim();
                                if trimmed.is_empty() {
                                    break;
                                }
                                if let Some((k, v)) = trimmed.split_once(':') {
                                    if k.eq_ignore_ascii_case("sec-websocket-key") {
                                        ws_key = v.trim().to_string();
                                    } else if k.eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                            if ws_key.is_empty() {
                                if content_len > 0 {
                                    let mut body = vec![0u8; content_len];
                                    let _ = reader.read_exact(&mut body).await;
                                }
                                let resp = if method == "PATCH" {
                                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                } else {
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                                };
                                let _ = w.write_all(resp.as_bytes()).await;
                                let _ = w.flush().await;
                                return;
                            }
                            let accept_input =
                                format!("{ws_key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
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
                                let _ = w
                                    .write_all(&ws_text_frame(br#"{"up":123,"down":456}"#))
                                    .await;
                            } else if route == "/memory" {
                                let _ = w
                                    .write_all(&ws_text_frame(br#"{"inuse":4096,"oslimit":0}"#))
                                    .await;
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

        Self {
            addr,
            active_by_route,
            seen_paths,
            cancel,
            task,
        }
    }

    async fn wait_for_routes(&self, expected: &[(&str, usize)]) {
        let target: std::collections::BTreeMap<String, usize> = expected
            .iter()
            .filter(|(_, c)| *c > 0)
            .map(|(k, c)| ((*k).to_string(), *c))
            .collect();
        let dl = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < dl {
            if *self.active_by_route.lock().expect("lock active") == target {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let actual = self.active_by_route.lock().expect("lock active").clone();
        panic!("timed out waiting for routes {target:?}; actual={actual:?}");
    }

    async fn wait_for_path(&self, expected: &str) {
        let dl = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < dl {
            if self
                .seen_paths
                .lock()
                .expect("lock paths")
                .iter()
                .any(|p| p == expected)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out waiting for WS path {expected}");
    }

    async fn shutdown(self) {
        self.cancel.cancel();
        let _ = self.task.await;
    }
}

async fn open_proxy_tunnel(
    mixed_port: u16,
    target_host: &str,
    sink_port: u16,
) -> tokio::net::TcpStream {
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

    stream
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

    let mut stream = open_proxy_tunnel(mixed_port, target_host, sink_port).await;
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

#[cfg(unix)]
struct RestartMockHelper {
    socket: PathBuf,
    api_sock: PathBuf,
    applied_calls: Arc<Mutex<Vec<(u16, String, bool)>>>,
    rollback_calls: Arc<std::sync::atomic::AtomicU32>,
    stop_calls: Arc<std::sync::atomic::AtomicU32>,
    fail_tun_apply_remaining: Arc<std::sync::atomic::AtomicU32>,
    state: Arc<tokio::sync::Mutex<RestartMockHelperState>>,
    cancel: CancellationToken,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

#[cfg(unix)]
struct RestartMockHelperState {
    core_running: bool,
    core_pid: Option<u32>,
    timeout_next_probe: bool,
    download_total: u64,
    tun_enabled: bool,
    mixed_port: u16,
    mode: String,
    port_holder: Option<tokio::net::TcpListener>,
}

#[cfg(unix)]
impl RestartMockHelper {
    async fn start(tmp: &Path) -> Self {
        Self::start_with_version(tmp, "0.30.5").await
    }

    async fn start_with_version(tmp: &Path, version: &'static str) -> Self {
        use meowoo_helper_proto::{
            HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, decode_request,
            encode_response,
        };
        use std::sync::atomic::AtomicU32;
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

        let socket = tmp.join("restart-mock-helper.sock");
        let api_sock = tmp.join("restart-mock-api.sock");
        let applied_calls: Arc<Mutex<Vec<(u16, String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let rollback_calls = Arc::new(AtomicU32::new(0));
        let stop_calls = Arc::new(AtomicU32::new(0));
        let fail_tun_apply_remaining = Arc::new(AtomicU32::new(0));
        let state = Arc::new(tokio::sync::Mutex::new(RestartMockHelperState {
            core_running: false,
            core_pid: None,
            timeout_next_probe: false,
            download_total: 0,
            tun_enabled: false,
            mixed_port: 0,
            mode: "rule".into(),
            port_holder: None,
        }));
        let cancel = CancellationToken::new();

        let api_listener = tokio::net::UnixListener::bind(&api_sock).expect("bind mock api sock");
        let api_state = Arc::clone(&state);
        let api_cancel = cancel.clone();
        let api_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = api_cancel.cancelled() => break,
                    accepted = api_listener.accept() => {
                        let Ok((mut stream, _)) = accepted else { continue };
                        let st = Arc::clone(&api_state);
                        tokio::spawn(async move {
                            let mut buf = [0u8; 4096];
                            let Ok(n) = stream.read(&mut buf).await else { return };
                            if n == 0 {
                                return;
                            }
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let first_line = req.lines().next().unwrap_or("");
                            let (status_line, body) = if first_line.starts_with("GET /version") {
                                ("200 OK", format!(r#"{{"version":"{version}"}}"#))
                            } else if first_line.starts_with("GET /connections") {
                                let total = st.lock().await.download_total;
                                ("200 OK", format!(r#"{{"downloadTotal":{total},"connections":[]}}"#))
                            } else if first_line.starts_with("PATCH /configs") {
                                if let Some((_, raw_body)) = req.split_once("\r\n\r\n")
                                    && let Ok(val) = serde_json::from_str::<serde_json::Value>(raw_body)
                                    && let Some(m) = val.get("mode").and_then(serde_json::Value::as_str)
                                {
                                    st.lock().await.mode = m.to_string();
                                }
                                ("204 No Content", String::new())
                            } else if first_line.starts_with("GET /configs") {
                                let guard = st.lock().await;
                                let body = serde_json::json!({
                                    "mixed-port": guard.mixed_port,
                                    "allow-lan": false,
                                    "mode": guard.mode,
                                    "log-level": "info",
                                    "tun-enable": guard.tun_enabled
                                })
                                .to_string();
                                ("200 OK", body)
                            } else if first_line.starts_with("GET /proxies") {
                                ("200 OK", r#"{"proxies":{}}"#.to_string())
                            } else if first_line.starts_with("GET /rules") {
                                ("200 OK", r#"{"rules":[]}"#.to_string())
                            } else {
                                ("200 OK", "{}".to_string())
                            };
                            let resp = format!(
                                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                        });
                    }
                }
            }
        });

        let helper_listener =
            tokio::net::UnixListener::bind(&socket).expect("bind mock helper sock");
        let srv_state = Arc::clone(&state);
        let srv_calls = Arc::clone(&applied_calls);
        let srv_rollbacks = Arc::clone(&rollback_calls);
        let srv_stops = Arc::clone(&stop_calls);
        let srv_fails = Arc::clone(&fail_tun_apply_remaining);
        let srv_api = api_sock.clone();
        let srv_cancel = cancel.clone();
        let helper_task = tokio::spawn(async move {
            let make_status = |g: &RestartMockHelperState, api: &Path| HelperStatus {
                protocol_version: PROTOCOL_VERSION,
                core_running: g.core_running,
                core_version: Some(version.into()),
                core_pid: g.core_pid,
                tun_enabled: g.tun_enabled,
                restart_count: 0,
                gave_up: false,
                control_socket_path: Some(api.display().to_string()),
            };
            loop {
                tokio::select! {
                    _ = srv_cancel.cancelled() => break,
                    accepted = helper_listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        let st = Arc::clone(&srv_state);
                        let calls = Arc::clone(&srv_calls);
                        let rollbacks = Arc::clone(&srv_rollbacks);
                        let stops = Arc::clone(&srv_stops);
                        let fails = Arc::clone(&srv_fails);
                        let api = srv_api.clone();
                        tokio::spawn(async move {
                            let (r, mut w) = stream.into_split();
                            let mut reader = BufReader::new(r);
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let resp = match decode_request(line.as_bytes()) {
                                Ok(HelperRequest::Ping | HelperRequest::Status) => {
                                    if std::mem::take(&mut st.lock().await.timeout_next_probe) {
                                        tokio::time::sleep(Duration::from_secs(3)).await;
                                        drop(w);
                                        return;
                                    }
                                    let g = st.lock().await;
                                    HelperResponse::Ok {
                                        status: make_status(&g, &api),
                                    }
                                }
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
                                        .expect("mixed-port");
                                    let mode = parsed
                                        .get("mode")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or("rule")
                                        .to_string();
                                    calls.lock().unwrap().push((port, mode.clone(), tun_enabled));

                                    if tun_enabled
                                        && fails
                                            .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                                                left.checked_sub(1)
                                            })
                                            .is_ok()
                                    {
                                        HelperResponse::Error {
                                            code: "tun_apply_failed".into(),
                                            message: "simulated macOS utun teardown race".into(),
                                        }
                                    } else {
                                        let mut g = st.lock().await;
                                        if g.port_holder.is_none() || g.mixed_port != port {
                                            g.port_holder = None;
                                            match tokio::net::TcpListener::bind(("127.0.0.1", port))
                                                .await
                                            {
                                                Ok(listener) => g.port_holder = Some(listener),
                                                Err(err) => {
                                                    let bytes = encode_response(
                                                        &HelperResponse::Error {
                                                            code: "spawn_failed".into(),
                                                            message: format!(
                                                                "bind 127.0.0.1:{port} failed: {err}"
                                                            ),
                                                        },
                                                    )
                                                    .expect("encode error");
                                                    let _ = w.write_all(&bytes).await;
                                                    let _ = w.shutdown().await;
                                                    return;
                                                }
                                            }
                                        }
                                        g.core_running = true;
                                        g.core_pid = Some(4242);
                                        g.tun_enabled = tun_enabled;
                                        g.mixed_port = port;
                                        g.mode = mode;
                                        HelperResponse::Ok {
                                            status: make_status(&g, &api),
                                        }
                                    }
                                }
                                Ok(op @ (HelperRequest::StopCore | HelperRequest::RollbackCore)) => {
                                    if op == HelperRequest::RollbackCore {
                                        rollbacks.fetch_add(1, Ordering::AcqRel);
                                    } else {
                                        stops.fetch_add(1, Ordering::AcqRel);
                                    }
                                    let mut g = st.lock().await;
                                    g.core_running = false;
                                    g.core_pid = None;
                                    g.tun_enabled = false;
                                    g.port_holder = None;
                                    HelperResponse::Ok {
                                        status: make_status(&g, &api),
                                    }
                                }
                                _ => HelperResponse::Error {
                                    code: "unexpected".into(),
                                    message: "unexpected request".into(),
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

        Self {
            socket,
            api_sock,
            applied_calls,
            rollback_calls,
            stop_calls,
            fail_tun_apply_remaining,
            state,
            cancel,
            tasks: vec![api_task, helper_task],
        }
    }

    async fn seed_running_core(&self, port: Port, mode: OutboundMode, tun_enabled: bool) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port.get()))
            .await
            .expect("bind seeded helper port");
        let mut g = self.state.lock().await;
        g.core_running = true;
        g.core_pid = Some(4242);
        g.tun_enabled = tun_enabled;
        g.mixed_port = port.get();
        g.mode = mode.as_api_str().to_string();
        g.port_holder = Some(listener);
    }

    fn bridge(&self) -> HelperBridge<SessionMockInstaller> {
        HelperBridge::new(
            HelperEndpointPolicy::IsolatedOverride(self.socket.clone()),
            Arc::new(SessionMockInstaller {
                installed: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            }),
            false,
        )
    }

    async fn shutdown(self) {
        self.cancel.cancel();
        self.state.lock().await.port_holder = None;
        for t in self.tasks {
            t.abort();
        }
    }
}

#[cfg(unix)]
#[test]
#[ignore = "internal cross-process sentinel child for stale meow.pid port holding test"]
fn stale_port_holder_sentinel_child() {
    let port: u16 = std::env::var("MEOWOO_TEST_HOLD_PORT")
        .expect("MEOWOO_TEST_HOLD_PORT")
        .parse()
        .expect("valid port");
    let _listener = std::net::TcpListener::bind(("127.0.0.1", port)).expect("bind held port");
    std::thread::sleep(Duration::from_secs(30));
}

fn usage_save(id: &str, cfg: &meowoo_model::StatsUsageConfig) -> UiCommand {
    UiCommand::SaveUsagePreferences {
        request_id: 42,
        subscription_id: id.into(),
        preferences: Some(meowoo_model::UsagePreferences {
            quota_bytes: cfg.quota_bytes.unwrap_or(1000),
            reset_day: cfg.reset_day,
            reset_offset: cfg.reset_offset,
            auto_parse_multiplier: cfg.auto_parse_multiplier,
            alerts_enabled: cfg.alerts_enabled,
            system_notifications_enabled: cfg.system_notifications_enabled,
            alert_thresholds_pct: cfg.alert_thresholds_pct.clone(),
        }),
    }
}
