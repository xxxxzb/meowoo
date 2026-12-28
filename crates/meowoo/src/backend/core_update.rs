use super::*;
use CoreEvent::{
    UpgradeAborted, UpgradeCanceled, UpgradeFailed, UpgradeRequested, UpgradeStageChanged,
    UpgradeSucceeded,
};
use UpgradeStage::{Authorizing, Extracting, HealthChecking, Restarting, Validating, Verifying};
use tokio::task::{JoinError, JoinHandle, JoinSet, spawn_blocking};

type CoreCheck = Result<CoreUpdateInfo, meowoo_core_manager::ReleaseError>;

#[derive(Default)]
pub(super) struct CoreUpdateJobs {
    pub(super) checks: JoinSet<CoreCheck>,
    pub(super) downloads: JoinSet<Result<PreparedCore, String>>,
    pub(super) pending_upgrade_channel: Option<UpdateChannel>,
    helper_rollback_pending: bool,
}

impl CoreUpdateJobs {
    pub(super) fn busy(&self) -> bool {
        !self.checks.is_empty() || !self.downloads.is_empty()
    }
}

pub(super) struct PreparedCore {
    pub(super) binary: PathBuf,
    pub(super) release: CoreRelease,
}

pub(super) struct CoreRelease {
    pub(super) channel: UpdateChannel,
    pub(super) version: String,
    pub(super) actual_version: CoreVersion,
    pub(super) sha: String,
}

pub(super) async fn resolve_active_core_sha256(
    store: &CoreStore,
    running_version: &str,
    under_helper: bool,
    env_override: Option<&Path>,
) -> Option<String> {
    if !under_helper && env_override.is_some() {
        return None;
    }
    let running = CoreVersion::parse_api_version(running_version)?;
    let (committed, sha) = committed_core(store).await?;
    (committed == running).then_some(sha)
}

pub(super) fn validate_core_binary_version(
    channel: UpdateChannel,
    expected_version: &str,
    actual: &CoreVersion,
) -> Result<(), String> {
    if actual.compatibility() == meowoo_model::CompatibilityStatus::BelowMinimum {
        return Err(format!("内核版本 {actual} 低于最低支持版本"));
    }
    match expected_version.parse::<CoreVersion>() {
        Ok(expected) if actual.matches_release_tag(&expected) => Ok(()),
        Err(_) if channel == UpdateChannel::Alpha => Ok(()),
        _ => Err(format!(
            "版本不匹配：预期 {expected_version}，实际 {actual}"
        )),
    }
}

impl<S: BackendServices> Runtime<S> {
    pub(super) async fn verify_upgraded_core(
        &self,
        client: &CoreClient,
        tun: bool,
        expected: &CoreVersion,
    ) -> Result<String, String> {
        let version = checked_version(client, self.active_port, Some(expected)).await?;
        let log_level = self.settings.log_level;
        if CoreVersion::parse_api_version(&version).as_ref() != Some(expected) {
            return Err(format!("内核版本不匹配，预期 {expected}，实际 {version}"));
        }
        let cfg = client
            .configs()
            .await
            .map_err(|e| format!("读取新内核配置失败：{e}"))?;
        if cfg.mixed_port != self.active_port.get()
            || cfg.tun_enable != tun
            || !cfg.mode.eq_ignore_ascii_case(self.mode.as_api_str())
            || !cfg.log_level.eq_ignore_ascii_case(log_level.as_api_str())
        {
            return Err("新内核未应用预期的代理端口、TUN、出站模式或日志级别".into());
        }
        Ok(version)
    }

    pub(super) fn check_core_update(&mut self) {
        if self.core_updates.busy() {
            return;
        }
        let status = &self.machine.status;
        let cur = status.running_version().unwrap_or("0.30.0").to_owned();
        let ch = self.settings.update_channel;
        let port = self.active_port.get();
        let store = self.store.clone();
        let under_helper = status.is_under_helper();
        self.emit.send(BackendEvent::CoreUpdateChecking(true));
        self.core_updates.checks.spawn(async move {
            let binary = CoreStore::env_override_binary();
            let active_sha =
                resolve_active_core_sha256(&store, &cur, under_helper, binary.as_deref()).await;
            ReleaseClient::new(Some(port))?
                .check_update(&cur, active_sha.as_deref(), ch)
                .await
        });
    }

    pub(super) fn start_core_upgrade(&mut self, version: String, channel: UpdateChannel) {
        if self.helper.busy()
            || matches!(
                self.app_updater.machine.status,
                meowoo_model::AppUpdateStatus::Installing { .. }
            )
        {
            self.emit.info("请等待应用和特权助手就绪后再升级内核");
            return;
        }
        if channel != self.settings.update_channel {
            self.emit.warn("更新通道已改变，请重新检查更新");
            return;
        }
        if self.core_updates.busy() {
            return;
        }
        let mut effects = self.machine.step(UpgradeRequested {
            target_version: version,
        });
        let [CoreEffect::RunUpgrade { target_version }] = effects.as_mut_slice() else {
            return self.emit.warn("请等待内核运行后再升级");
        };
        self.publish_core_status();
        self.core_updates.pending_upgrade_channel = None;
        let version = std::mem::take(target_version);
        let port = self.active_port.get();
        let store = self.store.clone();
        let shutdown = self.shutdown.clone();
        let emit = self.emit.clone();
        let internal_tx = self.internal_tx.clone();
        self.core_updates.downloads.spawn(async move {
            let describe = |err: meowoo_core_manager::ReleaseError| err.user_summary_zh();
            let client = ReleaseClient::new(Some(port)).map_err(describe)?;
            let asset = cancel_first(&shutdown, client.fetch_latest_asset(channel))
                .await
                .ok_or("升级任务已取消")?
                .map_err(describe)?;
            if asset.version != version {
                return Err("可用内核版本已改变，请重新检查更新".into());
            }
            let progress = |received_bytes, total_bytes| {
                emit.send(BackendEvent::CoreUpgradeProgress {
                    received_bytes,
                    total_bytes,
                });
            };
            let download = client.download_verified_archive_with_progress(&asset, progress);
            let (bytes, sha) = cancel_first(&shutdown, download)
                .await
                .ok_or("升级任务已取消")?
                .map_err(describe)?;
            let advance = async |stage| {
                let _ = internal_tx.send(UpgradeStageChanged(stage)).await;
            };
            advance(Verifying).await;
            advance(Extracting).await;
            let (version, sha, binary) = spawn_blocking(move || {
                let binary = store
                    .stage_verified_archive(&version, &asset.archive_name, &bytes, &sha)
                    .map_err(|err| err.to_string())?;
                Ok::<_, String>((version, sha, binary))
            })
            .await
            .map_err(|err| err.to_string())??;
            advance(Validating).await;
            let actual_version = cancel_first(&shutdown, validate_version(&binary))
                .await
                .ok_or("升级任务已取消")?
                .map_err(|err| err.to_string())?;
            validate_core_binary_version(channel, &version, &actual_version)?;
            Ok(PreparedCore {
                binary,
                release: CoreRelease {
                    channel,
                    version,
                    actual_version,
                    sha,
                },
            })
        });
    }

    pub(super) fn finish_core_check(&self, result: Result<CoreCheck, JoinError>) {
        let error = match result {
            Ok(Ok(info)) if info.channel == self.settings.update_channel => {
                return self.emit.send(BackendEvent::CoreUpdateChecked(info));
            }
            Ok(Ok(_)) => None,
            Ok(Err(err)) => Some(FormattedError::from(&err)),
            Err(err) => Some(format_text_error(
                "检查内核更新任务异常中断，请稍后重试。",
                &err.to_string(),
            )),
        };
        self.emit.send(BackendEvent::CoreUpdateChecking(false));
        if let Some(error) = error {
            self.emit.error("检查内核更新失败", error);
        }
    }

    pub(super) async fn handle_core_upgrade_download_result(
        &mut self,
        result: Result<Result<PreparedCore, String>, JoinError>,
    ) {
        let upgrading = matches!(self.machine.status, CoreStatus::Upgrading { .. });
        let reason = match result {
            Ok(Ok(prepared))
                if upgrading && prepared.release.channel == self.settings.update_channel =>
            {
                return self.run_upgrade_flow(prepared).await;
            }
            Ok(Ok(_)) => "内核或更新通道已改变，请重新检查更新".into(),
            Ok(Err(reason)) => reason,
            Err(err) => err.to_string(),
        };
        if upgrading {
            return self.handle_core_event(UpgradeAborted { reason }).await;
        }
        self.core_updates.pending_upgrade_channel = None;
        self.publish_core_status();
        self.emit.explain(
            "内核升级未执行",
            "内核升级准备失败，请展开详情查看原因。",
            &reason,
        );
        self.update_streams(StreamChange::Reconcile);
    }

    pub(super) async fn set_update_channel(&mut self, channel: UpdateChannel) {
        if channel != self.settings.update_channel
            && self.set_field(|s| &mut s.update_channel, channel)
        {
            self.core_updates.checks = JoinSet::new();
            self.core_updates.pending_upgrade_channel = None;
            self.emit.send(BackendEvent::CoreUpdateChecking(false));
            if !self.core_updates.downloads.is_empty() {
                self.core_updates.downloads.shutdown().await;
                self.handle_core_event(UpgradeCanceled).await;
                self.emit.info("更新通道已切换，已取消原通道升级");
            }
        }
    }

    pub(super) async fn rollback_pending_helper_core(&mut self) -> BackendResult<()> {
        if !self.core_updates.helper_rollback_pending {
            return Ok(());
        }
        let client = self.helper.client().ok_or("特权助手客户端不可用")?;
        let status = match client.rollback_core().await {
            Err(err) if err.is_unavailable() => {
                client.wait_for_ready(HELPER_STARTUP_WAIT_TIMEOUT).await?;
                client.rollback_core().await?
            }
            result => result?,
        };
        self.core_updates.helper_rollback_pending = false;
        self.helper.core_pid = status.core_pid;
        Ok(())
    }

    pub(super) fn advance_upgrade_stage(&mut self, next: UpgradeStage) {
        if matches!(self.machine.status, CoreStatus::Upgrading { stage, .. } if stage < next) {
            let _ = self.machine.step(UpgradeStageChanged(next));
            self.emit.send(BackendEvent::CoreUpgradeStage(next));
        }
    }

    pub(super) async fn run_upgrade_flow(&mut self, prepared: PreparedCore) {
        self.advance_upgrade_stage(Validating);
        let event = match (self.upgrade(prepared).await, &self.machine.status) {
            (Ok(event), _) => event,
            (Err(reason), CoreStatus::Upgrading { stage, .. }) if !stage.is_pre_swap() => {
                UpgradeFailed { reason }
            }
            (Err(reason), _) => UpgradeAborted { reason },
        };
        self.send_core_event(event).await;
    }

    async fn upgrade(&mut self, prepared: PreparedCore) -> Result<CoreEvent, String> {
        let validate = async |tun| {
            let profile = load_active_profile_yaml(&self.dirs, &self.settings)?;
            let yaml = self.render_active(profile.as_deref(), tun)?;
            validate_and_commit_yaml(&self.dirs, &prepared.binary, &yaml).await?;
            Ok::<_, BackendError>((yaml, profile))
        };
        let invalid_config = |err| format!("当前配置无法通过新内核校验：{err}");
        let activation = if self.helper.should_supervise_under_helper() {
            if !self.helper.can_run_installer() {
                return Err(
                    "当前隔离模式下无法执行管理员授权更新特权助手内核；请关闭隔离模式后重试".into(),
                );
            }
            if self.helper.busy() {
                return Err("特权助手正在安装或卸载中，请等待完成后再升级内核".into());
            }
            let source = self
                .helper
                .binary()
                .ok_or("未找到 meowoo-helper 可执行文件，无法同步新内核至特权助手")?;
            let uid = current_effective_uid().map_err(|e| format!("无法获取当前用户 UID：{e}"))?;
            let tun = self.helper.tun_desired;
            let (yaml, profile) = validate(tun).await.map_err(invalid_config)?;

            let probe = self
                .helper
                .installation_probe()
                .ok_or("特权助手套接字路径不可用，无法同步新内核")?;
            self.advance_upgrade_stage(Authorizing);
            let install = self
                .helper
                .installation(&self.dirs, source, Some(prepared.binary), uid);
            match self.await_helper_install(spawn_blocking(install)).await {
                Ok(()) => self.core_updates.helper_rollback_pending = true,
                Err(HelperInstallError::UserCanceled) => return Ok(UpgradeCanceled),
                Err(error) => {
                    let reason = format!("同步新内核至特权助手失败，{error}");
                    if let Ok(status) = probe.wait_for_ready(HELPER_STARTUP_WAIT_TIMEOUT).await
                        && self.helper.core_pid.is_some()
                        && status.core_running
                        && status.core_pid == self.helper.core_pid
                        && let Ok(client) = make_helper_core_client(&status)
                        && health_check(&client, self.active_port.get(), HELPER_PROBE_TIMEOUT)
                            .await
                            .is_ok()
                    {
                        return Err(reason);
                    }
                    self.advance_upgrade_stage(Restarting);
                    let _ = self.accounting.flush_if_dirty(unix_now());
                    return Err(reason);
                }
            }
            self.advance_upgrade_stage(Restarting);
            self.accounting
                .finalize_before_core_stop(None, self.mode, &self.settings, unix_now())
                .await;
            self.streams.disconnect();

            probe
                .wait_for_ready(HELPER_STARTUP_WAIT_TIMEOUT)
                .await
                .map_err(|err| match err {
                    HelperClientError::VersionMismatch { .. } => err.to_string(),
                    _ => format!("特权助手重启就绪超时：{err}"),
                })?;
            let client = self.helper.client().ok_or("特权助手客户端不可用")?;
            self.advance_upgrade_stage(HealthChecking);
            let activation = activate_helper(
                &client,
                yaml,
                TunRetry::Recovery(&self.shutdown),
                tun.then_some(|| Ok((self.render_active(profile.as_deref(), false)?, None))),
            )
            .await
            .map_err(|err| format!("同步新内核至特权助手后启动失败：{err}"))?;

            Some(activation)
        } else {
            validate(false).await.map_err(invalid_config)?;
            self.advance_upgrade_stage(Restarting);
            self.stop_for_restart().await;
            self.managed_core = Some(
                ManagedCore::spawn(&prepared.binary, &self.dirs).map_err(|err| err.to_string())?,
            );
            self.advance_upgrade_stage(HealthChecking);
            None
        };
        self.accept_upgrade(prepared.release, activation).await
    }

    async fn accept_upgrade(
        &mut self,
        release: CoreRelease,
        helper: Option<HelperActivation>,
    ) -> Result<CoreEvent, String> {
        let under_helper = helper.is_some();
        let expected = &release.actual_version;
        let (client, tun) = if let Some(activation) = &helper {
            let status = &activation.status;
            if status.core_pid.is_none() {
                return Err("助手未确认新内核及预期 TUN 状态".into());
            }
            let actual = status
                .core_version
                .as_deref()
                .and_then(CoreVersion::parse_api_version)
                .ok_or("助手未能确认新内核版本")?;
            if &actual != expected {
                return Err(format!(
                    "助手内核版本不匹配，预期 {expected}，实际 {actual}"
                ));
            }

            (&activation.client, status.tun_enabled)
        } else {
            (self.client.as_ref().ok_or("control client missing")?, false)
        };
        let version = self.verify_upgraded_core(client, tun, expected).await?;
        let commit = |store: &CoreStore| store.commit_version(&release.version, &release.sha);
        let pid = if let Some(activation) = helper {
            self.core_updates.helper_rollback_pending = false;
            self.helper.service_state = HelperServiceState::Installed;
            let (status, tun_error) = self.adopt_activation(activation);
            self.helper.publish_tun(&self.emit);
            match (commit(&self.store), tun_error) {
                (Ok(_), Some(message)) => self.emit.explain(
                    "内核已更新，但 TUN 模式未能重新开启",
                    "已恢复普通代理，请检查 TUN 设置。",
                    &message,
                ),
                (Ok(_), None) => self
                    .emit
                    .success(format!("内核已升级至 {version}（特权助手已同步）")),
                (Err(err), _) => self.emit.explain(
                    "特权助手已升级，本地内核版本保存失败",
                    "特权助手已升级，但保存本地内核版本记录失败，请检查文件权限后重试。",
                    &err.to_string(),
                ),
            }
            status.core_pid
        } else {
            commit(&self.store).map_err(|err| format!("保存内核版本失败：{err}"))?;
            self.emit.success(format!("内核已升级至 {version}"));
            self.managed_core.as_ref().and_then(ManagedCore::pid)
        };
        self.core_updates.pending_upgrade_channel = Some(release.channel);
        Ok(UpgradeSucceeded(version, core_session(pid, under_helper)))
    }

    pub(super) async fn await_helper_install(
        &mut self,
        mut install: JoinHandle<Result<(), HelperInstallError>>,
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
                        self.advance_upgrade_stage(Restarting);
                    }
                }
                _ = accounting.tick(), if self.machine.has_live_core() && self.client.is_some() => {
                    self.drain_live_usage(Duration::from_millis(200)).await;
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
}
