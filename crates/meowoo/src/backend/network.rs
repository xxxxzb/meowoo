use super::*;

impl<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> BackendRuntime<B, H, K>
{
    pub(super) fn toggle_system_proxy(&mut self) {
        // Persist the intended state immediately: quitting before the OS write settles would
        // otherwise leave a stale expectation on disk and flip the proxy back on at launch.
        let intended = self.sysproxy_coord.toggle_for_core(
            self.machine.status.is_running(),
            self.active_port.get(),
            &self.emit,
        );
        persist_session_proxy_expectation_value(
            &mut self.settings,
            intended,
            &self.dirs,
            &self.emit,
        );
    }

    pub(super) fn force_takeover_system_proxy(&mut self) {
        if !self.machine.status.is_running() {
            self.emit
                .toast(ToastLevel::Warning, "请等待内核运行后再接管系统代理", None);
            return;
        }
        self.sysproxy_coord
            .request_force_takeover(self.active_port.get());
        persist_session_proxy_expectation_value(&mut self.settings, true, &self.dirs, &self.emit);
    }

    pub(super) async fn set_mixed_port(&mut self, new_port: Port) {
        let old_port = self.active_port;
        if !self.machine.status.is_running() {
            self.emit
                .send(BackendEvent::Settings(Box::new(self.settings.clone())));
            self.emit
                .toast(ToastLevel::Warning, "请等待内核运行后再切换端口", None);
            return;
        }
        if new_port == old_port {
            edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                next.mixed_port = new_port;
            });
            return;
        }
        if !is_loopback_port_free(new_port.get()) {
            self.emit
                .send(BackendEvent::Settings(Box::new(self.settings.clone())));
            self.emit.toast(
                ToastLevel::Error,
                format!("端口 {} 已被占用", new_port.get()),
                None,
            );
            if let Some(c) = self.client.as_ref()
                && let Ok(cfg) = c.configs().await
            {
                self.emit.send(BackendEvent::Config(cfg));
            }
            return;
        }

        // `meow 0.30.0` does not rebind mixed-port on PUT /configs; restart core safely and verify dial.
        match self.restart_core_on_port(new_port, old_port).await {
            Ok(outcome) => {
                self.active_port = new_port;
                self.invalidate_route(false);
                let saved = edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                    next.mixed_port = new_port;
                });
                self.emit.send(BackendEvent::ActivePort(new_port));
                let proxy_updated = self
                    .sysproxy_coord
                    .settle_for_port_change(old_port.get(), new_port.get(), &self.emit)
                    .await;
                if let Some(c) = self.client.as_ref() {
                    if let Ok(cfg) = c.configs().await {
                        self.emit.send(BackendEvent::Config(cfg));
                    }
                    let _ =
                        refresh_snapshots_for_visibility(c, self.streams.visibility(), &self.emit)
                            .await;
                }
                if saved && proxy_updated && !outcome.tun_degraded {
                    self.emit.toast(
                        ToastLevel::Success,
                        format!("代理端口已切换为 {}", new_port.get()),
                        None,
                    );
                }
            }
            Err(err) => {
                self.emit
                    .send(BackendEvent::Settings(Box::new(self.settings.clone())));
                let summary = if self.client.is_none() {
                    self.sysproxy_coord
                        .suspend(old_port.get(), &self.emit)
                        .await;
                    let effects = self.machine.step(CoreEvent::ProcessExited {
                        code: None,
                        reason: err.clone(),
                    });
                    self.emit
                        .send(BackendEvent::CoreStatus(self.machine.status.clone()));
                    self.execute_effects(effects).await;
                    "原端口恢复失败，正在重试启动内核。"
                } else {
                    "未能切换端口，请检查配置和端口占用。"
                };
                self.emit
                    .toast_formatted_error("修改代理端口失败", format_text_error(summary, &err));
                if let Some(c) = self.client.as_ref()
                    && let Ok(cfg) = c.configs().await
                {
                    self.emit.send(BackendEvent::Config(cfg));
                }
            }
        }
    }

    pub(super) async fn set_allow_lan(&mut self, v: bool) {
        let mut next = self.settings.clone();
        next.allow_lan = v;
        if self
            .apply_settings_change(&next, self.streams.visibility())
            .await
        {
            self.settings = next;
        } else {
            self.emit
                .send(BackendEvent::Settings(Box::new(self.settings.clone())));
            if let Some(c) = self.client.as_ref()
                && let Ok(cfg) = c.configs().await
            {
                self.emit.send(BackendEvent::Config(cfg));
            }
        }
    }

    pub(super) fn set_system_proxy_bypass(&mut self, raw_entries: Vec<String>) {
        let normalized = match validate_system_proxy_bypass_entries(&raw_entries) {
            Ok(valid) => valid,
            Err(err) => {
                self.emit
                    .send(BackendEvent::Settings(Box::new(self.settings.clone())));
                self.emit.toast_formatted_error(
                    "系统代理绕过列表格式无效",
                    format_text_error(&err.user_summary_zh(), &err.to_string()),
                );
                return;
            }
        };
        if !edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
            next.system_proxy_bypass = normalized;
        }) {
            return;
        }
        let effective = self.effective_sysproxy_bypass();
        let applied_async = self.sysproxy_coord.update_effective_bypass(
            effective,
            self.active_port.get(),
            UpdateBypassOrigin::User,
        );
        if !applied_async {
            if self.sysproxy_coord.latest_expected_enabled() {
                self.emit
                    .toast(ToastLevel::Success, "系统代理绕过列表已是最新", None);
            } else {
                self.emit.toast(
                    ToastLevel::Success,
                    "已保存系统代理绕过列表",
                    Some("开启系统代理后生效。".into()),
                );
            }
        }
    }

    pub(super) async fn set_dns_strategy(&mut self, strategy: meowoo_model::DnsConfigStrategy) {
        let mut next = self.settings.clone();
        next.dns_strategy = strategy;
        if self
            .apply_settings_change(&next, self.streams.visibility())
            .await
        {
            self.settings = next;
        } else {
            self.emit
                .send(BackendEvent::Settings(Box::new(self.settings.clone())));
        }
    }

    pub(super) async fn set_ipv6(&mut self, enabled: bool) {
        let mut next = self.settings.clone();
        next.ipv6 = enabled;
        if self
            .apply_settings_change(&next, self.streams.visibility())
            .await
        {
            self.settings = next;
        } else {
            self.emit
                .send(BackendEvent::Settings(Box::new(self.settings.clone())));
        }
    }

    pub(super) async fn set_dns_mode(&mut self, m: meowoo_model::DnsMode) {
        let mut next = self.settings.clone();
        next.dns_mode = m;
        if self
            .apply_settings_change(&next, self.streams.visibility())
            .await
        {
            self.settings = next;
        } else {
            self.emit
                .send(BackendEvent::Settings(Box::new(self.settings.clone())));
        }
    }

    pub(super) async fn set_dns_upstream(&mut self, up: String) {
        let mut next = self.settings.clone();
        next.dns_upstream = up;
        if self
            .apply_settings_change(&next, self.streams.visibility())
            .await
        {
            self.settings = next;
        } else {
            self.emit
                .send(BackendEvent::Settings(Box::new(self.settings.clone())));
        }
    }

    pub(super) async fn set_log_level(&mut self, level: meowoo_model::LogLevel) {
        if !edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
            next.log_level = level;
        }) {
            return;
        }
        if let Some(c) = self.client.as_ref() {
            if let Err(e) = c.set_log_level(level).await {
                self.emit
                    .toast_formatted_error("切换日志级别失败", format_client_error(&e));
            } else {
                self.streams
                    .reconcile(Some(c), self.machine.has_live_core(), level, &self.emit);
            }
        }
    }

    pub(super) fn set_login_item(&mut self, enabled: bool) {
        match set_launch_at_login(enabled) {
            Ok(()) => {
                edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                    next.launch_at_login = enabled;
                });
            }
            Err(e) => {
                self.emit
                    .send(BackendEvent::Settings(Box::new(self.settings.clone())));
                let formatted = format_login_item_error(&e);
                self.emit.toast_with_detail(
                    ToastLevel::Info,
                    "无法修改登录项",
                    Some(formatted.summary),
                    formatted.detail,
                );
            }
        }
    }

    pub(super) fn set_auto_check_app_update(&mut self, enabled: bool) {
        if edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
            next.auto_check_app_update = enabled;
        }) {
            self.app_updater.set_auto_check(enabled);
        }
    }

    pub(super) async fn set_update_channel(&mut self, ch: UpdateChannel) {
        if ch != self.settings.update_channel
            && edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
                next.update_channel = ch;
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

    pub(super) async fn reload_config(&mut self) {
        let prev_hosts = self.system_hosts.clone();
        let prev_fp = self.system_hosts_fingerprint;
        self.reload_system_hosts_from_disk();
        let active_local_sync_id = self
            .settings
            .active_subscription_id
            .as_deref()
            .and_then(|active_id| {
                self.settings
                    .subscriptions
                    .iter()
                    .find(|s| s.id == active_id && s.kind == SubscriptionKind::LocalFile)
            })
            .filter(|sub| {
                sub.has_local_source || read_local_profile_source(&self.dirs, &sub.id).is_some()
            })
            .map(|sub| sub.id.clone());

        let reloaded = if let Some(sub_id) = active_local_sync_id {
            self.sync_local_profile_from_source(&sub_id, LocalSyncTrigger::ReloadConfig)
                .await
        } else {
            let candidate = self.settings.clone();
            if self
                .apply_settings_change(&candidate, self.streams.visibility())
                .await
            {
                self.emit.toast(ToastLevel::Success, "配置已重新载入", None);
                true
            } else {
                false
            }
        };
        if reloaded {
            self.emit.send(BackendEvent::SystemHostsRuleCount(
                self.system_hosts.routing_domains.len(),
            ));
            let effective = self.effective_sysproxy_bypass();
            let _ = self.sysproxy_coord.update_effective_bypass(
                effective,
                self.active_port.get(),
                UpdateBypassOrigin::SystemHostsSync,
            );
        } else {
            self.system_hosts = prev_hosts;
            self.system_hosts_fingerprint = prev_fp;
        }
    }

    pub(super) fn set_privacy_mode(&mut self, enabled: bool) {
        self.settings.privacy_mode = enabled;
        let persisted = save_or_notify(&self.dirs, &self.settings, &self.emit);
        self.emit
            .send(BackendEvent::PrivacyMode { enabled, persisted });
    }
}
