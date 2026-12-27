use super::*;

#[derive(Default)]
pub(super) struct CoreUpdateJobs {
    pub(super) checks: tokio::task::JoinSet<
        Result<meowoo_model::CoreUpdateInfo, meowoo_core_manager::ReleaseError>,
    >,
    pub(super) downloads: tokio::task::JoinSet<Result<PreparedCore, String>>,
    pub(super) pending_upgrade_channel: Option<UpdateChannel>,
    helper_rollback_pending: bool,
}

pub(super) struct PreparedCore {
    pub(super) channel: UpdateChannel,
    pub(super) version: String,
    pub(super) actual_version: CoreVersion,
    pub(super) sha: String,
    pub(super) binary: PathBuf,
}

pub(super) struct HelperCoreSyncRequest {
    pub(super) channel: UpdateChannel,
    pub(super) version: String,
    pub(super) actual_version: CoreVersion,
    pub(super) expected_sha: String,
    pub(super) staged_bin: PathBuf,
    pub(super) runtime_yaml: String,
    pub(super) profile: Option<String>,
    pub(super) source_helper_binary: PathBuf,
    pub(super) socket_path: PathBuf,
    pub(super) allow_uid: u32,
}

pub(super) async fn resolve_active_core_sha256(
    store: &CoreStore,
    running_version: &str,
    under_helper: bool,
) -> Option<String> {
    resolve_active_core_sha256_with_env_override(
        store,
        running_version,
        under_helper,
        CoreStore::env_override_binary().as_deref(),
    )
    .await
}

pub(super) async fn resolve_active_core_sha256_with_env_override(
    store: &CoreStore,
    running_version: &str,
    under_helper: bool,
    env_override: Option<&Path>,
) -> Option<String> {
    if !under_helper && env_override.is_some() {
        return None;
    }
    let running = CoreVersion::parse_api_version(running_version)?;
    let ptr = store.read_pointer().ok().flatten()?;
    let bin = store
        .resolve_binary_for_version(&ptr.version)
        .ok()
        .flatten()?;
    let committed = validate_version(&bin).await.ok()?;
    (committed == running).then_some(ptr.sha256)
}

pub(super) async fn prepare_core_update(
    store: CoreStore,
    port: u16,
    channel: UpdateChannel,
    version: String,
    shutdown: CancellationToken,
    emit: Arc<Emitter>,
    internal_tx: async_mpsc::Sender<CoreEvent>,
) -> Result<PreparedCore, String> {
    let describe = |err| format_release_error(&err).summary;
    let client = ReleaseClient::new(Some(port)).map_err(describe)?;
    let asset = tokio::select! {
        biased;
        _ = shutdown.cancelled() => return Err("升级任务已取消".into()),
        res = client.fetch_latest_asset(channel) => res.map_err(describe)?,
    };
    if asset.version != version {
        return Err("可用内核版本已改变，请重新检查更新".into());
    }
    let (bytes, sha) = tokio::select! {
        biased;
        _ = shutdown.cancelled() => return Err("升级任务已取消".into()),
        res = client.download_verified_archive_with_progress(&asset, |received_bytes, total_bytes| {
            emit.send(BackendEvent::CoreUpgradeProgress {
                received_bytes,
                total_bytes,
            });
        }) => res.map_err(describe)?,
    };
    let _ = internal_tx
        .send(CoreEvent::UpgradeStageChanged(UpgradeStage::Verifying))
        .await;
    let _ = internal_tx
        .send(CoreEvent::UpgradeStageChanged(UpgradeStage::Extracting))
        .await;
    let (version, sha, binary) = tokio::task::spawn_blocking(move || {
        let binary = store
            .stage_verified_archive(&version, &asset.archive_name, &bytes, &sha)
            .map_err(|err| err.to_string())?;
        Ok::<_, String>((version, sha, binary))
    })
    .await
    .map_err(|err| err.to_string())??;
    let _ = internal_tx
        .send(CoreEvent::UpgradeStageChanged(UpgradeStage::Validating))
        .await;
    let actual_version = tokio::select! {
        biased;
        _ = shutdown.cancelled() => return Err("升级任务已取消".into()),
        res = validate_version(&binary) => res.map_err(|err| err.to_string())?,
    };
    validate_core_binary_version(channel, &version, &actual_version)?;
    Ok(PreparedCore {
        channel,
        version,
        actual_version,
        sha,
        binary,
    })
}

pub(super) fn validate_core_binary_version(
    channel: UpdateChannel,
    expected_version: &str,
    actual: &meowoo_model::CoreVersion,
) -> Result<(), String> {
    if actual.compatibility() == meowoo_model::CompatibilityStatus::BelowMinimum {
        return Err(format!("内核版本 {actual} 低于最低支持版本"));
    }
    match expected_version.parse::<meowoo_model::CoreVersion>() {
        Ok(expected) if actual.matches_release_tag(&expected) => Ok(()),
        Err(_) if channel == UpdateChannel::Alpha => Ok(()),
        _ => Err(format!(
            "版本不匹配：预期 {expected_version}，实际 {actual}"
        )),
    }
}

pub(super) async fn verify_upgraded_core(
    client: &CoreClient,
    settings: &AppSettings,
    mode: OutboundMode,
    tun: bool,
    expected: &CoreVersion,
) -> Result<String, String> {
    let live = health_check(client, settings.mixed_port.get(), Duration::from_secs(5))
        .await
        .map_err(|e| format!("{e}"))?;
    let version = CoreVersion::reconcile_live_version(&live, Some(expected));
    if CoreVersion::parse_api_version(&version).as_ref() != Some(expected) {
        return Err(format!("内核版本不匹配，预期 {expected}，实际 {version}"));
    }
    let cfg = client
        .configs()
        .await
        .map_err(|e| format!("读取新内核配置失败：{e}"))?;
    if cfg.mixed_port != settings.mixed_port.get()
        || cfg.tun_enable != tun
        || !cfg.mode.eq_ignore_ascii_case(mode.as_api_str())
        || !cfg
            .log_level
            .eq_ignore_ascii_case(settings.log_level.as_api_str())
    {
        return Err("新内核未应用预期的代理端口、TUN、出站模式或日志级别".into());
    }
    Ok(version)
}

impl<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> BackendRuntime<B, H, K>
{
    pub(super) async fn set_update_channel(&mut self, channel: UpdateChannel) {
        if channel != self.settings.update_channel
            && edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                next.update_channel = channel;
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

    pub(super) async fn rollback_pending_helper_core(&mut self) -> Result<(), String> {
        if !self.core_updates.helper_rollback_pending {
            return Ok(());
        }
        let client = self.helper.client().ok_or("特权助手客户端不可用")?;
        let status = match client.rollback_core().await {
            Ok(status) => status,
            Err(err) if err.is_unavailable() => {
                client
                    .wait_for_ready(HELPER_STARTUP_WAIT_TIMEOUT)
                    .await
                    .map_err(|e| format!("{e}"))?;
                client.rollback_core().await.map_err(|e| format!("{e}"))?
            }
            Err(err) => return Err(format!("{err}")),
        };
        self.core_updates.helper_rollback_pending = false;
        self.helper.core_pid = status.core_pid;
        Ok(())
    }

    pub(super) fn advance_upgrade_stage(&mut self, next: UpgradeStage) {
        if matches!(self.machine.status, CoreStatus::Upgrading { stage, .. } if stage < next) {
            let _ = self.machine.step(CoreEvent::UpgradeStageChanged(next));
            self.emit.send(BackendEvent::CoreUpgradeStage(next));
        }
    }

    pub(super) async fn run_upgrade_flow(&mut self, prepared: PreparedCore) {
        self.advance_upgrade_stage(UpgradeStage::Validating);
        let eff = effective_settings(&self.settings, self.active_port);
        let under_helper = self.helper.should_supervise_under_helper();
        let helper_sync_ctx = if under_helper {
            if !self.helper.can_run_installer() {
                let _ = self
                    .internal_tx
                    .send(CoreEvent::UpgradeAborted {
                        reason:
                            "当前隔离模式下无法执行管理员授权更新特权助手内核；请关闭隔离模式后重试"
                                .into(),
                    })
                    .await;
                return;
            }
            if self.helper.op_in_flight {
                let _ = self
                    .internal_tx
                    .send(CoreEvent::UpgradeAborted {
                        reason: "特权助手正在安装或卸载中，请等待完成后再升级内核".into(),
                    })
                    .await;
                return;
            }
            let Some(helper_bin) = self
                .helper
                .helper_binary_override
                .clone()
                .or_else(locate_helper_binary)
            else {
                let _ = self
                    .internal_tx
                    .send(CoreEvent::UpgradeAborted {
                        reason: "未找到 meowoo-helper 可执行文件，无法同步新内核至特权助手".into(),
                    })
                    .await;
                return;
            };
            let Some(socket_path) = self.helper.policy.socket_path().map(PathBuf::from) else {
                let _ = self
                    .internal_tx
                    .send(CoreEvent::UpgradeAborted {
                        reason: "特权助手套接字路径不可用，无法同步新内核".into(),
                    })
                    .await;
                return;
            };
            let allow_uid = match current_effective_uid() {
                Ok(uid) => uid,
                Err(e) => {
                    let _ = self
                        .internal_tx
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
            channel,
            version,
            actual_version,
            sha: expected_sha,
            binary: staged_bin,
        } = prepared;
        let prepare = async {
            let profile = load_active_profile_yaml(&self.dirs, &eff)?;
            let yaml = build_runtime_config_with_system_hosts(
                &eff,
                self.mode,
                under_helper && self.helper.tun_desired,
                profile.as_deref(),
                &self.system_hosts,
            )
            .map_err(|err| err.to_string())?;
            validate_and_commit_yaml(&self.dirs, &staged_bin, &yaml).await?;
            Ok::<_, String>((yaml, profile))
        }
        .await;
        let (runtime_yaml, profile) = match prepare {
            Ok(validated) => validated,
            Err(e) => {
                let _ = self
                    .internal_tx
                    .send(CoreEvent::UpgradeAborted {
                        reason: format!("当前配置无法通过新内核校验：{e}"),
                    })
                    .await;
                return;
            }
        };

        if let Some((source_helper_binary, socket_path, allow_uid)) = helper_sync_ctx {
            self.sync_verified_core_to_helper(
                &eff,
                HelperCoreSyncRequest {
                    channel,
                    version,
                    actual_version,
                    expected_sha,
                    staged_bin,
                    runtime_yaml,
                    profile,
                    source_helper_binary,
                    socket_path,
                    allow_uid,
                },
            )
            .await;
            return;
        }

        self.advance_upgrade_stage(UpgradeStage::Restarting);
        self.accounting
            .finalize_before_core_stop(self.client.as_ref(), self.mode, &eff, unix_now())
            .await;
        self.streams.disconnect();
        if let Some(mut old) = self.managed_core.take() {
            old.stop_gracefully().await;
        }

        let core = match ManagedCore::spawn(&staged_bin, &self.dirs) {
            Ok(c) => c,
            Err(e) => {
                let _ = self
                    .internal_tx
                    .send(CoreEvent::UpgradeFailed {
                        reason: e.to_string(),
                    })
                    .await;
                return;
            }
        };
        let pid = core.pid();
        self.managed_core = Some(core);

        self.advance_upgrade_stage(UpgradeStage::HealthChecking);

        let Some(c) = self.client.as_ref() else {
            let _ = self
                .internal_tx
                .send(CoreEvent::UpgradeFailed {
                    reason: "control client missing".into(),
                })
                .await;
            return;
        };

        match verify_upgraded_core(c, &eff, self.mode, false, &actual_version).await {
            Ok(ver) => {
                if let Err(err) = self.store.commit_version(&version, &expected_sha) {
                    let _ = self
                        .internal_tx
                        .send(CoreEvent::UpgradeFailed {
                            reason: format!("保存内核版本失败：{err}"),
                        })
                        .await;
                    return;
                }
                self.core_updates.pending_upgrade_channel = Some(channel);
                self.emit
                    .toast(ToastLevel::Success, format!("内核已升级至 {ver}"), None);
                let _ = self
                    .internal_tx
                    .send(CoreEvent::UpgradeSucceeded {
                        version: ver,
                        pid,
                        started_at_unix: unix_now(),
                        under_helper: false,
                    })
                    .await;
            }
            Err(reason) => {
                let _ = self
                    .internal_tx
                    .send(CoreEvent::UpgradeFailed { reason })
                    .await;
            }
        }
    }

    pub(super) async fn await_helper_install(
        &mut self,
        eff: &AppSettings,
        mut install: tokio::task::JoinHandle<Result<(), HelperInstallError>>,
    ) -> Result<(), HelperInstallError> {
        let old_pid = self.helper.core_pid;
        let old_exited = || old_pid.is_some_and(|pid| !ManagedCore::recorded_process_exists(pid));
        if old_exited() {
            self.handle_helper_core_exit("授权前原内核已退出".into())
                .await;
        }
        let mut progress = delayed_interval(Duration::from_millis(50));
        let mut accounting = tokio::time::interval(Duration::from_secs(2));
        let mut switching = false;
        let result = loop {
            tokio::select! {
                biased;
                result = &mut install => break result,
                _ = progress.tick(), if self.machine.has_live_core() && old_pid.is_some() => {
                    if old_exited() {
                        switching = true;
                        self.advance_upgrade_stage(UpgradeStage::Restarting);
                    }
                }
                _ = accounting.tick(), if self.machine.has_live_core() && self.client.is_some() => {
                    if let Some(client) = &self.client {
                        self.accounting.sample_from_client(
                            client, self.mode, eff, unix_now(), Duration::from_millis(200),
                        ).await;
                    }
                }
            }
        };
        let result =
            result.unwrap_or_else(|err| Err(HelperInstallError::Io(std::io::Error::other(err))));
        if result.is_err() && self.helper.core_pid.is_some() && (switching || old_exited()) {
            self.handle_helper_core_exit("授权期间原内核已退出".into())
                .await;
        }
        result
    }

    /// Syncs an already downloaded, SHA-256 + `-v` + `-t` verified core binary into `meowoo-helper`
    /// via one-time explicit macOS administrator authorization, keeping the previous helper & proxy
    /// alive if authorization is canceled or fails.
    pub(super) async fn sync_verified_core_to_helper(
        &mut self,
        eff: &AppSettings,
        req: HelperCoreSyncRequest,
    ) {
        self.advance_upgrade_stage(UpgradeStage::Authorizing);
        let installer = Arc::clone(&self.helper.installer);
        let install_req = HelperInstallRequest {
            source_helper_binary: req.source_helper_binary,
            source_core_binary: Some(req.staged_bin),
            source_geodata_files: collect_seed_geodata_files(&self.dirs.home_dir),
            allow_uid: req.allow_uid,
            log_file: Some(self.dirs.logs_dir.join("helper-installer.log")),
        };
        let install = tokio::task::spawn_blocking(move || installer.install(&install_req));
        let install_res = self.await_helper_install(eff, install).await;
        match install_res {
            Ok(()) => {
                self.core_updates.helper_rollback_pending = true;
                self.advance_upgrade_stage(UpgradeStage::Restarting);
            }
            Err(HelperInstallError::UserCanceled) => {
                let _ = self.internal_tx.send(CoreEvent::UpgradeCanceled).await;
                return;
            }
            Err(error) => {
                let reason = format!("同步新内核至特权助手失败，{error}");
                let ready =
                    wait_for_helper_ready(&req.socket_path, HELPER_STARTUP_WAIT_TIMEOUT).await;
                let event = if self.helper.core_pid.is_some()
                    && let Ok(status) = ready
                    && status.core_running
                    && status.core_pid == self.helper.core_pid
                    && let Ok(client) = make_helper_core_client(&status)
                    && health_check(&client, eff.mixed_port.get(), Duration::from_secs(2))
                        .await
                        .is_ok()
                {
                    CoreEvent::UpgradeAborted { reason }
                } else {
                    self.advance_upgrade_stage(UpgradeStage::Restarting);
                    let _ = self.accounting.flush_if_dirty(unix_now());
                    CoreEvent::UpgradeFailed { reason }
                };
                let _ = self.internal_tx.send(event).await;
                return;
            }
        }

        self.accounting
            .finalize_before_core_stop(None, self.mode, eff, unix_now())
            .await;
        self.streams.disconnect();

        if let Err(e) = wait_for_helper_ready(&req.socket_path, HELPER_STARTUP_WAIT_TIMEOUT).await {
            let reason = match e {
                HelperOpError::UserCanceled => "已取消管理员授权".into(),
                HelperOpError::VersionMismatch {
                    installed,
                    expected,
                } => format!("特权助手协议版本不匹配（已安装 v{installed}，需要 v{expected}）"),
                HelperOpError::Failed(detail) => format!("特权助手重启就绪超时：{detail}"),
            };
            let _ = self
                .internal_tx
                .send(CoreEvent::UpgradeFailed { reason })
                .await;
            return;
        }

        let Some(hc) = self.helper.client() else {
            let _ = self
                .internal_tx
                .send(CoreEvent::UpgradeFailed {
                    reason: "特权助手客户端不可用".into(),
                })
                .await;
            return;
        };
        let preserve_tun = self.helper.tun_desired;
        self.advance_upgrade_stage(UpgradeStage::HealthChecking);
        let yaml = req.runtime_yaml;
        let apply_res = if preserve_tun {
            apply_core_tun_with_backoff(&hc, &yaml, &self.shutdown).await
        } else {
            hc.apply_core(yaml.clone(), false).await
        };
        let mut tun_error = None;
        let applied = match apply_res {
            Ok(status) => Ok((status, yaml)),
            Err(HelperClientError::Remote { code, message })
                if preserve_tun && (code == "tun_blocked" || code == "tun_apply_failed") =>
            {
                let degraded = if code == "tun_blocked" {
                    TunStatus::BlockedByOther {
                        reason: message.clone(),
                    }
                } else {
                    TunStatus::Off
                };
                tun_error = Some((message, degraded));
                match build_runtime_config_with_system_hosts(
                    eff,
                    self.mode,
                    false,
                    req.profile.as_deref(),
                    &self.system_hosts,
                ) {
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
                let verified = async {
                    if !status.core_running
                        || status.core_pid.is_none()
                        || status.tun_enabled != (preserve_tun && tun_error.is_none())
                    {
                        return Err("助手未确认新内核及预期 TUN 状态".to_owned());
                    }
                    let binary_version = status
                        .core_version
                        .as_deref()
                        .and_then(CoreVersion::parse_api_version)
                        .ok_or_else(|| "助手未能确认新内核版本".to_owned())?;
                    if binary_version != req.actual_version {
                        return Err(format!(
                            "助手内核版本不匹配，预期 {}，实际 {binary_version}",
                            req.actual_version
                        ));
                    }
                    let client = make_helper_core_client(&status)?;
                    let ver = verify_upgraded_core(
                        &client,
                        eff,
                        self.mode,
                        status.tun_enabled,
                        &binary_version,
                    )
                    .await?;
                    Ok((client, ver))
                }
                .await;
                let (client, ver) = match verified {
                    Ok(live) => live,
                    Err(reason) => {
                        let _ = self
                            .internal_tx
                            .send(CoreEvent::UpgradeFailed { reason })
                            .await;
                        return;
                    }
                };
                self.core_updates.helper_rollback_pending = false;
                let _ = atomic_write_private(&self.dirs.config_yaml, applied_yaml.as_bytes());
                self.helper.service_state = HelperServiceState::Installed;
                self.helper.core_pid = status.core_pid;
                self.helper.tun_desired = status.tun_enabled;
                self.helper.tun_status = match &tun_error {
                    Some((_, state)) => state.clone(),
                    None if status.tun_enabled => TunStatus::Running,
                    None => TunStatus::Off,
                };
                self.helper.consecutive_probe_failures = 0;
                self.client = Some(client);
                self.emit
                    .send(BackendEvent::Tun(self.helper.tun_status.clone()));
                self.core_updates.pending_upgrade_channel = Some(req.channel);
                match (
                    self.store.commit_version(&req.version, &req.expected_sha),
                    tun_error,
                ) {
                    (Ok(_), Some((message, _))) => self.emit.toast_formatted_error(
                        "内核已更新，但 TUN 模式未能重新开启",
                        format_text_error("已恢复普通代理，请检查 TUN 设置。", &message),
                    ),
                    (Ok(_), None) => self.emit.toast(
                        ToastLevel::Success,
                        format!("内核已升级至 {ver}（特权助手已同步）"),
                        None,
                    ),
                    (Err(err), _) => self.emit.toast_formatted_error(
                        "特权助手已升级，本地内核版本保存失败",
                        format_text_error(
                            "特权助手已升级，但保存本地内核版本记录失败，请检查文件权限后重试。",
                            &err.to_string(),
                        ),
                    ),
                }
                let _ = self
                    .internal_tx
                    .send(CoreEvent::UpgradeSucceeded {
                        version: ver,
                        pid: status.core_pid,
                        started_at_unix: unix_now(),
                        under_helper: true,
                    })
                    .await;
            }
            Err(reason) => {
                let _ = self
                    .internal_tx
                    .send(CoreEvent::UpgradeFailed {
                        reason: format!("同步新内核至特权助手后启动失败：{reason}"),
                    })
                    .await;
            }
        }
    }
}
