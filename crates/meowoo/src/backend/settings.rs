use super::*;

pub(super) fn core_is_under_helper(machine: &CoreMachine) -> bool {
    machine.status.is_under_helper() || machine.is_pre_swap_under_helper()
}

impl<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> BackendRuntime<B, H, K>
{
    pub(super) async fn apply_settings_change(
        &mut self,
        candidate: &AppSettings,
        visibility: UiVisibility,
    ) -> bool {
        self.apply_settings_change_inner(candidate, visibility, false)
            .await
            .is_some()
    }

    pub(super) async fn apply_settings_change_inner(
        &mut self,
        candidate: &AppSettings,
        visibility: UiVisibility,
        record_subscription_transition: bool,
    ) -> Option<Option<meowoo_model::ProxiesSnapshot>> {
        let previous = match std::fs::read_to_string(&self.dirs.config_yaml) {
            Ok(yaml) => Some(yaml),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                self.emit.toast_formatted_error(
                    "读取当前配置失败",
                    format_io_error("读取当前配置", &err),
                );
                return None;
            }
        };
        let eff = effective_settings(candidate, self.active_port);
        let (yaml, disabled) = match self
            .hot_apply_config(&eff, record_subscription_transition)
            .await
        {
            Ok(applied) => applied,
            Err(err) => {
                let sanitized = sanitize_validation_error(&err, &self.dirs);
                self.emit.toast_formatted_error(
                    "应用配置失败（已保留旧配置）",
                    format_text_error("新配置未能生效，已保留原配置以维持网络连接。", &sanitized),
                );
                return None;
            }
        };
        let commit = atomic_write_private(&self.dirs.config_yaml, yaml.as_bytes())
            .and_then(|()| save_settings(&self.dirs, candidate));
        if let Err(err) = commit {
            let under_helper = core_is_under_helper(&self.machine);
            let restored = if let Some(yaml) = previous {
                let disk = atomic_write_private(&self.dirs.config_yaml, yaml.as_bytes());
                let live = async {
                    self.apply_live_yaml(&yaml).await?;
                    if let Some(core) = &self.client {
                        core.set_rules_disabled(&disabled)
                            .await
                            .map_err(|err| err.to_string())?;
                    }
                    Ok::<(), String>(())
                }
                .await;
                live.and(disk.map_err(|err| err.to_string()))
            } else if self.client.is_none() && !under_helper {
                let _ = std::fs::remove_file(&self.dirs.config_yaml);
                Ok(())
            } else {
                Err("无可恢复的运行配置".to_owned())
            };
            match restored {
                Ok(()) => self.emit.toast_formatted_error(
                    "保存设置失败，已撤销变更",
                    format_io_error("保存设置", &err),
                ),
                Err(reason) => self.emit.toast_formatted_error(
                    "保存设置和恢复配置均失败",
                    FormattedError::with_detail(
                        "保存设置失败，且无法自动恢复原配置，请展开详情排查原因。",
                        format!("{err}；{reason}"),
                    ),
                ),
            }
            return None;
        }
        self.emit
            .send(BackendEvent::Settings(Box::new(candidate.clone())));
        self.emit.send(BackendEvent::ProxyDialers(
            meowoo_core_manager::config_gen::runtime_dialers(&yaml),
        ));
        let proxies = if let Some(c) = self.client.as_ref() {
            replay_active_disabled_rules(c, &self.dirs, candidate, &self.system_hosts).await;
            let visibility = if record_subscription_transition {
                visibility.with_tray()
            } else {
                visibility
            };
            refresh_snapshots_for_visibility(c, visibility, &self.emit).await
        } else {
            None
        };
        Some(proxies)
    }

    async fn hot_apply_config(
        &mut self,
        eff: &AppSettings,
        record_subscription_transition: bool,
    ) -> Result<(String, Vec<(usize, bool)>), String> {
        let active_sub_yaml = load_active_profile_yaml(&self.dirs, eff)?;
        let under_helper = core_is_under_helper(&self.machine);
        let tun_req = under_helper && self.helper.tun_desired;
        let yaml = build_runtime_config_with_system_hosts(
            eff,
            self.mode,
            tun_req,
            active_sub_yaml.as_deref(),
            &self.system_hosts,
        )
        .map_err(|e| e.to_string())?;

        if let Some(id) = &eff.active_subscription_id
            && let Some(requested) = eff.dialer_overrides.get(id)
            && self.settings.dialer_overrides.get(id) != Some(requested)
        {
            let previous = self.settings.dialer_overrides.get(id);
            let rendered = meowoo_core_manager::config_gen::runtime_dialers(&yaml);
            if requested.iter().any(|(exit, front)| {
                previous.and_then(|map| map.get(exit)) != Some(front)
                    && rendered.get(exit) != Some(front)
            }) {
                return Err("出口已变更，请重新选择节点".into());
            }
        }
        if !under_helper {
            let binary = self.store.resolve_binary().map_err(|e| e.to_string())?;
            let candidate_path = self.dirs.root.join("config.candidate.yaml");
            atomic_write_private(&candidate_path, yaml.as_bytes()).map_err(|e| e.to_string())?;
            let validation = validate_config(&binary, &self.dirs.home_dir, &candidate_path).await;
            let _ = std::fs::remove_file(&candidate_path);
            validation.map_err(|err| err.to_string())?;
        }
        let disabled = if let Some(core) = &self.client {
            core.rules()
                .await
                .map_err(|err| format!("读取现有规则状态失败：{err}"))?
                .rules
                .into_iter()
                .enumerate()
                .filter_map(|(index, rule)| rule.extra.disabled.then_some((index, true)))
                .collect()
        } else {
            Vec::new()
        };
        if record_subscription_transition && let Some(core) = &self.client {
            self.accounting
                .finish_subscription_interval(core, self.mode, &self.settings, unix_now())
                .await;
        }
        self.apply_live_yaml(&yaml).await?;
        Ok((yaml, disabled))
    }

    async fn apply_live_yaml(&mut self, yaml: &str) -> Result<(), String> {
        ActiveDelayTest::cancel_chain(&mut self.delay_test, &self.emit);
        if core_is_under_helper(&self.machine) {
            let hc = self.helper.client().ok_or("特权助手客户端不可用")?;
            let status = hc
                .apply_core(yaml.to_owned(), self.helper.tun_desired)
                .await
                .map_err(|err| err.to_string())?;
            self.helper.core_pid = status.core_pid;
        } else if let Some(c) = self.client.as_ref() {
            c.reload_config_yaml(yaml)
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub(super) async fn hot_apply_system_hosts_update(&mut self) -> Result<(), String> {
        let eff = effective_settings(&self.settings, self.active_port);
        let (yaml, _disabled) = self.hot_apply_config(&eff, false).await?;
        let _ = atomic_write_private(&self.dirs.config_yaml, yaml.as_bytes());
        if let Some(c) = self.client.as_ref() {
            replay_active_disabled_rules(c, &self.dirs, &self.settings, &self.system_hosts).await;
            if self.streams.is_main_visible()
                && let Ok(rules) = c.rules().await
            {
                self.emit.send(BackendEvent::Rules(rules));
            }
        }
        Ok(())
    }

    pub(super) fn sync_runtime_config_on_disk(&self) {
        let eff = effective_settings(&self.settings, self.active_port);
        let Ok(active_sub_yaml) = load_active_profile_yaml(&self.dirs, &self.settings) else {
            return;
        };
        let tun_req = core_is_under_helper(&self.machine) && self.helper.tun_desired;
        if let Ok(yaml) = build_runtime_config_with_system_hosts(
            &eff,
            self.mode,
            tun_req,
            active_sub_yaml.as_deref(),
            &self.system_hosts,
        ) {
            let _ = atomic_write_private(&self.dirs.config_yaml, yaml.as_bytes());
        }
    }
}

pub(super) async fn replay_active_disabled_rules(
    client: &CoreClient,
    dirs: &AppDirs,
    settings: &AppSettings,
    system_hosts: &SystemHostsSnapshot,
) {
    let Some(overlay) = settings.active_rule_overlay() else {
        return;
    };
    if overlay.disabled_rules.is_empty() {
        return;
    }
    let Ok(active_sub_yaml) = load_active_profile_yaml(dirs, settings) else {
        return;
    };
    let Ok(resolved) = resolve_runtime_rules_with_system_hosts(
        active_sub_yaml.as_deref(),
        Some(overlay),
        system_hosts,
    ) else {
        return;
    };
    if !resolved.has_disabled() {
        return;
    }
    let Ok(live) = client.rules().await else {
        return;
    };
    let states: Vec<(usize, bool)> = resolved
        .live_disabled_indices(&live.rules)
        .into_iter()
        .map(|idx| (idx, true))
        .collect();
    if !states.is_empty()
        && let Err(err) = client.set_rules_disabled(&states).await
    {
        warn!(
            error = %err,
            count = states.len(),
            "failed to replay disabled rules overlay"
        );
    }
}

pub(super) fn read_profile(dirs: &AppDirs, id: &str) -> Result<String, String> {
    let yaml = std::fs::read_to_string(dirs.profile_path(id))
        .map_err(|err| format!("无法读取订阅配置，请重新同步或导入订阅（{err}）"))?;
    if yaml.trim().is_empty() {
        return Err("订阅配置为空，请重新同步或导入订阅".into());
    }
    Ok(yaml)
}

pub(super) fn load_active_profile_yaml(
    dirs: &AppDirs,
    settings: &AppSettings,
) -> Result<Option<String>, String> {
    settings
        .active_subscription_id
        .as_deref()
        .map(|id| read_profile(dirs, id))
        .transpose()
}

pub(super) fn profile_or_notify(
    dirs: &AppDirs,
    settings: &AppSettings,
    emit: &Emitter,
) -> Result<Option<String>, ()> {
    load_active_profile_yaml(dirs, settings).map_err(|reason| {
        emit.toast_formatted_error(
            "读取当前订阅失败",
            format_text_error("无法读取订阅配置，请重新同步或导入订阅。", &reason),
        );
    })
}

pub(super) fn save_settings(dirs: &AppDirs, settings: &AppSettings) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(settings).map_err(std::io::Error::other)?;
    atomic_write_private(&dirs.settings_json, &bytes)
}

pub(super) fn save_or_notify(dirs: &AppDirs, settings: &AppSettings, emit: &Emitter) -> bool {
    if let Err(err) = save_settings(dirs, settings) {
        warn!(error = %err, "failed to save settings");
        emit.toast_formatted_error(
            "保存设置失败，变更未写入磁盘",
            format_io_error("保存设置", &err),
        );
        return false;
    }
    true
}

pub(super) fn edit_settings(
    dirs: &AppDirs,
    settings: &mut AppSettings,
    emit: &Emitter,
    edit: impl FnOnce(&mut AppSettings),
) -> bool {
    let mut next = settings.clone();
    edit(&mut next);
    let saved = save_or_notify(dirs, &next, emit);
    if saved {
        *settings = next;
    }
    emit.send(BackendEvent::Settings(Box::new(settings.clone())));
    saved
}
