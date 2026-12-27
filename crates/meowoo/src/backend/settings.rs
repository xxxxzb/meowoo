use super::*;
use meowoo_model::{
    ResolvedRules, RuleEntry, RuleOverlay, RulesSnapshot,
    rule_overlay::{
        apply_legacy_meow_rule_overlay, apply_meow_rule_overlay, first_fallback, is_fallback,
    },
};

#[derive(Clone, Copy)]
pub(super) enum RuleEdit<'a> {
    Toggle { index: usize, disabled: bool },
    Move { from: usize, to: usize },
    Add(&'a str),
}

fn disabled_indices(rules: &[RuleEntry]) -> Vec<usize> {
    rules
        .iter()
        .enumerate()
        .filter_map(|(i, r)| r.extra.disabled.then_some(i))
        .collect()
}

fn ordered_rule_slots(expected: &ResolvedRules, rules: &[RuleEntry]) -> Option<Vec<LiveRuleSlot>> {
    if rules.len() != expected.meow_rule_count()
        || rules
            .iter()
            .enumerate()
            .any(|(i, r)| r.index != i || r.rule_type.eq_ignore_ascii_case("final"))
    {
        return None;
    }
    expected.align_slots_with_live(rules).into_iter().collect()
}

fn matching_rule_slots(expected: &ResolvedRules, rules: &[RuleEntry]) -> Option<Vec<LiveRuleSlot>> {
    let slots = ordered_rule_slots(expected, rules)?;
    (disabled_indices(rules) == expected.live_disabled_indices(rules)).then_some(slots)
}

fn handoff_moves(
    overlay: &RuleOverlay,
    legacy: &ResolvedRules,
    current: &ResolvedRules,
) -> Option<Vec<(usize, usize)>> {
    let moved: std::collections::HashSet<_> = overlay.moves.iter().map(|m| &m.rule).collect();
    let mut order: Vec<_> = legacy.entries.iter().map(|r| &r.id).collect();
    let target: Vec<_> = current.entries.iter().map(|r| &r.id).collect();
    let mut moves = Vec::new();
    // Unmoved rules keep their relative order. Place only moved IDs after their new predecessor.
    for (i, id) in target.iter().enumerate() {
        if !moved.contains(id) {
            continue;
        }
        let from = order.iter().position(|r| r == id)?;
        let item = order.remove(from);
        let to = if i == 0 {
            0
        } else {
            order.iter().position(|r| *r == target[i - 1])? + 1
        };
        order.insert(to, item);
        if from != to {
            moves.push((from, to));
        }
    }
    (order == target).then_some(moves)
}

fn read_adopted_config(dirs: &AppDirs, expected: &ResolvedRules) -> Result<String, String> {
    let yaml = std::fs::read_to_string(&dirs.config_yaml).map_err(|e| e.to_string())?;
    verify_runtime_rules(&yaml, expected)?;
    Ok(yaml)
}

fn verify_runtime_rules(yaml: &str, expected: &ResolvedRules) -> Result<(), String> {
    let saved = meowoo_helper_proto::parse_yaml_no_duplicate_keys(yaml)?;
    if saved["rules"] != serde_json::json!(expected.raw_rules()) {
        return Err("运行配置与预期的规则不符".into());
    }
    Ok(())
}

async fn confirm_rule_state(core: &CoreClient, expected: &ResolvedRules) -> Result<(), String> {
    // A write may already have taken effect. Retry only a failed read, never a mismatched list.
    let live = match core.rules().await {
        Ok(live) => live,
        Err(_) => core.rules().await.map_err(|err| err.to_string())?,
    };
    if matching_rule_slots(expected, &live.rules).is_none() {
        return Err("内核规则顺序或禁用状态不一致".into());
    }
    Ok(())
}

async fn move_adopted_rule(
    core: &CoreClient,
    expected: &mut ResolvedRules,
    from: usize,
    to: usize,
) -> Result<(), String> {
    // Meow 0.30 indexes /rules/reorder by YAML position, including FINAL lines omitted by GET /rules.
    let prefix = expected.prefix_rules.len();
    let reply = core.reorder_rule(prefix + from, prefix + to).await;
    let rule = expected.entries.remove(from);
    expected.entries.insert(to, rule);
    if let Err(reason) = confirm_rule_state(core, expected).await {
        let rule = expected.entries.remove(to);
        expected.entries.insert(from, rule);
        return Err(reply.err().map_or(reason, |e| e.to_string()));
    }
    Ok(())
}

async fn checked_rules(
    core: &CoreClient,
    expected: impl Fn(&[RuleEntry]) -> Option<Vec<usize>>,
) -> Result<RulesSnapshot, String> {
    let mut live = core.rules().await.map_err(|e| e.to_string())?;
    let disabled = expected(&live.rules).ok_or("内核规则顺序不一致")?;
    let changes: Vec<_> = live
        .rules
        .iter()
        .enumerate()
        .filter_map(|(i, r)| {
            let state = disabled.binary_search(&i).is_ok();
            (r.extra.disabled != state).then_some((i, state))
        })
        .collect();
    if !changes.is_empty() {
        core.set_rules_disabled(&changes)
            .await
            .map_err(|e| e.to_string())?;
        live = core.rules().await.map_err(|e| e.to_string())?;
        if expected(&live.rules).is_none() || disabled_indices(&live.rules) != disabled {
            return Err("内核规则顺序或禁用状态不一致".into());
        }
    }
    Ok(live)
}

fn same_rule_order(rules: &[RuleEntry], before: &RulesSnapshot) -> bool {
    rules.len() == before.rules.len()
        && rules.iter().zip(&before.rules).all(|(a, b)| {
            a.rule_type == b.rule_type && a.payload == b.payload && a.proxy == b.proxy
        })
}

async fn restore_disabled_rules(core: &CoreClient, before: &RulesSnapshot) -> Result<(), String> {
    checked_rules(core, |rules| {
        same_rule_order(rules, before).then(|| disabled_indices(&before.rules))
    })
    .await?;
    Ok(())
}

struct HotConfig {
    yaml: String,
    before: Option<RulesSnapshot>,
    expected: Option<meowoo_model::ResolvedRules>,
}

async fn verify_resolved_rules(
    core: &CoreClient,
    expected: &meowoo_model::ResolvedRules,
) -> Result<(), String> {
    checked_rules(core, |rules| {
        if rules.len() != expected.meow_rule_count()
            || expected
                .align_slots_with_live(rules)
                .iter()
                .any(Option::is_none)
        {
            return None;
        }
        Some(expected.live_disabled_indices(rules))
    })
    .await?;
    Ok(())
}

pub(super) enum SettingsChange {
    Persist,
    Edit,
    RefreshProfile,
    Switch,
}

#[derive(Default)]
pub(super) struct AppliedSettings {
    pub(super) proxies: Option<meowoo_model::ProxiesSnapshot>,
    pub(super) usage_alerted: bool,
}

pub(super) fn core_is_under_helper(machine: &CoreMachine) -> bool {
    machine.status.is_under_helper() || machine.is_pre_swap_under_helper()
}

impl<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> BackendRuntime<B, H, K>
{
    pub(super) fn edit_active_preferences(
        &mut self,
        subscription_id: Option<String>,
        edit: impl FnOnce(&mut AppSettings),
    ) {
        if subscription_id != self.settings.active_subscription_id {
            self.emit
                .send(BackendEvent::Settings(Box::new(self.settings.clone())));
            return;
        }
        edit_settings(&self.dirs, &mut self.settings, &self.emit, |settings| {
            edit(settings);
            settings.prune_orphaned_subscription_state();
        });
    }

    pub(super) async fn sync_adopted_rules(
        &self,
        core: &CoreClient,
        eff: &AppSettings,
    ) -> Result<(), String> {
        let Some(overlay) = eff.active_rule_overlay() else {
            return Ok(());
        };
        let may_have_lost_anchor = !overlay.has_insertions()
            && overlay
                .moves
                .iter()
                .any(|m| matches!(m.placement, RulePlacement::Before { .. }));
        if !may_have_lost_anchor && overlay.disabled_rules.is_empty() {
            return Ok(());
        }
        let profile = load_active_profile_yaml(&self.dirs, eff)?;
        let base = extract_base_rules(profile.as_deref()).map_err(|e| e.to_string())?;
        let current = apply_meow_rule_overlay(&base, Some(overlay))
            .with_prefix_rules(self.system_hosts.direct_rules());
        let live = core.rules().await.map_err(|e| e.to_string())?;
        if ordered_rule_slots(&current, &live.rules).is_some() {
            let saved = current.live_disabled_indices(&live.rules);
            let actual = disabled_indices(&live.rules);
            if actual == saved || actual.iter().any(|i| saved.binary_search(i).is_err()) {
                return Ok(());
            }
            read_adopted_config(&self.dirs, &current)?;
            let checked = core.rules().await.map_err(|e| e.to_string())?;
            if ordered_rule_slots(&current, &checked.rules).is_none()
                || disabled_indices(&checked.rules) != actual
            {
                return Err("内核规则顺序或禁用状态不一致".into());
            }
            let missing: Vec<_> = saved
                .into_iter()
                .filter(|&i| !checked.rules[i].extra.disabled)
                .map(|i| (i, true))
                .collect();
            core.set_rules_disabled(&missing)
                .await
                .map_err(|e| e.to_string())?;
            return confirm_rule_state(core, &current).await;
        }
        if !may_have_lost_anchor {
            return Ok(());
        }
        let mut legacy = apply_legacy_meow_rule_overlay(&base, Some(overlay))
            .with_prefix_rules(self.system_hosts.direct_rules());
        if legacy == current || matching_rule_slots(&legacy, &live.rules).is_none() {
            return Ok(());
        }
        let moves = handoff_moves(overlay, &legacy, &current).ok_or("无法确定规则移动位置")?;
        let previous = read_adopted_config(&self.dirs, &legacy)?;
        let yaml = build_runtime_config_with_system_hosts(
            eff,
            self.mode,
            core_is_under_helper(&self.machine) && self.helper.tun_desired,
            profile.as_deref(),
            &self.system_hosts,
        )
        .map_err(|e| e.to_string())?;
        confirm_rule_state(core, &legacy).await?;
        let mut applied = 0;
        let commit = async {
            for &(from, to) in &moves {
                move_adopted_rule(core, &mut legacy, from, to).await?;
                applied += 1;
            }
            if std::fs::read_to_string(&self.dirs.config_yaml).map_err(|e| e.to_string())?
                != previous
            {
                return Err("运行配置已变化".into());
            }
            atomic_write_private(&self.dirs.config_yaml, yaml.as_bytes()).map_err(|e| e.to_string())
        }
        .await;
        if commit.is_err() && applied > 0 {
            confirm_rule_state(core, &legacy).await?;
            for &(from, to) in moves[..applied].iter().rev() {
                move_adopted_rule(core, &mut legacy, to, from).await?;
            }
        }
        commit
    }

    pub(super) async fn edit_rule(
        &mut self,
        edit: RuleEdit<'_>,
        revision: Option<u64>,
    ) -> Option<usize> {
        let Some(core) = self.client.clone() else {
            self.emit
                .toast(ToastLevel::Warning, "内核未运行，无法修改规则", None);
            return None;
        };
        let before = match core.rules().await {
            Ok(snapshot) => snapshot,
            Err(err) => {
                self.emit
                    .toast_formatted_error("读取当前规则失败", format_client_error(&err));
                return None;
            }
        };
        if revision.is_some_and(|rev| {
            rev != before.edit_revision(self.settings.active_subscription_id.as_deref())
        }) {
            self.emit.send(BackendEvent::Rules(before));
            self.emit.toast(
                ToastLevel::Warning,
                "规则列表已变化，未应用修改",
                Some("请核对最新列表后重试".into()),
            );
            return None;
        }
        let result = self.commit_rule_edit(&core, &before, edit).await;
        match result {
            Ok((live, index)) => {
                self.invalidate_route(false);
                self.emit.send(BackendEvent::Rules(live));
                if let Some(i) = index {
                    self.emit.toast(
                        ToastLevel::Success,
                        "已添加规则",
                        Some(format!("第 {} 条 · 规则模式下生效", i + 1)),
                    );
                }
                index
            }
            Err(()) => {
                if let Ok(live) = core.rules().await {
                    self.emit.send(BackendEvent::Rules(live));
                }
                None
            }
        }
    }

    async fn commit_rule_edit(
        &mut self,
        core: &CoreClient,
        before: &RulesSnapshot,
        edit: RuleEdit<'_>,
    ) -> Result<(RulesSnapshot, Option<usize>), ()> {
        let profile = profile_or_notify(&self.dirs, &self.settings, &self.emit)?;
        let base = extract_base_rules(profile.as_deref()).map_err(|err| {
            self.emit
                .toast_formatted_error("读取规则失败", format_config_gen_error(&err));
        })?;
        let resolve = |settings: &AppSettings| {
            apply_meow_rule_overlay(&base, settings.active_rule_overlay())
                .with_prefix_rules(self.system_hosts.direct_rules())
        };
        let current = resolve(&self.settings);
        let Some(slots) = matching_rule_slots(&current, &before.rules) else {
            self.emit
                .toast(ToastLevel::Warning, "规则列表已变化，请重新加载配置", None);
            return Err(());
        };
        let managed = |i: usize| match slots.get(i) {
            Some(LiveRuleSlot::Managed(id)) => Ok(id.clone()),
            Some(LiveRuleSlot::SystemHostsPrefix) => {
                self.emit.toast(
                    ToastLevel::Info,
                    "系统 /etc/hosts 规则默认置顶直连，不支持修改",
                    None,
                );
                Err(())
            }
            _ => {
                self.emit
                    .toast(ToastLevel::Warning, "规则列表已变化，请重新加载配置", None);
                Err(())
            }
        };
        let mut next = self.settings.clone();
        let overlay = next.active_rule_overlay_mut();
        let mut added = None;
        match edit {
            RuleEdit::Toggle { index, disabled } => {
                overlay.set_disabled(managed(index)?, disabled);
                overlay.refresh_fallback_anchors(&base);
            }
            RuleEdit::Move { from, to } => {
                let moved = managed(from)?;
                let anchor = managed(to)?;
                if from == to {
                    return Ok((before.clone(), None));
                }
                let placement = if from > to
                    && slots
                        .iter()
                        .position(|s| matches!(s, LiveRuleSlot::Managed(_)))
                        == Some(to)
                {
                    RulePlacement::Top
                } else if from > to {
                    RulePlacement::Before { anchor }
                } else {
                    RulePlacement::After { anchor }
                };
                overlay.record_move(moved, placement, &base);
            }
            RuleEdit::Add(raw) => {
                if !raw.contains(',') || raw.contains(['\n', '\r']) {
                    self.emit.toast_formatted_error(
                        "添加规则失败",
                        format_text_error("请输入一条完整的规则", "规则格式无效"),
                    );
                    return Err(());
                }
                let fallback = first_fallback(&before.rules);
                if fallback.is_some()
                    && raw
                        .split_once(',')
                        .is_some_and(|(kind, _)| is_fallback(kind))
                {
                    self.emit.toast(
                        ToastLevel::Warning,
                        "已有启用的兜底规则，请先停用原规则",
                        None,
                    );
                    return Err(());
                }
                added = Some(fallback.unwrap_or(before.rules.len()));
                overlay.insert_user_rule(raw, &base);
            }
        }
        next.prune_empty_rule_overlay(self.settings.active_subscription_id.as_deref());
        let desired = resolve(&next);
        let reordered = current
            .entries
            .iter()
            .map(|r| &r.id)
            .ne(desired.entries.iter().map(|r| &r.id));
        let render = |settings| {
            build_runtime_config_with_system_hosts(
                &effective_settings(settings, self.active_port),
                self.mode,
                core_is_under_helper(&self.machine) && self.helper.tun_desired,
                profile.as_deref(),
                &self.system_hosts,
            )
            .map_err(|err| {
                self.emit
                    .toast_formatted_error("生成规则配置失败", format_config_gen_error(&err))
            })
        };
        let yaml = render(&next)?;
        let previous = match std::fs::read_to_string(&self.dirs.config_yaml) {
            Ok(yaml) => Some(yaml),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                self.emit.toast_formatted_error(
                    "读取当前配置失败",
                    format_io_error("读取当前配置", &err),
                );
                return Err(());
            }
        };
        let original = match &previous {
            Some(yaml) if verify_runtime_rules(yaml, &current).is_ok() => yaml.clone(),
            None if profile.is_none() && current.raw_rules() == base => render(&self.settings)?,
            _ => {
                self.emit
                    .toast(ToastLevel::Warning, "规则列表已变化，请重新加载配置", None);
                return Err(());
            }
        };
        let mut wrote_yaml = false;
        let result = async {
            let skipped = current.entries.len() + current.prefix_rules.len() != before.rules.len();
            match edit {
                _ if skipped && reordered => self.apply_live_yaml(&yaml).await?,
                RuleEdit::Toggle { .. } if reordered => self.apply_live_yaml(&yaml).await?,
                RuleEdit::Toggle { index, disabled } => core
                    .set_rule_disabled(index, disabled)
                    .await
                    .map_err(|e| e.to_string())?,
                RuleEdit::Move { from, to } => core
                    .reorder_rule(from, to)
                    .await
                    .map_err(|e| e.to_string())?,
                RuleEdit::Add(raw) => {
                    core.append_rule(raw).await.map_err(|e| e.to_string())?;
                    let tail = before.rules.len();
                    if let Some(to) = added
                        && to < tail
                    {
                        core.reorder_rule(tail, to)
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                }
            }
            let live = checked_rules(core, |rules| {
                if rules.len() != before.rules.len() + usize::from(added.is_some())
                    || desired
                        .align_slots_with_live(rules)
                        .iter()
                        .any(Option::is_none)
                {
                    return None;
                }
                Some(desired.live_disabled_indices(rules))
            })
            .await?;
            if reordered {
                atomic_write_private(&self.dirs.config_yaml, yaml.as_bytes())
                    .map_err(|e| format!("写入运行配置失败：{e}"))?;
                wrote_yaml = true;
            }
            save_settings(&self.dirs, &next).map_err(|e| format!("保存设置失败：{e}"))?;
            Ok::<_, String>(live)
        }
        .await;
        match result {
            Ok(live) => {
                self.settings = next;
                self.emit
                    .send(BackendEvent::Settings(Box::new(self.settings.clone())));
                Ok((live, added))
            }
            Err(err) => {
                let disk = if !wrote_yaml {
                    Ok(())
                } else if let Some(old) = previous {
                    atomic_write_private(&self.dirs.config_yaml, old.as_bytes())
                } else {
                    std::fs::remove_file(&self.dirs.config_yaml)
                };
                let restored = self.restore_rules(core, before, &original).await;
                let title = if added.is_some() {
                    "添加规则失败"
                } else {
                    "修改规则失败"
                };
                match restored.and(disk.map_err(|e| e.to_string())) {
                    Ok(()) => self.emit.toast_formatted_error(
                        format!("{title}，已恢复原规则"),
                        FormattedError::with_detail("规则变更未保存", err),
                    ),
                    Err(reason) => self.emit.toast_formatted_error(
                        format!("{title}，无法恢复原规则，请重新加载配置"),
                        FormattedError::with_detail(
                            "运行规则可能与已保存的配置不一致",
                            format!("{err}；{reason}"),
                        ),
                    ),
                }
                Err(())
            }
        }
    }

    async fn restore_rules(
        &mut self,
        core: &CoreClient,
        before: &RulesSnapshot,
        yaml: &str,
    ) -> Result<(), String> {
        if !core
            .rules()
            .await
            .is_ok_and(|s| same_rule_order(&s.rules, before))
        {
            self.apply_live_yaml(yaml).await?;
        }
        restore_disabled_rules(core, before).await
    }

    async fn restore_hot_config(
        &mut self,
        previous: Option<&str>,
        before: Option<&RulesSnapshot>,
        wrote_yaml: bool,
    ) -> Result<(), String> {
        let disk = if !wrote_yaml {
            Ok(())
        } else if let Some(yaml) = previous {
            atomic_write_private(&self.dirs.config_yaml, yaml.as_bytes())
        } else {
            std::fs::remove_file(&self.dirs.config_yaml)
        };
        if self.client.is_some() || core_is_under_helper(&self.machine) {
            self.apply_live_yaml(previous.ok_or("无可恢复的运行配置")?)
                .await?;
            if let (Some(core), Some(before)) = (&self.client, before) {
                restore_disabled_rules(core, before).await?;
            }
        }
        disk.map_err(|err| err.to_string())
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
                self.publish_settings();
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

    pub(super) fn set_privacy_mode(&mut self, enabled: bool) {
        self.settings.privacy_mode = enabled;
        let persisted = save_or_notify(&self.dirs, &self.settings, &self.emit);
        self.emit
            .send(BackendEvent::PrivacyMode { enabled, persisted });
    }

    pub(super) fn publish_settings(&self) {
        self.emit
            .send(BackendEvent::Settings(Box::new(self.settings.clone())));
    }

    pub(super) fn publish_subscriptions(&self) {
        self.emit.send(BackendEvent::Subscriptions(
            self.settings.subscriptions.clone(),
            self.settings.active_subscription_id.clone(),
        ));
    }

    pub(super) async fn commit_settings(
        &mut self,
        mut candidate: AppSettings,
        change: SettingsChange,
    ) -> Option<AppliedSettings> {
        let visibility = self.streams.visibility();
        let (visibility, switching) = match change {
            SettingsChange::Persist => {
                if !save_or_notify(&self.dirs, &candidate, &self.emit) {
                    return None;
                }
                self.settings = candidate;
                self.publish_settings();
                return Some(AppliedSettings::default());
            }
            SettingsChange::Edit => (visibility, false),
            SettingsChange::RefreshProfile => (visibility.with_tray(), false),
            SettingsChange::Switch => (visibility.with_tray(), true),
        };
        let (yaml, usage_alerted) = self.activate_and_save(&mut candidate, switching).await?;
        if self.settings.active_subscription_id != candidate.active_subscription_id
            && let Some(test) = self.delay_test.take()
        {
            test.cancel();
        }
        self.settings = candidate;
        self.publish_settings();
        self.emit.send(BackendEvent::ProxyDialers(
            meowoo_core_manager::config_gen::runtime_dialers(&yaml),
        ));
        let proxies = if let Some(c) = self.client.as_ref() {
            if !visibility.main_visible
                && (switching || (self.streams.is_hibernating() && visibility.popover_visible))
            {
                self.emit
                    .send(BackendEvent::Rules(c.rules().await.unwrap_or_default()));
            }
            refresh_snapshots_for_visibility(c, visibility, &self.emit).await
        } else {
            None
        };
        Some(AppliedSettings {
            proxies,
            usage_alerted,
        })
    }

    async fn activate_and_save(
        &mut self,
        candidate: &mut AppSettings,
        record_subscription_transition: bool,
    ) -> Option<(String, bool)> {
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
        let applied = match self
            .prepare_hot_config(&eff, record_subscription_transition)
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
        let usage_alerted = record_subscription_transition
            && usage_alerts::carry_over_alerts(&self.settings, candidate);
        let mut wrote_yaml = false;
        let commit = match self.activate_hot_config(&applied).await {
            Ok(()) => atomic_write_private(&self.dirs.config_yaml, applied.yaml.as_bytes())
                .and_then(|()| {
                    wrote_yaml = true;
                    save_settings(&self.dirs, candidate)
                })
                .map_err(|err| ("保存设置", format_io_error("保存设置", &err))),
            Err((stage, err)) => Err((
                stage,
                format_text_error(
                    "未能确认内核已正确应用配置。",
                    &sanitize_validation_error(&err, &self.dirs),
                ),
            )),
        };
        if let Err((stage, err)) = commit {
            match self
                .restore_hot_config(previous.as_deref(), applied.before.as_ref(), wrote_yaml)
                .await
            {
                Ok(()) => self
                    .emit
                    .toast_formatted_error(format!("{stage}失败，已撤销变更"), err),
                Err(reason) => self.emit.toast_formatted_error(
                    format!("{stage}和恢复配置均失败"),
                    FormattedError::with_detail(
                        format!("{stage}失败，且无法自动恢复原配置，请展开详情排查原因。"),
                        format!("{}；{reason}", err.detail.unwrap_or(err.summary)),
                    ),
                ),
            }
            return None;
        }
        Some((applied.yaml, usage_alerted))
    }

    async fn prepare_hot_config(
        &mut self,
        eff: &AppSettings,
        record_subscription_transition: bool,
    ) -> Result<HotConfig, String> {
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
            && let Some(requested) = eff.dialer_overrides(id)
            && self.settings.dialer_overrides(id) != Some(requested)
        {
            let previous = self.settings.dialer_overrides(id);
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
        let expected = eff
            .active_rule_overlay()
            .filter(|overlay| !overlay.is_empty())
            .map(|overlay| {
                resolve_runtime_rules_with_system_hosts(
                    active_sub_yaml.as_deref(),
                    Some(overlay),
                    &self.system_hosts,
                )
            })
            .transpose()
            .map_err(|err| err.to_string())?;
        let before = if let Some(core) = &self.client {
            Some(
                core.rules()
                    .await
                    .map_err(|err| format!("读取现有规则状态失败：{err}"))?,
            )
        } else if expected.is_some() && (under_helper || self.machine.has_live_core()) {
            return Err("无法连接内核核对规则".into());
        } else {
            None
        };
        if record_subscription_transition {
            if let Some(core) = &self.client {
                self.accounting
                    .finish_subscription_interval(core, self.mode, &self.settings, unix_now())
                    .await;
            }
            self.refresh_usage(UsageRefresh::Sample);
        }
        Ok(HotConfig {
            yaml,
            before,
            expected,
        })
    }

    async fn activate_hot_config(
        &mut self,
        config: &HotConfig,
    ) -> Result<(), (&'static str, String)> {
        self.streams.cancel_bootstrap();
        self.invalidate_route(false);
        self.apply_live_yaml(&config.yaml)
            .await
            .map_err(|err| ("应用配置", err))?;
        if let (Some(core), Some(expected)) = (self.client.as_ref(), &config.expected) {
            verify_resolved_rules(core, expected)
                .await
                .map_err(|err| ("应用规则", err))?;
        }
        Ok(())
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
        let previous = match std::fs::read_to_string(&self.dirs.config_yaml) {
            Ok(yaml) => Some(yaml),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.to_string()),
        };
        let applied = self.prepare_hot_config(&eff, false).await?;
        let commit = self
            .activate_hot_config(&applied)
            .await
            .map_err(|(stage, err)| format!("{stage}失败：{err}"))
            .and_then(|()| {
                atomic_write_private(&self.dirs.config_yaml, applied.yaml.as_bytes())
                    .map_err(|e| e.to_string())
            });
        if let Err(err) = commit {
            if let Err(reason) = self
                .restore_hot_config(previous.as_deref(), applied.before.as_ref(), false)
                .await
            {
                self.emit.toast_formatted_error(
                    "同步系统 hosts 和恢复配置均失败",
                    format_text_error("请重新加载配置并核对规则。", &reason),
                );
                return Err(format!("{err}；恢复配置失败：{reason}"));
            }
            return Err(err);
        }
        if self.streams.is_main_visible()
            && let Some(c) = self.client.as_ref()
            && let Ok(rules) = c.rules().await
        {
            self.emit.send(BackendEvent::Rules(rules));
        }
        Ok(())
    }
}

pub(super) async fn replay_active_disabled_rules(
    client: &CoreClient,
    dirs: &AppDirs,
    settings: &AppSettings,
    system_hosts: &SystemHostsSnapshot,
    emit: &Emitter,
) -> bool {
    let Some(overlay) = settings
        .active_rule_overlay()
        .filter(|o| !o.disabled_rules.is_empty())
    else {
        return true;
    };
    let result = async {
        let profile = load_active_profile_yaml(dirs, settings)?;
        let resolved = resolve_runtime_rules_with_system_hosts(
            profile.as_deref(),
            Some(overlay),
            system_hosts,
        )
        .map_err(|err| err.to_string())?;
        if !resolved.has_disabled() {
            return Ok(());
        }
        if verify_resolved_rules(client, &resolved).await.is_err() {
            verify_resolved_rules(client, &resolved).await?;
        }
        Ok::<_, String>(())
    }
    .await;
    if let Err(err) = result {
        emit.toast_formatted_error(
            "未能恢复停用的规则，请重新加载配置",
            format_text_error(
                "部分已停用的规则可能仍然生效。",
                &sanitize_validation_error(&err, dirs),
            ),
        );
        return false;
    }
    true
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

pub(crate) fn migrate_rule_placements(dirs: &AppDirs, settings: &mut AppSettings) {
    let mut changed = false;
    for (id, state) in &mut settings.subscription_states {
        let Some(overlay) = &mut state.rule_overlay else {
            continue;
        };
        if !overlay.needs_fallback_migration() {
            continue;
        }
        let base = if id == meowoo_model::BOOTSTRAP_RULE_SCOPE {
            extract_base_rules(None).ok()
        } else {
            read_profile(dirs, id)
                .ok()
                .and_then(|yaml| extract_base_rules(Some(&yaml)).ok())
        };
        if let Some(base) = base {
            overlay.refresh_fallback_anchors(&base);
            changed = true;
        } else {
            // Store a readable placeholder once. Missing occurrence metadata keeps migration pending.
            changed |= overlay.moves.iter().any(|mv| {
                matches!(
                    mv.placement,
                    RulePlacement::BeforeFirstFallback { anchor: None }
                )
            });
        }
    }
    if changed && let Err(err) = save_settings(dirs, settings) {
        warn!(error = %err, "failed to migrate rule placements");
    }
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
