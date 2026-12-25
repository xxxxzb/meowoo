use super::*;

pub(super) async fn supervise_helper_core<H: HelperServiceInstaller + 'static>(
    helper: &mut HelperBridge<H>,
    emit: &Arc<Emitter>,
) -> Option<String> {
    let hc = helper.client()?;
    match hc.with_timeout(Duration::from_secs(2)).status().await {
        Ok(status) => {
            helper.consecutive_probe_failures = 0;
            if !status.core_running {
                return Some("特权助手托管的内核进程意外退出".into());
            }
            helper.core_pid = status.core_pid;
            if helper.tun_status.is_active() && !status.tun_enabled {
                helper.tun_desired = false;
                helper.tun_status = TunStatus::Off;
                emit.send(BackendEvent::Tun(TunStatus::Off));
            }
            None
        }
        Err(HelperClientError::VersionMismatch {
            installed,
            expected,
        }) => {
            helper.service_state = HelperServiceState::VersionMismatch {
                installed,
                expected,
            };
            helper.tun_desired = false;
            helper.tun_status = TunStatus::HelperVersionMismatch {
                installed,
                expected,
            };
            emit.send(BackendEvent::HelperService(helper.service_state));
            emit.send(BackendEvent::Tun(helper.tun_status.clone()));
            None
        }
        Err(err) => {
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

impl<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> BackendRuntime<B, H, K>
{
    pub(super) async fn handle_helper_core_exit(&mut self, reason: String) {
        self.helper.core_pid = None;
        self.client = None;
        if self.helper.tun_status.is_active() {
            self.helper.tun_status = TunStatus::Off;
            self.emit.send(BackendEvent::Tun(TunStatus::Off));
        }
        let _ = self.accounting.flush_if_dirty(unix_now());
        self.accounting.reset_core_cursor();
        self.handle_core_event(CoreEvent::ProcessExited { code: None, reason })
            .await;
    }

    pub(super) async fn handle_toggle_tun(&mut self) {
        if self.helper.op_in_flight {
            self.emit.toast(
                ToastLevel::Info,
                "特权助手操作正在进行中",
                Some("请等待当前安装或卸载完成。".into()),
            );
            return;
        }
        if matches!(
            self.machine.status,
            CoreStatus::Upgrading { .. } | CoreStatus::RollingBack { .. }
        ) {
            self.emit.toast(
                ToastLevel::Info,
                "内核升级或回滚进行中",
                Some("请等待内核操作完成后再切换 TUN 模式。".into()),
            );
            return;
        }
        if let HelperEndpointPolicy::DisabledForIsolation { reason } = self.helper.policy {
            self.helper.tun_status = TunStatus::Off;
            self.emit.send(BackendEvent::Tun(TunStatus::Off));
            self.emit.toast(
                ToastLevel::Info,
                "当前为隔离运行模式，未连接宿主机特权助手",
                Some(format!(
                    "{reason}；如需在开发或测试中启用 TUN 助手，请设置 MEOWOO_HELPER_SOCKET。"
                )),
            );
            return;
        }

        // Turning TUN OFF when already running: hot-reload `tun.enable: false` via helper without
        // restarting the core, dropping active ports, or uninstalling the helper.
        if self.helper.tun_status.is_active() || self.helper.tun_desired {
            let Some(hc) = self.helper.client() else {
                self.helper.tun_desired = false;
                self.helper.tun_status = TunStatus::Off;
                self.emit.send(BackendEvent::Tun(TunStatus::Off));
                return;
            };
            let eff = effective_settings(&self.settings, self.active_port);
            let Ok(active_sub_yaml) = profile_or_notify(&self.dirs, &self.settings, &self.emit)
            else {
                return;
            };
            let yaml = match build_runtime_config_with_system_hosts(
                &eff,
                self.mode,
                false,
                active_sub_yaml.as_deref(),
                &self.system_hosts,
            ) {
                Ok(y) => y,
                Err(e) => {
                    self.emit
                        .toast_formatted_error("关闭 TUN 失败", format_config_gen_error(&e));
                    return;
                }
            };
            match hc.apply_core(yaml.clone(), false).await {
                Ok(status) => {
                    let _ = atomic_write_private(&self.dirs.config_yaml, yaml.as_bytes());
                    self.helper.tun_desired = false;
                    self.helper.tun_status = TunStatus::Off;
                    self.helper.core_pid = status.core_pid;
                    self.emit.send(BackendEvent::Tun(TunStatus::Off));
                    if let Some(c) = self.client.as_ref() {
                        let restored = replay_active_disabled_rules(
                            c,
                            &self.dirs,
                            &self.settings,
                            &self.system_hosts,
                            &self.emit,
                        )
                        .await;
                        if let Ok(cfg) = c.configs().await {
                            self.emit.send(BackendEvent::Config(cfg));
                        }
                        if let Ok(rules) = c.rules().await {
                            self.emit.send(BackendEvent::Rules(rules));
                        }
                        if !restored {
                            return;
                        }
                    }
                    self.emit.toast(
                        ToastLevel::Info,
                        "TUN 模式已关闭",
                        Some("已通过特权助手热重载配置并自动恢复路由与 DNS。".into()),
                    );
                }
                Err(HelperClientError::VersionMismatch {
                    installed,
                    expected,
                }) => {
                    self.helper.service_state = HelperServiceState::VersionMismatch {
                        installed,
                        expected,
                    };
                    self.helper.tun_desired = false;
                    self.helper.tun_status = TunStatus::HelperVersionMismatch {
                        installed,
                        expected,
                    };
                    self.emit
                        .send(BackendEvent::HelperService(self.helper.service_state));
                    self.emit
                        .send(BackendEvent::Tun(self.helper.tun_status.clone()));
                }
                Err(err) if err.is_unavailable() => {
                    self.helper.tun_desired = false;
                    self.helper.tun_status = TunStatus::Off;
                    self.helper.core_pid = None;
                    self.emit.send(BackendEvent::Tun(TunStatus::Off));
                    let fx = self.machine.step(CoreEvent::ProcessExited {
                        code: None,
                        reason: format!("关闭 TUN 时特权助手断开：{err}"),
                    });
                    self.emit
                        .send(BackendEvent::CoreStatus(self.machine.status.clone()));
                    self.execute_effects(fx).await;
                }
                Err(err) => {
                    self.emit
                        .toast_formatted_error("关闭 TUN 失败", format_helper_error(&err));
                }
            }
            return;
        }

        // Turning TUN ON: probe helper first.
        let Some(hc) = self.helper.client() else {
            return;
        };
        match hc.clone().with_timeout(Duration::from_secs(2)).ping().await {
            Ok(_status) => {
                self.helper.service_state = HelperServiceState::Installed;
                self.emit
                    .send(BackendEvent::HelperService(HelperServiceState::Installed));
                if self.machine.status.is_under_helper() {
                    // Already supervised by helper: seamless hot-reload `tun.enable: true`.
                    let eff = effective_settings(&self.settings, self.active_port);
                    let Ok(active_sub_yaml) =
                        profile_or_notify(&self.dirs, &self.settings, &self.emit)
                    else {
                        return;
                    };
                    let yaml = match build_runtime_config_with_system_hosts(
                        &eff,
                        self.mode,
                        true,
                        active_sub_yaml.as_deref(),
                        &self.system_hosts,
                    ) {
                        Ok(y) => y,
                        Err(e) => {
                            self.emit.toast_formatted_error(
                                "生成 TUN 配置失败",
                                format_config_gen_error(&e),
                            );
                            return;
                        }
                    };
                    match hc.apply_core(yaml.clone(), true).await {
                        Ok(st) => {
                            let _ = atomic_write_private(&self.dirs.config_yaml, yaml.as_bytes());
                            self.helper.tun_desired = true;
                            self.helper.tun_status = TunStatus::Running;
                            self.helper.core_pid = st.core_pid;
                            self.emit.send(BackendEvent::Tun(TunStatus::Running));
                            if let Some(c) = self.client.as_ref() {
                                let restored = replay_active_disabled_rules(
                                    c,
                                    &self.dirs,
                                    &self.settings,
                                    &self.system_hosts,
                                    &self.emit,
                                )
                                .await;
                                if let Ok(cfg) = c.configs().await {
                                    self.emit.send(BackendEvent::Config(cfg));
                                }
                                if let Ok(rules) = c.rules().await {
                                    self.emit.send(BackendEvent::Rules(rules));
                                }
                                if !restored {
                                    return;
                                }
                            }
                            self.emit.toast(ToastLevel::Success, "TUN 模式已开启", None);
                        }
                        Err(HelperClientError::Remote { code, message })
                            if code == "tun_blocked" =>
                        {
                            self.helper.tun_desired = false;
                            self.helper.tun_status = TunStatus::BlockedByOther {
                                reason: message.clone(),
                            };
                            self.emit
                                .send(BackendEvent::Tun(self.helper.tun_status.clone()));
                            self.emit.toast_formatted_error(
                                "TUN 模式未能启动",
                                format_text_error(
                                    "检测到 TUN 设备被其他程序占用，请关闭冲突程序后重试。",
                                    &message,
                                ),
                            );
                        }
                        Err(HelperClientError::Remote { code, message })
                            if code == "tun_apply_failed" =>
                        {
                            self.helper.tun_desired = false;
                            self.helper.tun_status = TunStatus::Off;
                            self.emit.send(BackendEvent::Tun(TunStatus::Off));
                            self.emit.toast_formatted_error(
                                "TUN 模式未能启动",
                                format_text_error(
                                    "无法启动 TUN 模式，请展开详情查看原因。",
                                    &message,
                                ),
                            );
                        }
                        Err(HelperClientError::VersionMismatch {
                            installed,
                            expected,
                        }) => {
                            self.helper.service_state = HelperServiceState::VersionMismatch {
                                installed,
                                expected,
                            };
                            self.helper.tun_desired = false;
                            self.helper.tun_status = TunStatus::HelperVersionMismatch {
                                installed,
                                expected,
                            };
                            self.emit
                                .send(BackendEvent::HelperService(self.helper.service_state));
                            self.emit
                                .send(BackendEvent::Tun(self.helper.tun_status.clone()));
                        }
                        Err(err) => {
                            self.helper.tun_desired = false;
                            self.helper.tun_status = TunStatus::Off;
                            self.emit.send(BackendEvent::Tun(TunStatus::Off));
                            self.emit
                                .toast_formatted_error("开启 TUN 失败", format_helper_error(&err));
                        }
                    }
                } else {
                    self.migrate_core_to_helper(true).await;
                }
            }
            Err(HelperClientError::VersionMismatch {
                installed,
                expected,
            }) => {
                self.helper.service_state = HelperServiceState::VersionMismatch {
                    installed,
                    expected,
                };
                self.helper.tun_status = TunStatus::HelperVersionMismatch {
                    installed,
                    expected,
                };
                self.emit
                    .send(BackendEvent::HelperService(self.helper.service_state));
                self.emit
                    .send(BackendEvent::Tun(self.helper.tun_status.clone()));
                if self.helper.can_run_installer() {
                    self.helper.spawn_install(&self.dirs, &self.store, true);
                    self.emit
                        .send(BackendEvent::HelperService(self.helper.service_state));
                    self.emit
                        .send(BackendEvent::Tun(self.helper.tun_status.clone()));
                } else {
                    self.emit.toast(
                        ToastLevel::Error,
                        "特权助手协议版本不匹配",
                        Some(format!(
                            "已安装协议 v{installed}，当前需要 v{expected}；请在非隔离环境中升级修复特权助手。"
                        )),
                    );
                }
            }
            Err(err) if err.is_unavailable() => {
                if self.helper.can_run_installer() {
                    self.helper.spawn_install(&self.dirs, &self.store, true);
                    self.emit
                        .send(BackendEvent::HelperService(self.helper.service_state));
                    self.emit
                        .send(BackendEvent::Tun(self.helper.tun_status.clone()));
                } else {
                    self.helper.tun_status = TunStatus::Off;
                    self.emit.send(BackendEvent::Tun(TunStatus::Off));
                    self.emit
                        .toast_formatted_error("隔离测试特权助手未运行", format_helper_error(&err));
                }
            }
            Err(err) => {
                self.helper.tun_status = TunStatus::Off;
                self.emit.send(BackendEvent::Tun(TunStatus::Off));
                self.emit
                    .toast_formatted_error("无法连接特权助手", format_helper_error(&err));
            }
        }
    }

    pub(super) async fn handle_install_helper(&mut self) {
        if self.helper.op_in_flight {
            self.emit.toast(
                ToastLevel::Info,
                "特权助手操作正在进行中",
                Some("请等待当前安装或卸载完成。".into()),
            );
            return;
        }
        if !self.helper.can_run_installer() {
            self.emit.toast(
                ToastLevel::Info,
                "当前隔离模式已禁用宿主机特权助手安装",
                Some("开发或无头验证环境不会改动宿主机 /Library/LaunchDaemons。".into()),
            );
            return;
        }
        if matches!(
            self.machine.status,
            CoreStatus::Upgrading { .. } | CoreStatus::RollingBack { .. }
        ) {
            self.emit.toast(
                ToastLevel::Info,
                "内核升级或回滚进行中",
                Some("请等待内核操作完成后再安装或修复特权助手。".into()),
            );
            return;
        }
        if let Some(hc) = self.helper.client()
            && hc.with_timeout(Duration::from_secs(2)).ping().await.is_ok()
        {
            self.helper.service_state = HelperServiceState::Installed;
            self.emit
                .send(BackendEvent::HelperService(HelperServiceState::Installed));
            if !self.machine.status.is_under_helper() {
                let enable_tun = self.helper.tun_desired;
                self.migrate_core_to_helper(enable_tun).await;
            } else {
                self.emit
                    .toast(ToastLevel::Info, "特权助手已处于运行状态", None);
            }
            return;
        }

        self.helper.spawn_install(&self.dirs, &self.store, false);
        self.emit
            .send(BackendEvent::HelperService(self.helper.service_state));
        self.emit
            .send(BackendEvent::Tun(self.helper.tun_status.clone()));
    }

    pub(super) fn handle_uninstall_helper(&mut self) {
        if self.helper.op_in_flight {
            self.emit.toast(
                ToastLevel::Info,
                "特权助手操作正在进行中",
                Some("请等待当前安装或卸载完成。".into()),
            );
            return;
        }
        if matches!(
            self.machine.status,
            CoreStatus::Upgrading { .. } | CoreStatus::RollingBack { .. }
        ) {
            self.emit.toast(
                ToastLevel::Info,
                "内核升级或回滚进行中",
                Some("请等待内核操作完成后再卸载特权助手。".into()),
            );
            return;
        }
        if !self.helper.can_run_installer() {
            self.emit.toast(
                ToastLevel::Info,
                "当前隔离模式已禁用宿主机特权助手卸载",
                Some("开发或无头验证环境不会改动宿主机 /Library/LaunchDaemons。".into()),
            );
            return;
        }
        self.helper.spawn_uninstall(&self.dirs);
        self.emit
            .send(BackendEvent::HelperService(self.helper.service_state));
    }

    pub(super) async fn handle_helper_async_msg(&mut self, msg: HelperAsyncMsg) {
        self.helper.op_in_flight = false;
        match msg {
            HelperAsyncMsg::InstallFinished {
                enable_tun_after,
                result,
            } => match result {
                Ok(_status) => {
                    self.helper.service_state = HelperServiceState::Installed;
                    self.emit
                        .send(BackendEvent::HelperService(HelperServiceState::Installed));
                    self.migrate_core_to_helper(enable_tun_after).await;
                }
                Err(HelperOpError::UserCanceled) => {
                    let (svc, tun) = self.helper.probe().await;
                    self.emit.send(BackendEvent::HelperService(svc));
                    self.emit.send(BackendEvent::Tun(tun));
                    self.emit.toast(ToastLevel::Info, "已取消管理员授权", None);
                }
                Err(HelperOpError::VersionMismatch {
                    installed,
                    expected,
                }) => {
                    self.helper.service_state = HelperServiceState::VersionMismatch {
                        installed,
                        expected,
                    };
                    self.helper.tun_status = TunStatus::HelperVersionMismatch {
                        installed,
                        expected,
                    };
                    self.emit
                        .send(BackendEvent::HelperService(self.helper.service_state));
                    self.emit
                        .send(BackendEvent::Tun(self.helper.tun_status.clone()));
                    self.emit.toast(
                        ToastLevel::Error,
                        "特权助手版本不匹配",
                        Some(format!("检测到协议 v{installed}，需要 v{expected}")),
                    );
                }
                Err(HelperOpError::Failed(detail)) => {
                    let (svc, tun) = self.helper.probe().await;
                    self.emit.send(BackendEvent::HelperService(svc));
                    self.emit.send(BackendEvent::Tun(tun));
                    self.emit.toast_formatted_error(
                        "安装特权助手失败",
                        format_text_error(
                            "无法完成特权助手安装，请检查管理员权限或展开详情排查。",
                            &detail,
                        ),
                    );
                }
            },
            HelperAsyncMsg::UninstallFinished { result } => match result {
                Ok(()) => {
                    self.helper.service_state = HelperServiceState::NotInstalled;
                    self.helper.tun_desired = false;
                    self.helper.tun_status = TunStatus::Off;
                    self.helper.core_pid = None;
                    self.emit.send(BackendEvent::HelperService(
                        HelperServiceState::NotInstalled,
                    ));
                    self.emit.send(BackendEvent::Tun(TunStatus::Off));
                    self.migrate_core_to_user_mode().await;
                }
                Err(HelperOpError::UserCanceled) => {
                    let (svc, tun) = self.helper.probe().await;
                    self.emit.send(BackendEvent::HelperService(svc));
                    self.emit.send(BackendEvent::Tun(tun));
                    self.emit
                        .toast(ToastLevel::Info, "已取消卸载特权助手", None);
                }
                Err(HelperOpError::Failed(detail)) => {
                    let (svc, tun) = self.helper.probe().await;
                    self.emit.send(BackendEvent::HelperService(svc));
                    self.emit.send(BackendEvent::Tun(tun));
                    self.emit.toast_formatted_error(
                        "卸载特权助手失败",
                        format_text_error(
                            "无法完成特权助手卸载，请检查管理员权限或展开详情排查。",
                            &detail,
                        ),
                    );
                }
                Err(HelperOpError::VersionMismatch {
                    installed,
                    expected,
                }) => {
                    let (svc, tun) = self.helper.probe().await;
                    self.emit.send(BackendEvent::HelperService(svc));
                    self.emit.send(BackendEvent::Tun(tun));
                    self.emit.toast(
                        ToastLevel::Error,
                        "卸载特权助手失败",
                        Some(format!("协议版本不匹配（v{installed} / v{expected}）")),
                    );
                }
            },
        }
    }

    /// Transfers core supervision from user-mode `ManagedCore` to `meowoo-helper`.
    async fn migrate_core_to_helper(&mut self, enable_tun: bool) {
        let Some(hc) = self.helper.client() else {
            return;
        };
        let eff = effective_settings(&self.settings, self.active_port);
        let Ok(active_sub_yaml) = profile_or_notify(&self.dirs, &self.settings, &self.emit) else {
            return;
        };
        let Ok(secret) = ensure_secret_file(&self.dirs) else {
            self.emit.toast(
                ToastLevel::Error,
                "切换至特权助手失败",
                Some("无法读写密钥文件".into()),
            );
            return;
        };
        let Ok(yaml) = build_runtime_config_with_system_hosts(
            &eff,
            self.mode,
            enable_tun,
            active_sub_yaml.as_deref(),
            &self.system_hosts,
        ) else {
            self.emit.toast(
                ToastLevel::Error,
                "切换至特权助手失败",
                Some("生成配置失败".into()),
            );
            return;
        };

        // Release user-mode core before helper binds the same mixed port & control socket.
        self.accounting
            .finalize_before_core_stop(self.client.as_ref(), self.mode, &self.settings, unix_now())
            .await;
        self.streams.disconnect();
        if let Some(mut old) = self.managed_core.take() {
            old.stop_gracefully().await;
        }

        match hc.apply_core(yaml.clone(), enable_tun).await {
            Ok(status) => {
                let _ = atomic_write_private(&self.dirs.config_yaml, yaml.as_bytes());
                self.helper.core_pid = status.core_pid;
                self.helper.tun_desired = status.tun_enabled;
                self.helper.tun_status = if status.tun_enabled {
                    TunStatus::Running
                } else {
                    TunStatus::Off
                };
                self.helper.consecutive_probe_failures = 0;
                match make_helper_core_client(&status) {
                    Ok(hc_client) => self.client = Some(hc_client),
                    Err(msg) => {
                        warn!(error = %msg, "helper did not provide readable control endpoint");
                    }
                }
                let ver = reconcile_helper_status_version(
                    &self.store,
                    status.core_version.as_deref(),
                    "0.30.0",
                )
                .await;
                let fx = step_supervision_running(&mut self.machine, ver, status.core_pid, true);
                self.emit
                    .send(BackendEvent::CoreStatus(self.machine.status.clone()));
                self.execute_effects(fx).await;

                self.emit
                    .send(BackendEvent::Tun(self.helper.tun_status.clone()));
                if self.helper.tun_status.is_active() {
                    self.emit.toast(
                        ToastLevel::Success,
                        "特权助手已接管内核并开启 TUN 模式",
                        None,
                    );
                } else {
                    self.emit.toast(
                        ToastLevel::Success,
                        "特权助手已就绪",
                        Some(
                            "内核已切换至特权助手统一托管，后续开关 TUN 将热重载且不断流。".into(),
                        ),
                    );
                }
            }
            Err(HelperClientError::Remote { code, message })
                if enable_tun && (code == "tun_blocked" || code == "tun_apply_failed") =>
            {
                // Keep proxy running under helper with TUN off so the user stays online while seeing the reason.
                self.helper.tun_desired = false;
                self.helper.tun_status = if code == "tun_blocked" {
                    TunStatus::BlockedByOther {
                        reason: message.clone(),
                    }
                } else {
                    TunStatus::Off
                };
                if let Ok(yaml_off) = build_runtime_config_with_system_hosts(
                    &eff,
                    self.mode,
                    false,
                    active_sub_yaml.as_deref(),
                    &self.system_hosts,
                ) && let Ok(st) = hc.apply_core(yaml_off.clone(), false).await
                {
                    let _ = atomic_write_private(&self.dirs.config_yaml, yaml_off.as_bytes());
                    self.helper.core_pid = st.core_pid;
                    if let Ok(hc_client) = make_helper_core_client(&st) {
                        self.client = Some(hc_client);
                    }
                    let ver = reconcile_helper_status_version(
                        &self.store,
                        st.core_version.as_deref(),
                        "0.30.0",
                    )
                    .await;
                    let fx = step_supervision_running(&mut self.machine, ver, st.core_pid, true);
                    self.emit
                        .send(BackendEvent::CoreStatus(self.machine.status.clone()));
                    self.execute_effects(fx).await;
                }
                self.emit
                    .send(BackendEvent::Tun(self.helper.tun_status.clone()));
                self.emit.toast_formatted_error(
                    "TUN 模式未能启动",
                    format_text_error("无法启动 TUN 模式，已回退为普通代理模式。", &message),
                );
            }
            Err(err) => {
                warn!(error = %err, "helper takeover failed; restoring user-mode ManagedCore");
                self.helper.tun_desired = false;
                self.helper.tun_status = TunStatus::Off;
                self.helper.core_pid = None;
                self.emit.send(BackendEvent::Tun(TunStatus::Off));
                self.emit.toast_formatted_error(
                    "切换至特权助手失败（已恢复普通内核）",
                    format_helper_error(&err),
                );
                // Restore user-mode core immediately so user never loses connectivity.
                if let Ok(binary_version) = self
                    .spawn_user_mode_core(&eff, active_sub_yaml.as_deref(), secret)
                    .await
                    && let Some(c) = self.client.as_ref()
                    && let Ok(api_ver) =
                        health_check(c, self.active_port.get(), Duration::from_secs(5)).await
                {
                    let ver =
                        CoreVersion::reconcile_live_version(&api_ver, binary_version.as_ref());
                    let pid = self.managed_core.as_ref().and_then(ManagedCore::pid);
                    let fx = step_supervision_running(&mut self.machine, ver, pid, false);
                    self.emit
                        .send(BackendEvent::CoreStatus(self.machine.status.clone()));
                    self.execute_effects(fx).await;
                }
            }
        }
    }

    /// Smoothly migrates core supervision from uninstalled `meowoo-helper` back to user-mode `ManagedCore`.
    async fn migrate_core_to_user_mode(&mut self) {
        let eff = effective_settings(&self.settings, self.active_port);
        let Ok(active_sub_yaml) = profile_or_notify(&self.dirs, &self.settings, &self.emit) else {
            return;
        };
        self.accounting
            .finalize_before_core_stop(self.client.as_ref(), self.mode, &self.settings, unix_now())
            .await;
        self.streams.disconnect();
        let _ = std::fs::remove_file(&self.dirs.control_sock);

        let Ok(secret) = ensure_secret_file(&self.dirs) else {
            self.emit.toast(
                ToastLevel::Error,
                "迁回普通内核失败",
                Some("无法读写密钥文件".into()),
            );
            return;
        };

        // Wait briefly in case `launchctl bootout` is finishing graceful SIGTERM teardown of old `meow`.
        let port_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !is_loopback_port_free(self.active_port.get())
            && tokio::time::Instant::now() < port_deadline
        {
            tokio::time::sleep(Duration::from_millis(80)).await;
        }

        match self
            .spawn_user_mode_core(&eff, active_sub_yaml.as_deref(), secret)
            .await
        {
            Ok(binary_version) => {
                if let Some(c) = self.client.as_ref() {
                    match health_check(c, self.active_port.get(), Duration::from_secs(5)).await {
                        Ok(api_ver) => {
                            let ver = CoreVersion::reconcile_live_version(
                                &api_ver,
                                binary_version.as_ref(),
                            );
                            let pid = self.managed_core.as_ref().and_then(ManagedCore::pid);
                            let fx = step_supervision_running(&mut self.machine, ver, pid, false);
                            self.emit
                                .send(BackendEvent::CoreStatus(self.machine.status.clone()));
                            self.execute_effects(fx).await;
                            self.emit.toast(
                                ToastLevel::Success,
                                "特权助手已卸载",
                                Some(
                                    "已平滑迁回普通用户态内核，代理端口与订阅配置保持不变。".into(),
                                ),
                            );
                        }
                        Err(e) => {
                            let fx = self.machine.step(CoreEvent::ProcessExited {
                                code: None,
                                reason: format!("卸载特权助手后重启普通内核失败：{e}"),
                            });
                            self.emit
                                .send(BackendEvent::CoreStatus(self.machine.status.clone()));
                            self.execute_effects(fx).await;
                        }
                    }
                }
            }
            Err(e) => {
                let fx = self.machine.step(CoreEvent::ProcessExited {
                    code: None,
                    reason: format!("卸载特权助手后启动普通内核失败：{e}"),
                });
                self.emit
                    .send(BackendEvent::CoreStatus(self.machine.status.clone()));
                self.execute_effects(fx).await;
            }
        }
    }
}
