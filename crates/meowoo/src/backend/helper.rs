use super::*;
use HelperClientError::Remote;
use ToastLevel::{Info, Success};
use meowoo_helper_proto::HelperStatus;

pub(super) struct HelperActivation {
    pub(super) status: HelperStatus,
    pub(super) client: CoreClient,
    pub(super) yaml: String,
    degraded: Option<(String, TunStatus)>,
}

impl HelperActivation {
    pub(super) fn confirmed(
        status: HelperStatus,
        yaml: String,
        tun: bool,
    ) -> Result<Self, HelperClientError> {
        let invalid = |message| Remote {
            code: "unexpected_status".into(),
            message,
        };
        if !status.core_running || status.tun_enabled != tun {
            return Err(invalid("助手未确认新内核及预期 TUN 状态".into()));
        }
        let client = make_helper_core_client(&status).map_err(invalid)?;
        Ok(Self {
            status,
            client,
            yaml,
            degraded: None,
        })
    }
}

pub(super) async fn activate_helper(
    client: &HelperClient,
    yaml: String,
    retry: TunRetry<'_>,
    fallback: Option<
        impl FnOnce() -> Result<(String, Option<HelperStatus>), meowoo_core_manager::ConfigGenError>,
    >,
) -> Result<HelperActivation, HelperClientError> {
    match (
        retry.apply(client, yaml, fallback.is_some()).await,
        fallback,
    ) {
        (Err(Remote { code, message }), Some(fallback)) if tun_recoverable(&code) => {
            let (yaml, base) = fallback().map_err(|err| Remote {
                code: code.clone(),
                message: format!("{message}；生成普通代理配置失败：{err}"),
            })?;
            let mut plain = match base {
                Some(status) => HelperActivation::confirmed(status, yaml, false)?,
                None => TunRetry::Immediate.apply(client, yaml, false).await?,
            };
            let state = degraded_tun(&code, &message);
            plain.degraded = Some((message, state));
            Ok(plain)
        }
        (result, _) => result,
    }
}

pub(super) fn tun_recoverable(code: &str) -> bool {
    matches!(code, "tun_blocked" | "tun_apply_failed")
}

fn degraded_tun(code: &str, message: &str) -> TunStatus {
    if code == "tun_blocked" {
        TunStatus::BlockedByOther {
            reason: message.into(),
        }
    } else {
        TunStatus::Off
    }
}

impl<H: HelperServiceInstaller + 'static> HelperBridge<H> {
    pub(super) async fn running_status(&self) -> Option<HelperStatus> {
        let probe = self.client()?.with_timeout(HELPER_PROBE_TIMEOUT);
        probe.status().await.ok().filter(|s| s.core_running)
    }

    pub(super) async fn inherited_config(
        &mut self,
        saved: Port,
        emit: &Emitter,
    ) -> Option<meowoo_model::CoreConfigSnapshot> {
        if !self.should_supervise_under_helper() || self.core_pid.is_none() {
            return None;
        }
        let status = self.running_status().await?;
        let config = async {
            let client = make_helper_core_client(&status)?.with_timeout(HELPER_PROBE_TIMEOUT);
            client.configs().await.map_err(|e| e.to_string())
        }
        .await;
        if let Err(err) = &config
            && !is_loopback_port_free(saved.get())
        {
            warn!(
                error = %err, port = saved.get(),
                "helper control unavailable on startup; stopping stale helper core before port selection"
            );
            self.stop_core(self.client()?, emit).await;
        }
        config.ok()
    }

    pub(super) async fn stop_core(&mut self, client: HelperClient, emit: &Emitter) {
        let _ = client
            .with_timeout(Duration::from_secs(8))
            .stop_core()
            .await;
        self.lost_core(emit);
    }

    pub(super) fn lost_core(&mut self, emit: &Emitter) {
        self.core_pid = None;
        if self.tun_status.is_active() {
            self.set_tun(TunStatus::Off, emit);
        }
    }

    pub(super) fn adopt_core(&mut self, status: &HelperStatus) {
        self.core_pid = status.core_pid;
        self.tun_desired = status.tun_enabled;
        self.tun_status = if status.tun_enabled {
            TunStatus::Running
        } else {
            TunStatus::Off
        };
        self.consecutive_probe_failures = 0;
    }

    pub(super) fn publish(&self, emit: &Emitter) {
        emit.send(BackendEvent::HelperService(self.service_state));
        self.publish_tun(emit);
    }

    pub(super) fn version_mismatch(&mut self, installed: u32, expected: u32, emit: &Emitter) {
        self.note_mismatch(installed, expected);
        self.publish(emit);
    }

    pub(super) fn disable_mismatched_tun(&mut self, installed: u32, expected: u32, emit: &Emitter) {
        self.tun_desired = false;
        self.version_mismatch(installed, expected, emit);
    }

    pub(super) fn mark_absent(&mut self, emit: &Emitter) {
        self.reset_service();
        self.publish(emit);
    }

    pub(super) fn set_tun(&mut self, status: TunStatus, emit: &Emitter) {
        self.tun_status = status;
        self.publish_tun(emit);
    }

    pub(super) fn publish_tun(&self, emit: &Emitter) {
        emit.send(BackendEvent::Tun(self.tun_status.clone()));
    }

    pub(super) fn clear_tun(&mut self, emit: &Emitter) {
        self.tun_desired = false;
        self.set_tun(TunStatus::Off, emit);
    }

    pub(super) fn tun_failed(&mut self, code: &str, message: &str, emit: &Emitter) {
        self.tun_desired = false;
        self.set_tun(degraded_tun(code, message), emit);
    }
}

pub(super) async fn supervise_helper_core<H: HelperServiceInstaller + 'static>(
    helper: &mut HelperBridge<H>,
    emit: &Arc<Emitter>,
) -> Option<String> {
    let hc = helper.client()?;
    match hc.with_timeout(HELPER_PROBE_TIMEOUT).status().await {
        Ok(status) => {
            helper.consecutive_probe_failures = 0;
            if !status.core_running {
                return Some("特权助手托管的内核进程意外退出".into());
            }
            helper.core_pid = status.core_pid;
            if helper.tun_status.is_active() && !status.tun_enabled {
                helper.clear_tun(emit);
            }
            None
        }
        Err(err) => {
            if let Some((installed, expected)) = err.version_mismatch() {
                helper.disable_mismatched_tun(installed, expected, emit);
                return None;
            }
            helper.consecutive_probe_failures = helper.consecutive_probe_failures.saturating_add(1);
            if helper.consecutive_probe_failures >= 2 {
                helper.consecutive_probe_failures = 0;
                warn!(error = %err, "privileged helper connection lost; triggering recovery");
                return Some(format!("特权助手连接异常断开：{err}"));
            }
            None
        }
    }
}

impl<S: BackendServices> Runtime<S> {
    pub(super) fn adopt_activation(
        &mut self,
        activation: HelperActivation,
    ) -> (HelperStatus, Option<String>) {
        if let Err(err) = atomic_write_private(&self.dirs.config_yaml, activation.yaml.as_bytes()) {
            self.emit.error(
                "内核已启动，但保存配置失败",
                format_io_error("保存运行配置", &err),
            );
        }
        self.client = Some(activation.client);
        self.helper.adopt_core(&activation.status);
        let message = activation.degraded.map(|(message, state)| {
            self.helper.tun_status = state;
            message
        });
        (activation.status, message)
    }

    pub(super) async fn handle_helper_core_exit(&mut self, reason: String) {
        self.client = None;
        self.helper.lost_core(&self.emit);
        let _ = self.accounting.flush_if_dirty(unix_now());
        self.accounting.reset_core_cursor();
        self.handle_core_event(CoreEvent::ProcessExited { code: None, reason })
            .await;
    }

    fn helper_blocked(&self, action: &str, installer: Option<&str>) -> bool {
        let busy = |title, summary| self.emit.toast(Info, title, Some(summary));
        if self.helper.busy() {
            busy(
                "特权助手操作正在进行中",
                "请等待当前安装或卸载完成。".into(),
            );
        } else if self.core_updating() {
            busy(
                "内核升级或回滚进行中",
                format!("请等待内核操作完成后再{action}。"),
            );
        } else if let Some(verb) = installer
            && !self.helper.can_run_installer()
        {
            self.emit.toast(
                Info,
                format!("当前隔离模式已禁用宿主机特权助手{verb}"),
                Some("开发或无头验证环境不会改动宿主机 /Library/LaunchDaemons。".into()),
            );
        } else {
            return false;
        }
        true
    }

    fn helper_installed(&mut self) {
        self.helper.service_state = HelperServiceState::Installed;
        self.emit
            .send(BackendEvent::HelperService(self.helper.service_state));
    }

    pub(super) async fn handle_toggle_tun(&mut self) {
        if self.helper_blocked("切换 TUN 模式", None) {
            return;
        }
        if let HelperEndpointPolicy::DisabledForIsolation { reason } = self.helper.policy {
            self.helper.set_tun(TunStatus::Off, &self.emit);
            self.emit.toast(
                Info,
                "当前为隔离运行模式，未连接宿主机特权助手",
                Some(format!(
                    "{reason}；如需在开发或测试中启用 TUN 助手，请设置 MEOWOO_HELPER_SOCKET。"
                )),
            );
            return;
        }

        if !self.helper.wants_tun() {
            self.ensure_helper(true).await;
        } else if let Some(hc) = self.helper.client() {
            self.apply_tun(&hc, false).await;
        } else {
            self.helper.clear_tun(&self.emit);
        }
    }

    async fn ensure_helper(&mut self, enable_tun: bool) {
        let Some(hc) = self.helper.client() else {
            return;
        };
        let Err(err) = hc.clone().with_timeout(HELPER_PROBE_TIMEOUT).ping().await else {
            self.helper_installed();
            if !self.machine.status.is_under_helper() {
                self.migrate_core(Some((hc, enable_tun || self.helper.tun_desired)))
                    .await;
            } else if enable_tun {
                self.apply_tun(&hc, true).await;
            } else {
                self.emit.info("特权助手已处于运行状态");
            }
            return;
        };
        if enable_tun {
            let installer = self.helper.can_run_installer();
            if let Some((installed, expected)) = err.version_mismatch() {
                self.helper
                    .version_mismatch(installed, expected, &self.emit);
                if !installer {
                    let summary = format!(
                        "已安装协议 v{installed}，当前需要 v{expected}；请在非隔离环境中升级修复特权助手。"
                    );
                    return self.emit.error(
                        "特权助手协议版本不匹配",
                        FormattedError::summary_only(summary),
                    );
                }
            } else if !installer || !err.is_unavailable() {
                self.helper.set_tun(TunStatus::Off, &self.emit);
                let title = if err.is_unavailable() {
                    "隔离测试特权助手未运行"
                } else {
                    "无法连接特权助手"
                };
                return self.emit.error(title, &err);
            }
        }
        self.helper
            .spawn_install(&self.dirs, &self.store, enable_tun);
        self.helper.publish(&self.emit);
    }

    async fn apply_tun(&mut self, hc: &HelperClient, enable: bool) {
        let Ok(profile) = profile_or_notify(&self.dirs, &self.settings, &self.emit) else {
            return;
        };
        let failure = |on| if enable { on } else { "关闭 TUN 失败" };
        let yaml = match self.render_active(profile.as_deref(), enable) {
            Ok(yaml) => yaml,
            Err(err) => return self.emit.error(failure("生成 TUN 配置失败"), &err),
        };
        match TunRetry::Immediate.apply(hc, yaml, enable).await {
            Ok(activation) => {
                self.adopt_activation(activation);
                self.helper.publish_tun(&self.emit);
                if let Some(c) = &self.client {
                    let restored = self.replay_rules(c).await;
                    self.publish_live_config().await;
                    self.emit
                        .snapshot(c.rules().await.ok(), BackendEvent::Rules);
                    if !restored {
                        return;
                    }
                }
                if enable {
                    self.emit.success("TUN 模式已开启");
                } else {
                    self.emit.toast(
                        Info,
                        "TUN 模式已关闭",
                        Some("已通过特权助手热重载配置并自动恢复路由与 DNS。".into()),
                    );
                }
            }
            Err(Remote { code, message }) if enable && tun_recoverable(&code) => {
                self.helper.tun_failed(&code, &message, &self.emit);
                let summary = if code == "tun_blocked" {
                    "检测到 TUN 设备被其他程序占用，请关闭冲突程序后重试。"
                } else {
                    "无法启动 TUN 模式，请展开详情查看原因。"
                };
                self.emit.explain("TUN 模式未能启动", summary, &message);
            }
            Err(err) if !enable && err.is_unavailable() => {
                self.helper.core_pid = None;
                self.helper.clear_tun(&self.emit);
                self.step_core(CoreEvent::ProcessExited {
                    code: None,
                    reason: format!("关闭 TUN 时特权助手断开：{err}"),
                })
                .await;
            }
            Err(err) => {
                if let Some((installed, expected)) = err.version_mismatch() {
                    return self
                        .helper
                        .disable_mismatched_tun(installed, expected, &self.emit);
                }
                if enable {
                    self.helper.clear_tun(&self.emit);
                }
                self.emit.error(failure("开启 TUN 失败"), &err);
            }
        }
    }

    pub(super) async fn handle_install_helper(&mut self) {
        if !self.helper_blocked("安装或修复特权助手", Some("安装")) {
            self.ensure_helper(false).await;
        }
    }

    pub(super) fn handle_uninstall_helper(&mut self) {
        if self.helper_blocked("卸载特权助手", Some("卸载")) {
            return;
        }
        self.helper.spawn_uninstall(&self.dirs);
        self.emit
            .send(BackendEvent::HelperService(self.helper.service_state));
    }

    pub(super) async fn handle_helper_async_msg(
        &mut self,
        action: HelperAction,
        result: Result<(), HelperOpError>,
    ) {
        use HelperAction::{Install, Uninstall};
        use HelperOpError::{Failed, UserCanceled, VersionMismatch};

        let install = matches!(action, Install { .. });
        let err = match (action, result) {
            (Install { enable_tun_after }, Ok(())) => {
                self.helper_installed();
                if let Some(hc) = self.helper.client() {
                    self.migrate_core(Some((hc, enable_tun_after))).await;
                }
                return;
            }
            (Uninstall, Ok(())) => {
                self.helper.mark_absent(&self.emit);
                return self.migrate_core(None).await;
            }
            (
                Install { .. },
                Err(VersionMismatch {
                    installed,
                    expected,
                }),
            ) => {
                self.helper
                    .version_mismatch(installed, expected, &self.emit);
                let reason = format!("检测到协议 v{installed}，需要 v{expected}");
                return self
                    .emit
                    .error("特权助手版本不匹配", FormattedError::summary_only(reason));
            }
            (_, Err(err)) => err,
        };
        self.helper.probe().await;
        self.helper.publish(&self.emit);
        match err {
            UserCanceled => self.emit.info(if install {
                "已取消管理员授权"
            } else {
                "已取消卸载特权助手"
            }),
            VersionMismatch {
                installed,
                expected,
            } => {
                let reason = format!("协议版本不匹配（v{installed} / v{expected}）");
                self.emit
                    .error("卸载特权助手失败", FormattedError::summary_only(reason));
            }
            Failed(detail) => {
                let verb = if install { "安装" } else { "卸载" };
                self.emit.explain(
                    format!("{verb}特权助手失败"),
                    &format!("无法完成特权助手{verb}，请检查管理员权限或展开详情排查。"),
                    &detail,
                );
            }
        }
    }

    async fn migrate_core(&mut self, target: Option<(HelperClient, bool)>) {
        let Ok(profile) = profile_or_notify(&self.dirs, &self.settings, &self.emit) else {
            return;
        };
        let profile = profile.as_deref();
        if target.is_none() {
            self.disconnect_for_restart().await;
            let _ = std::fs::remove_file(&self.dirs.control_sock);
        }
        let title = if target.is_some() {
            "切换至特权助手失败"
        } else {
            "迁回普通内核失败"
        };
        let failure = |reason| self.emit.error(title, FormattedError::summary_only(reason));
        let Ok(secret) = ensure_secret_file(&self.dirs) else {
            return failure("无法读写密钥文件");
        };
        let Some((hc, enable_tun)) = target else {
            // Wait briefly in case `launchctl bootout` is finishing graceful SIGTERM teardown of old `meow`.
            self.wait_for_helper_port(5, 80).await;

            if self.resume_user_core(profile, secret).await {
                self.emit.toast(
                    Success,
                    "特权助手已卸载",
                    Some("已平滑迁回普通用户态内核，代理端口与订阅配置保持不变。".into()),
                );
            }
            return;
        };
        let Ok(yaml) = self.render_active(profile, enable_tun) else {
            return failure("生成配置失败");
        };
        self.stop_for_restart().await;
        let activation = match activate_helper(
            &hc,
            yaml,
            TunRetry::Immediate,
            enable_tun.then_some(|| Ok((self.render_active(profile, false)?, None))),
        )
        .await
        {
            Ok(activation) => activation,
            Err(err) => {
                self.helper.core_pid = None;
                self.helper.clear_tun(&self.emit);
                let restored = self.resume_user_core(profile, secret).await;
                let title = if restored {
                    "切换至特权助手失败（已恢复普通内核）"
                } else {
                    "切换至特权助手失败，普通内核未能恢复"
                };
                return self.emit.error(title, &err);
            }
        };
        let (status, degraded) = self.adopt_activation(activation);
        let effects = self.transfer_to_helper(&status, Some("0.30.0")).await;
        self.execute_effects(effects).await;
        self.helper.publish_tun(&self.emit);
        if let Some(message) = degraded {
            self.emit.explain(
                "TUN 模式未能启动",
                "无法启动 TUN 模式，已回退为普通代理模式。",
                &message,
            );
        } else if self.helper.tun_status.is_active() {
            self.emit.success("特权助手已接管内核并开启 TUN 模式");
        } else {
            self.emit.toast(
                Success,
                "特权助手已就绪",
                Some("内核已切换至特权助手统一托管，后续开关 TUN 将热重载且不断流。".into()),
            );
        }
    }

    async fn resume_user_core(&mut self, profile: Option<&str>, secret: String) -> bool {
        let result = async {
            let binary = self.spawn_user_mode_core(profile, secret).await?;
            let client = self.client.as_ref().ok_or("内核控制接口不可用")?;
            Ok::<_, BackendError>(checked_version(client, self.active_port, binary.as_ref()).await?)
        }
        .await;
        match result {
            Ok(version) => {
                let pid = self.managed_core.as_ref().and_then(ManagedCore::pid);
                let fx = step_supervision_running(&mut self.machine, version, pid, false);
                self.publish_core_status();
                self.execute_effects(fx).await;
                true
            }
            Err(err) => {
                self.stop_managed_core().await;
                self.client = None;
                let reason = format!("迁回普通内核失败：{err}");
                self.step_core(CoreEvent::ProcessExited { code: None, reason })
                    .await;
                false
            }
        }
    }
}
