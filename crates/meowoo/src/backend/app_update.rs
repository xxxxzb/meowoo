use super::*;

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

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_app_update_internal<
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
pub(super) async fn step_app_update<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
>(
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
                let resume = match app_updater.on_before_handoff.as_ref() {
                    Some(hook) => Some(hook().await),
                    None => None,
                };
                let restore_proxy = sysproxy_coord.latest_expected_enabled();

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
                    sysproxy_coord.restore_when_ready = restore_proxy;
                    if let Some(resume) = resume {
                        resume();
                    }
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
                                    "启动应用更新器失败，正在恢复本地代理内核。",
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
