use super::*;

use meowoo_core_manager::{
    ConfigGenError, SubscriptionFetchResult, config_gen::SubscriptionUserInfo,
};
use tokio::task::{AbortHandle, Id, JoinSet};

pub(super) enum Download {
    Import {
        name: String,
        url: String,
        result: Result<SubscriptionFetchResult, ConfigGenError>,
    },
    Refresh {
        id: String,
        result: Result<SubscriptionFetchResult, ConfigGenError>,
    },
    Edit {
        id: String,
        name: String,
        url: String,
        result: Result<SubscriptionFetchResult, ConfigGenError>,
    },
    Usage {
        id: String,
        result: Result<SubscriptionUserInfo, ConfigGenError>,
    },
}

pub(super) enum SubscriptionRequest {
    Import,
    Refresh(String),
    Edit(String),
    Usage(String),
}

pub(super) struct CompletedDownload {
    pub(super) download: Download,
    pub(super) activate: bool,
    pub(super) update_usage: bool,
    shutdown: CancellationToken,
}

struct ActiveDownload {
    operation: SubscriptionRequest,
    handle: AbortHandle,
    update_usage: bool,
}

pub(super) struct SubscriptionJobs {
    pub(super) tasks: JoinSet<Download>,
    active: std::collections::HashMap<Id, ActiveDownload>,
    latest_import: Option<Id>,
    pub(super) shutdown: CancellationToken,
    limit: Arc<tokio::sync::Semaphore>,
}

impl Default for SubscriptionJobs {
    fn default() -> Self {
        Self {
            tasks: JoinSet::new(),
            active: Default::default(),
            latest_import: None,
            shutdown: CancellationToken::new(),
            limit: Arc::new(tokio::sync::Semaphore::new(4)),
        }
    }
}

impl SubscriptionJobs {
    pub(super) fn preserve_selection(&mut self) {
        self.latest_import = None;
    }

    pub(super) fn cancel_refresh(&mut self, id: &str) {
        self.active.retain(|_, task| {
            if matches!(&task.operation, SubscriptionRequest::Refresh(key) if key == id) {
                task.handle.abort();
                return false;
            }
            true
        });
    }

    pub(super) fn cancel_edit(&mut self, id: &str, emit: &Emitter) {
        self.active.retain(|_, task| {
            if matches!(&task.operation, SubscriptionRequest::Edit(key) if key == id) {
                task.handle.abort();
                emit.send(BackendEvent::SubscriptionEditFinished {
                    id: id.to_string(),
                    ok: false,
                    error: Some("编辑已取消".into()),
                });
                return false;
            }
            true
        });
    }

    pub(super) fn cancel_usage(&mut self, id: &str) {
        self.active.retain(|_, task| {
            match &task.operation {
                SubscriptionRequest::Usage(key) if key == id => {
                    task.handle.abort();
                    return false;
                }
                SubscriptionRequest::Refresh(key) if key == id => task.update_usage = false,
                _ => {}
            }
            true
        });
    }

    pub(super) fn start(
        &mut self,
        operation: SubscriptionRequest,
        request: impl std::future::Future<Output = Download> + Send + 'static,
    ) {
        let limit = Arc::clone(&self.limit);
        let task = self.tasks.spawn(async move {
            let _permit = limit.acquire().await;
            request.await
        });
        let update_usage = match &operation {
            SubscriptionRequest::Import => {
                self.latest_import = Some(task.id());
                true
            }
            SubscriptionRequest::Refresh(id) => !self.active.values().any(
                |active| matches!(&active.operation, SubscriptionRequest::Usage(key) if key == id),
            ),
            SubscriptionRequest::Edit(_) | SubscriptionRequest::Usage(_) => true,
        };
        self.active.insert(
            task.id(),
            ActiveDownload {
                operation,
                handle: task,
                update_usage,
            },
        );
    }

    pub(super) fn complete(
        &mut self,
        result: Result<(tokio::task::Id, Download), tokio::task::JoinError>,
        emit: &Emitter,
    ) -> Option<CompletedDownload> {
        let task_id = match &result {
            Ok((task_id, _)) => *task_id,
            Err(err) => err.id(),
        };
        let task = self.active.remove(&task_id)?;
        let activate = self.latest_import == Some(task_id);
        if activate {
            self.latest_import = None;
        }
        match result {
            Ok((_, download)) => Some(CompletedDownload {
                download,
                activate,
                update_usage: task.update_usage,
                shutdown: self.shutdown.clone(),
            }),
            Err(err) => {
                match task.operation {
                    SubscriptionRequest::Import => {
                        emit.send(BackendEvent::SubscriptionImportFinished {
                            ok: false,
                            error: Some("订阅请求异常中断".into()),
                        });
                    }
                    SubscriptionRequest::Edit(id) => {
                        emit.send(BackendEvent::SubscriptionEditFinished {
                            id,
                            ok: false,
                            error: Some("订阅请求异常中断".into()),
                        });
                    }
                    SubscriptionRequest::Refresh(_) | SubscriptionRequest::Usage(_) => {}
                }
                emit.toast_formatted_error(
                    "订阅请求异常中断",
                    format_text_error("订阅下载任务异常中断，请稍后重试。", &err.to_string()),
                );
                None
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn finish_subscription<H: HelperServiceInstaller + 'static>(
    completed: CompletedDownload,
    dirs: &AppDirs,
    store: &CoreStore,
    keychain: &impl CredentialStore,
    settings: &mut AppSettings,
    active_port: Port,
    mode: OutboundMode,
    machine: &CoreMachine,
    helper: &mut HelperBridge<H>,
    client: &Option<CoreClient>,
    streams: &StreamSupervisor,
    accounting: &mut TrafficAccountingRuntime,
    delay_cancel: &mut Option<CancellationToken>,
    emit: &Arc<Emitter>,
) {
    let CompletedDownload {
        download,
        activate,
        update_usage,
        shutdown,
    } = completed;
    match download {
        Download::Import { name, url, result } => {
            let id = next_subscription_id("sub", &settings.subscriptions);
            let host_label = redact_subscription_url(&url);
            let res = match result {
                Ok(r) => r,
                Err(e) => {
                    let formatted = format_config_gen_error(&e);
                    let inline_err = formatted.summary.clone();
                    emit.toast_formatted_error("下载订阅失败", formatted);
                    emit.send(BackendEvent::SubscriptionImportFinished {
                        ok: false,
                        error: Some(inline_err),
                    });
                    return;
                }
            };
            // Validate candidate YAML via `meow -t` BEFORE persisting keychain, profile, or settings.json.
            let Some(validation) = validate_download(
                &shutdown,
                dirs,
                validate_candidate_profile(
                    dirs,
                    store,
                    settings,
                    active_port,
                    mode,
                    &res.body,
                    None,
                ),
            )
            .await
            else {
                return;
            };
            if let Err(err) = validation {
                let sanitized = sanitize_validation_error(&err, dirs);
                let formatted = format_text_error(
                    "订阅配置校验失败，请确认格式为有效的 Clash / mihomo 配置。",
                    &sanitized,
                );
                let inline_err = formatted.summary.clone();
                emit.toast_formatted_error("订阅配置校验失败（未保存）", formatted);
                emit.send(BackendEvent::SubscriptionImportFinished {
                    ok: false,
                    error: Some(inline_err),
                });
                return;
            }
            if let Err(e) = keychain.store(&format!("subscription:{id}"), &url) {
                let formatted = format_keychain_error(&e);
                let inline_err = formatted.summary.clone();
                emit.toast_formatted_error("写入系统钥匙串失败", formatted);
                emit.send(BackendEvent::SubscriptionImportFinished {
                    ok: false,
                    error: Some(inline_err),
                });
                return;
            }
            let profile_path = dirs.profile_path(&id);
            if let Err(e) = atomic_write_private(&profile_path, res.body.as_bytes()) {
                remove_import_credential(keychain, &id, emit);
                let formatted = format_io_error("保存订阅文件", &e);
                let inline_err = formatted.summary.clone();
                emit.toast_formatted_error("保存订阅失败", formatted);
                emit.send(BackendEvent::SubscriptionImportFinished {
                    ok: false,
                    error: Some(inline_err),
                });
                return;
            }
            let now = unix_now();
            let meta = SubscriptionMeta {
                id: id.clone(),
                name,
                kind: SubscriptionKind::Remote,
                source_label: host_label,
                has_local_source: false,
                node_count: res.node_count,
                used_bytes: res.userinfo.used_bytes,
                total_bytes: res.userinfo.total_bytes,
                expire_date: res.userinfo.expire_unix.and_then(format_unix_date_utc),
                updated_label: Some("刚刚更新".into()),
                updated_at_unix: Some(now),
                userinfo_synced_at_unix: res.userinfo.used_bytes.map(|_| now),
                usage_sync_error: None,
            };
            let committed = commit_new_subscription(
                meta,
                activate,
                accounting,
                dirs,
                store,
                settings,
                active_port,
                mode,
                machine,
                helper,
                client,
                delay_cancel,
                streams.visibility(),
                emit,
            )
            .await;
            if !committed {
                remove_import_credential(keychain, &id, emit);
                return;
            }
            if let Some(used_bytes) = res.userinfo.used_bytes {
                let reset_day = settings.usage_estimate_for(Some(&id)).reset_day;
                accounting.anchor_provider_subscription(&id, used_bytes, reset_day, now);
            }
            emit_traffic_accounting(accounting, streams.is_main_visible(), true, settings, emit);
        }
        Download::Refresh { id, result } => {
            if !settings
                .subscriptions
                .iter()
                .any(|sub| sub.id == id && sub.kind == SubscriptionKind::Remote)
            {
                return;
            }
            match result {
                Ok(res) => {
                    let Some(validation) = validate_download(
                        &shutdown,
                        dirs,
                        validate_candidate_profile(
                            dirs,
                            store,
                            settings,
                            active_port,
                            mode,
                            &res.body,
                            settings.rule_overlay_for(Some(&id)),
                        ),
                    )
                    .await
                    else {
                        return;
                    };
                    if let Err(err) = validation {
                        let sanitized = sanitize_validation_error(&err, dirs);
                        emit.toast_formatted_error(
                            "新订阅内容校验失败（已保留旧版）",
                            format_text_error(
                                "新拉取的订阅配置校验未通过，已继续保留原配置。",
                                &sanitized,
                            ),
                        );
                        return;
                    }
                    if machine.has_live_core()
                        && let Some(c) = client.as_ref()
                    {
                        let _ = accounting
                            .sample_from_client(
                                c,
                                mode,
                                settings,
                                unix_now(),
                                ACCOUNTING_RPC_TIMEOUT,
                            )
                            .await;
                    }
                    let now = unix_now();
                    let mut next = settings.clone();
                    let Some(sub) = next.subscriptions.iter_mut().find(|s| s.id == id) else {
                        return;
                    };
                    let had_prev_provider_usage = sub.used_bytes.is_some();
                    sub.node_count = res.node_count;
                    sub.mark_updated("刚刚更新", now);
                    if update_usage {
                        if res.userinfo.expire_unix.is_some() {
                            sub.expire_date =
                                res.userinfo.expire_unix.and_then(format_unix_date_utc);
                        }
                        if let Some(used_bytes) = res.userinfo.used_bytes {
                            sub.used_bytes = Some(used_bytes);
                            sub.total_bytes = res.userinfo.total_bytes.or(sub.total_bytes);
                            sub.userinfo_synced_at_unix = Some(now);
                            sub.usage_sync_error = None;
                            if let Some(cfg) = next.usage_estimates.get_mut(&id) {
                                cfg.calibration = None;
                            }
                        } else if had_prev_provider_usage {
                            prepare_local_usage(&id, "订阅响应未返回流量信息", &mut next);
                        } else {
                            sub.total_bytes = res.userinfo.total_bytes;
                        }
                    }
                    if !commit_profile_refresh(
                        &id,
                        &res.body,
                        next,
                        dirs,
                        store,
                        settings,
                        active_port,
                        mode,
                        machine,
                        helper,
                        client,
                        streams.visibility(),
                        emit,
                    )
                    .await
                    {
                        return;
                    }
                    if let Some(used_bytes) = res.userinfo.used_bytes.filter(|_| update_usage) {
                        let reset_day = settings.usage_estimate_for(Some(&id)).reset_day;
                        accounting.anchor_provider_subscription(&id, used_bytes, reset_day, now);
                    } else if update_usage && had_prev_provider_usage {
                        apply_local_usage(&id, settings, accounting, now);
                    }
                    emit_traffic_accounting(
                        accounting,
                        streams.is_main_visible(),
                        true,
                        settings,
                        emit,
                    );
                    emit.toast(ToastLevel::Success, "订阅已更新", None);
                }
                Err(e) => emit.toast_formatted_error("更新订阅失败", format_config_gen_error(&e)),
            }
        }
        Download::Edit {
            id,
            name,
            url,
            result,
        } => {
            let Some(existing) = settings.subscriptions.iter().find(|s| s.id == id).cloned() else {
                emit.send(BackendEvent::SubscriptionEditFinished {
                    id,
                    ok: false,
                    error: Some("未找到对应订阅".into()),
                });
                return;
            };
            let res = match result {
                Ok(r) => r,
                Err(e) => {
                    let formatted = format_config_gen_error(&e);
                    let inline_err = formatted.summary.clone();
                    emit.toast_formatted_error("下载订阅失败", formatted);
                    emit.send(BackendEvent::SubscriptionEditFinished {
                        id,
                        ok: false,
                        error: Some(inline_err),
                    });
                    return;
                }
            };
            let Some(validation) = validate_download(
                &shutdown,
                dirs,
                validate_candidate_profile(
                    dirs,
                    store,
                    settings,
                    active_port,
                    mode,
                    &res.body,
                    settings.rule_overlay_for(Some(&id)),
                ),
            )
            .await
            else {
                return;
            };
            if let Err(err) = validation {
                let sanitized = sanitize_validation_error(&err, dirs);
                let formatted = format_text_error(
                    "订阅配置校验失败，请确认格式为有效的 Clash / mihomo 配置。",
                    &sanitized,
                );
                let inline_err = formatted.summary.clone();
                emit.toast_formatted_error("订阅配置校验失败（已保留原订阅）", formatted);
                emit.send(BackendEvent::SubscriptionEditFinished {
                    id,
                    ok: false,
                    error: Some(inline_err),
                });
                return;
            }
            if !settings.subscriptions.iter().any(|s| s.id == id) {
                emit.send(BackendEvent::SubscriptionEditFinished {
                    id,
                    ok: false,
                    error: Some("未找到对应订阅".into()),
                });
                return;
            }
            if machine.has_live_core()
                && let Some(c) = client.as_ref()
            {
                let _ = accounting
                    .sample_from_client(c, mode, settings, unix_now(), ACCOUNTING_RPC_TIMEOUT)
                    .await;
            }
            let prev_was_remote = existing.kind == SubscriptionKind::Remote;
            let prev_keychain = if prev_was_remote {
                keychain.load(&format!("subscription:{id}")).ok().flatten()
            } else {
                None
            };
            if let Err(e) = keychain.store(&format!("subscription:{id}"), &url) {
                let formatted = format_keychain_error(&e);
                let inline_err = formatted.summary.clone();
                emit.toast_formatted_error("写入系统钥匙串失败", formatted);
                emit.send(BackendEvent::SubscriptionEditFinished {
                    id,
                    ok: false,
                    error: Some(inline_err),
                });
                return;
            }
            let now = unix_now();
            let mut next = settings.clone();
            let Some(sub) = next.subscriptions.iter_mut().find(|s| s.id == id) else {
                return;
            };
            sub.name = name;
            sub.kind = SubscriptionKind::Remote;
            sub.source_label = redact_subscription_url(&url);
            sub.has_local_source = false;
            sub.node_count = res.node_count;
            sub.mark_updated("刚刚更新", now);
            sub.expire_date = res.userinfo.expire_unix.and_then(format_unix_date_utc);
            if let Some(used_bytes) = res.userinfo.used_bytes {
                sub.used_bytes = Some(used_bytes);
                sub.total_bytes = res.userinfo.total_bytes;
                sub.userinfo_synced_at_unix = Some(now);
                sub.usage_sync_error = None;
            } else {
                sub.used_bytes = None;
                sub.total_bytes = res.userinfo.total_bytes;
                sub.userinfo_synced_at_unix = None;
                sub.usage_sync_error = None;
            }
            if let Some(cfg) = next.usage_estimates.get_mut(&id) {
                cfg.calibration = None;
            }
            if !commit_profile_refresh(
                &id,
                &res.body,
                next,
                dirs,
                store,
                settings,
                active_port,
                mode,
                machine,
                helper,
                client,
                streams.visibility(),
                emit,
            )
            .await
            {
                match prev_keychain {
                    Some(old_url) => {
                        let _ = keychain.store(&format!("subscription:{id}"), &old_url);
                    }
                    None => remove_import_credential(keychain, &id, emit),
                }
                emit.send(BackendEvent::SubscriptionEditFinished {
                    id,
                    ok: false,
                    error: Some("保存或应用订阅配置失败".into()),
                });
                return;
            }
            if !prev_was_remote {
                let _ = std::fs::remove_file(dirs.profile_source_path(&id));
            }
            if let Some(used_bytes) = res.userinfo.used_bytes {
                let reset_day = settings.usage_estimate_for(Some(&id)).reset_day;
                accounting.anchor_provider_subscription(&id, used_bytes, reset_day, now);
            } else {
                accounting.reset_subscription_calibration(&id, now);
            }
            emit_traffic_accounting(accounting, streams.is_main_visible(), true, settings, emit);
            emit.send(BackendEvent::SubscriptionEditFinished {
                id,
                ok: true,
                error: None,
            });
            emit.toast(ToastLevel::Success, "订阅已更新", None);
        }
        Download::Usage { id: sub_id, result } => {
            let Some((sub_name, prev_total)) = settings
                .subscriptions
                .iter()
                .find(|sub| sub.id == sub_id && sub.kind == SubscriptionKind::Remote)
                .map(|sub| (sub.name.clone(), sub.total_bytes))
            else {
                return;
            };
            match result {
                Ok(userinfo) => {
                    let effective_total = userinfo
                        .total_bytes
                        .filter(|&t| t > 0)
                        .or_else(|| prev_total.filter(|&t| t > 0));
                    if let (Some(used_bytes), Some(total_bytes)) =
                        (userinfo.used_bytes, effective_total)
                    {
                        if machine.has_live_core()
                            && let Some(c) = client.as_ref()
                        {
                            let _ = accounting
                                .sample_from_client(
                                    c,
                                    mode,
                                    settings,
                                    unix_now(),
                                    ACCOUNTING_RPC_TIMEOUT,
                                )
                                .await;
                        }
                        let sync_now = unix_now();
                        if !edit_settings(dirs, settings, emit, |next| {
                            if let Some(sub) =
                                next.subscriptions.iter_mut().find(|s| s.id == sub_id)
                            {
                                sub.used_bytes = Some(used_bytes);
                                sub.total_bytes = Some(total_bytes);
                                if let Some(exp) =
                                    userinfo.expire_unix.and_then(format_unix_date_utc)
                                {
                                    sub.expire_date = Some(exp);
                                }
                                sub.userinfo_synced_at_unix = Some(sync_now);
                                sub.usage_sync_error = None;
                                sub.mark_updated("刚刚校准", sync_now);
                            }
                            if let Some(cfg) = next.usage_estimates.get_mut(&sub_id) {
                                cfg.calibration = None;
                            }
                        }) {
                            return;
                        }
                        let reset_day = settings.usage_estimate_for(Some(&sub_id)).reset_day;
                        accounting
                            .anchor_provider_subscription(&sub_id, used_bytes, reset_day, sync_now);
                        emit.send(BackendEvent::Subscriptions(
                            settings.subscriptions.clone(),
                            settings.active_subscription_id.clone(),
                        ));
                        emit_traffic_accounting(accounting, true, true, settings, emit);
                        emit.toast(
                            ToastLevel::Success,
                            "已同步机场最新用量",
                            Some(format!(
                                "{sub_name} 已用 {} / {}，后续代理流量将从此处实时叠加。",
                                format_bytes(used_bytes),
                                format_bytes(total_bytes),
                            )),
                        );
                    } else {
                        let sync_now = unix_now();
                        if !degrade_subscription_usage_to_local(
                            &sub_id,
                            "订阅响应未返回流量信息",
                            settings,
                            accounting,
                            sync_now,
                            dirs,
                            emit,
                        ) {
                            return;
                        }
                        emit.toast(
                            ToastLevel::Error,
                            "订阅未返回用量信息，已转为本地估算",
                            Some(format!(
                                "「{sub_name}」响应缺少 subscription-userinfo 流量头，已保留上次已知基准继续累加本地代理流量，也可手动修改基准。"
                            )),
                        );
                    }
                }
                Err(e) => {
                    let sync_now = unix_now();
                    let formatted = format_config_gen_error(&e);
                    let short_reason = match &e {
                        meowoo_core_manager::ConfigGenError::DownloadFailed {
                            kind: meowoo_core_manager::DownloadErrorKind::HttpStatus(code),
                            ..
                        } => format!("订阅链接返回 HTTP {code}"),
                        meowoo_core_manager::ConfigGenError::DownloadFailed {
                            kind: meowoo_core_manager::DownloadErrorKind::Timeout,
                            ..
                        } => "订阅服务器连接超时".into(),
                        _ => "订阅链接无法访问".into(),
                    };
                    if !degrade_subscription_usage_to_local(
                        &sub_id,
                        &short_reason,
                        settings,
                        accounting,
                        sync_now,
                        dirs,
                        emit,
                    ) {
                        return;
                    }
                    emit.toast_formatted_error(
                        "订阅用量同步失败，已转为本地估算",
                        FormattedError {
                            summary: format!(
                                "{} 已保留上次基准继续累加本地代理流量，可手动调整基准。",
                                formatted.summary
                            ),
                            detail: formatted.detail,
                        },
                    );
                }
            }
        }
    }
}

fn expand_local_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| {
            trimmed
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
        })
        .unwrap_or(trimmed);
    if let Some(rest) = unquoted.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(unquoted)
}

pub(super) fn resolve_local_source_path(raw: &str) -> PathBuf {
    let expanded = expand_local_path(raw);
    if expanded.is_relative()
        && let Ok(cwd) = std::env::current_dir()
    {
        return cwd.join(expanded);
    }
    expanded
}

pub(super) fn local_file_label(path: &Path) -> String {
    path.file_name()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("profile.yaml")
        .to_string()
}

pub(super) fn next_subscription_id(prefix: &str, existing: &[SubscriptionMeta]) -> String {
    let base = format!("{prefix}-{}", unix_now());
    if !existing.iter().any(|s| s.id == base) {
        return base;
    }
    for suffix in 1u32.. {
        let candidate = format!("{base}-{suffix}");
        if !existing.iter().any(|s| s.id == candidate) {
            return candidate;
        }
    }
    unreachable!("u32 suffix space exhausted")
}

pub(super) fn write_local_profile_source(
    dirs: &AppDirs,
    id: &str,
    src: &Path,
) -> std::io::Result<()> {
    let encoded = src.to_string_lossy();
    atomic_write_private(&dirs.profile_source_path(id), encoded.as_bytes())
}

pub(super) fn read_local_profile_source(dirs: &AppDirs, id: &str) -> Option<PathBuf> {
    let raw = std::fs::read_to_string(dirs.profile_source_path(id)).ok()?;
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return None;
    }
    Some(PathBuf::from(trimmed))
}

/// Redacts local app-support paths from `meow -t` validation output before surfacing it in UI toasts.
pub(super) fn sanitize_validation_error(err: &str, dirs: &AppDirs) -> String {
    const MAX_CHARS: usize = 240;
    let candidate = dirs.root.join("config.candidate.yaml");
    let mut cleaned = err
        .replace(candidate.to_string_lossy().as_ref(), "config.yaml")
        .replace(dirs.root.to_string_lossy().as_ref(), "<app-data>");
    cleaned = cleaned.trim().to_string();
    if cleaned.chars().count() > MAX_CHARS {
        let truncated: String = cleaned.chars().take(MAX_CHARS).collect();
        format!("{truncated}…")
    } else {
        cleaned
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LocalSyncTrigger {
    ReloadConfig,
    RefreshCard,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn sync_local_profile_from_source<H: HelperServiceInstaller + 'static>(
    id: &str,
    trigger: LocalSyncTrigger,
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &mut AppSettings,
    active_port: Port,
    mode: OutboundMode,
    machine: &CoreMachine,
    helper: &mut HelperBridge<H>,
    client: &Option<CoreClient>,
    visibility: UiVisibility,
    emit: &Arc<Emitter>,
) -> bool {
    let file_label = settings
        .subscriptions
        .iter()
        .find(|s| s.id == id)
        .map(|s| s.source_label.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "profile.yaml".into());

    let Some(src_path) = read_local_profile_source(dirs, id) else {
        warn!(
            subscription_id = %id,
            source_label = %file_label,
            "local profile has no recorded source path; keeping existing copy"
        );
        match trigger {
            LocalSyncTrigger::RefreshCard => emit.toast(
                ToastLevel::Error,
                "该本地配置未关联外部源文件",
                Some("仅通过本地 YAML 文件导入的配置支持从源文件同步更新；当前副本继续生效。".into()),
            ),
            LocalSyncTrigger::ReloadConfig => emit.toast(
                ToastLevel::Error,
                "未找到本地源文件记录（已保留旧配置）",
                Some(format!(
                    "无法定位「{file_label}」的源文件路径，当前代理与旧副本继续生效；如需重新关联请重新导入。"
                )),
            ),
        }
        return false;
    };

    let raw_body = match std::fs::read_to_string(&src_path) {
        Ok(body) => body,
        Err(err) => {
            warn!(
                subscription_id = %id,
                source_label = %file_label,
                error_kind = ?err.kind(),
                "failed to read local profile source; keeping existing copy"
            );
            let (title, detail) = match err.kind() {
                std::io::ErrorKind::NotFound => (
                    "本地源文件不存在（已保留旧配置）",
                    format!(
                        "未找到源文件「{file_label}」（可能已被移动或删除），当前代理与旧副本继续生效。"
                    ),
                ),
                std::io::ErrorKind::PermissionDenied => (
                    "无权限读取本地源文件（已保留旧配置）",
                    format!(
                        "无权读取源文件「{file_label}」，请检查文件权限；当前代理与旧副本继续生效。"
                    ),
                ),
                _ => (
                    "读取本地源文件失败（已保留旧配置）",
                    format!("读取源文件「{file_label}」失败，当前代理与旧副本继续生效。"),
                ),
            };
            emit.toast(ToastLevel::Error, title, Some(detail));
            return false;
        }
    };

    let Ok((normalized, node_count)) = normalize_profile_content(&raw_body) else {
        warn!(
            subscription_id = %id,
            source_label = %file_label,
            "local profile source format unsupported; keeping existing copy"
        );
        emit.toast(
            ToastLevel::Error,
            "本地配置格式不受支持（已保留旧配置）",
            Some(format!(
                "源文件「{file_label}」不是有效的 Clash / mihomo YAML 或节点链接，已保留旧副本生效。"
            )),
        );
        return false;
    };

    if let Err(err) = validate_candidate_profile(
        dirs,
        store,
        settings,
        active_port,
        mode,
        &normalized,
        settings.rule_overlay_for(Some(id)),
    )
    .await
    {
        warn!(
            subscription_id = %id,
            source_label = %file_label,
            "local profile source failed core validation; keeping existing copy"
        );
        let sanitized = sanitize_validation_error(&err, dirs);
        emit.toast_formatted_error(
            "本地配置校验失败（已保留旧配置）",
            format_text_error("新配置未能通过内核校验，已保留旧副本继续生效。", &sanitized),
        );
        return false;
    }

    let mut next = settings.clone();
    let Some(sub) = next.subscriptions.iter_mut().find(|s| s.id == id) else {
        return false;
    };
    sub.node_count = node_count;
    sub.has_local_source = true;
    sub.mark_updated("刚刚同步", unix_now());
    if !commit_profile_refresh(
        id,
        &normalized,
        next,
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
    )
    .await
    {
        return false;
    }
    let title = match trigger {
        LocalSyncTrigger::ReloadConfig => {
            format!("已从本地源文件重新载入配置（{node_count} 个节点）")
        }
        LocalSyncTrigger::RefreshCard => format!("本地配置已同步更新（{node_count} 个节点）"),
    };
    emit.toast(ToastLevel::Success, title, None);
    true
}

pub(super) struct ProfileValidationCtx<'a> {
    pub(super) dirs: &'a AppDirs,
    pub(super) store: &'a CoreStore,
    pub(super) settings: &'a AppSettings,
    pub(super) active_port: Port,
    pub(super) mode: OutboundMode,
    pub(super) overlay: Option<&'a RuleOverlay>,
    pub(super) emit: &'a Emitter,
}

pub(super) async fn read_and_validate_local_profile(
    raw_path: &str,
    ctx: ProfileValidationCtx<'_>,
    validation_fail_title: &str,
) -> Result<(PathBuf, String, String, usize), String> {
    let src = resolve_local_source_path(raw_path);
    let file_name = local_file_label(&src);
    let raw_body = std::fs::read_to_string(&src).map_err(|err| {
        warn!(
            source_label = %file_name,
            error_kind = ?err.kind(),
            "failed to read local profile"
        );
        let (title, summary) = match err.kind() {
            std::io::ErrorKind::NotFound => (
                "本地配置文件不存在",
                format!("未找到配置文件「{file_name}」，请检查路径后重试。"),
            ),
            std::io::ErrorKind::PermissionDenied => (
                "无权限读取本地配置文件",
                format!("无权读取配置文件「{file_name}」，请检查文件权限。"),
            ),
            _ => (
                "无法读取本地配置文件",
                format!("无法读取配置文件「{file_name}」，请确认文件格式与权限。"),
            ),
        };
        ctx.emit.toast(ToastLevel::Error, title, Some(summary));
        title.to_string()
    })?;
    let (normalized, node_count) = normalize_profile_content(&raw_body).map_err(|e| {
        warn!(
            source_label = %file_name,
            "local profile format unsupported"
        );
        ctx.emit.toast_formatted_error(
            "配置文件格式不受支持",
            FormattedError::with_detail(
                format!("文件「{file_name}」不是有效的 Clash / mihomo YAML 或节点链接。"),
                e.diagnostic_detail(),
            ),
        );
        "配置文件格式不受支持，仅支持 Clash / mihomo YAML 或节点链接".to_string()
    })?;
    if let Err(err) = validate_candidate_profile(
        ctx.dirs,
        ctx.store,
        ctx.settings,
        ctx.active_port,
        ctx.mode,
        &normalized,
        ctx.overlay,
    )
    .await
    {
        let sanitized = sanitize_validation_error(&err, ctx.dirs);
        let formatted = format_text_error(
            "本地配置校验失败，请检查 YAML 配置内容是否正确。",
            &sanitized,
        );
        let inline_err = formatted.summary.clone();
        ctx.emit
            .toast_formatted_error(validation_fail_title, formatted);
        return Err(inline_err);
    }
    Ok((src, file_name, normalized, node_count))
}

pub(super) async fn parse_and_validate_proxy_links(
    content: &str,
    ctx: ProfileValidationCtx<'_>,
    validation_fail_title: &str,
) -> Result<(String, usize), String> {
    let (normalized, node_count) = normalize_profile_content(content).map_err(|e| {
        let formatted = FormattedError::with_detail(
            "无法解析剪贴板内容，支持 ss / trojan / vless / vmess / hysteria2 / anytls 链接或 Clash YAML。",
            e.diagnostic_detail(),
        );
        ctx.emit.toast_formatted_error("无法解析代理链接", formatted);
        "剪贴板内容无法解析为节点或 Clash 配置".to_string()
    })?;
    if let Err(err) = validate_candidate_profile(
        ctx.dirs,
        ctx.store,
        ctx.settings,
        ctx.active_port,
        ctx.mode,
        &normalized,
        ctx.overlay,
    )
    .await
    {
        let sanitized = sanitize_validation_error(&err, ctx.dirs);
        let formatted = format_text_error(
            "节点配置校验失败，请检查导入的节点参数是否正确。",
            &sanitized,
        );
        let inline_err = formatted.summary.clone();
        ctx.emit
            .toast_formatted_error(validation_fail_title, formatted);
        return Err(inline_err);
    }
    Ok((normalized, node_count))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn commit_profile_refresh<H: HelperServiceInstaller + 'static>(
    id: &str,
    body: &str,
    next: AppSettings,
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &mut AppSettings,
    active_port: Port,
    mode: OutboundMode,
    machine: &CoreMachine,
    helper: &mut HelperBridge<H>,
    client: &Option<CoreClient>,
    visibility: UiVisibility,
    emit: &Arc<Emitter>,
) -> bool {
    let path = dirs.profile_path(id);
    let previous = match std::fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            emit.toast_formatted_error("读取原订阅失败", format_io_error("读取订阅文件", &err));
            return false;
        }
    };
    if let Err(err) = atomic_write_private(&path, body.as_bytes()) {
        emit.toast_formatted_error("写入订阅文件失败", format_io_error("写入订阅文件", &err));
        return false;
    }

    let is_active = settings.active_subscription_id.as_deref() == Some(id);
    let committed = if is_active {
        apply_settings_change(
            dirs,
            store,
            &next,
            active_port,
            mode,
            machine,
            helper,
            client,
            visibility.with_tray(),
            emit,
        )
        .await
    } else {
        save_or_notify(dirs, &next, emit)
    };
    if committed {
        *settings = next;
    } else {
        let restored = match previous {
            Some(bytes) => atomic_write_private(&path, &bytes),
            None => std::fs::remove_file(&path),
        };
        if let Err(err) = restored {
            emit.toast_formatted_error("恢复原订阅失败", format_io_error("恢复订阅文件", &err));
        }
    }
    if !is_active || !committed {
        emit.send(BackendEvent::Settings(Box::new(settings.clone())));
    }
    emit.send(BackendEvent::Subscriptions(
        settings.subscriptions.clone(),
        settings.active_subscription_id.clone(),
    ));
    committed
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DelayTestOrigin {
    Manual,
    Auto,
}

pub(super) fn spawn_group_delay_test(
    client: Option<&CoreClient>,
    delay_cancel: &mut Option<CancellationToken>,
    emit: &Arc<Emitter>,
    group: String,
    origin: DelayTestOrigin,
) {
    // Latest-wins cancellation for repeated speed-test requests.
    if let Some(prev) = delay_cancel.take() {
        prev.cancel();
    }
    let token = CancellationToken::new();
    *delay_cancel = Some(token.clone());
    if let Some(c) = client.cloned() {
        let emit_c = Arc::clone(emit);
        tokio::spawn(async move {
            emit_c.send(BackendEvent::GroupDelayTesting {
                group: group.clone(),
                testing: true,
            });
            tokio::select! {
                _ = token.cancelled() => {}
                res = c.group_delay(&group, DELAY_TEST_URL, DELAY_TIMEOUT_MS) => {
                    if let Err(e) = res && origin == DelayTestOrigin::Manual {
                        emit_c.toast_formatted_error("测速失败", format_client_error(&e));
                    }
                    if let Ok(proxies) = c.proxies().await {
                        emit_c.send(BackendEvent::Proxies(proxies));
                    }
                }
            }
            emit_c.send(BackendEvent::GroupDelayTesting {
                group,
                testing: false,
            });
        });
    }
}

pub(super) fn remove_import_credential(keychain: &impl CredentialStore, id: &str, emit: &Emitter) {
    if let Err(err) = keychain.delete(&format!("subscription:{id}")) {
        emit.toast_formatted_error("清理订阅钥匙串记录失败", format_keychain_error(&err));
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn commit_new_subscription<H: HelperServiceInstaller + 'static>(
    meta: SubscriptionMeta,
    activate: bool,
    accounting: &mut TrafficAccountingRuntime,
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &mut AppSettings,
    active_port: Port,
    mode: OutboundMode,
    machine: &CoreMachine,
    helper: &mut HelperBridge<H>,
    client: &Option<CoreClient>,
    delay_cancel: &mut Option<CancellationToken>,
    visibility: UiVisibility,
    emit: &Arc<Emitter>,
) -> bool {
    let id = meta.id.clone();
    let count = meta.node_count;
    let mut next = settings.clone();
    next.subscriptions.push(meta);
    let committed = if activate {
        next.active_subscription_id = Some(id.clone());
        apply_settings_change_inner(
            dirs,
            store,
            &next,
            active_port,
            mode,
            machine,
            helper,
            client,
            visibility,
            emit,
            Some((accounting, settings)),
        )
        .await
    } else if save_or_notify(dirs, &next, emit) {
        emit.send(BackendEvent::Settings(Box::new(next.clone())));
        Some(None)
    } else {
        None
    };
    if let Some(proxies) = committed {
        *settings = next;
        emit.send(BackendEvent::Subscriptions(
            settings.subscriptions.clone(),
            settings.active_subscription_id.clone(),
        ));
        emit.send(BackendEvent::SubscriptionImportFinished {
            ok: true,
            error: None,
        });
        emit.toast(
            ToastLevel::Success,
            if activate {
                format!("订阅已导入并启用（{count} 个节点）")
            } else {
                format!("订阅已导入（{count} 个节点）")
            },
            None,
        );
        // Automatically run a latency test on the primary strategy group once nodes are loaded.
        if let Some(snap) = proxies
            && snap.leaf_node_count() > 0
            && let Some(first_group) = snap.visible_groups().first().map(|g| g.name.clone())
        {
            spawn_group_delay_test(
                client.as_ref(),
                delay_cancel,
                emit,
                first_group,
                DelayTestOrigin::Auto,
            );
        }
        true
    } else {
        let _ = std::fs::remove_file(dirs.profile_path(&id));
        let _ = std::fs::remove_file(dirs.profile_source_path(&id));
        emit.send(BackendEvent::Settings(Box::new(settings.clone())));
        emit.send(BackendEvent::Subscriptions(
            settings.subscriptions.clone(),
            settings.active_subscription_id.clone(),
        ));
        emit.send(BackendEvent::SubscriptionImportFinished {
            ok: false,
            error: Some("应用订阅配置失败".into()),
        });
        false
    }
}

async fn validate_download(
    shutdown: &CancellationToken,
    dirs: &AppDirs,
    validation: impl std::future::Future<Output = Result<(), String>>,
) -> Option<Result<(), String>> {
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => {
            let _ = std::fs::remove_file(dirs.root.join("config.candidate.yaml"));
            None
        },
        result = validation => Some(result),
    }
}

pub(super) async fn validate_candidate_profile(
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    active_port: Port,
    mode: OutboundMode,
    profile_yaml: &str,
    candidate_overlay: Option<&RuleOverlay>,
) -> Result<(), String> {
    let binary = store.resolve_binary().map_err(|e| e.to_string())?;
    let eff = effective_settings(settings, active_port);
    let yaml =
        build_runtime_config_with_overlay(&eff, mode, false, Some(profile_yaml), candidate_overlay)
            .map_err(|e| e.to_string())?;
    let candidate_path = dirs.root.join("config.candidate.yaml");
    atomic_write_private(&candidate_path, yaml.as_bytes()).map_err(|e| e.to_string())?;
    let check = validate_config(&binary, &dirs.home_dir, &candidate_path).await;
    let _ = std::fs::remove_file(&candidate_path);
    check.map_err(|e| e.to_string())
}

pub(super) fn degrade_subscription_usage_to_local(
    subscription_id: &str,
    reason: &str,
    settings: &mut AppSettings,
    accounting: &mut TrafficAccountingRuntime,
    now_unix: u64,
    dirs: &AppDirs,
    emit: &Emitter,
) -> bool {
    if !edit_settings(dirs, settings, emit, |next| {
        prepare_local_usage(subscription_id, reason, next);
    }) {
        return false;
    }
    apply_local_usage(subscription_id, settings, accounting, now_unix);
    emit.send(BackendEvent::Subscriptions(
        settings.subscriptions.clone(),
        settings.active_subscription_id.clone(),
    ));
    emit_traffic_accounting(accounting, true, true, settings, emit);
    true
}

fn prepare_local_usage(subscription_id: &str, reason: &str, settings: &mut AppSettings) {
    let Some(sub) = settings
        .subscriptions
        .iter_mut()
        .find(|s| s.id == subscription_id)
    else {
        return;
    };
    sub.usage_sync_error = Some(reason.to_string());
    let last_total = sub.total_bytes.filter(|&total| total > 0);
    let cfg = settings.usage_estimate_mut(Some(subscription_id));
    if cfg.quota_bytes.is_none() {
        cfg.quota_bytes = last_total;
    }
}

fn apply_local_usage(
    subscription_id: &str,
    settings: &AppSettings,
    accounting: &mut TrafficAccountingRuntime,
    now_unix: u64,
) {
    let Some(sub) = settings
        .subscriptions
        .iter()
        .find(|s| s.id == subscription_id)
    else {
        return;
    };
    let cfg = settings.usage_estimate_for(Some(subscription_id));
    let reset_day = cfg.reset_day;
    accounting.configure_subscription(subscription_id, cfg.to_ledger_config(), now_unix);

    if !accounting.has_current_cycle_anchor(subscription_id, reset_day, now_unix)
        && let Some(used) = sub.used_bytes
    {
        let current_cycle = meowoo_model::billing_cycle_key_utc(now_unix, reset_day);
        let in_current_cycle = sub
            .userinfo_synced_at_unix
            .is_none_or(|ts| meowoo_model::billing_cycle_key_utc(ts, reset_day) == current_cycle);
        if in_current_cycle {
            accounting.calibrate_subscription(subscription_id, used, now_unix);
        }
    }
}
