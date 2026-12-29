use super::*;
use meowoo_core_manager::config_gen::runtime_dialers;
use meowoo_model::{
    ResolvedRule, ResolvedRules, RuleEntry, RuleOverlay, RuleRef, RulesSnapshot,
    rule_overlay::{apply_legacy_meow_rule_overlay, first_fallback, is_fallback},
};
use std::{borrow::Cow, collections::BTreeMap, io};

#[derive(Default)]
pub(super) struct LoginTasks {
    pub(super) tasks: tokio::task::JoinSet<Result<bool, LoginItemError>>,
    changing: bool,
    pending: Option<bool>,
}

impl LoginTasks {
    pub(super) fn start(saved: bool) -> Self {
        let mut jobs = Self::default();
        jobs.tasks
            .spawn_blocking(move || login_item::sync_launch_at_login(saved));
        jobs
    }

    pub(super) fn set(&mut self, enabled: bool) {
        if self.tasks.is_empty() {
            self.changing = true;
            self.tasks
                .spawn_blocking(move || login_item::set_launch_at_login(enabled).map(|()| enabled));
        } else {
            self.pending = Some(enabled);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum RuleEdit<'a> {
    Toggle { index: usize, disabled: bool },
    Move { from: usize, to: usize },
    Add(&'a str),
}

const RULE_STATE_MISMATCH: &str = "内核规则顺序或禁用状态不一致";

#[derive(Clone, Copy)]
enum RuleTarget<'a> {
    Snapshot(&'a RulesSnapshot),
    Resolved(&'a ResolvedRules, usize),
    Editable(&'a ResolvedRules),
}

impl RuleTarget<'_> {
    fn check(
        self,
        rules: &[RuleEntry],
        mut accept: impl FnMut(usize, usize, bool) -> bool,
    ) -> bool {
        let expected = match self {
            Self::Snapshot(before) => {
                return same_rule_order(rules, before)
                    && live_states(&before.rules)
                        .enumerate()
                        .all(|(i, disabled)| accept(i, i, disabled));
            }
            Self::Resolved(expected, count) if rules.len() == count => expected,
            Self::Editable(expected) if rules.len() == expected.meow_rule_count() => expected,
            _ => return false,
        };
        let prefix = expected.prefix_rules.len();
        for (i, slot) in expected.aligned_indices(rules).enumerate() {
            let Some(slot) = slot else { return false };
            if matches!(self, Self::Editable(_))
                && (rules[i].index != i || rules[i].rule_type.eq_ignore_ascii_case("final"))
            {
                return false;
            }
            let disabled = slot
                .checked_sub(prefix)
                .is_some_and(|j| expected.entries[j].disabled);
            if !accept(i, slot, disabled) {
                return false;
            }
        }
        true
    }

    fn matches(self, rules: &[RuleEntry]) -> bool {
        self.check(rules, |i, _, state| rules[i].extra.disabled == state)
    }

    fn changes(self, rules: &[RuleEntry]) -> Option<Vec<(usize, bool)>> {
        let mut changes = Vec::new();
        self.check(rules, |i, _, state| {
            if rules[i].extra.disabled != state {
                changes.push((i, state));
            }
            true
        })
        .then_some(changes)
    }
}

fn live_states(rules: &[RuleEntry]) -> impl Iterator<Item = bool> {
    rules.iter().map(|r| r.extra.disabled)
}

fn rule_ids(entries: &[ResolvedRule]) -> impl Iterator<Item = &RuleRef> {
    entries.iter().map(|r| &r.id)
}

fn move_rule<T>(rules: &mut [T], from: usize, to: usize) {
    if from < to {
        rules[from..=to].rotate_left(1);
    } else {
        rules[to..=from].rotate_right(1);
    }
}

fn handoff_moves(
    overlay: &RuleOverlay,
    legacy: &[ResolvedRule],
    current: &[ResolvedRule],
) -> Option<Vec<(usize, usize)>> {
    let moved: std::collections::HashSet<_> = overlay.moves.iter().map(|m| &m.rule).collect();
    let mut order: Vec<_> = rule_ids(legacy).collect();
    let mut moves = Vec::new();
    // Unmoved rules keep their relative order. Place only moved IDs after their new predecessor.
    for (i, id) in rule_ids(current).enumerate() {
        if !moved.contains(id) {
            continue;
        }
        let from = order.iter().position(|&r| r == id)?;
        let mut remaining = order[..from].iter().chain(&order[from + 1..]);
        let to = match current[..i].last() {
            Some(anchor) => remaining.position(|&r| r == &anchor.id)? + 1,
            None => 0,
        };
        if from != to {
            move_rule(&mut order, from, to);
            moves.push((from, to));
        }
    }
    order.into_iter().eq(rule_ids(current)).then_some(moves)
}

fn combine_failures(
    first: BackendResult<()>,
    second: BackendResult<()>,
    stage: &str,
) -> BackendResult<()> {
    match (first, second) {
        (Err(err), Err(reason)) => Err(format!("{err}；{stage}失败：{reason}").into()),
        (result, Ok(())) | (Ok(()), result) => result,
    }
}

fn read_adopted_config(dirs: &AppDirs, expected: &ResolvedRules) -> BackendResult<String> {
    let yaml = std::fs::read_to_string(&dirs.config_yaml)?;
    verify_runtime_rules(&yaml, expected)?;
    Ok(yaml)
}

fn verify_runtime_rules(yaml: &str, expected: &ResolvedRules) -> BackendResult<()> {
    let saved = meowoo_helper_proto::parse_yaml_no_duplicate_keys(yaml)?;
    if !saved["rules"]
        .as_array()
        .is_some_and(|rules| rules.iter().eq(expected.iter_raw_rules()))
    {
        return Err("运行配置与预期的规则不符".into());
    }
    Ok(())
}

async fn confirm_rule_state(core: &CoreClient, expected: &ResolvedRules) -> BackendResult<()> {
    // A write may already have taken effect. Retry only a failed read, never a mismatched list.
    let live = match core.rules().await {
        Ok(live) => live,
        Err(_) => core.rules().await?,
    };
    if !RuleTarget::Editable(expected).matches(&live.rules) {
        return Err(RULE_STATE_MISMATCH.into());
    }
    Ok(())
}

async fn move_adopted_rule(
    core: &CoreClient,
    expected: &mut ResolvedRules,
    from: usize,
    to: usize,
) -> BackendResult<()> {
    // Meow 0.30 indexes /rules/reorder by YAML position, including FINAL lines omitted by GET /rules.
    let prefix = expected.prefix_rules.len();
    let reply = core.reorder_rule(prefix + from, prefix + to).await;
    move_rule(&mut expected.entries, from, to);
    if let Err(reason) = confirm_rule_state(core, expected).await {
        move_rule(&mut expected.entries, to, from);
        return combine_failures(reply.map_err(Into::into), Err(reason), "确认规则状态");
    }
    Ok(())
}

async fn checked_rules(core: &CoreClient, target: RuleTarget<'_>) -> BackendResult<RulesSnapshot> {
    let live = core.rules().await?;
    let changes = target.changes(&live.rules).ok_or("内核规则顺序不一致")?;
    if changes.is_empty() {
        return Ok(live);
    }
    core.set_rules_disabled(&changes).await?;
    let mut disabled: Vec<_> = live_states(&live.rules).collect();
    for (i, state) in changes {
        disabled[i] = state;
    }
    drop(live);
    let checked = core.rules().await?;
    if !target.check(&checked.rules, |i, _, _| {
        checked.rules[i].extra.disabled == disabled[i]
    }) {
        return Err(RULE_STATE_MISMATCH.into());
    }
    Ok(checked)
}

fn same_rule_order(rules: &[RuleEntry], before: &RulesSnapshot) -> bool {
    rules.len() == before.rules.len()
        && rules.iter().zip(&before.rules).all(|(a, b)| {
            a.rule_type == b.rule_type && a.payload == b.payload && a.proxy == b.proxy
        })
}

struct HotConfig {
    yaml: String,
    dialers: Option<BTreeMap<String, String>>,
    before: Option<RulesSnapshot>,
    expected: Option<ResolvedRules>,
}

pub(super) fn restore_file(path: &Path, previous: Option<&[u8]>) -> io::Result<()> {
    match previous {
        Some(bytes) => atomic_write_private(path, bytes),
        None => std::fs::remove_file(path),
    }
}

#[derive(Default)]
struct ConfigWrite {
    written: bool,
}

impl ConfigWrite {
    fn save(
        &mut self,
        dirs: &AppDirs,
        yaml: Option<&str>,
        settings: Option<&AppSettings>,
    ) -> Result<(), (&'static str, io::Error)> {
        if let Some(yaml) = yaml {
            atomic_write_private(&dirs.config_yaml, yaml.as_bytes())
                .map_err(|e| ("写入运行配置", e))?;
            self.written = true;
        }
        if let Some(settings) = settings {
            save_settings(dirs, settings).map_err(|e| ("保存设置", e))?;
        }
        Ok(())
    }

    fn restore(self, dirs: &AppDirs, previous: Option<&str>) -> BackendResult<()> {
        if self.written {
            restore_file(&dirs.config_yaml, previous.map(str::as_bytes))?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) enum SettingsChange<'a> {
    Persist,
    Edit,
    RefreshProfile(&'a str),
    Switch,
    ActivateImport(&'a str),
}

#[derive(Default)]
pub(super) struct AppliedSettings {
    pub(super) test_group: Option<String>,
    pub(super) usage_alerted: bool,
}

pub(super) fn core_is_under_helper(machine: &CoreMachine) -> bool {
    machine.status.is_under_helper() || machine.is_pre_swap_under_helper()
}

impl<S: BackendServices> Runtime<S> {
    fn render_runtime(
        &self,
        settings: &AppSettings,
        profile: Option<&str>,
    ) -> Result<String, meowoo_core_manager::ConfigGenError> {
        self.render_config(
            &settings_for_port(settings, self.active_port),
            profile,
            core_is_under_helper(&self.machine) && self.helper.tun_desired,
        )
    }

    fn previous_config(&self) -> Result<Option<String>, ()> {
        if_present(std::fs::read_to_string(&self.dirs.config_yaml)).map_err(|err| {
            self.emit
                .error("读取当前配置失败", format_io_error("读取当前配置", &err));
        })
    }

    pub(super) fn set_field<T>(&mut self, field: fn(&mut AppSettings) -> &mut T, value: T) -> bool {
        let saved = save_field(&mut self.settings, &self.dirs, &self.emit, field, value);
        self.publish_settings();
        saved
    }

    pub(super) fn edit_settings(&mut self, edit: impl FnOnce(&mut AppSettings)) -> bool {
        let mut next = self.settings.clone();
        edit(&mut next);
        let saved = save_or_notify(&self.dirs, &next, &self.emit);
        if saved {
            self.settings = next;
        }
        self.publish_settings();
        saved
    }

    fn accept_settings(&mut self, settings: AppSettings) {
        self.settings = settings;
        self.publish_settings();
    }

    pub(super) fn edit_active_preferences(
        &mut self,
        subscription_id: Option<String>,
        edit: impl FnOnce(&mut AppSettings),
    ) {
        if subscription_id != self.settings.active_subscription_id {
            self.publish_settings();
            return;
        }
        self.edit_settings(|settings| {
            edit(settings);
            settings.prune_orphaned_subscription_state();
        });
    }

    pub(super) async fn restore_session_rules(&self, client: &CoreClient, restore: RuleRestore) {
        if matches!(restore, RuleRestore::ReplayDisabled) {
            self.replay_rules(client).await;
        } else if let Err(reason) = self.sync_adopted_rules(client, &self.settings).await {
            self.emit.explain(
                "未能同步接管的规则，请重新加载配置",
                "请核对当前规则后再编辑。",
                &sanitize_validation_error(&reason.to_string(), &self.dirs),
            );
        }
    }

    pub(super) async fn sync_adopted_rules(
        &self,
        core: &CoreClient,
        settings: &AppSettings,
    ) -> BackendResult<()> {
        let Some(overlay) = settings.active_rule_overlay() else {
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
        let profile = load_active_profile_yaml(&self.dirs, settings)?;
        let source = RuleSource::parse(profile.as_deref())?;
        let current = source
            .resolve(Some(overlay))
            .with_prefix_rules(self.system_hosts.direct_rules());
        let live = core.rules().await?;
        let target = RuleTarget::Editable(&current);
        if let Some(missing) = target.changes(&live.rules) {
            if missing.is_empty() || missing.iter().any(|&(_, disabled)| !disabled) {
                return Ok(());
            }
            read_adopted_config(&self.dirs, &current)?;
            let checked = core.rules().await?;
            if !target.check(&checked.rules, |i, _, _| {
                checked.rules[i].extra.disabled == live.rules[i].extra.disabled
            }) {
                return Err(RULE_STATE_MISMATCH.into());
            }
            core.set_rules_disabled(&missing).await?;
            return confirm_rule_state(core, &current).await;
        }
        if !may_have_lost_anchor {
            return Ok(());
        }
        let mut legacy = source
            .project(apply_legacy_meow_rule_overlay(&source.base, Some(overlay)))
            .with_prefix_rules(current.prefix_rules);
        if legacy.entries == current.entries || !RuleTarget::Editable(&legacy).matches(&live.rules)
        {
            return Ok(());
        }
        let moves = handoff_moves(overlay, &legacy.entries, &current.entries)
            .ok_or("无法确定规则移动位置")?;
        drop((current.entries, source, live));
        let previous = read_adopted_config(&self.dirs, &legacy)?;
        let yaml = self.render_runtime(settings, profile.as_deref())?;
        confirm_rule_state(core, &legacy).await?;
        let mut applied = 0;
        let commit = async {
            for &(from, to) in &moves {
                move_adopted_rule(core, &mut legacy, from, to).await?;
                applied += 1;
            }
            if std::fs::read_to_string(&self.dirs.config_yaml)? != previous {
                return Err("运行配置已变化".into());
            }
            atomic_write_private(&self.dirs.config_yaml, yaml.as_bytes())?;
            Ok(())
        }
        .await;
        if commit.is_ok() || applied == 0 {
            return commit;
        }
        let rollback = async {
            confirm_rule_state(core, &legacy).await?;
            for &(from, to) in moves[..applied].iter().rev() {
                move_adopted_rule(core, &mut legacy, to, from).await?;
            }
            Ok(())
        }
        .await;
        combine_failures(commit, rollback, "恢复规则顺序")
    }

    pub(super) async fn append_rule(
        &mut self,
        request_id: u64,
        subscription_id: Option<String>,
        rule: &str,
    ) {
        let index = if subscription_id == self.settings.active_subscription_id {
            let rule = rule.trim();
            let canonical = match rule.split_once(',') {
                Some((kind, policy)) if kind.trim().eq_ignore_ascii_case("final") => {
                    Cow::Owned(format!("MATCH,{policy}"))
                }
                _ => Cow::Borrowed(rule),
            };
            self.edit_rule(RuleEdit::Add(&canonical), None).await
        } else {
            self.emit.warn("当前订阅已切换，未添加规则");
            None
        };
        self.emit
            .send(BackendEvent::RuleSaved { request_id, index });
    }

    pub(super) async fn edit_rule(
        &mut self,
        edit: RuleEdit<'_>,
        revision: Option<u64>,
    ) -> Option<usize> {
        let Some(core) = self.client.clone() else {
            self.emit.warn("内核未运行，无法修改规则");
            return None;
        };
        let before = core
            .rules()
            .await
            .inspect_err(|err| self.emit.error("读取当前规则失败", err))
            .ok()?;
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
        let Ok((live, index)) = self.commit_rule_edit(&core, before, edit).await else {
            self.emit
                .snapshot(core.rules().await.ok(), BackendEvent::Rules);
            return None;
        };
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

    async fn commit_rule_edit(
        &mut self,
        core: &CoreClient,
        before: RulesSnapshot,
        edit: RuleEdit<'_>,
    ) -> Result<(RulesSnapshot, Option<usize>), ()> {
        let profile = profile_or_notify(&self.dirs, &self.settings, &self.emit)?;
        let source = RuleSource::parse(profile.as_deref())
            .map_err(|err| self.emit.error("读取规则失败", &err))?;
        let base = &source.base;
        let mut current = source
            .resolve(self.settings.active_rule_overlay())
            .with_prefix_rules(self.system_hosts.direct_rules());
        let stale = || self.emit.warn("规则列表已变化，请重新加载配置");
        let mut slots = Vec::with_capacity(before.rules.len());
        if !RuleTarget::Editable(&current).check(&before.rules, |i, slot, disabled| {
            slots.push(slot);
            before.rules[i].extra.disabled == disabled
        }) {
            stale();
            return Err(());
        }
        let managed = |i: usize| match slots
            .get(i)
            .and_then(|&slot| current.slot_at(None, slot))
            .ok_or_else(stale)?
        {
            LiveRuleSlot::Managed(id) => Ok(id),
            LiveRuleSlot::SystemHostsPrefix => {
                self.emit
                    .info("系统 /etc/hosts 规则默认置顶直连，不支持修改");
                Err(())
            }
        };
        if let RuleEdit::Move { from, to } = edit
            && from == to
        {
            managed(from)?;
            return Ok((before, None));
        }
        let mut next = self.settings.clone();
        let overlay = next.active_rule_overlay_mut();
        let tail = before.rules.len();
        let mut added = None;
        match edit {
            RuleEdit::Toggle { index, disabled } => {
                overlay.set_disabled(managed(index)?, disabled);
                let entry = slots[index] - current.prefix_rules.len();
                current.entries[entry].disabled = disabled;
                overlay.refresh_fallback_anchors(base);
            }
            RuleEdit::Move { from, to } => {
                let moved = managed(from)?;
                let anchor = managed(to)?;
                let first = slots.partition_point(|&slot| slot < current.prefix_rules.len());
                let placement = if from < to {
                    RulePlacement::After { anchor }
                } else if to == first {
                    RulePlacement::Top
                } else {
                    RulePlacement::Before { anchor }
                };
                source.record_move(overlay, moved, placement);
            }
            RuleEdit::Add(raw) => {
                if source.rejects(raw) {
                    self.emit.warn("规则集不可用，请检查订阅配置");
                    return Err(());
                }
                let Some((kind, _)) = raw.split_once(',').filter(|_| !raw.contains(['\n', '\r']))
                else {
                    self.emit
                        .explain("添加规则失败", "请输入一条完整的规则", "规则格式无效");
                    return Err(());
                };
                let fallback = first_fallback(&before.rules);
                if fallback.is_some() && is_fallback(kind) {
                    self.emit.warn("已有启用的兜底规则，请先停用原规则");
                    return Err(());
                }
                added = Some(fallback.unwrap_or(tail));
                overlay.insert_user_rule(raw, base);
            }
        }
        let rebuild = !matches!(edit, RuleEdit::Toggle { .. }) || !overlay.moves.is_empty();
        next.prune_empty_rule_overlay(self.settings.active_subscription_id.as_deref());
        drop(slots);
        let render = |settings| {
            self.render_runtime(settings, profile.as_deref())
                .map_err(|err| self.emit.error("生成规则配置失败", &err))
        };
        let yaml = render(&next)?;
        let previous = self.previous_config()?;
        let original = match previous.as_deref() {
            Some(yaml) if verify_runtime_rules(yaml, &current).is_ok() => Cow::Borrowed(yaml),
            None if profile.is_none() && current.iter_raw_rules().eq(base) => {
                Cow::Owned(render(&self.settings)?)
            }
            _ => {
                stale();
                return Err(());
            }
        };
        let skipped = current.entries.len() + current.prefix_rules.len() != tail;
        let mut reordered = false;
        if rebuild {
            let updated = source.resolve(next.active_rule_overlay());
            reordered = rule_ids(&current.entries).ne(rule_ids(&updated.entries));
            current.entries = updated.entries;
        }
        drop((source, profile));
        let mut disk = ConfigWrite::default();
        let result = async {
            match edit {
                _ if reordered && (skipped || matches!(edit, RuleEdit::Toggle { .. })) => {
                    self.apply_live_yaml(&yaml).await?
                }
                RuleEdit::Toggle { index, disabled } => {
                    core.set_rule_disabled(index, disabled).await?
                }
                RuleEdit::Move { from, to } => core.reorder_rule(from, to).await?,
                RuleEdit::Add(raw) => {
                    core.append_rule(raw).await?;
                    if let Some(to) = added.filter(|&to| to < tail) {
                        core.reorder_rule(tail, to).await?;
                    }
                }
            }
            let count = tail + usize::from(added.is_some());
            let live = checked_rules(core, RuleTarget::Resolved(&current, count)).await?;
            disk.save(&self.dirs, reordered.then_some(&yaml), Some(&next))
                .map_err(|(stage, e)| format!("{stage}失败：{e}"))?;
            Ok::<_, BackendError>(live)
        }
        .await;
        match result {
            Ok(live) => {
                self.accept_settings(next);
                Ok((live, added))
            }
            Err(err) => {
                let restored = self
                    .restore_config(disk, previous.as_deref(), Some(&before), Some(&original))
                    .await;
                let title = if added.is_some() {
                    "添加规则失败"
                } else {
                    "修改规则失败"
                };
                match restored {
                    Ok(()) => self.emit.error(
                        format!("{title}，已恢复原规则"),
                        FormattedError::with_detail("规则变更未保存", err.to_string()),
                    ),
                    Err(reason) => self.emit.error(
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

    async fn restore_config(
        &mut self,
        disk: ConfigWrite,
        previous: Option<&str>,
        before: Option<&RulesSnapshot>,
        rule_original: Option<&str>,
    ) -> BackendResult<()> {
        let file = disk.restore(&self.dirs, previous);
        let previous = rule_original.or(previous);
        let live = async {
            // A profile change must reload even if it exposes identical rules.
            let same_order = match (rule_original, &self.client, before) {
                (Some(_), Some(core), Some(before)) => core
                    .rules()
                    .await
                    .is_ok_and(|live| same_rule_order(&live.rules, before)),
                _ => false,
            };
            if !same_order && (self.client.is_some() || core_is_under_helper(&self.machine)) {
                self.apply_live_yaml(previous.ok_or("无可恢复的运行配置")?)
                    .await?;
            }
            if let (Some(core), Some(before)) = (&self.client, before) {
                checked_rules(core, RuleTarget::Snapshot(before)).await?;
            }
            Ok(())
        }
        .await;
        combine_failures(live, file, "恢复运行配置文件")
    }

    pub(super) async fn set_log_level(&mut self, level: meowoo_model::LogLevel) {
        if self.set_field(|s| &mut s.log_level, level)
            && let Some(c) = &self.client
            && self
                .emit
                .command_ok("切换日志级别失败", c.set_log_level(level).await)
        {
            self.update_streams(StreamChange::Reconcile);
        }
    }

    pub(super) fn finish_login_item(
        &mut self,
        login: &mut LoginTasks,
        result: Result<Result<bool, LoginItemError>, tokio::task::JoinError>,
    ) {
        let changing = std::mem::take(&mut login.changing);
        let result = result.unwrap_or_else(|err| Err(LoginItemError::Io(io::Error::other(err))));
        let mut publish = changing;
        match result {
            Ok(enabled) if enabled != self.settings.launch_at_login => {
                self.settings.launch_at_login = enabled;
                save_or_notify(&self.dirs, &self.settings, &self.emit);
                publish = true;
            }
            Err(err) if changing => self
                .emit
                .formatted(ToastLevel::Info, "无法修改登录项", &err),
            Err(LoginItemError::DisabledInDev) | Ok(_) => {}
            Err(err) => warn!(error = %err, "failed to synchronize macOS login item"),
        }
        if let Some(enabled) = login.pending.take() {
            login.set(enabled);
        } else if publish {
            self.publish_settings();
        }
    }

    pub(super) fn set_auto_check_app_update(&mut self, enabled: bool) {
        if self.set_field(|s| &mut s.auto_check_app_update, enabled) {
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
        change: SettingsChange<'_>,
    ) -> Option<AppliedSettings> {
        use SettingsChange::*;
        let mut visibility = self.streams.visibility;
        let (switching, profile) = match change {
            Persist => {
                if !save_or_notify(&self.dirs, &candidate, &self.emit) {
                    return None;
                }
                self.accept_settings(candidate);
                return Some(AppliedSettings::default());
            }
            Edit => (false, None),
            Switch => (true, None),
            RefreshProfile(body) => (false, Some(body)),
            ActivateImport(body) => (true, Some(body)),
        };
        let previous = self.previous_config().ok()?;
        let applied = self
            .prepare_hot_config(&candidate, profile)
            .await
            .inspect_err(|err| {
                self.emit.explain(
                    "应用配置失败（已保留旧配置）",
                    "新配置未能生效，已保留原配置以维持网络连接。",
                    &sanitize_validation_error(&err.to_string(), &self.dirs),
                );
            })
            .ok()?;
        if switching {
            if let Some(core) = &self.client {
                self.accounting
                    .finish_subscription_interval(core, self.mode, &self.settings, unix_now())
                    .await;
            }
            self.refresh_usage(UsageRefresh::Sample);
        }
        let usage_alerted =
            switching && usage_alerts::carry_over_alerts(&self.settings, &mut candidate);
        self.commit_hot_config(&applied, previous.as_deref(), Some(&candidate))
            .await
            .ok()?;
        drop((previous, applied.before, applied.expected));
        let dialers = applied
            .dialers
            .unwrap_or_else(|| runtime_dialers(&applied.yaml));
        drop(applied.yaml);
        if self.settings.active_subscription_id != candidate.active_subscription_id {
            self.delay_test = None;
        }
        self.accept_settings(candidate);
        self.emit.send(BackendEvent::ProxyDialers(dialers));
        let test_group = if let Some(c) = &self.client {
            if !visibility.main_visible
                && (switching || (profile.is_some() && !visibility.popover_visible))
            {
                self.emit
                    .send(BackendEvent::Rules(c.rules().await.unwrap_or_default()));
            }
            visibility.popover_visible |= switching || profile.is_some();
            let select = matches!(change, ActivateImport(_));
            refresh_snapshots_for_visibility(c, visibility, &self.emit, select).await
        } else {
            None
        };
        if switching {
            self.subscriptions.preserve_selection();
        }
        Some(AppliedSettings {
            test_group,
            usage_alerted,
        })
    }

    async fn prepare_hot_config(
        &self,
        settings: &AppSettings,
        written_profile: Option<&str>,
    ) -> BackendResult<HotConfig> {
        let profile = match written_profile {
            Some(yaml) if yaml.trim().is_empty() => {
                return Err("订阅配置为空，请重新同步或导入订阅".into());
            }
            Some(yaml) => Some(Cow::Borrowed(yaml)),
            None => load_active_profile_yaml(&self.dirs, settings)?.map(Cow::Owned),
        };
        let under_helper = core_is_under_helper(&self.machine);
        let yaml = self.render_runtime(settings, profile.as_deref())?;

        let mut dialers = None;
        if let Some(id) = &settings.active_subscription_id
            && let Some(requested) = settings.dialer_overrides(id)
        {
            let previous = self.settings.dialer_overrides(id);
            if previous != Some(requested) {
                let actual = runtime_dialers(&yaml);
                if requested.iter().any(|(exit, front)| {
                    previous.and_then(|map| map.get(exit)) != Some(front)
                        && actual.get(exit) != Some(front)
                }) {
                    return Err("出口已变更，请重新选择节点".into());
                }
                dialers = Some(actual);
            }
        }
        if !under_helper {
            let binary = self.store.resolve_binary()?;
            validate_yaml(&self.dirs, &binary, &yaml).await?;
        }
        let resolve = |overlay| {
            resolve_runtime_rules_with_system_hosts(
                profile.as_deref(),
                Some(overlay),
                &self.system_hosts,
            )
        };
        let expected = settings.active_rule_overlay().map(resolve).transpose()?;
        drop(profile);
        let before = match &self.client {
            Some(core) => Some(
                core.rules()
                    .await
                    .map_err(|err| format!("读取现有规则状态失败：{err}"))?,
            ),
            None if expected.is_some() && (under_helper || self.machine.has_live_core()) => {
                return Err("无法连接内核核对规则".into());
            }
            None => None,
        };
        Ok(HotConfig {
            yaml,
            dialers,
            before,
            expected,
        })
    }

    async fn commit_hot_config(
        &mut self,
        config: &HotConfig,
        previous: Option<&str>,
        settings: Option<&AppSettings>,
    ) -> BackendResult<()> {
        self.streams.cancel_bootstrap();
        self.invalidate_route(false);
        let mut disk = ConfigWrite::default();
        let mut stage = "应用配置";
        let commit = async {
            self.apply_live_yaml(&config.yaml).await?;
            if let (Some(core), Some(expected)) = (&self.client, &config.expected) {
                stage = "应用规则";
                let target = RuleTarget::Resolved(expected, expected.meow_rule_count());
                checked_rules(core, target).await?;
            }
            Ok::<_, BackendError>(())
        }
        .await;
        let (error, formatted) = match commit {
            Err(err) => {
                let detail = sanitize_validation_error(&err.to_string(), &self.dirs);
                let formatted = format_text_error("未能确认内核已正确应用配置。", &detail);
                (format!("{stage}失败：{err}"), formatted)
            }
            Ok(()) => {
                let Err((_, err)) = disk.save(&self.dirs, Some(&config.yaml), settings) else {
                    return Ok(());
                };
                stage = "保存设置";
                (err.to_string(), format_io_error(stage, &err))
            }
        };
        let rollback = self
            .restore_config(disk, previous, config.before.as_ref(), None)
            .await;
        if settings.is_none() {
            if let Err(reason) = &rollback {
                self.emit.explain(
                    "同步系统 hosts 和恢复配置均失败",
                    "请重新加载配置并核对规则。",
                    &reason.to_string(),
                );
            }
            return combine_failures(Err(error.into()), rollback, "恢复配置");
        }
        match rollback {
            Ok(()) => self
                .emit
                .error(format!("{stage}失败，已撤销变更"), formatted),
            Err(reason) => self.emit.error(
                format!("{stage}和恢复配置均失败"),
                FormattedError::with_detail(
                    format!("{stage}失败，且无法自动恢复原配置，请展开详情排查原因。"),
                    format!(
                        "{}；{reason}",
                        formatted.detail.unwrap_or(formatted.summary)
                    ),
                ),
            ),
        }
        Err(stage.into())
    }

    async fn apply_live_yaml(&mut self, yaml: &str) -> BackendResult<()> {
        ActiveDelayTest::cancel_chain(&mut self.delay_test, &self.emit);
        if core_is_under_helper(&self.machine) {
            let hc = self.helper.client().ok_or("特权助手客户端不可用")?;
            let status = hc
                .apply_core(yaml.to_owned(), self.helper.tun_desired)
                .await?;
            self.helper.core_pid = status.core_pid;
        } else if let Some(c) = self.client.as_ref() {
            c.reload_config_yaml(yaml).await?;
        }
        Ok(())
    }

    pub(super) async fn hot_apply_system_hosts_update(&mut self) -> BackendResult<()> {
        let previous = if_present(std::fs::read_to_string(&self.dirs.config_yaml))?;
        let applied = self.prepare_hot_config(&self.settings, None).await?;
        self.commit_hot_config(&applied, previous.as_deref(), None)
            .await?;
        if self.streams.is_main_visible()
            && let Some(c) = &self.client
        {
            self.emit
                .snapshot(c.rules().await.ok(), BackendEvent::Rules);
        }
        Ok(())
    }

    pub(super) async fn replay_rules(&self, client: &CoreClient) -> bool {
        let Some(overlay) = self
            .settings
            .active_rule_overlay()
            .filter(|o| !o.disabled_rules.is_empty())
        else {
            return true;
        };
        let result = async {
            let profile = load_active_profile_yaml(&self.dirs, &self.settings)?;
            let resolved = resolve_runtime_rules_with_system_hosts(
                profile.as_deref(),
                Some(overlay),
                &self.system_hosts,
            )?;
            if !resolved.has_disabled() {
                return Ok(());
            }
            let target = RuleTarget::Resolved(&resolved, resolved.meow_rule_count());
            if checked_rules(client, target).await.is_err() {
                checked_rules(client, target).await?;
            }
            Ok::<_, BackendError>(())
        }
        .await;
        if let Err(err) = result {
            self.emit.explain(
                "未能恢复停用的规则，请重新加载配置",
                "部分已停用的规则可能仍然生效。",
                &sanitize_validation_error(&err.to_string(), &self.dirs),
            );
            return false;
        }
        true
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
        emit.explain(
            "读取当前订阅失败",
            "无法读取订阅配置，请重新同步或导入订阅。",
            &reason,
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
        let source = if id == meowoo_model::BOOTSTRAP_RULE_SCOPE {
            RuleSource::parse(None).ok()
        } else {
            read_profile(dirs, id)
                .ok()
                .and_then(|yaml| RuleSource::parse(Some(&yaml)).ok())
        };
        if let Some(source) = source {
            overlay.refresh_fallback_anchors(&source.base);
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

pub(super) fn save_settings(dirs: &AppDirs, settings: &AppSettings) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(settings).map_err(io::Error::other)?;
    atomic_write_private(&dirs.settings_json, &bytes)
}

pub(super) struct SessionField<T>(fn(&mut AppSettings) -> &mut Option<T>);

pub(super) const LAST_TUN: SessionField<bool> = SessionField(|s| &mut s.last_session_tun_enabled);
pub(super) const LAST_PROXY: SessionField<bool> =
    SessionField(|s| &mut s.last_session_sysproxy_enabled);
pub(super) const LAST_MODE: SessionField<OutboundMode> =
    SessionField(|s| &mut s.last_session_outbound_mode);

impl<T: PartialEq> SessionField<T> {
    pub(super) fn save(self, settings: &mut AppSettings, dirs: &AppDirs, emit: &Emitter, value: T) {
        let field = self.0;
        if field(settings).as_ref() != Some(&value) {
            save_field(settings, dirs, emit, field, Some(value));
        }
    }
}

fn save_field<T>(
    settings: &mut AppSettings,
    dirs: &AppDirs,
    emit: &Emitter,
    field: fn(&mut AppSettings) -> &mut T,
    value: T,
) -> bool {
    let previous = std::mem::replace(field(settings), value);
    let saved = save_or_notify(dirs, settings, emit);
    if !saved {
        *field(settings) = previous;
    }
    saved
}

pub(super) fn save_or_notify(dirs: &AppDirs, settings: &AppSettings, emit: &Emitter) -> bool {
    if let Err(err) = save_settings(dirs, settings) {
        warn!(error = %err, "failed to save settings");
        emit.error(
            "保存设置失败，变更未写入磁盘",
            format_io_error("保存设置", &err),
        );
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use meowoo_model::rule_overlay::apply_meow_rule_overlay;

    #[test]
    fn handoff_moves_match_remove_insert_and_reverse_each_applied_prefix() {
        use meowoo_model::rule_overlay::RuleMove;

        let base = vec!["DOMAIN,same.test,DIRECT".into(); 8];
        let legacy = apply_meow_rule_overlay(&base, None).entries;
        for from in 0..legacy.len() {
            for to in 0..legacy.len() {
                let mut current = legacy.clone();
                let mut overlay = RuleOverlay::default();
                for (start, end) in [(from, to), (to / 2, from / 2)] {
                    let rule = current.remove(start);
                    overlay.moves.push(RuleMove {
                        rule: rule.id.clone(),
                        placement: RulePlacement::Top,
                    });
                    current.insert(end, rule);
                }
                let moves = handoff_moves(&overlay, &legacy, &current).unwrap();
                let mut actual = legacy.clone();
                for (index, &(src, dst)) in moves.iter().enumerate() {
                    let mut expected = actual.clone();
                    let rule = expected.remove(src);
                    expected.insert(dst, rule);
                    move_rule(&mut actual, src, dst);
                    assert_eq!(actual, expected);
                    for &(a, b) in moves[..=index].iter().rev() {
                        move_rule(&mut expected, b, a);
                    }
                    assert_eq!(expected, legacy);
                }
                assert_eq!(actual, current);
            }
        }
    }

    #[tokio::test]
    async fn hot_writes_restore_live_yaml_and_disk_even_if_the_old_rules_match() {
        use crate::backend::tests::{live_backend_update_rules::rule_server, validated_runtime};
        for hosts_only in [true, false] {
            let (_temp, mut rt, events) = validated_runtime();
            let previous = "mode: direct";
            let path = &rt.dirs.config_yaml;
            if hosts_only {
                std::fs::create_dir(path).unwrap();
            } else {
                std::fs::write(path, previous).unwrap();
            }
            std::fs::create_dir(&rt.dirs.settings_json).unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let log = requests.clone();
            let (client, server) = rule_server(move |request| {
                log.lock().unwrap().push(request.to_owned());
                Some(RulesSnapshot::default())
            })
            .await;
            rt.client = Some(client);
            let config = HotConfig {
                yaml: "mode: global".to_owned(),
                dialers: None,
                before: Some(RulesSnapshot::default()),
                expected: None,
            };
            let settings = AppSettings::default();
            assert!(
                rt.commit_hot_config(&config, Some(previous), (!hosts_only).then_some(&settings))
                    .await
                    .is_err()
            );
            server.abort();
            let log = requests.lock().unwrap();
            assert_eq!(log.len(), 3);
            use base64::{Engine, engine::general_purpose::STANDARD};
            for (request, yaml) in log.iter().zip([&config.yaml[..], previous]) {
                assert!(request.starts_with("PUT /configs?force=true "));
                let (_, json) = request.split_once("\r\n\r\n").unwrap();
                let body: serde_json::Value = serde_json::from_str(json).unwrap();
                assert_eq!(body["payload"], STANDARD.encode(yaml));
            }
            assert!(log[2].starts_with("GET /rules "));
            if hosts_only {
                assert!(rt.dirs.config_yaml.is_dir());
            } else {
                assert_eq!(
                    std::fs::read_to_string(&rt.dirs.config_yaml).unwrap(),
                    previous
                );
            }
            assert_eq!(
                events
                    .try_iter()
                    .filter(|e| matches!(e, BackendEvent::Toast(_)))
                    .count(),
                usize::from(!hosts_only)
            );
        }
    }

    #[tokio::test]
    async fn only_rule_rollbacks_can_skip_reloading_profiles_with_identical_rules() {
        use crate::backend::tests::{live_backend_update_rules::rule_server, validated_runtime};
        for rule_only in [true, false] {
            let (_temp, mut runtime, _events) = validated_runtime();
            let before = RulesSnapshot {
                rules: vec![RuleEntry {
                    rule_type: "Domain".into(),
                    payload: "same.test".into(),
                    proxy: "DIRECT".into(),
                    ..Default::default()
                }],
            };
            let mut current = before.clone();
            current.rules[0].extra.disabled = true;
            let requests = Arc::new(Mutex::new(Vec::new()));
            let captured = requests.clone();
            let (client, server) = rule_server(move |request| {
                let method = request.split_whitespace().next().unwrap();
                captured.lock().unwrap().push(method.to_string());
                if method == "PATCH" {
                    current.rules[0].extra.disabled = false;
                }
                Some(current.clone())
            })
            .await;
            runtime.client = Some(client);
            let yaml = "mode: direct";
            runtime
                .restore_config(
                    ConfigWrite::default(),
                    Some(yaml),
                    Some(&before),
                    rule_only.then_some(yaml),
                )
                .await
                .unwrap();
            server.abort();
            let first = if rule_only { "GET" } else { "PUT" };
            assert_eq!(*requests.lock().unwrap(), [first, "GET", "PATCH", "GET"]);
        }
    }

    #[test]
    fn aligned_disabled_rules_respect_prefix_duplicates_and_omitted_final() {
        for omitted in [false, true] {
            let mut base = vec!["DOMAIN,a,DIRECT".to_string(), "DOMAIN,a,DIRECT".into()];
            if omitted {
                base.insert(1, "FINAL,REJECT".into());
            }
            let mut expected = apply_meow_rule_overlay(&base, None)
                .with_prefix_rules(vec!["DOMAIN,p,DIRECT".into()]);
            expected.entries.last_mut().unwrap().disabled = true;
            let mut live: Vec<_> = ["p", "a", "a"]
                .into_iter()
                .enumerate()
                .map(|(index, payload)| RuleEntry {
                    index,
                    rule_type: "Domain".into(),
                    payload: payload.into(),
                    proxy: "DIRECT".into(),
                    ..Default::default()
                })
                .collect();
            let target = RuleTarget::Editable(&expected);
            let disabled: Vec<_> = target
                .changes(&live)
                .unwrap()
                .into_iter()
                .filter_map(|(i, d)| d.then_some(i))
                .collect();
            assert_eq!(disabled, expected.live_disabled_indices(&live));
            assert_eq!(disabled, [2]);
            assert!(!target.matches(&live));
            live[2].extra.disabled = true;
            assert!(target.matches(&live));
            live[0].payload = "changed".into();
            assert!(!target.matches(&live));
        }
    }
    #[test]
    fn failed_settings_commit_restores_only_the_yaml_it_replaced() {
        for (previous, write, expected) in [
            (None, Some("new"), None),
            (Some("old"), Some("new"), Some("old")),
            (Some("old"), None, Some("other")),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dirs = AppDirs::from_root(tmp.path().join("app"));
            dirs.ensure_layout().unwrap();
            std::fs::create_dir(&dirs.settings_json).unwrap();
            if let Some(previous) = previous {
                std::fs::write(&dirs.config_yaml, previous).unwrap();
            }
            let mut disk = ConfigWrite::default();
            let (stage, _) = disk
                .save(&dirs, write, Some(&AppSettings::default()))
                .unwrap_err();
            assert_eq!(stage, "保存设置");
            if write.is_none() {
                std::fs::write(&dirs.config_yaml, "other").unwrap();
            } else {
                assert_eq!(std::fs::read_to_string(&dirs.config_yaml).unwrap(), "new");
            }
            disk.restore(&dirs, previous).unwrap();
            assert_eq!(
                if_present(std::fs::read_to_string(&dirs.config_yaml))
                    .unwrap()
                    .as_deref(),
                expected
            );
        }
    }
    #[tokio::test]
    async fn rollback_reports_both_file_and_live_failures() {
        use crate::backend::tests::{live_backend_update_rules::rule_server, validated_runtime};
        let (_temp, mut rt, _events) = validated_runtime();
        let mut disk = ConfigWrite::default();
        disk.save(&rt.dirs, Some("mode: global"), None).unwrap();
        std::fs::remove_file(&rt.dirs.config_yaml).unwrap();
        std::fs::create_dir(&rt.dirs.config_yaml).unwrap();
        let (client, server) = rule_server(|_| None).await;
        rt.client = Some(client);
        let err = rt
            .restore_config(disk, None, None, Some("mode: direct"))
            .await
            .unwrap_err()
            .to_string();
        server.abort();
        assert!(err.contains("503"), "{err}");
        assert!(err.contains("恢复运行配置文件"), "{err}");
    }

    #[test]
    fn runtime_rule_verification_preserves_prefix_duplicates_order_and_types() {
        let base = vec![
            "DOMAIN,a,DIRECT".into(),
            "DOMAIN,a,DIRECT".into(),
            "MATCH,REJECT".into(),
        ];
        let expected =
            apply_meow_rule_overlay(&base, None).with_prefix_rules(vec!["DOMAIN,p,DIRECT".into()]);
        let mut rules = expected.raw_rules();
        let check = |rules: &[String]| {
            verify_runtime_rules(&serde_json::json!({"rules":rules}).to_string(), &expected)
        };
        check(&rules).unwrap();
        assert!(check(&rules[1..]).is_err());
        rules.swap(2, 3);
        assert!(check(&rules).is_err());
        rules.remove(3);
        assert!(check(&rules).is_err());
        assert!(
            verify_runtime_rules(
                r#"rules: ["DOMAIN,p,DIRECT", "DOMAIN,a,DIRECT", true, "MATCH,REJECT"]"#,
                &expected
            )
            .is_err()
        );
    }
}
