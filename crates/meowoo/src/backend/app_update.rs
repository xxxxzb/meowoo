use super::*;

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
    let timeout = Duration::from_secs(2);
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

pub(super) async fn find_update_core<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    helper: &mut HelperBridge<H>,
    emit: &Emitter,
) -> Option<ResumedCore> {
    if let Some(hc) = helper.client()
        && let Ok(st) = hc.with_timeout(Duration::from_secs(2)).status().await
        && st.core_running
        && st.core_pid.is_some()
    {
        let client = make_helper_core_client(&st).ok()?;
        let session = read_live_core(client, st.core_version.as_deref(), st.tun_enabled).await?;
        helper.service_state = HelperServiceState::Installed;
        helper.core_pid = st.core_pid;
        helper.tun_status = if st.tun_enabled {
            TunStatus::Running
        } else {
            TunStatus::Off
        };
        helper.tun_desired = st.tun_enabled;
        helper.consecutive_probe_failures = 0;
        emit.send(BackendEvent::HelperService(helper.service_state));
        emit.send(BackendEvent::Tun(helper.tun_status.clone()));
        return Some(session);
    }
    #[cfg(target_os = "macos")]
    if let Ok(Some((core, client))) =
        tokio::time::timeout(Duration::from_secs(2), ManagedCore::adopt_for_update(dirs)).await
    {
        if let Some(mut session) = read_live_core(client, None, false).await {
            session.managed = Some(core);
            return Some(session);
        }
        core.detach_for_update();
    }
    None
}

pub(super) async fn update_port_available(port: Port, under_helper: bool) -> bool {
    let address = ([127, 0, 0, 1], port.get());
    match std::net::TcpListener::bind(std::net::SocketAddr::from(address)) {
        Ok(_) => true,
        Err(err)
            if under_helper
                && matches!(
                    err.kind(),
                    std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                ) =>
        {
            // A user-mode bind can fail while the privileged listener is already gone.
            matches!(tokio::time::timeout(Duration::from_millis(200),
                tokio::net::TcpStream::connect(std::net::SocketAddr::from(address))).await,
                Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused)
        }
        Err(_) => false,
    }
}

struct StagedAppRelease {
    pub(super) version: String,
    unpacked_app: PathBuf,
    target_bundle: PathBuf,
    current_exe: PathBuf,
}

pub(super) enum AppUpdateInternalMsg {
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

pub(super) struct AppUpdateRuntime {
    pub(super) machine: AppUpdateMachine,
    pub(super) tx: async_mpsc::Sender<AppUpdateInternalMsg>,
    pub(super) rx: async_mpsc::Receiver<AppUpdateInternalMsg>,
    pending_offer: Option<(u64, ValidatedRelease, InstallEnvEvaluation)>,
    staged_release: Option<StagedAppRelease>,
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
        let env_rolled_back = std::env::var(ENV_UPDATE_ROLLED_BACK).ok();
        Self::new_with_rollback_env(
            dirs,
            allow_auto_check,
            auto_check_enabled,
            env_rolled_back.as_deref(),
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

    pub(super) fn set_auto_check(&mut self, enabled: bool) {
        self.next_auto_check = (self.allow_auto_check && enabled)
            .then(|| tokio::time::Instant::now() + APP_UPDATE_CHECK_INTERVAL);
    }

    fn cleanup_staged_unpack(staged: &StagedAppRelease) {
        if let Some(unpack_dir) = staged.unpacked_app.parent() {
            let _ = std::fs::remove_dir_all(unpack_dir);
        }
    }
}

impl<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> BackendRuntime<B, H, K>
{
    pub(super) async fn handle_app_update_internal(&mut self, msg: AppUpdateInternalMsg) -> bool {
        match msg {
            AppUpdateInternalMsg::Event(ev) => self.step_app_update(ev).await,
            AppUpdateInternalMsg::CheckDiscovered {
                op_id,
                release,
                env_eval,
            } => {
                if self.app_updater.machine.active_op_id() != Some(op_id) {
                    return false;
                }
                let capability = env_eval.capability();
                let offer = release.to_offer();
                self.app_updater.pending_offer = Some((op_id, release, env_eval));
                self.step_app_update(AppUpdateEvent::CheckFoundNewer {
                    op_id,
                    offer,
                    capability,
                })
                .await
            }
            AppUpdateInternalMsg::VerifiedReady {
                op_id,
                release,
                unpacked_app,
                target_bundle,
                current_exe,
            } => {
                if self.app_updater.machine.active_op_id() != Some(op_id) {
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
                let quit = self
                    .step_app_update(AppUpdateEvent::VerifySucceeded {
                        op_id,
                        version: release.version_str,
                        release_url: release.release_url,
                        notes: release.notes,
                    })
                    .await;
                if matches!(
                    self.app_updater.machine.status,
                    meowoo_model::AppUpdateStatus::ReadyToRestart { .. }
                ) {
                    if let Some(prev) = self.app_updater.staged_release.replace(next_staged) {
                        AppUpdateRuntime::cleanup_staged_unpack(&prev);
                    }
                } else {
                    AppUpdateRuntime::cleanup_staged_unpack(&next_staged);
                }
                quit
            }
        }
    }

    pub(super) async fn step_app_update(&mut self, event: AppUpdateEvent) -> bool {
        if matches!(event, AppUpdateEvent::RestartToUpdateRequested) {
            let busy = match self.machine.status {
                CoreStatus::Upgrading { .. } | CoreStatus::RollingBack { .. } => {
                    Some("内核更新完成后即可重启应用")
                }
                _ if self.helper.op_in_flight || self.sysproxy_coord.is_busy() => {
                    Some("代理设置正在生效，请稍后重启应用")
                }
                _ => None,
            };
            if let Some(message) = busy {
                self.emit.toast(ToastLevel::Info, message, None);
                return false;
            }
        }
        let effects = self.app_updater.machine.step(event);
        self.emit.send(BackendEvent::AppUpdateStatus(
            self.app_updater.machine.status.clone(),
        ));

        for effect in effects {
            match effect {
                AppUpdateEffect::StartCheck { op_id, .. } => {
                    let tx = self.app_updater.tx.clone();
                    let core_running = self.machine.has_live_core();
                    let port = self.active_port.get();
                    let shutdown = self.shutdown.clone();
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
                        let res = tokio::select! {
                            biased;
                            _ = shutdown.cancelled() => return,
                            res = fetch_manifest_with_fallback(
                                DEFAULT_APP_UPDATE_MANIFEST_URL,
                                arch,
                                core_running,
                                port,
                            ) => res,
                        };
                        match res {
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
                                    .send(AppUpdateInternalMsg::Event(
                                        AppUpdateEvent::CheckFailed { op_id, reason },
                                    ))
                                    .await;
                            }
                        }
                    });
                }
                AppUpdateEffect::StartDownloadAndVerify { op_id, offer } => {
                    let pending = self
                        .app_updater
                        .pending_offer
                        .take()
                        .filter(|(_, rel, _)| rel.version_str == offer.version);
                    let Some((_, release, InstallEnvEvaluation::Replaceable { bundle_path, .. })) =
                        pending
                    else {
                        let _ = self
                            .app_updater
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
                        let _ = self
                            .app_updater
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
                        let _ = self
                            .app_updater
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

                    let tx = self.app_updater.tx.clone();
                    let updates_dir = self.app_updater.updates_dir.clone();
                    let core_running = self.machine.has_live_core();
                    let port = self.active_port.get();
                    let shutdown = self.shutdown.clone();
                    tokio::spawn(async move {
                        let zip_path = updates_dir
                            .join(format!("download-{}-{op_id}.zip", std::process::id()));
                        let progress_tx = tx.clone();
                        let download_res = tokio::select! {
                            biased;
                            _ = shutdown.cancelled() => {
                                let _ = std::fs::remove_file(&zip_path);
                                return;
                            }
                            res = download_archive_with_fallback(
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
                            ) => res,
                        };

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
                            let expectation = ArchiveExpectation {
                                current_version: &current,
                                expected_version: &verify_release.version_str,
                                expected_arch: &verify_release.arch,
                                expected_asset_name: &verify_release.asset.asset_name,
                                expected_size: verify_release.asset.size,
                                expected_sha256: &verify_release.asset.sha256,
                                signature_b64: &verify_release.asset.signature,
                                public_key_b64,
                            };
                            let (_digest, unpacked) = verify_and_unpack_app_bundle(
                                &verify_zip,
                                &expectation,
                                &verify_updates_dir,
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
                    let handoff = prepare_verified_handoff(&self.app_updater, &version).await;
                    let handoff = match handoff {
                        Ok(h) => h,
                        Err(reason) => {
                            self.fail_app_handoff(
                                reason,
                                "准备应用更新失败，请展开详情查看原因后重试。",
                            );
                            return false;
                        }
                    };
                    return self.execute_apply_and_restart_handoff(handoff).await;
                }
                AppUpdateEffect::OpenExternalUrl { url } => {
                    if let Err(err) = open_external_url(&url) {
                        self.emit.toast_formatted_error(
                            "无法打开发布页",
                            format_text_error("无法调用系统浏览器打开发布页面，请手动访问。", &err),
                        );
                    }
                }
                AppUpdateEffect::NotifyError { title, detail } => {
                    self.emit.toast_formatted_error(
                        title,
                        format_text_error(
                            "应用更新过程中发生错误，请展开详情或稍后重试。",
                            &detail,
                        ),
                    );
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
            if let Some(hc) = self.helper.client()
                && let Ok(status) = hc.with_timeout(Duration::from_secs(2)).status().await
                && status.core_running
                && status.core_pid == Some(session.pid)
            {
                self.helper.core_pid = status.core_pid;
                self.helper.tun_desired = status.tun_enabled;
                return true;
            }
        } else {
            #[cfg(target_os = "macos")]
            if let Ok(Some((core, _))) = tokio::time::timeout(
                Duration::from_secs(2),
                ManagedCore::adopt_for_update(&self.dirs),
            )
            .await
            {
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
        let checkpoint = checkpoint.filter(|c| {
            Some(c.pid) == pid && c.under_helper == under_helper && c.port == self.active_port
        });
        let version = CoreVersion::reconcile_live_version(
            &session.version,
            checkpoint
                .as_ref()
                .and_then(|c| CoreVersion::parse_api_version(&c.version))
                .as_ref(),
        );
        let started_at = checkpoint
            .as_ref()
            .map_or_else(unix_now, |session| session.started_at_unix);
        self.accounting
            .resume_live_core(
                &session.client,
                self.mode,
                &self.settings,
                unix_now(),
                checkpoint.map(|c| c.accounting),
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
        self.emit
            .send(BackendEvent::CoreStatus(self.machine.status.clone()));
        self.sync_streams_taking_over();
        self.execute_effects_with_rules(effects, RuleRestore::Adopt)
            .await;
    }

    fn save_update_session(&mut self) -> std::io::Result<()> {
        let path = UpdateSession::path(&self.dirs);
        let CoreStatus::Running {
            pid: Some(pid),
            version,
            started_at_unix,
            under_helper,
        } = &self.machine.status
        else {
            let _ = std::fs::remove_file(path);
            return Ok(());
        };
        let session = UpdateSession {
            pid: *pid,
            port: self.active_port,
            under_helper: *under_helper,
            started_at_unix: *started_at_unix,
            version: version.clone(),
            accounting: self.accounting.checkpoint_for_update(unix_now())?,
        };
        let data = serde_json::to_vec(&session).map_err(std::io::Error::other)?;
        atomic_write_private(&path, &data)
    }

    fn fail_app_handoff(&mut self, reason: String, summary: &str) {
        let effects = self
            .app_updater
            .machine
            .step(AppUpdateEvent::HandoffFailed { reason });
        self.emit.send(BackendEvent::AppUpdateStatus(
            self.app_updater.machine.status.clone(),
        ));
        for effect in effects {
            if let AppUpdateEffect::NotifyError { title, detail } = effect {
                self.emit
                    .toast_formatted_error(title, format_text_error(summary, &detail));
            }
        }
    }

    pub(super) async fn execute_apply_and_restart_handoff(
        &mut self,
        mut handoff: meowoo_platform::app_update::PreparedHandoff,
    ) -> bool {
        let restore_proxy = self.sysproxy_coord.desired_enabled_for_persistence();
        let restore_tun = self.helper.tun_desired || self.helper.tun_status.is_active();
        let mut next = self.settings.clone();
        next.last_session_sysproxy_enabled = Some(restore_proxy);
        next.last_session_tun_enabled = Some(restore_tun);
        next.last_session_outbound_mode = Some(self.mode);
        if let Err(err) = save_settings(&self.dirs, &next).and_then(|()| self.save_update_session())
        {
            handoff.cleanup();
            self.fail_app_handoff(err.to_string(), "无法保存当前代理设置，已取消重启。");
            return false;
        }
        self.settings = next;
        let resume = match self.app_updater.on_before_handoff.as_ref() {
            Some(hook) => Some(hook().await),
            None => None,
        };
        if let Some(window) = &resume {
            handoff.args.reopen_page = window.page;
        }
        if let Err(err) = handoff.spawn_detached() {
            let _ = std::fs::remove_file(UpdateSession::path(&self.dirs));
            handoff.cleanup();
            if let Some(resume) = resume {
                (resume.on_failure)();
            }
            self.fail_app_handoff(format!("{err}"), "无法启动应用更新器，已保留当前代理连接。");
            return false;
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
