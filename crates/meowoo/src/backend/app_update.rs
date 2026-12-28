use super::*;
use AppUpdateEffect::*;
use AppUpdateEvent::*;
use AppUpdateFailureStage::{Download as DownloadStage, Verify};
use AppUpdateInternalMsg::*;
use InstallEnvEvaluation::{ManualOnly, Replaceable};
use meowoo_model::AppUpdateStatus::Verifying;
use meowoo_platform::app_update::PreparedHandoff;
const UPDATE_ERROR: &str = "应用更新过程中发生错误，请展开详情或稍后重试。";

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct UpdateSession {
    pub(super) port: Port,
    pid: u32,
    under_helper: bool,
    started_at_unix: u64,
    version: String,
    accounting: crate::traffic_accounting::AccountingCheckpoint,
}

impl UpdateSession {
    fn path(dirs: &AppDirs) -> PathBuf {
        dirs.root.join("app-update-session.json")
    }

    pub(super) fn pending(dirs: &AppDirs) -> bool {
        Self::path(dirs).is_file()
    }

    pub(super) fn take(dirs: &AppDirs) -> Option<Self> {
        let path = Self::path(dirs);
        let data = std::fs::read(&path).ok()?;
        let _ = std::fs::remove_file(path);
        serde_json::from_slice(&data).ok()
    }

    pub(super) fn process_exists(&self) -> bool {
        ManagedCore::recorded_process_exists(self.pid)
    }
}

pub(super) struct ResumedCore {
    client: CoreClient,
    version: String,
    managed: Option<ManagedCore>,
    pub(super) port: Port,
    pub(super) mode: OutboundMode,
}

async fn read_live_core(
    client: CoreClient,
    reported_version: Option<&str>,
    tun: bool,
) -> Option<ResumedCore> {
    let timeout = HELPER_PROBE_TIMEOUT;
    let cfg = client.clone().with_timeout(timeout).configs().await.ok()?;
    if cfg.tun_enable != tun {
        return None;
    }
    let port = Port::try_new(cfg.mixed_port).ok()?;
    let live = health_check(&client, port.get(), timeout).await.ok()?;
    let binary = reported_version.and_then(CoreVersion::parse_api_version);
    Some(ResumedCore {
        client,
        version: CoreVersion::reconcile_live_version(&live, binary.as_ref()),
        managed: None,
        port,
        mode: OutboundMode::parse_lenient(&cfg.mode),
    })
}

#[cfg(target_os = "macos")]
async fn adopt_update_core(dirs: &AppDirs) -> Option<(ManagedCore, CoreClient)> {
    tokio::time::timeout(HELPER_PROBE_TIMEOUT, ManagedCore::adopt_for_update(dirs))
        .await
        .ok()?
}

pub(super) async fn find_update_core<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    helper: &mut HelperBridge<H>,
    emit: &Emitter,
) -> Option<ResumedCore> {
    if let Some(st) = helper.running_status().await
        && st.core_pid.is_some()
    {
        let client = make_helper_core_client(&st).ok()?;
        let session = read_live_core(client, st.core_version.as_deref(), st.tun_enabled).await?;
        helper.service_state = HelperServiceState::Installed;
        helper.adopt_core(&st);
        helper.publish(emit);
        return Some(session);
    }
    #[cfg(target_os = "macos")]
    if let Some((core, client)) = adopt_update_core(dirs).await {
        if let Some(mut session) = read_live_core(client, None, false).await {
            session.managed = Some(core);
            return Some(session);
        }
        core.detach_for_update();
    }
    None
}

pub(super) async fn update_port_available(port: Port, under_helper: bool) -> bool {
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

pub(super) struct StagedAppRelease {
    version: String,
    unpacked_app: PathBuf,
    target_bundle: PathBuf,
    current_exe: PathBuf,
}

impl Drop for StagedAppRelease {
    fn drop(&mut self) {
        // The verifier creates a private unpack directory. Handoff copies it to a separate stage.
        if let Some(directory) = self.unpacked_app.parent() {
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

pub(super) enum AppUpdateInternalMsg {
    Event(AppUpdateEvent),
    CheckDiscovered(u64, Box<ValidatedRelease>, InstallEnvEvaluation),
    VerifiedReady(u64, StagedAppRelease, String, Option<String>),
}

pub(super) struct AppUpdateRuntime {
    pub(super) machine: AppUpdateMachine,
    tx: async_mpsc::Sender<AppUpdateInternalMsg>,
    pub(super) rx: async_mpsc::Receiver<AppUpdateInternalMsg>,
    staged_release: Option<Arc<StagedAppRelease>>,
    pub(super) next_auto_check: Option<tokio::time::Instant>,
    allow_auto_check: bool,
    updates_dir: PathBuf,
    rollback_notice_path: PathBuf,
    pub(super) on_before_handoff: Option<BeforeAppUpdateHandoff>,
}

impl AppUpdateRuntime {
    pub(super) fn new(
        dirs: &AppDirs,
        allow_auto_check: bool,
        auto_check_enabled: bool,
        emit: &Emitter,
    ) -> Self {
        let rollback = std::env::var(ENV_UPDATE_ROLLED_BACK).ok();
        Self::new_with_rollback_env(
            dirs,
            allow_auto_check,
            auto_check_enabled,
            rollback.as_deref(),
            emit,
        )
    }

    pub(super) fn new_with_rollback_env(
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
        let bundle = startup_env.bundle_path();
        cleanup_stale_update_artifacts(
            &updates_dir,
            bundle.and_then(Path::parent),
            bundle.and_then(Path::file_name).and_then(|s| s.to_str()),
        );

        let mut runtime = Self {
            machine: AppUpdateMachine::new(),
            tx,
            rx,
            staged_release: None,
            next_auto_check: (allow_auto_check && auto_check_enabled)
                .then(|| tokio::time::Instant::now() + APP_UPDATE_INITIAL_CHECK_DELAY),
            allow_auto_check,
            updates_dir,
            rollback_notice_path,
            on_before_handoff: None,
        };
        let rollback = consume_rollback_notice(&runtime.rollback_notice_path)
            .map(|notice: RollbackNotice| RollbackObserved {
                failed_version: notice.failed_version,
                reason: notice.reason,
            })
            .or_else(|| {
                let version = env_rolled_back_version?.trim();
                (!version.is_empty()).then(|| RollbackObserved {
                    failed_version: version.into(),
                    reason: "新版本启动未就绪，已自动回滚至上一版本".into(),
                })
            });
        if let Some(event) = rollback {
            runtime.report_error(
                emit,
                event,
                "应用更新过程中发生错误，请查看详情或稍后重试。",
            );
        }
        runtime
    }

    fn advance(&mut self, emit: &Emitter, event: AppUpdateEvent) -> Vec<AppUpdateEffect> {
        let effects = self.machine.step(event);
        if !self.machine.has_staged_ready() {
            self.staged_release = None;
        }
        emit.send(BackendEvent::AppUpdateStatus(self.machine.status.clone()));
        effects
    }

    fn report_error(&mut self, emit: &Emitter, event: AppUpdateEvent, summary: &str) {
        for effect in self.advance(emit, event) {
            if let NotifyError { title, detail } = effect {
                emit.explain(title, summary, &detail);
            }
        }
    }

    pub(super) fn set_auto_check(&mut self, enabled: bool) {
        self.next_auto_check = (self.allow_auto_check && enabled)
            .then(|| tokio::time::Instant::now() + APP_UPDATE_CHECK_INTERVAL);
    }
}

impl<S: BackendServices> Runtime<S> {
    pub(super) fn open_release_page(&self, url: &str) {
        if let Err(err) = open_external_url(url) {
            self.emit.explain(
                "无法打开发布页",
                "无法调用系统浏览器打开发布页面，请手动访问。",
                &err,
            );
        }
    }

    pub(super) async fn step_app_update(&mut self, msg: AppUpdateInternalMsg) -> bool {
        let mut pending_offer = None;
        let machine = &self.app_updater.machine;
        let active = machine.active_op_id();
        let event = match msg {
            Event(RestartToUpdateRequested) if self.core_updating() => {
                self.emit.info("内核更新完成后即可重启应用");
                return false;
            }
            Event(RestartToUpdateRequested)
                if self.helper.busy() || self.sysproxy_coord.is_busy() =>
            {
                self.emit.info("代理设置正在生效，请稍后重启应用");
                return false;
            }
            Event(event) => event,
            CheckDiscovered(op_id, release, env_eval) if active == Some(op_id) => {
                let event = CheckFoundNewer {
                    op_id,
                    offer: release.to_offer(),
                    capability: env_eval.capability(),
                };
                if let Replaceable { bundle_path, .. } = env_eval {
                    pending_offer = Some((release, bundle_path));
                }
                event
            }
            VerifiedReady(op_id, staged, release_url, notes)
                if active == Some(op_id)
                    && matches!(&machine.status, Verifying { version } if *version == staged.version) =>
            {
                let version = staged.version.clone();
                self.app_updater.staged_release = Some(Arc::new(staged));
                VerifySucceeded {
                    op_id,
                    version,
                    release_url,
                    notes,
                }
            }
            CheckDiscovered(..) | VerifiedReady(..) => return false,
        };
        let proxy = self.machine.has_live_core().then_some(self.active_port);
        for effect in self.app_updater.advance(&self.emit, event) {
            let updater = &mut self.app_updater;
            match effect {
                StartCheck { op_id, .. } => {
                    let check = check_release(op_id, proxy, self.shutdown.clone());
                    spawn_reply(&updater.tx, check);
                }
                StartDownloadAndVerify { op_id, offer } => {
                    let pending = pending_offer
                        .take()
                        .filter(|(r, _)| r.version_str == offer.version);
                    if let Err(event) =
                        updater.start_download(op_id, pending, proxy, self.shutdown.clone())
                    {
                        updater.report_error(&self.emit, event, UPDATE_ERROR);
                    }
                }
                ApplyAndRestart { version } => {
                    return match prepare_verified_handoff(updater, &version).await {
                        Ok(handoff) => self.execute_apply_and_restart_handoff(handoff).await,
                        Err(reason) => self.fail_app_handoff(
                            reason,
                            "准备应用更新失败，请展开详情查看原因后重试。",
                        ),
                    };
                }
                OpenExternalUrl { url } => self.open_release_page(&url),
                NotifyError { title, detail } => {
                    self.emit.explain(title, UPDATE_ERROR, &detail);
                }
            }
        }
        false
    }

    pub(super) async fn confirm_update_owner_for_quit(
        &mut self,
        pending: Option<&UpdateSession>,
    ) -> bool {
        let Some(session) = pending else {
            return false;
        };
        if session.under_helper {
            if let Some(status) = self.helper.running_status().await
                && status.core_pid == Some(session.pid)
            {
                self.helper.core_pid = status.core_pid;
                self.helper.tun_desired = status.tun_enabled;
                return true;
            }
        } else {
            #[cfg(target_os = "macos")]
            if let Some((core, _)) = adopt_update_core(&self.dirs).await {
                if core.pid() == Some(session.pid) {
                    self.managed_core = Some(core);
                    return true;
                }
                core.detach_for_update();
            }
        }
        false
    }

    pub(super) async fn attach_update_core(
        &mut self,
        session: ResumedCore,
        checkpoint: Option<UpdateSession>,
    ) {
        if session.port != self.active_port {
            self.active_port = session.port;
            self.emit.send(BackendEvent::ActivePort(session.port));
        }
        if !self.sysproxy_coord.known_state().is_ours()
            && let Ok(state) =
                inspect_sysproxy(self.sysproxy_coord.service(), session.port.get()).await
        {
            self.sysproxy_coord.note_observed_state(state.clone());
            self.emit.send(BackendEvent::SystemProxy(state));
        }
        self.mode = session.mode;
        let under_helper = session.managed.is_none();
        self.managed_core = session.managed;
        let pid = active_core_pid(self.managed_core.as_ref(), &self.helper);
        let owner = (pid, under_helper, session.port);
        let (version, started_at, accounting) = match checkpoint {
            Some(c) if (Some(c.pid), c.under_helper, c.port) == owner => {
                let binary = CoreVersion::parse_api_version(&c.version);
                let version =
                    CoreVersion::reconcile_live_version(&session.version, binary.as_ref());
                (version, c.started_at_unix, Some(c.accounting))
            }
            _ => (session.version, unix_now(), None),
        };
        self.accounting
            .resume_live_core(
                &session.client,
                self.mode,
                &self.settings,
                unix_now(),
                accounting,
            )
            .await;
        self.client = Some(session.client);
        let effects = step_supervision_running_since(
            &mut self.machine,
            version,
            pid,
            under_helper,
            started_at,
        );
        self.publish_core_status();
        self.sync_streams_taking_over();
        self.execute_effects_with_rules(effects, RuleRestore::Adopt)
            .await;
    }

    fn save_update_session(&mut self) -> std::io::Result<()> {
        let path = UpdateSession::path(&self.dirs);
        let CoreStatus::Running {
            pid: Some(pid),
            ref version,
            started_at_unix,
            under_helper,
        } = self.machine.status
        else {
            let _ = std::fs::remove_file(path);
            return Ok(());
        };
        let session = UpdateSession {
            pid,
            port: self.active_port,
            under_helper,
            started_at_unix,
            version: version.clone(),
            accounting: self.accounting.checkpoint_for_update(unix_now())?,
        };
        let data = serde_json::to_vec(&session).map_err(std::io::Error::other)?;
        atomic_write_private(&path, &data)
    }

    fn fail_app_handoff(&mut self, reason: String, summary: &str) -> bool {
        self.app_updater.staged_release = None;
        self.app_updater
            .report_error(&self.emit, HandoffFailed { reason }, summary);
        false
    }

    pub(super) async fn execute_apply_and_restart_handoff(
        &mut self,
        mut handoff: PreparedHandoff,
    ) -> bool {
        let proxy = self.sysproxy_coord.desired_enabled_for_persistence();
        let settings = &mut self.settings;
        let old_proxy = settings.last_session_sysproxy_enabled.replace(proxy);
        let old_tun = settings
            .last_session_tun_enabled
            .replace(self.helper.wants_tun());
        let old_mode = settings.last_session_outbound_mode.replace(self.mode);
        if let Err(err) =
            save_settings(&self.dirs, settings).and_then(|()| self.save_update_session())
        {
            self.settings.last_session_sysproxy_enabled = old_proxy;
            self.settings.last_session_tun_enabled = old_tun;
            self.settings.last_session_outbound_mode = old_mode;
            handoff.cleanup();
            return self.fail_app_handoff(err.to_string(), "无法保存当前代理设置，已取消重启。");
        }
        let resume = if let Some(hook) = &self.app_updater.on_before_handoff {
            let window = hook().await;
            handoff.args.reopen_page = window.page;
            Some(window.on_failure)
        } else {
            None
        };
        if let Err(err) = handoff.spawn_detached() {
            let _ = std::fs::remove_file(UpdateSession::path(&self.dirs));
            handoff.cleanup();
            if let Some(resume) = resume {
                resume();
            }
            return self
                .fail_app_handoff(err.to_string(), "无法启动应用更新器，已保留当前代理连接。");
        }
        self.cancel_session_tasks().await;
        self.streams.disconnect();
        if let Some(core) = self.managed_core.take() {
            core.detach_for_update();
        }
        self.emit.send(BackendEvent::RequestAppQuitForUpdate);
        true
    }
}

async fn check_release(
    op_id: u64,
    proxy: Option<Port>,
    shutdown: CancellationToken,
) -> Option<AppUpdateInternalMsg> {
    let Some(arch) = current_macos_arch() else {
        return Some(Event(CheckFailed {
            op_id,
            reason: "当前平台暂不支持自动检查应用更新".into(),
        }));
    };
    let env_eval = detect_current_install_env();
    let check = request_update(proxy, |client| async move {
        client
            .fetch_manifest(DEFAULT_APP_UPDATE_MANIFEST_URL, arch)
            .await
    });
    Some(match cancel_first(&shutdown, check).await? {
        Ok(release) if release.version > current_app_version() => {
            CheckDiscovered(op_id, Box::new(release), env_eval)
        }
        Ok(_) => Event(CheckFoundUpToDate {
            op_id,
            checked_at_unix: unix_now(),
        }),
        Err(reason) => Event(CheckFailed { op_id, reason }),
    })
}

impl AppUpdateRuntime {
    fn start_download(
        &self,
        op_id: u64,
        offer: Option<(Box<ValidatedRelease>, PathBuf)>,
        proxy: Option<Port>,
        shutdown: CancellationToken,
    ) -> Result<(), AppUpdateEvent> {
        let failed = move |stage, reason: String| DownloadOrVerifyFailed {
            op_id,
            stage,
            reason,
        };
        let (release, target_bundle) =
            offer.ok_or_else(|| failed(DownloadStage, "缺少待下载版本的清单上下文".into()))?;
        let public_key_b64 = EMBEDDED_UPDATE_PUBLIC_KEY
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .ok_or_else(|| failed(Verify, "当前构建未嵌入离线更新验签公钥".into()))?;
        let current_exe = std::env::current_exe()
            .map_err(|_| failed(Verify, "无法定位当前运行可执行文件路径".into()))?;
        let dir = self.updates_dir.clone();
        let tx = self.tx.clone();
        spawn_reply(&self.tx, async move {
            let zip =
                TemporaryFile(dir.join(format!("download-{}-{op_id}.zip", std::process::id())));
            let progress = |received_bytes, total_bytes| {
                let _ = tx.try_send(Event(DownloadProgress {
                    op_id,
                    received_bytes,
                    total_bytes,
                }));
            };
            let asset = &release.asset;
            let dest = zip.path();
            let download = request_update(proxy, |client| async move {
                client
                    .download_archive_to_file(&asset.url, asset.size, dest, progress)
                    .await
            });
            if let Err(reason) = cancel_first(&shutdown, download).await? {
                return Some(Event(failed(DownloadStage, reason)));
            }
            tx.send(Event(DownloadFinished { op_id })).await.ok()?;
            let verified = zip
                .process(move |path| {
                    let expected = ArchiveExpectation {
                        current_version: &current_app_version(),
                        expected_version: &release.version_str,
                        expected_arch: &release.arch,
                        expected_asset_name: &release.asset.asset_name,
                        expected_size: release.asset.size,
                        expected_sha256: &release.asset.sha256,
                        signature_b64: &release.asset.signature,
                        public_key_b64,
                    };
                    let (_, unpacked_app) = verify_and_unpack_app_bundle(
                        path,
                        &expected,
                        &dir,
                        &default_codesign_policy(),
                    )
                    .map_err(|e| e.to_string())?;
                    let staged = StagedAppRelease {
                        version: release.version_str,
                        unpacked_app,
                        target_bundle,
                        current_exe,
                    };
                    Ok(VerifiedReady(
                        op_id,
                        staged,
                        release.release_url,
                        release.notes,
                    ))
                })
                .await;
            Some(verified.unwrap_or_else(|reason| Event(failed(Verify, reason))))
        });
        Ok(())
    }
}

async fn prepare_verified_handoff(
    app_updater: &AppUpdateRuntime,
    expected_version: &str,
) -> Result<PreparedHandoff, String> {
    let staged = app_updater
        .staged_release
        .as_ref()
        .filter(|s| s.version == expected_version)
        .ok_or("未找到已验签的新版本暂存包，请重新检查更新")?;
    if !staged.unpacked_app.is_dir() {
        return Err("已验签的新版本暂存目录已失效，请重新检查更新".into());
    }
    match detect_current_install_env() {
        Replaceable { bundle_path, .. } if bundle_path == staged.target_bundle => {}
        ManualOnly(reason) => return Err(reason.detail().into()),
        Replaceable { .. } => return Err("当前应用安装路径已发生变化，请重新检查更新".into()),
    }
    let staged = Arc::clone(staged);
    let notice_path = app_updater.rollback_notice_path.clone();

    tokio::task::spawn_blocking(move || {
        prepare_same_volume_handoff(
            &staged.target_bundle,
            &staged.unpacked_app,
            &staged.current_exe,
            &staged.version,
            Some(notice_path),
            LaunchModeArg::LaunchServices,
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("准备更新暂存任务中断: {e}"))?
}

fn current_app_version() -> AppVersion {
    AppVersion::parse_str(env!("CARGO_PKG_VERSION")).unwrap_or(AppVersion::new(0, 0, 0))
}

async fn request_update<T, F>(
    proxy: Option<Port>,
    request: impl Fn(AppUpdateClient) -> F,
) -> Result<T, String>
where
    F: Future<Output = Result<T, meowoo_platform::app_update::ManifestError>>,
{
    let client = |route| AppUpdateClient::new(route, UrlPolicy::ProductionGithubOnly);
    if let Some(port) = proxy
        && let Ok(proxied) = client(ProxyRoute::LoopbackMixedPort(port.get()))
        && let Ok(result) = request(proxied).await
    {
        return Ok(result);
    }
    let direct = client(ProxyRoute::Direct).map_err(|e| e.to_string())?;
    request(direct).await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_session_writes_restore_preferences_and_discard_only_the_stage() {
        use meowoo_platform::app_update::ApplyUpdateArgs;
        for fail_checkpoint in [false, true] {
            let (temp, mut rt, events) = crate::backend::tests::validated_runtime();
            rt.settings.last_session_tun_enabled = Some(true);
            rt.settings.last_session_outbound_mode = Some(OutboundMode::Direct);
            let original = rt.settings.clone();
            let blocked = if fail_checkpoint {
                UpdateSession::path(&rt.dirs)
            } else {
                rt.dirs.settings_json.clone()
            };
            std::fs::create_dir(&blocked).unwrap();
            let target = temp.path().join("current.app");
            let stage = temp.path().join("stage");
            std::fs::create_dir(&target).unwrap();
            std::fs::create_dir(&stage).unwrap();
            let handoff = PreparedHandoff {
                helper_bin: stage.join("missing-helper"),
                stage_dir: stage.clone(),
                args: ApplyUpdateArgs {
                    wait_pid: 1,
                    target_app: target.clone(),
                    staged_app: stage.join("staged.app"),
                    stage_dir: stage.clone(),
                    ready_file: stage.join("ready"),
                    ready_token: String::new(),
                    expected_version: "2.0.0".into(),
                    rollback_notice_file: None,
                    wait_timeout_ms: 1,
                    ready_timeout_ms: 1,
                    launch_mode: LaunchModeArg::LaunchServices,
                    reopen_page: None,
                },
            };
            rt.app_updater.machine.status = meowoo_model::AppUpdateStatus::Installing {
                version: "2.0.0".into(),
            };
            assert!(!rt.execute_apply_and_restart_handoff(handoff).await);
            assert_eq!(rt.settings, original);
            assert!(target.is_dir() && blocked.is_dir() && !stage.exists());
            assert!(rt.machine.has_live_core());
            let sent = events.try_iter().collect::<Vec<_>>();
            assert!(matches!(
                sent.as_slice(),
                [
                    BackendEvent::AppUpdateStatus(meowoo_model::AppUpdateStatus::Failed {
                        stage: AppUpdateFailureStage::Install,
                        ..
                    }),
                    BackendEvent::Toast(notice),
                ] if notice.level == ToastLevel::Error
            ));
        }
    }

    #[tokio::test]
    async fn stale_or_premature_verification_never_displaces_the_staged_release() {
        let (temp, mut runtime, _events) = crate::backend::tests::validated_runtime();
        runtime
            .app_updater
            .machine
            .step(CheckRequested { manual: true });
        let id = runtime.app_updater.machine.active_op_id().unwrap();
        for op_id in [id, id + 1] {
            let directory = temp.path().join(format!("unpacked-{op_id}"));
            let unpacked_app = directory.join("Meowoo.app");
            std::fs::create_dir_all(&unpacked_app).unwrap();
            let message = VerifiedReady(
                op_id,
                StagedAppRelease {
                    version: "2.0.0".into(),
                    unpacked_app,
                    current_exe: temp.path().join("current"),
                    target_bundle: temp.path().join("target"),
                },
                "https://example.test/2".into(),
                None,
            );
            assert!(!runtime.step_app_update(message).await);
            assert!(runtime.app_updater.staged_release.is_none());
            assert_eq!(runtime.app_updater.machine.active_op_id(), Some(id));
            assert!(!directory.exists());
        }
    }

    #[tokio::test]
    async fn busy_core_defers_handoff_then_missing_stage_fails_without_quitting() {
        use meowoo_model::{AppUpdateOffer, AppUpdateStatus, UpdateCapability};
        let (temp, mut rt, events) = crate::backend::tests::validated_runtime();
        let machine = &mut rt.app_updater.machine;
        machine.step(CheckRequested { manual: true });
        machine.step(CheckFoundNewer {
            op_id: machine.active_op_id().unwrap(),
            offer: AppUpdateOffer {
                version: "2.0.0".into(),
                release_url: "https://example.test/2".into(),
                notes: None,
                asset_name: "app.zip".into(),
                size_bytes: 1,
            },
            capability: UpdateCapability::Replaceable,
        });
        let op_id = machine.active_op_id().unwrap();
        machine.step(DownloadFinished { op_id });
        let stale_dir = temp.path().join("stale-version");
        std::fs::create_dir(&stale_dir).unwrap();
        let stale = VerifiedReady(
            op_id,
            StagedAppRelease {
                version: "1.9.9".into(),
                unpacked_app: stale_dir.join("old.app"),
                current_exe: temp.path().join("current"),
                target_bundle: temp.path().join("target"),
            },
            "https://example.test/old".into(),
            None,
        );
        assert!(!rt.step_app_update(stale).await);
        assert!(!stale_dir.exists());
        assert!(rt.app_updater.staged_release.is_none());
        assert_eq!(rt.app_updater.machine.active_op_id(), Some(op_id));
        assert!(events.try_recv().is_err());
        let directory = temp.path().join("unpacked");
        std::fs::create_dir(&directory).unwrap();
        let verified = VerifiedReady(
            op_id,
            StagedAppRelease {
                version: "2.0.0".into(),
                unpacked_app: directory.join("missing.app"),
                current_exe: temp.path().join("current"),
                target_bundle: temp.path().join("target"),
            },
            "https://example.test/2".into(),
            None,
        );
        assert!(!rt.step_app_update(verified).await);
        rt.machine.step(CoreEvent::UpgradeRequested {
            target_version: "0.33.0".into(),
        });
        assert!(!rt.step_app_update(Event(RestartToUpdateRequested)).await);
        assert!(directory.is_dir());
        assert_eq!(rt.app_updater.machine.staged_ready_version(), Some("2.0.0"));
        rt.machine.step(CoreEvent::UpgradeCanceled);
        assert!(!rt.step_app_update(Event(RestartToUpdateRequested)).await);
        assert!(
            matches!(&rt.app_updater.machine.status, AppUpdateStatus::Failed {
            stage: AppUpdateFailureStage::Install, reason, ..
        } if reason.contains("暂存目录已失效"))
        );
        assert!(!directory.exists() && !rt.app_updater.machine.has_staged_ready());
        let events = events.try_iter().collect::<Vec<_>>();
        assert!(!events.contains(&BackendEvent::RequestAppQuitForUpdate));
        assert_eq!(
            events
                .iter()
                .filter(|ev| matches!(ev, BackendEvent::Toast(t) if t.level == ToastLevel::Error))
                .count(),
            1
        );
    }

    #[test]
    fn verified_unpack_lives_until_the_last_handoff_reader_and_never_owns_the_target()
    -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let unpacked_app = root.path().join("unpacked-test/Meowoo.app");
        let target_bundle = root.path().join("Meowoo.app");
        std::fs::create_dir_all(&unpacked_app)?;
        std::fs::create_dir(&target_bundle)?;
        let staged = Arc::new(StagedAppRelease {
            version: "1.2.3".into(),
            unpacked_app: unpacked_app.clone(),
            target_bundle: target_bundle.clone(),
            current_exe: target_bundle.join("Contents/MacOS/meowoo"),
        });
        let reader = Arc::clone(&staged);
        drop(staged);
        assert!(unpacked_app.is_dir());
        drop(reader);
        assert!(!root.path().join("unpacked-test").exists());
        assert!(target_bundle.is_dir());
        Ok(())
    }

    #[tokio::test]
    async fn archive_lifetime_follows_blocking_verifier_after_waiter_is_aborted()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("test.zip");
        std::fs::write(&path, b"archive")?;
        let archive = TemporaryFile(path.clone());
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let (read, done) = tokio::sync::oneshot::channel();
        let waiter = tokio::spawn(archive.process(move |path| {
            let _ = started.send(());
            resume
                .recv_timeout(Duration::from_secs(5))
                .map_err(|err| err.to_string())?;
            let _ = read.send(std::fs::read(path));
            Ok(())
        }));
        ready.await?;
        waiter.abort();
        assert!(waiter.await.is_err_and(|err| err.is_cancelled()));
        assert!(path.exists());
        release.send(())?;
        assert_eq!(done.await??, b"archive");
        tokio::time::timeout(Duration::from_secs(2), async {
            while path.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        Ok(())
    }
}
