use super::*;

use std::io::Read as _;

use meowoo_core_manager::{
    ConfigGenError, SubscriptionFetchResult, config_gen::SubscriptionUserInfo,
};
use meowoo_model::{SubscriptionPreview, SubscriptionSourceInputKind as InputKind};
use tokio::task::{AbortHandle, Id, JoinSet};

enum ImportSource {
    Remote(String, SubscriptionUserInfo),
    File(PathBuf),
    Inline,
}

struct PreparedImport {
    source: ImportSource,
    preview: SubscriptionPreview,
    body: String,
}

impl PreparedImport {
    fn local(kind: InputKind, path: Option<PathBuf>, body: String, node_count: usize) -> Self {
        let (source, source_label, suggested_name) = if let Some(path) = path {
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("本地配置")
                .to_owned();
            let label = local_file_label(&path);
            (ImportSource::File(path), label, name)
        } else {
            let label = if kind == InputKind::Yaml {
                "YAML 配置"
            } else {
                "节点分享链接"
            };
            let name = (node_count == 1)
                .then(|| meowoo_core_manager::config_gen::single_node_name(&body))
                .flatten()
                .unwrap_or_else(|| format!("{label} · {node_count} 个节点"));
            (ImportSource::Inline, label.to_owned(), name)
        };
        Self {
            source,
            body,
            preview: SubscriptionPreview {
                kind,
                source_label,
                suggested_name,
                node_count,
            },
        }
    }

    fn remote(url: String, result: SubscriptionFetchResult) -> Self {
        let source_label = redact_subscription_url(&url);
        let suggested_name = source_label
            .split_once("://")
            .map_or("远程订阅", |(_, host)| host)
            .to_owned();
        Self {
            source: ImportSource::Remote(url, result.userinfo),
            preview: SubscriptionPreview {
                kind: InputKind::RemoteUrl,
                source_label,
                suggested_name,
                node_count: result.node_count,
            },
            body: result.body,
        }
    }
}

pub(super) const MAX_LOCAL_PROFILE_BYTES: u64 = 16 * 1024 * 1024;

impl Emitter {
    fn import_error(&self, title: &str, formatted: FormattedError) -> String {
        let summary = formatted.summary.clone();
        self.toast_formatted_error(title, formatted);
        summary
    }

    fn subscription_edit_error(&self, id: String, title: &str, error: FormattedError) {
        let summary = error.summary.clone();
        self.toast_formatted_error(title, error);
        self.send(BackendEvent::SubscriptionEditFinished {
            id,
            ok: false,
            error: Some(summary),
        });
    }
}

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
    Preview(u64),
    Refresh(String),
    Edit(String),
    Usage(String),
}

pub(super) struct CompletedDownload {
    pub(super) download: Download,
    preview_id: Option<u64>,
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
    prepared: Option<(u64, PreparedImport)>,
    pub(super) shutdown: CancellationToken,
    limit: Arc<tokio::sync::Semaphore>,
}

impl Default for SubscriptionJobs {
    fn default() -> Self {
        Self::with_shutdown(CancellationToken::new())
    }
}

impl SubscriptionJobs {
    pub(super) fn with_shutdown(shutdown: CancellationToken) -> Self {
        Self {
            tasks: JoinSet::new(),
            active: Default::default(),
            latest_import: None,
            prepared: None,
            shutdown,
            limit: Arc::new(tokio::sync::Semaphore::new(4)),
        }
    }

    pub(super) fn discard_preview(&mut self, id: Option<u64>) {
        if self
            .prepared
            .as_ref()
            .is_some_and(|(key, _)| id.is_none_or(|id| id == *key))
        {
            self.prepared = None;
        }
        self.active.retain(|_, task| {
            if let SubscriptionRequest::Preview(key) = task.operation
                && id.is_none_or(|id| id == key)
            {
                task.handle.abort();
                return false;
            }
            true
        });
    }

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
            SubscriptionRequest::Preview(_)
            | SubscriptionRequest::Edit(_)
            | SubscriptionRequest::Usage(_) => true,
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
                preview_id: match task.operation {
                    SubscriptionRequest::Preview(id) => Some(id),
                    _ => None,
                },
                activate,
                update_usage: task.update_usage,
                shutdown: self.shutdown.clone(),
            }),
            Err(err) => {
                match task.operation {
                    SubscriptionRequest::Preview(request_id) => {
                        emit.send(BackendEvent::SubscriptionPreview {
                            request_id,
                            result: Err("订阅请求异常中断".into()),
                        });
                    }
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

pub(super) struct ActiveDelayTest {
    group: String,
    origin: DelayTestOrigin,
    token: CancellationToken,
}

impl ActiveDelayTest {
    pub(super) fn cancel_chain(active: &mut Option<Self>, emit: &Emitter) {
        if active
            .as_ref()
            .is_some_and(|test| test.origin == DelayTestOrigin::Chain)
            && let Some(test) = active.take()
        {
            test.token.cancel();
            emit.send(BackendEvent::GroupDelayTesting {
                group: test.group,
                testing: false,
            });
        }
    }

    pub(super) fn cancel(self) {
        self.token.cancel();
    }
}

pub(super) async fn read_local_profile_bounded(
    path: PathBuf,
    max_bytes: u64,
) -> std::io::Result<String> {
    tokio::task::spawn_blocking(move || read_local_profile_bounded_sync(&path, max_bytes))
        .await
        .map_err(|err| std::io::Error::other(format!("profile read task failed: {err}")))?
}

fn read_local_profile_bounded_sync(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    use rustix::fs::{Mode, OFlags, open};
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
    let file = std::fs::File::from(open(path, flags, Mode::empty())?);
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "local profile must be a regular file",
        ));
    }
    if meta.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("local profile exceeds maximum allowed size of {max_bytes} bytes"),
        ));
    }
    let mut buf = Vec::with_capacity(meta.len().min(max_bytes) as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("local profile exceeds maximum allowed size of {max_bytes} bytes"),
        ));
    }
    String::from_utf8(buf).map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

impl<
    B: SystemProxyBackend + 'static,
    H: HelperServiceInstaller + 'static,
    K: CredentialStore + 'static,
> BackendRuntime<B, H, K>
{
    pub(super) async fn start_import(
        &mut self,
        kind: InputKind,
        source: String,
        name: String,
        preview_id: Option<u64>,
    ) {
        let prepared = match kind {
            InputKind::RemoteUrl => match SubscriptionFetcher::new() {
                Ok(fetcher) => {
                    let job = preview_id
                        .map_or(SubscriptionRequest::Import, SubscriptionRequest::Preview);
                    self.subscriptions.start(job, async move {
                        let result = fetcher.fetch(&source).await;
                        Download::Import {
                            name,
                            url: source,
                            result,
                        }
                    });
                    return;
                }
                Err(err) => Err(self
                    .emit
                    .import_error("初始化下载器失败", format_config_gen_error(&err))),
            },
            InputKind::LocalPath => self
                .read_and_validate_local_profile(&source, None, "本地配置校验失败（未保存）")
                .await
                .map(|(src, _, body, count)| PreparedImport::local(kind, Some(src), body, count)),
            InputKind::ProxyLinks | InputKind::Yaml => self
                .parse_and_validate_proxy_links(&source, None, "配置校验失败（未保存）")
                .await
                .map(|(body, count)| PreparedImport::local(kind, None, body, count)),
        };
        self.deliver_import(prepared, preview_id, &name, true).await;
    }

    async fn deliver_import(
        &mut self,
        prepared: Result<PreparedImport, String>,
        preview_id: Option<u64>,
        name: &str,
        activate: bool,
    ) {
        if let Some(request_id) = preview_id {
            let result = prepared.map(|import| {
                let preview = import.preview.clone();
                self.subscriptions.prepared = Some((request_id, import));
                preview
            });
            self.emit
                .send(BackendEvent::SubscriptionPreview { request_id, result });
            return;
        }
        let result = match prepared {
            Ok(import) => self.persist_import(&import, name, activate).await,
            Err(err) => Err(err),
        };
        self.emit.send(BackendEvent::SubscriptionImportFinished {
            ok: result.is_ok(),
            error: result.err(),
        });
    }

    pub(super) async fn confirm_import(&mut self, request_id: u64, name: &str, activate: bool) {
        let Some((_, import)) = self
            .subscriptions
            .prepared
            .take_if(|(id, _)| *id == request_id)
        else {
            self.emit.send(BackendEvent::SubscriptionImportResult {
                request_id,
                result: Err("预览已失效，请重新预览后再导入。".into()),
            });
            return;
        };
        let result = self.persist_import(&import, name, activate).await;
        if result.is_err() {
            self.subscriptions.prepared = Some((request_id, import));
        }
        self.emit
            .send(BackendEvent::SubscriptionImportResult { request_id, result });
    }

    async fn persist_import(
        &mut self,
        import: &PreparedImport,
        name: &str,
        activate: bool,
    ) -> Result<String, String> {
        let preview = &import.preview;
        let name = if name.trim().is_empty() {
            &preview.suggested_name
        } else {
            name.trim()
        };
        if meowoo_model::settings::subscription_name_contains_source(name) {
            return Err("请使用不含链接或配置的订阅名称。".into());
        }
        let prefix = match import.source {
            ImportSource::Remote(..) => "sub",
            ImportSource::File(_) => "local",
            ImportSource::Inline => "links",
        };
        let id = next_subscription_id(prefix, &self.settings.subscriptions);
        let path = self.dirs.profile_path(&id);
        let now = unix_now();
        let mut meta = SubscriptionMeta {
            id: id.clone(),
            name: self.settings.unique_subscription_name(name),
            kind: SubscriptionKind::LocalFile,
            source_label: preview.source_label.clone(),
            node_count: preview.node_count,
            updated_label: Some("刚刚导入".into()),
            updated_at_unix: Some(now),
            ..Default::default()
        };
        if let ImportSource::Remote(url, info) = &import.source {
            meowoo_platform::keychain::store_async(
                Arc::clone(&self.keychain),
                format!("subscription:{id}"),
                url.clone(),
            )
            .await
            .map_err(|err| {
                self.emit
                    .import_error("写入系统钥匙串失败", format_keychain_error(&err))
            })?;
            meta.kind = SubscriptionKind::Remote;
            meta.used_bytes = info.used_bytes;
            meta.total_bytes = info.total_bytes;
            meta.expire_date = info.expire_unix.and_then(format_unix_date_utc);
            meta.userinfo_synced_at_unix = info.used_bytes.map(|_| now);
            meta.updated_label = Some("刚刚更新".into());
        }
        if let Err(err) = atomic_write_private(&path, import.body.as_bytes()) {
            if meta.kind == SubscriptionKind::Remote {
                remove_import_credential(&self.keychain, &id, &self.emit).await;
            }
            return Err(self
                .emit
                .import_error("保存订阅失败", format_io_error("保存订阅文件", &err)));
        }
        if let ImportSource::File(src) = &import.source {
            if let Err(err) = write_local_profile_source(&self.dirs, &id, src) {
                let _ = std::fs::remove_file(path);
                return Err(self.emit.import_error(
                    "记录本地源文件路径失败",
                    format_io_error("记录本地源文件路径", &err),
                ));
            }
            meta.has_local_source = true;
        }
        let remote = meta.kind == SubscriptionKind::Remote;
        let used = meta.used_bytes;
        if !self.commit_new_subscription(meta, activate).await {
            if remote {
                remove_import_credential(&self.keychain, &id, &self.emit).await;
            }
            return Err("保存或应用订阅失败，请检查后重试。".into());
        }
        if activate {
            self.subscriptions.preserve_selection();
        }
        if let Some(used) = used {
            let reset_day = self.accounting.effective_reset_day(&id, &self.settings);
            self.accounting
                .anchor_provider_subscription(&id, used, reset_day, now);
        }
        emit_traffic_accounting(
            &mut self.accounting,
            self.streams.is_main_visible(),
            remote,
            &self.settings,
            &self.emit,
        );
        Ok(id)
    }

    pub(super) async fn finish_subscription(&mut self, completed: CompletedDownload) {
        let CompletedDownload {
            download,
            preview_id,
            activate,
            update_usage,
            shutdown,
        } = completed;
        match download {
            Download::Import { name, url, result } => {
                let prepared = match result {
                    Ok(res) => {
                        let Some(validation) = validate_download(
                            &shutdown,
                            &self.dirs,
                            validate_candidate_profile(
                                &self.dirs,
                                &self.store,
                                &self.settings,
                                self.active_port,
                                self.mode,
                                &res.body,
                                None,
                                &self.system_hosts,
                            ),
                        )
                        .await
                        else {
                            return;
                        };
                        validation.map(|()| PreparedImport::remote(url, res)).map_err(|_| {
                            self.emit.import_error("订阅配置校验失败（未保存）", FormattedError::summary_only(
                                "订阅配置校验失败，请确认格式为有效的 Clash / mihomo 配置。"
                            ))
                        })
                    }
                    Err(e) => Err(self
                        .emit
                        .import_error("下载订阅失败", format_config_gen_error(&e))),
                };
                self.deliver_import(prepared, preview_id, &name, activate)
                    .await;
            }
            Download::Refresh { id, result } => {
                if !self
                    .settings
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
                            &self.dirs,
                            validate_candidate_profile(
                                &self.dirs,
                                &self.store,
                                &self.settings,
                                self.active_port,
                                self.mode,
                                &res.body,
                                Some(&id),
                                &self.system_hosts,
                            ),
                        )
                        .await
                        else {
                            return;
                        };
                        if let Err(err) = validation {
                            let sanitized = sanitize_validation_error(&err, &self.dirs);
                            self.emit.toast_formatted_error(
                                "新订阅内容校验失败（已保留旧版）",
                                format_text_error(
                                    "新拉取的订阅配置校验未通过，已继续保留原配置。",
                                    &sanitized,
                                ),
                            );
                            return;
                        }
                        if self.machine.has_live_core()
                            && let Some(c) = self.client.as_ref()
                        {
                            let _ = self
                                .accounting
                                .sample_from_client(
                                    c,
                                    self.mode,
                                    &self.settings,
                                    unix_now(),
                                    ACCOUNTING_RPC_TIMEOUT,
                                )
                                .await;
                        }
                        let now = unix_now();
                        let mut next = self.settings.clone();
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
                        if !self.commit_profile_refresh(&id, &res.body, next).await {
                            return;
                        }
                        if let Some(used_bytes) = res.userinfo.used_bytes.filter(|_| update_usage) {
                            let reset_day =
                                self.accounting.effective_reset_day(&id, &self.settings);
                            self.accounting
                                .anchor_provider_subscription(&id, used_bytes, reset_day, now);
                        } else if update_usage && had_prev_provider_usage {
                            apply_local_usage(&id, &self.settings, &mut self.accounting, now);
                        }
                        emit_traffic_accounting(
                            &mut self.accounting,
                            self.streams.is_main_visible(),
                            true,
                            &self.settings,
                            &self.emit,
                        );
                        self.emit.toast(ToastLevel::Success, "订阅已更新", None);
                    }
                    Err(e) => self
                        .emit
                        .toast_formatted_error("更新订阅失败", format_config_gen_error(&e)),
                }
            }
            Download::Edit {
                id,
                name,
                url,
                result,
            } => {
                let Some(existing) = self
                    .settings
                    .subscriptions
                    .iter()
                    .find(|s| s.id == id)
                    .cloned()
                else {
                    self.emit.send(BackendEvent::SubscriptionEditFinished {
                        id,
                        ok: false,
                        error: Some("未找到对应订阅".into()),
                    });
                    return;
                };
                let res = match result {
                    Ok(r) => r,
                    Err(e) => {
                        self.emit.subscription_edit_error(
                            id,
                            "下载订阅失败",
                            format_config_gen_error(&e),
                        );
                        return;
                    }
                };
                let Some(validation) = validate_download(
                    &shutdown,
                    &self.dirs,
                    validate_candidate_profile(
                        &self.dirs,
                        &self.store,
                        &self.settings,
                        self.active_port,
                        self.mode,
                        &res.body,
                        Some(&id),
                        &self.system_hosts,
                    ),
                )
                .await
                else {
                    return;
                };
                if let Err(err) = validation {
                    let sanitized = sanitize_validation_error(&err, &self.dirs);
                    let formatted = format_text_error(
                        "订阅配置校验失败，请确认格式为有效的 Clash / mihomo 配置。",
                        &sanitized,
                    );
                    self.emit.subscription_edit_error(
                        id,
                        "订阅配置校验失败（已保留原订阅）",
                        formatted,
                    );
                    return;
                }
                if !self.settings.subscriptions.iter().any(|s| s.id == id) {
                    self.emit.send(BackendEvent::SubscriptionEditFinished {
                        id,
                        ok: false,
                        error: Some("未找到对应订阅".into()),
                    });
                    return;
                }
                if self.machine.has_live_core()
                    && let Some(c) = self.client.as_ref()
                {
                    let _ = self
                        .accounting
                        .sample_from_client(
                            c,
                            self.mode,
                            &self.settings,
                            unix_now(),
                            ACCOUNTING_RPC_TIMEOUT,
                        )
                        .await;
                }
                let prev_was_remote = existing.kind == SubscriptionKind::Remote;
                let account = format!("subscription:{id}");
                let prev_keychain = if prev_was_remote {
                    match meowoo_platform::keychain::load_async(
                        Arc::clone(&self.keychain),
                        account.clone(),
                    )
                    .await
                    {
                        Ok(previous) => previous,
                        Err(err) => {
                            self.emit.subscription_edit_error(
                                id,
                                "读取系统钥匙串失败",
                                format_keychain_error(&err),
                            );
                            return;
                        }
                    }
                } else {
                    None
                };
                let source_label = redact_subscription_url(&url);
                if let Err(e) = meowoo_platform::keychain::store_async(
                    Arc::clone(&self.keychain),
                    account.clone(),
                    url,
                )
                .await
                {
                    self.emit.subscription_edit_error(
                        id,
                        "写入系统钥匙串失败",
                        format_keychain_error(&e),
                    );
                    return;
                }
                let now = unix_now();
                let mut next = self.settings.clone();
                let Some(sub) = next.subscriptions.iter_mut().find(|s| s.id == id) else {
                    return;
                };
                sub.name = name;
                sub.kind = SubscriptionKind::Remote;
                sub.source_label = source_label;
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
                if !self.commit_profile_refresh(&id, &res.body, next).await {
                    let rollback = match prev_keychain {
                        Some(old_url) => {
                            meowoo_platform::keychain::store_async(
                                Arc::clone(&self.keychain),
                                account,
                                old_url,
                            )
                            .await
                        }
                        None => {
                            meowoo_platform::keychain::delete_async(
                                Arc::clone(&self.keychain),
                                account,
                            )
                            .await
                        }
                    };
                    if let Err(err) = rollback {
                        self.emit.subscription_edit_error(
                            id,
                            "恢复原订阅链接失败",
                            FormattedError::with_detail(
                                "订阅未保存，钥匙串中的链接可能已变更。请重新填写原订阅链接。",
                                err.to_string(),
                            ),
                        );
                        return;
                    }
                    self.emit.send(BackendEvent::SubscriptionEditFinished {
                        id,
                        ok: false,
                        error: Some("保存或应用订阅配置失败".into()),
                    });
                    return;
                }
                if !prev_was_remote {
                    let _ = std::fs::remove_file(self.dirs.profile_source_path(&id));
                }
                if let Some(used_bytes) = res.userinfo.used_bytes {
                    let reset_day = self.accounting.effective_reset_day(&id, &self.settings);
                    self.accounting
                        .anchor_provider_subscription(&id, used_bytes, reset_day, now);
                } else {
                    self.accounting.reset_subscription_calibration(&id, now);
                }
                emit_traffic_accounting(
                    &mut self.accounting,
                    self.streams.is_main_visible(),
                    true,
                    &self.settings,
                    &self.emit,
                );
                self.emit.send(BackendEvent::SubscriptionEditFinished {
                    id,
                    ok: true,
                    error: None,
                });
                self.emit.toast(ToastLevel::Success, "订阅已更新", None);
            }
            Download::Usage { id: sub_id, result } => {
                let Some((sub_name, prev_total)) = self
                    .settings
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
                            if self.machine.has_live_core()
                                && let Some(c) = self.client.as_ref()
                            {
                                let _ = self
                                    .accounting
                                    .sample_from_client(
                                        c,
                                        self.mode,
                                        &self.settings,
                                        unix_now(),
                                        ACCOUNTING_RPC_TIMEOUT,
                                    )
                                    .await;
                            }
                            let sync_now = unix_now();
                            if !edit_settings(&self.dirs, &mut self.settings, &self.emit, |next| {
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
                            let reset_day =
                                self.accounting.effective_reset_day(&sub_id, &self.settings);
                            self.accounting.anchor_provider_subscription(
                                &sub_id, used_bytes, reset_day, sync_now,
                            );
                            self.emit.send(BackendEvent::Subscriptions(
                                self.settings.subscriptions.clone(),
                                self.settings.active_subscription_id.clone(),
                            ));
                            emit_traffic_accounting(
                                &mut self.accounting,
                                true,
                                true,
                                &self.settings,
                                &self.emit,
                            );
                            self.emit.toast(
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
                                &mut self.settings,
                                &mut self.accounting,
                                sync_now,
                                &self.dirs,
                                &self.emit,
                            ) {
                                return;
                            }
                            self.emit.toast(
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
                            &mut self.settings,
                            &mut self.accounting,
                            sync_now,
                            &self.dirs,
                            &self.emit,
                        ) {
                            return;
                        }
                        self.emit.toast_formatted_error(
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

    pub(super) async fn sync_local_profile_from_source(
        &mut self,
        id: &str,
        trigger: LocalSyncTrigger,
    ) -> bool {
        let file_label = self
            .settings
            .subscriptions
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.source_label.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "profile.yaml".into());

        let Some(src_path) = read_local_profile_source(&self.dirs, id) else {
            warn!(
                subscription_id = %id,
                source_label = %file_label,
                "local profile has no recorded source path; keeping existing copy"
            );
            match trigger {
                LocalSyncTrigger::RefreshCard => self.emit.toast(
                    ToastLevel::Error,
                    "该本地配置未关联外部源文件",
                    Some(
                        "仅通过本地 YAML 文件导入的配置支持从源文件同步更新；当前副本继续生效。"
                            .into(),
                    ),
                ),
                LocalSyncTrigger::ReloadConfig => self.emit.toast(
                    ToastLevel::Error,
                    "未找到本地源文件记录（已保留旧配置）",
                    Some(format!(
                        "无法定位「{file_label}」的源文件路径，当前代理与旧副本继续生效；如需重新关联请重新导入。"
                    )),
                ),
            }
            return false;
        };

        let raw_body = match read_local_profile_bounded(src_path, MAX_LOCAL_PROFILE_BYTES).await {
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
                    std::io::ErrorKind::InvalidData => (
                        "本地源文件体积过大或编码无效（已保留旧配置）",
                        format!(
                            "源文件「{file_label}」超过 16 MiB 上限或不是有效 UTF-8 文本，当前代理与旧副本继续生效。"
                        ),
                    ),
                    _ => (
                        "读取本地源文件失败（已保留旧配置）",
                        format!("读取源文件「{file_label}」失败，当前代理与旧副本继续生效。"),
                    ),
                };
                self.emit.toast(ToastLevel::Error, title, Some(detail));
                return false;
            }
        };

        let Ok((normalized, node_count)) = normalize_profile_content(&raw_body) else {
            warn!(
                subscription_id = %id,
                source_label = %file_label,
                "local profile source format unsupported; keeping existing copy"
            );
            self.emit.toast(
                ToastLevel::Error,
                "本地配置格式不受支持（已保留旧配置）",
                Some(format!(
                    "源文件「{file_label}」不是有效的 Clash / mihomo YAML 或节点链接，已保留旧副本生效。"
                )),
            );
            return false;
        };

        if let Err(err) = validate_candidate_profile(
            &self.dirs,
            &self.store,
            &self.settings,
            self.active_port,
            self.mode,
            &normalized,
            Some(id),
            &self.system_hosts,
        )
        .await
        {
            warn!(
                subscription_id = %id,
                source_label = %file_label,
                "local profile source failed core validation; keeping existing copy"
            );
            let sanitized = sanitize_validation_error(&err, &self.dirs);
            self.emit.toast_formatted_error(
                "本地配置校验失败（已保留旧配置）",
                format_text_error("新配置未能通过内核校验，已保留旧副本继续生效。", &sanitized),
            );
            return false;
        }

        let mut next = self.settings.clone();
        let Some(sub) = next.subscriptions.iter_mut().find(|s| s.id == id) else {
            return false;
        };
        sub.node_count = node_count;
        sub.has_local_source = true;
        sub.mark_updated("刚刚同步", unix_now());
        if !self.commit_profile_refresh(id, &normalized, next).await {
            return false;
        }
        let title = match trigger {
            LocalSyncTrigger::ReloadConfig => {
                format!("已从本地源文件重新载入配置（{node_count} 个节点）")
            }
            LocalSyncTrigger::RefreshCard => format!("本地配置已同步更新（{node_count} 个节点）"),
        };
        self.emit.toast(ToastLevel::Success, title, None);
        true
    }

    pub(super) async fn read_and_validate_local_profile(
        &self,
        raw_path: &str,
        subscription_id: Option<&str>,
        validation_fail_title: &str,
    ) -> Result<(PathBuf, String, String, usize), String> {
        let src = resolve_local_source_path(raw_path);
        let file_name = local_file_label(&src);
        let raw_body = read_local_profile_bounded(src.clone(), MAX_LOCAL_PROFILE_BYTES)
            .await
            .map_err(|err| {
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
                    std::io::ErrorKind::InvalidData => (
                        "本地配置文件体积过大或编码无效",
                        format!("文件「{file_name}」超过 16 MiB 上限或不是有效 UTF-8 文本。"),
                    ),
                    _ => (
                        "无法读取本地配置文件",
                        format!("无法读取配置文件「{file_name}」，请确认文件格式与权限。"),
                    ),
                };
                self.emit.toast(ToastLevel::Error, title, Some(summary));
                title.to_string()
            })?;
        let (normalized, node_count) = normalize_profile_content(&raw_body).map_err(|e| {
            warn!(
                source_label = %file_name,
                "local profile format unsupported"
            );
            self.emit.toast_formatted_error(
                "配置文件格式不受支持",
                FormattedError::with_detail(
                    format!("文件「{file_name}」不是有效的 Clash / mihomo YAML 或节点链接。"),
                    e.diagnostic_detail(),
                ),
            );
            "配置文件格式不受支持，仅支持 Clash / mihomo YAML 或节点链接".to_string()
        })?;
        if validate_candidate_profile(
            &self.dirs,
            &self.store,
            &self.settings,
            self.active_port,
            self.mode,
            &normalized,
            subscription_id,
            &self.system_hosts,
        )
        .await
        .is_err()
        {
            let formatted =
                FormattedError::summary_only("本地配置校验失败，请检查 YAML 配置内容是否正确。");
            let inline_err = formatted.summary.clone();
            self.emit
                .toast_formatted_error(validation_fail_title, formatted);
            return Err(inline_err);
        }
        Ok((src, file_name, normalized, node_count))
    }

    pub(super) async fn parse_and_validate_proxy_links(
        &self,
        content: &str,
        subscription_id: Option<&str>,
        validation_fail_title: &str,
    ) -> Result<(String, usize), String> {
        let (normalized, node_count) = normalize_profile_content(content).map_err(|e| {
            let formatted = FormattedError::with_detail(
                "无法解析输入内容，支持 ss / trojan / vless / vmess / hysteria2 / anytls 链接或 Clash YAML。",
                e.diagnostic_detail(),
            );
            self.emit
                .toast_formatted_error("无法解析代理链接", formatted);
            "输入内容无法解析为节点或 Clash 配置".to_string()
        })?;
        if validate_candidate_profile(
            &self.dirs,
            &self.store,
            &self.settings,
            self.active_port,
            self.mode,
            &normalized,
            subscription_id,
            &self.system_hosts,
        )
        .await
        .is_err()
        {
            let formatted =
                FormattedError::summary_only("配置校验失败，请检查节点参数或 YAML 配置内容。");
            let inline_err = formatted.summary.clone();
            self.emit
                .toast_formatted_error(validation_fail_title, formatted);
            return Err(inline_err);
        }
        Ok((normalized, node_count))
    }

    pub(super) async fn commit_profile_refresh(
        &mut self,
        id: &str,
        body: &str,
        next: AppSettings,
    ) -> bool {
        let path = self.dirs.profile_path(id);
        let previous = match std::fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                self.emit
                    .toast_formatted_error("读取原订阅失败", format_io_error("读取订阅文件", &err));
                return false;
            }
        };
        if let Err(err) = atomic_write_private(&path, body.as_bytes()) {
            self.emit
                .toast_formatted_error("写入订阅文件失败", format_io_error("写入订阅文件", &err));
            return false;
        }

        let is_active = self.settings.active_subscription_id.as_deref() == Some(id);
        let committed = if is_active {
            self.apply_settings_change(&next, self.streams.visibility().with_tray())
                .await
        } else {
            save_or_notify(&self.dirs, &next, &self.emit)
        };
        if committed {
            self.settings = next;
        } else {
            let restored = match previous {
                Some(bytes) => atomic_write_private(&path, &bytes),
                None => std::fs::remove_file(&path),
            };
            if let Err(err) = restored {
                self.emit
                    .toast_formatted_error("恢复原订阅失败", format_io_error("恢复订阅文件", &err));
            }
        }
        if !is_active || !committed {
            self.emit
                .send(BackendEvent::Settings(Box::new(self.settings.clone())));
        }
        self.emit.send(BackendEvent::Subscriptions(
            self.settings.subscriptions.clone(),
            self.settings.active_subscription_id.clone(),
        ));
        committed
    }

    pub(super) async fn commit_new_subscription(
        &mut self,
        meta: SubscriptionMeta,
        activate: bool,
    ) -> bool {
        let id = meta.id.clone();
        let count = meta.node_count;
        let mut next = self.settings.clone();
        next.subscriptions.push(meta);
        let committed = if activate {
            next.active_subscription_id = Some(id.clone());
            self.apply_settings_change_inner(&next, self.streams.visibility(), true)
                .await
        } else if save_or_notify(&self.dirs, &next, &self.emit) {
            self.emit
                .send(BackendEvent::Settings(Box::new(next.clone())));
            Some(None)
        } else {
            None
        };
        if let Some(proxies) = committed {
            self.settings = next;
            self.emit.send(BackendEvent::Subscriptions(
                self.settings.subscriptions.clone(),
                self.settings.active_subscription_id.clone(),
            ));
            self.emit.toast(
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
                    self.client.as_ref(),
                    &mut self.delay_test,
                    &self.shutdown,
                    &self.emit,
                    first_group,
                    DelayTestOrigin::Auto,
                );
            }
            true
        } else {
            let _ = std::fs::remove_file(self.dirs.profile_path(&id));
            let _ = std::fs::remove_file(self.dirs.profile_source_path(&id));
            self.emit
                .send(BackendEvent::Settings(Box::new(self.settings.clone())));
            self.emit.send(BackendEvent::Subscriptions(
                self.settings.subscriptions.clone(),
                self.settings.active_subscription_id.clone(),
            ));
            false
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DelayTestOrigin {
    Chain,
    Manual,
    Auto,
}

pub(super) fn spawn_group_delay_test(
    client: Option<&CoreClient>,
    active_delay_test: &mut Option<ActiveDelayTest>,
    shutdown: &CancellationToken,
    emit: &Arc<Emitter>,
    group: String,
    origin: DelayTestOrigin,
) {
    // Latest-wins cancellation for repeated speed-test requests.
    if let Some(prev) = active_delay_test.take() {
        prev.token.cancel();
        if prev.group != group {
            emit.send(BackendEvent::GroupDelayTesting {
                group: prev.group,
                testing: false,
            });
        }
    }
    let Some(c) = client.cloned() else {
        emit.send(BackendEvent::GroupDelayTesting {
            group,
            testing: false,
        });
        return;
    };
    let token = shutdown.child_token();
    *active_delay_test = Some(ActiveDelayTest {
        origin,
        group: group.clone(),
        token: token.clone(),
    });
    let emit_c = Arc::clone(emit);
    emit_c.send(BackendEvent::GroupDelayTesting {
        group: group.clone(),
        testing: true,
    });
    tokio::spawn(async move {
        // Never emit `testing: false` on cancellation: if superseded by a newer test for the same
        // group, clearing here would race and wipe out the newer test's spinner.
        let delay_res = tokio::select! {
            biased;
            _ = token.cancelled() => return,
            res = async {
                if origin == DelayTestOrigin::Chain {
                    c.proxy_delay(&group, DELAY_TEST_URL, DELAY_TIMEOUT_MS).await.map(Some)
                } else {
                    c.group_delay(&group, DELAY_TEST_URL, DELAY_TIMEOUT_MS).await.map(|_| None)
                }
            } => res,
        };
        if token.is_cancelled() {
            return;
        }
        match delay_res {
            Ok(Some(0)) => emit_c.toast(ToastLevel::Warning, "链路测速未收到响应", None),
            Ok(Some(ms)) => emit_c.toast(ToastLevel::Success, format!("链路延迟 {ms} ms"), None),
            Err(e) if origin != DelayTestOrigin::Auto => {
                emit_c.toast_formatted_error("测速失败", format_client_error(&e))
            }
            _ => {}
        }
        let proxies_res = tokio::select! {
            biased;
            _ = token.cancelled() => return,
            proxies = c.proxies() => proxies,
        };
        if token.is_cancelled() {
            return;
        }
        if let Ok(proxies) = proxies_res {
            emit_c.send(BackendEvent::Proxies(proxies));
        }
        emit_c.send(BackendEvent::GroupDelayTesting {
            group,
            testing: false,
        });
    });
}

pub(super) async fn remove_import_credential<K: CredentialStore + 'static>(
    keychain: &Arc<K>,
    id: &str,
    emit: &Emitter,
) {
    if let Err(err) =
        meowoo_platform::keychain::delete_async(Arc::clone(keychain), format!("subscription:{id}"))
            .await
    {
        emit.toast_formatted_error("清理订阅钥匙串记录失败", format_keychain_error(&err));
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

#[allow(clippy::too_many_arguments)]
pub(super) async fn validate_candidate_profile(
    dirs: &AppDirs,
    store: &CoreStore,
    settings: &AppSettings,
    active_port: Port,
    mode: OutboundMode,
    profile_yaml: &str,
    subscription_id: Option<&str>,
    system_hosts: &SystemHostsSnapshot,
) -> Result<(), String> {
    let binary = store.resolve_binary().map_err(|e| e.to_string())?;
    let mut eff = effective_settings(settings, active_port);
    let validate = async |yaml: String| {
        let path = dirs.root.join("config.candidate.yaml");
        atomic_write_private(&path, yaml.as_bytes()).map_err(|e| e.to_string())?;
        let check = validate_config(&binary, &dirs.home_dir, &path).await;
        let _ = std::fs::remove_file(&path);
        check.map_err(|e| e.to_string())
    };
    // The source must remain usable after restoring the subscription's own dialer.
    let base = build_runtime_config_with_overlay_and_system_hosts(
        &eff,
        mode,
        false,
        Some(profile_yaml),
        subscription_id.and_then(|id| eff.rule_overlay_for(Some(id))),
        system_hosts,
    )
    .map_err(|e| e.to_string())?;
    validate(base).await?;
    if let Some(id) = subscription_id
        && eff.dialer_overrides.contains_key(id)
    {
        eff.active_subscription_id = Some(id.to_owned());
        let with_dialers = build_runtime_config_with_system_hosts(
            &eff,
            mode,
            false,
            Some(profile_yaml),
            system_hosts,
        )
        .map_err(|e| e.to_string())?;
        validate(with_dialers).await?;
    }
    Ok(())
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
    let reset_day = accounting.effective_reset_day(subscription_id, settings);
    let mut ledger_cfg = settings
        .usage_estimate_for(Some(subscription_id))
        .to_ledger_config();
    let zone = accounting.effective_reset_offset(subscription_id, settings);
    ledger_cfg.reset_offset = zone;
    let has_anchor =
        accounting.has_current_cycle_anchor(subscription_id, reset_day, zone, now_unix);
    ledger_cfg.enabled |= has_anchor;
    ledger_cfg.reset_day = Some(reset_day);
    accounting.configure_subscription(subscription_id, ledger_cfg, now_unix);

    if !has_anchor && let Some(used) = sub.used_bytes {
        let current_cycle = zone.cycle_key(now_unix, reset_day);
        let in_current_cycle = sub
            .userinfo_synced_at_unix
            .is_none_or(|ts| zone.cycle_key(ts, reset_day) == current_cycle);
        if in_current_cycle {
            let anchor_ts = sub.userinfo_synced_at_unix.unwrap_or(now_unix);
            accounting.anchor_provider_subscription(subscription_id, used, reset_day, anchor_ts);
        }
    }
}
