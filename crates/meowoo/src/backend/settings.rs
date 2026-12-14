use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) async fn apply_settings_change<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    active_port: Port,
    mode: OutboundMode,
    machine: &CoreMachine,
    helper: &mut HelperBridge<H>,
    client: &Option<CoreClient>,
    visibility: UiVisibility,
    emit: &Arc<Emitter>,
) -> bool {
    apply_settings_change_inner(
        dirs,
        store,
        settings,
        active_port,
        mode,
        machine,
        helper,
        client,
        visibility,
        emit,
        None,
    )
    .await
    .is_some()
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn apply_settings_change_inner<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    active_port: Port,
    mode: OutboundMode,
    machine: &CoreMachine,
    helper: &mut HelperBridge<H>,
    client: &Option<CoreClient>,
    visibility: UiVisibility,
    emit: &Arc<Emitter>,
    transition: Option<(&mut TrafficAccountingRuntime, &AppSettings)>,
) -> Option<Option<meowoo_model::ProxiesSnapshot>> {
    let previous = match std::fs::read_to_string(&dirs.config_yaml) {
        Ok(yaml) => Some(yaml),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            emit.toast_formatted_error("读取当前配置失败", format_io_error("读取当前配置", &err));
            return None;
        }
    };
    let eff = effective_settings(settings, active_port);
    let changing_subscription = transition.is_some();
    let (yaml, disabled) = match hot_apply_config(
        dirs, store, &eff, mode, machine, helper, client, transition,
    )
    .await
    {
        Ok(applied) => applied,
        Err(err) => {
            let sanitized = sanitize_validation_error(&err, dirs);
            emit.toast_formatted_error(
                "应用配置失败（已保留旧配置）",
                format_text_error("新配置未能生效，已保留原配置以维持网络连接。", &sanitized),
            );
            return None;
        }
    };
    let commit = atomic_write_private(&dirs.config_yaml, yaml.as_bytes())
        .and_then(|()| save_settings(dirs, settings));
    if let Err(err) = commit {
        let restored = if let Some(yaml) = previous {
            let disk = atomic_write_private(&dirs.config_yaml, yaml.as_bytes());
            let live = async {
                apply_live_yaml(&yaml, machine, helper, client).await?;
                if let Some(core) = client {
                    core.set_rules_disabled(&disabled)
                        .await
                        .map_err(|err| err.to_string())?;
                }
                Ok::<(), String>(())
            }
            .await;
            live.and(disk.map_err(|err| err.to_string()))
        } else if client.is_none() && !machine.status.is_under_helper() {
            let _ = std::fs::remove_file(&dirs.config_yaml);
            Ok(())
        } else {
            Err("无可恢复的运行配置".to_owned())
        };
        match restored {
            Ok(()) => emit.toast_formatted_error(
                "保存设置失败，已撤销变更",
                format_io_error("保存设置", &err),
            ),
            Err(reason) => emit.toast_formatted_error(
                "保存设置和恢复配置均失败",
                FormattedError::with_detail(
                    "保存设置失败，且无法自动恢复原配置，请展开详情排查原因。",
                    format!("{err}；{reason}"),
                ),
            ),
        }
        return None;
    }
    emit.send(BackendEvent::Settings(Box::new(settings.clone())));
    let proxies = if let Some(c) = client.as_ref() {
        replay_active_disabled_rules(c, dirs, settings).await;
        let visibility = if changing_subscription {
            visibility.with_tray()
        } else {
            visibility
        };
        refresh_snapshots_for_visibility(c, visibility, emit).await
    } else {
        None
    };
    Some(proxies)
}

#[allow(clippy::too_many_arguments)]
async fn hot_apply_config<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    mode: OutboundMode,
    machine: &CoreMachine,
    helper: &mut HelperBridge<H>,
    client: &Option<CoreClient>,
    transition: Option<(&mut TrafficAccountingRuntime, &AppSettings)>,
) -> Result<(String, Vec<(usize, bool)>), String> {
    let active_sub_yaml = load_active_profile_yaml(dirs, settings)?;
    let tun_req = machine.status.is_under_helper() && helper.tun_desired;
    let yaml = build_runtime_config(settings, mode, tun_req, active_sub_yaml.as_deref())
        .map_err(|e| e.to_string())?;

    if !machine.status.is_under_helper() {
        let binary = store.resolve_binary().map_err(|e| e.to_string())?;
        let candidate_path = dirs.root.join("config.candidate.yaml");
        atomic_write_private(&candidate_path, yaml.as_bytes()).map_err(|e| e.to_string())?;
        let validation = validate_config(&binary, &dirs.home_dir, &candidate_path).await;
        let _ = std::fs::remove_file(&candidate_path);
        validation.map_err(|err| err.to_string())?;
    }
    let disabled = if let Some(core) = client {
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
    if let Some((accounting, previous)) = transition
        && let Some(core) = client
    {
        accounting
            .finish_subscription_interval(core, mode, previous, unix_now())
            .await;
    }
    apply_live_yaml(&yaml, machine, helper, client).await?;
    Ok((yaml, disabled))
}

async fn apply_live_yaml<H: HelperServiceInstaller + 'static>(
    yaml: &str,
    machine: &CoreMachine,
    helper: &mut HelperBridge<H>,
    client: &Option<CoreClient>,
) -> Result<(), String> {
    if machine.status.is_under_helper() {
        let hc = helper.client().ok_or("特权助手客户端不可用")?;
        let status = hc
            .apply_core(yaml.to_owned(), helper.tun_desired)
            .await
            .map_err(|err| err.to_string())?;
        helper.core_pid = status.core_pid;
    } else if let Some(c) = client.as_ref() {
        c.reload_config_yaml(yaml)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(super) async fn replay_active_disabled_rules(
    client: &CoreClient,
    dirs: &AppDirs,
    settings: &AppSettings,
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
    let Ok(resolved) = resolve_runtime_rules(active_sub_yaml.as_deref(), Some(overlay)) else {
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

pub(super) fn sync_runtime_config_on_disk<H: HelperServiceInstaller + 'static>(
    dirs: &AppDirs,
    settings: &AppSettings,
    active_port: Port,
    mode: OutboundMode,
    machine: &CoreMachine,
    helper: &HelperBridge<H>,
) {
    let eff = effective_settings(settings, active_port);
    let Ok(active_sub_yaml) = load_active_profile_yaml(dirs, settings) else {
        return;
    };
    let tun_req = machine.status.is_under_helper() && helper.tun_desired;
    if let Ok(yaml) = build_runtime_config(&eff, mode, tun_req, active_sub_yaml.as_deref()) {
        let _ = atomic_write_private(&dirs.config_yaml, yaml.as_bytes());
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
    atomic_write_public(&dirs.settings_json, &bytes)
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

pub(super) fn persist_and_sync_settings(
    dirs: &AppDirs,
    settings: &AppSettings,
    emit: &Emitter,
) -> bool {
    let saved = save_or_notify(dirs, settings, emit);
    emit.send(BackendEvent::Settings(Box::new(settings.clone())));
    saved
}
