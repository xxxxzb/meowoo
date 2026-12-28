use super::*;

use std::io::{self, ErrorKind, Read as _};

use meowoo_core_manager::{
    ConfigGenError, ProcessError, StoreError, SubscriptionFetchResult,
    config_gen::{Profile, SubscriptionDownload, SubscriptionUserInfo},
};
use meowoo_model::settings::validate_subscription_name;
use meowoo_model::{SubscriptionPreview, SubscriptionSourceInputKind as InputKind};
use tokio::task::{AbortHandle, Id, JoinSet};

enum ImportSource {
    Remote {
        url: String,
        info: SubscriptionUserInfo,
        downloaded_at_unix: u64,
    },
    File(PathBuf),
    Inline(InputKind, Option<String>),
}

pub(super) struct PreparedImport {
    source: ImportSource,
    node_count: usize,
    source_label: String,
    body: String,
}

fn set_usage_snapshot(sub: &mut SubscriptionMeta, info: &SubscriptionUserInfo) {
    update_expiry(sub, info.expire_unix);
    sub.total_bytes = info.total_bytes.or(sub.total_bytes);
    sub.used_bytes = info.used_bytes;
    sub.userinfo_synced_at_unix = info.used_bytes.map(|_| info.received_at_unix);
    sub.usage_sync_error = None;
}

pub(super) fn clear_calibration(settings: &mut AppSettings, id: &str) {
    if let Some(cfg) = settings.existing_usage_estimate_mut(id) {
        cfg.calibration = None;
    }
}

fn update_expiry(sub: &mut SubscriptionMeta, expire_unix: Option<u64>) {
    if expire_unix == Some(0) {
        sub.expire_date = None;
    } else if let Some(date) = expire_unix.and_then(format_unix_date_utc) {
        sub.expire_date = Some(date);
    }
}

impl PreparedImport {
    pub(super) fn local(
        kind: InputKind,
        path: Option<(PathBuf, String)>,
        body: String,
        node_count: usize,
        suggestion: Option<String>,
    ) -> Self {
        let (source, source_label) = match path {
            Some((path, label)) => (ImportSource::File(path), label),
            None => {
                let label = if kind == InputKind::Yaml {
                    "YAML 配置"
                } else {
                    "节点分享链接"
                };
                (ImportSource::Inline(kind, suggestion), label.into())
            }
        };
        Self {
            source,
            body,
            node_count,
            source_label,
        }
    }

    fn suggested_name(&self) -> String {
        match &self.source {
            ImportSource::File(path) => safe_name(
                path.file_stem().and_then(|s| s.to_str()).map(str::trim),
                "本地配置",
            ),
            ImportSource::Inline(_, name) => name
                .clone()
                .unwrap_or_else(|| format!("{} · {} 个节点", self.source_label, self.node_count)),
            ImportSource::Remote { .. } => safe_name(
                self.source_label.split_once("://").map(|(_, host)| host),
                "远程订阅",
            ),
        }
    }

    fn preview(&self) -> SubscriptionPreview {
        let kind = match self.source {
            ImportSource::Remote { .. } => InputKind::RemoteUrl,
            ImportSource::File(_) => InputKind::LocalPath,
            ImportSource::Inline(kind, _) => kind,
        };
        SubscriptionPreview {
            kind,
            node_count: self.node_count,
            suggested_name: self.suggested_name(),
            source_label: self.source_label.clone(),
        }
    }

    fn describe(&self, sub: &mut SubscriptionMeta, editing: bool, now: u64) {
        let count = self.node_count;
        let inline_edit = editing && matches!(self.source, ImportSource::Inline(..));
        *sub = SubscriptionMeta {
            id: std::mem::take(&mut sub.id),
            name: std::mem::take(&mut sub.name),
            display_number: sub.display_number,
            kind: SubscriptionKind::LocalFile,
            source_label: if inline_edit {
                format!("{count} 个导入节点")
            } else {
                self.source_label.clone()
            },
            node_count: count,
            has_local_source: matches!(self.source, ImportSource::File(_)),
            ..Default::default()
        };
        match &self.source {
            ImportSource::Remote {
                info,
                downloaded_at_unix,
                ..
            } => {
                sub.kind = SubscriptionKind::Remote;
                set_usage_snapshot(sub, info);
                sub.mark_updated("刚刚更新", *downloaded_at_unix);
            }
            _ if !editing => sub.mark_updated("刚刚导入", now),
            ImportSource::File(_) => sub.mark_updated("刚刚同步", now),
            ImportSource::Inline(..) => sub.mark_updated("刚刚更新", now),
        }
    }

    pub(super) fn update_settings(
        &self,
        next: &mut AppSettings,
        id: &str,
        name: String,
        now: u64,
    ) -> Result<(), &'static str> {
        self.describe(
            next.rename_subscription(id, name).ok_or("未找到对应订阅")?,
            true,
            now,
        );
        clear_calibration(next, id);
        Ok(())
    }

    fn remote(url: String, result: SubscriptionFetchResult, downloaded_at_unix: u64) -> Self {
        Self {
            source_label: redact_subscription_url(&url),
            node_count: result.node_count,
            source: ImportSource::Remote {
                url,
                info: result.userinfo,
                downloaded_at_unix,
            },
            body: result.body,
        }
    }
}

pub(super) const MAX_LOCAL_PROFILE_BYTES: u64 = 16 * 1024 * 1024;

impl Emitter {
    pub(super) fn import_error(&self, title: &str, formatted: impl Into<FormattedError>) -> String {
        let formatted = formatted.into();
        let summary = formatted.summary.clone();
        self.error(title, formatted);
        summary
    }

    fn source_error(&self, err: io::Error) -> String {
        self.import_error(
            "记录本地源文件路径失败",
            format_io_error("记录本地源文件路径", &err),
        )
    }

    fn import_finished(&self, result: Result<String, String>) {
        self.send(BackendEvent::SubscriptionImportFinished {
            ok: result.is_ok(),
            error: result.err(),
        });
    }

    pub(super) fn edit_finished(&self, id: String, result: Result<(), String>) {
        self.send(BackendEvent::SubscriptionEditFinished {
            id,
            ok: result.is_ok(),
            error: result.err(),
        });
    }
}

pub(super) enum Download {
    Profile {
        name: String,
        url: String,
        result: Result<SubscriptionDownload, ConfigGenError>,
    },
    Usage(Result<SubscriptionUserInfo, ConfigGenError>),
}

pub(super) enum SubscriptionRequest {
    Import(Option<u64>),
    Refresh(String),
    Edit(String),
    Usage(usage::SyncReceipt),
}

impl SubscriptionRequest {
    pub(super) fn failed(&self, emit: &Emitter, reason: String) {
        match self {
            Self::Import(Some(request_id)) => emit.send(BackendEvent::SubscriptionPreview {
                request_id: *request_id,
                result: Err(reason),
            }),
            Self::Import(None) => emit.import_finished(Err(reason)),
            Self::Edit(id) => emit.edit_finished(id.clone(), Err(reason)),
            Self::Refresh(_) | Self::Usage(_) => {}
        }
    }
}

type TimedDownload = (Download, u64);

pub(super) struct CompletedDownload {
    pub(super) download: Download,
    downloaded_at_unix: u64,
    operation: SubscriptionRequest,
    pub(super) activate: bool,
    pub(super) update_usage: bool,
}

struct ActiveDownload {
    operation: SubscriptionRequest,
    handle: AbortHandle,
    update_usage: bool,
}

impl ActiveDownload {
    fn refreshes(&self, id: &str) -> bool {
        matches!(&self.operation, SubscriptionRequest::Refresh(key) if key == id)
    }

    fn syncs_usage(&self, id: &str) -> bool {
        matches!(&self.operation, SubscriptionRequest::Usage(receipt) if receipt.subscription_id.trim() == id)
    }
}

pub(super) struct SubscriptionJobs {
    pub(super) tasks: JoinSet<TimedDownload>,
    active: std::collections::HashMap<Id, ActiveDownload>,
    latest_import: Option<Id>,
    prepared: Option<(u64, PreparedImport)>,
    limit: Arc<tokio::sync::Semaphore>,
}

impl Default for SubscriptionJobs {
    fn default() -> Self {
        Self {
            tasks: JoinSet::new(),
            active: Default::default(),
            latest_import: None,
            prepared: None,
            limit: Arc::new(tokio::sync::Semaphore::new(4)),
        }
    }
}

impl SubscriptionJobs {
    pub(super) fn discard_preview(&mut self, id: Option<u64>) {
        self.prepared
            .take_if(|(key, _)| id.is_none_or(|id| id == *key));
        self.cancel_where(|task| match task.operation {
            SubscriptionRequest::Import(Some(key)) => id.is_none_or(|id| id == key),
            _ => false,
        });
    }

    fn cancel_where(&mut self, matches: impl Fn(&mut ActiveDownload) -> bool) {
        for (_, task) in self.active.extract_if(|_, task| matches(task)) {
            task.handle.abort();
        }
    }

    pub(super) fn preserve_selection(&mut self) {
        self.latest_import = None;
    }

    pub(super) fn cancel_refresh(&mut self, id: &str) {
        self.cancel_where(|task| task.refreshes(id));
    }

    pub(super) fn cancel_source_requests(&mut self, id: &str) {
        self.cancel_where(|task| task.refreshes(id) || task.syncs_usage(id));
    }

    pub(super) fn fetch(
        &mut self,
        operation: SubscriptionRequest,
        url: String,
        name: String,
        emit: &Emitter,
    ) {
        let refresh = matches!(operation, SubscriptionRequest::Refresh(_));
        let fetcher = match SubscriptionFetcher::new() {
            Ok(f) => f,
            Err(err) => {
                let title = if refresh {
                    "更新订阅失败"
                } else {
                    "初始化下载器失败"
                };
                return operation.failed(emit, emit.import_error(title, &err));
            }
        };
        self.start(operation, async move {
            let result = fetcher.download(&url).await;
            let url = if refresh { String::new() } else { url };
            Download::Profile { name, url, result }
        });
    }

    pub(super) fn cancel_edit(&mut self, id: &str, emit: &Emitter) {
        for (_, task) in self.active.extract_if(
            |_, task| matches!(&task.operation, SubscriptionRequest::Edit(key) if key == id),
        ) {
            task.handle.abort();
            task.operation.failed(emit, "编辑已取消".into());
        }
    }

    pub(super) fn cancel_usage(&mut self, id: &str) {
        self.cancel_where(|task| {
            if task.refreshes(id) {
                task.update_usage = false;
            }
            task.syncs_usage(id)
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
            let download = request.await;
            (download, unix_now())
        });
        let update_usage = match &operation {
            SubscriptionRequest::Import(None) => {
                self.latest_import = Some(task.id());
                true
            }
            SubscriptionRequest::Refresh(id) => {
                !self.active.values().any(|task| task.syncs_usage(id))
            }
            _ => true,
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
        result: Result<(Id, TimedDownload), tokio::task::JoinError>,
        emit: &Emitter,
    ) -> Option<CompletedDownload> {
        let task_id = joined_id(&result);
        let task = self.active.remove(&task_id)?;
        let activate = self.latest_import.take_if(|id| *id == task_id).is_some();
        match result {
            Ok((_, (download, downloaded_at_unix))) => Some(CompletedDownload {
                operation: task.operation,
                download,
                downloaded_at_unix,
                activate,
                update_usage: task.update_usage,
            }),
            Err(err) => {
                task.operation.failed(emit, "订阅请求异常中断".into());
                emit.explain(
                    "订阅请求异常中断",
                    "订阅下载任务异常中断，请稍后重试。",
                    &err.to_string(),
                );
                None
            }
        }
    }
}

pub(super) async fn read_local_profile_bounded(
    path: PathBuf,
    max_bytes: u64,
) -> io::Result<String> {
    tokio::task::spawn_blocking(move || read_local_profile_bounded_sync(&path, max_bytes))
        .await
        .map_err(|err| io::Error::other(format!("profile read task failed: {err}")))?
}

fn read_local_profile_bounded_sync(path: &Path, max_bytes: u64) -> io::Result<String> {
    use rustix::fs::{Mode, OFlags, open};
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
    let file = std::fs::File::from(open(path, flags, Mode::empty())?);
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "local profile must be a regular file",
        ));
    }
    let too_large = || {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("local profile exceeds maximum allowed size of {max_bytes} bytes"),
        )
    };
    if meta.len() > max_bytes {
        return Err(too_large());
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(too_large());
    }
    String::from_utf8(buf).map_err(|err| io::Error::new(ErrorKind::InvalidData, err))
}

impl<S: BackendServices> Runtime<S> {
    pub(super) async fn validate_candidate_profile(
        &self,
        profile: &mut Profile<'_>,
        subscription_id: Option<&str>,
    ) -> Result<(), FormattedError> {
        let binary = self.store.resolve_binary().map_err(|err| {
            FormattedError::summary_only(match err {
                StoreError::Io(e) if e.kind() == ErrorKind::PermissionDenied => {
                    "内核文件权限异常，请在「设置」中检查内核状态。"
                }
                StoreError::NoCoreBinaryFound => "未找到可用内核，请在「设置」中检查内核状态。",
                _ => "无法读取内核版本信息，请在「设置」中检查内核状态。",
            })
        })?;
        let eff = settings_for_port(&self.settings, self.active_port);
        let with_dialers = subscription_id
            .and_then(|id| eff.dialer_overrides(id))
            .is_some();
        for apply in std::iter::once(false).chain(with_dialers.then_some(true)) {
            let yaml = profile
                .render_candidate(&eff, self.mode, subscription_id, &self.system_hosts, apply)
                .map_err(|e| FormattedError::from(&e))?;
            let check = validate_candidate(&self.dirs, &binary, &yaml)
                .await
                .map_err(|_| {
                    FormattedError::summary_only("无法写入临时校验文件，请检查磁盘空间和目录权限。")
                })?;
            check.map_err(|err| {
                FormattedError::summary_only(match err {
                    ProcessError::Io(e) if e.kind() == ErrorKind::PermissionDenied => {
                        "无法启动内核校验，请检查内核文件的执行权限。"
                    }
                    ProcessError::ConfigCheck(_) => "内核校验未通过，请检查配置内容和内核状态。",
                    _ => "无法启动内核校验，请在「设置」中检查内核状态。",
                })
            })?;
        }
        Ok(())
    }

    async fn write_source(
        &self,
        id: &str,
        url: Option<String>,
    ) -> Result<(), meowoo_platform::KeychainError> {
        use meowoo_platform::keychain::{delete_async, store_async};
        let account = format!("subscription:{id}");
        let keychain = self.keychain.clone();
        match url {
            Some(url) => store_async(keychain, account, url).await,
            None => delete_async(keychain, account).await,
        }
    }

    async fn store_source(&self, id: &str, url: String) -> Result<(), String> {
        self.write_source(id, Some(url))
            .await
            .map_err(|e| self.emit.import_error("写入系统钥匙串失败", &e))
    }

    async fn remove_credential(&self, id: &str) {
        if let Err(err) = self.write_source(id, None).await {
            self.emit.error("清理订阅钥匙串记录失败", &err);
        }
    }

    fn publish_profile_commit(&self, committed: bool) {
        if !committed {
            self.publish_settings();
        }
        self.publish_subscriptions();
    }

    pub(super) async fn start_import(
        &mut self,
        kind: InputKind,
        source: String,
        name: String,
        preview_id: Option<u64>,
    ) {
        if kind == InputKind::RemoteUrl {
            let job = SubscriptionRequest::Import(preview_id);
            return self.subscriptions.fetch(job, source, name, &self.emit);
        }
        let prepared = self.prepare_local_profile(kind, source, None).await;
        self.deliver_import(prepared, preview_id, &name, true).await;
    }

    async fn deliver_import(
        &mut self,
        prepared: Result<PreparedImport, String>,
        preview_id: Option<u64>,
        name: &str,
        activate: bool,
    ) {
        let import = match prepared {
            Ok(import) => import,
            Err(error) => return SubscriptionRequest::Import(preview_id).failed(&self.emit, error),
        };
        if let Some(request_id) = preview_id {
            let result = Ok(import.preview());
            self.subscriptions.prepared = Some((request_id, import));
            self.emit
                .send(BackendEvent::SubscriptionPreview { request_id, result });
            return;
        }
        let result = self.persist_import(&import, name, activate).await;
        self.emit.import_finished(result);
    }

    pub(super) async fn confirm_import(&mut self, request_id: u64, name: &str, activate: bool) {
        let result = if let Some((_, import)) = self
            .subscriptions
            .prepared
            .take_if(|(id, _)| *id == request_id)
        {
            let result = self.persist_import(&import, name, activate).await;
            if result.is_err() {
                self.subscriptions.prepared = Some((request_id, import));
            }
            result
        } else {
            Err("预览已失效，请重新预览后再导入。".into())
        };
        self.emit
            .send(BackendEvent::SubscriptionImportResult { request_id, result });
    }

    async fn persist_import(
        &mut self,
        import: &PreparedImport,
        name: &str,
        activate: bool,
    ) -> Result<String, String> {
        let suggestion;
        let mut name = name.trim();
        if name.is_empty() {
            suggestion = import.suggested_name();
            name = &suggestion;
        }
        validate_subscription_name(name)?;
        let prefix = match import.source {
            ImportSource::Remote { .. } => "sub",
            ImportSource::File(_) => "local",
            ImportSource::Inline(..) => "links",
        };
        let id = next_subscription_id(prefix, &self.settings.subscriptions);
        let path = self.dirs.profile_path(&id);
        let mut meta = SubscriptionMeta {
            id: id.clone(),
            name: self.settings.unique_subscription_name(name),
            ..Default::default()
        };
        import.describe(&mut meta, false, unix_now());
        if let ImportSource::Remote { url, .. } = &import.source {
            self.store_source(&id, url.clone()).await?;
        }
        if let Err(err) = atomic_write_private(&path, import.body.as_bytes()) {
            if meta.kind == SubscriptionKind::Remote {
                self.remove_credential(&id).await;
            }
            return Err(self
                .emit
                .import_error("保存订阅失败", format_io_error("保存订阅文件", &err)));
        }
        if let ImportSource::File(src) = &import.source
            && let Err(err) = write_local_profile_source(&self.dirs, &id, src)
        {
            let _ = std::fs::remove_file(path);
            return Err(self.emit.source_error(err));
        }
        let remote = meta.kind == SubscriptionKind::Remote;
        let count = meta.node_count;
        let mut next = self.settings.clone();
        next.subscriptions.push(meta);
        let change = if activate {
            next.active_subscription_id = Some(id.clone());
            SettingsChange::ActivateImport(&import.body)
        } else {
            SettingsChange::Persist
        };
        let applied = self.commit_settings(next, change).await;
        if applied.is_none() {
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_file(self.dirs.profile_source_path(&id));
        }
        self.publish_profile_commit(applied.is_some());
        let Some(applied) = applied else {
            if remote {
                self.remove_credential(&id).await;
            }
            return Err("保存或应用订阅失败，请检查后重试。".into());
        };
        if !applied.usage_alerted {
            let action = if activate {
                "导入并启用"
            } else {
                "导入"
            };
            self.emit
                .success(format!("订阅已{action}（{count} 个节点）"));
        }
        if let Some(group) = applied.test_group {
            self.start_delay(group, DelayTestOrigin::Auto);
        }
        if remote {
            self.accounting.anchor_synced_usage(&id, &self.settings);
        }
        self.refresh_usage(UsageRefresh::Snapshot);
        Ok(id)
    }

    fn remote_subscription(&self, id: &str) -> Option<&SubscriptionMeta> {
        self.settings
            .subscription(id)
            .filter(|s| s.kind == SubscriptionKind::Remote)
    }

    pub(super) async fn finish_subscription(&mut self, completed: CompletedDownload) {
        use SubscriptionRequest::*;
        let CompletedDownload {
            operation,
            download,
            downloaded_at_unix: now,
            activate,
            update_usage,
        } = completed;
        let Download::Profile { name, url, result } = download else {
            if let (Usage(receipt), Download::Usage(result)) = (operation, download) {
                self.finish_usage(receipt.subscription_id.trim(), result, now)
                    .await;
            }
            return;
        };
        let (id, validation_failure) = match &operation {
            Refresh(id) if self.remote_subscription(id).is_some() => {
                (Some(id.as_str()), "新订阅内容校验失败（已保留旧版）")
            }
            Refresh(_) | Usage(_) => return,
            Edit(id) if self.settings.subscription(id).is_some() => {
                (Some(id.as_str()), "订阅配置校验失败（已保留原订阅）")
            }
            Edit(_) => return operation.failed(&self.emit, "未找到对应订阅".into()),
            Import(_) => (None, "订阅校验失败（未保存）"),
        };
        let parsed = result.and_then(|doc| {
            Profile::parse(doc.body).map(|(profile, count)| (profile, count, doc.userinfo))
        });
        let (mut profile, node_count, userinfo) = match parsed {
            Err(err) => {
                let title = match operation {
                    Refresh(_) => "更新订阅失败",
                    Import(_) if !matches!(err, ConfigGenError::DownloadFailed { .. }) => {
                        "订阅内容解析失败"
                    }
                    _ => "下载订阅失败",
                };
                return operation.failed(&self.emit, self.emit.import_error(title, &err));
            }
            Ok(profile) => profile,
        };
        let check = self.validate_candidate_profile(&mut profile, id);
        let Some(result) = cancel_first(&self.shutdown, check).await else {
            // Cancellation can win before validation creates its temporary file guard.
            let _ = std::fs::remove_file(self.dirs.root.join("config.candidate.yaml"));
            return;
        };
        if let Err(err) = result {
            return operation.failed(&self.emit, self.emit.import_error(validation_failure, err));
        }
        let res = SubscriptionFetchResult {
            body: profile.into_yaml(),
            node_count,
            userinfo,
        };
        match operation {
            Import(preview) => {
                let import = PreparedImport::remote(url, res, now);
                self.deliver_import(Ok(import), preview, &name, activate)
                    .await;
            }
            Edit(id) => {
                let result = self
                    .replace_subscription(&id, name, PreparedImport::remote(url, res, now))
                    .await;
                self.emit.edit_finished(id, result);
            }
            Refresh(id) => self.commit_refresh(id, res, now, update_usage).await,
            Usage(_) => {}
        }
    }

    async fn commit_refresh(
        &mut self,
        id: String,
        res: SubscriptionFetchResult,
        downloaded_at_unix: u64,
        update_usage: bool,
    ) {
        self.sample_usage(UsageRefresh::Sample).await;
        let mut next = self.settings.clone();
        let Some(sub) = next.subscription_mut(&id) else {
            return;
        };
        sub.node_count = res.node_count;
        sub.mark_updated("刚刚更新", downloaded_at_unix);
        let info = &res.userinfo;
        let synced = update_usage && info.used_bytes.is_some();
        let lost_header = update_usage && !synced && sub.used_bytes.is_some();
        if synced {
            set_usage_snapshot(sub, info);
            clear_calibration(&mut next, &id);
        } else if lost_header {
            prepare_local_usage(&id, "订阅响应未返回流量信息", &mut next, info.expire_unix);
        } else if update_usage {
            update_expiry(sub, info.expire_unix);
            sub.total_bytes = info.total_bytes;
        }
        if !self.commit_profile_refresh(&id, &res.body, next).await {
            return;
        }
        if synced {
            self.accounting.anchor_synced_usage(&id, &self.settings);
        } else if lost_header {
            self.accounting
                .apply_local_usage(&id, &self.settings, downloaded_at_unix);
        }
        self.subscription_updated();
    }

    async fn finish_usage(
        &mut self,
        id: &str,
        result: Result<SubscriptionUserInfo, ConfigGenError>,
        now: u64,
    ) {
        use meowoo_core_manager::DownloadErrorKind;

        let Some(sub) = self.remote_subscription(id) else {
            return;
        };
        let mut info = match result {
            Ok(info) => info,
            Err(err) => {
                let mut formatted = FormattedError::from(&err);
                let reason = match err {
                    ConfigGenError::DownloadFailed {
                        kind: DownloadErrorKind::HttpStatus(code),
                        ..
                    } => format!("订阅链接返回 HTTP {code}"),
                    ConfigGenError::DownloadFailed {
                        kind: DownloadErrorKind::Timeout,
                        ..
                    } => "订阅服务器连接超时".into(),
                    _ => "订阅链接无法访问".into(),
                };
                formatted
                    .summary
                    .push_str(" 已保留上次基准继续累加本地代理流量，可手动调整基准。");
                self.usage_sync_failed(id, &reason, now, formatted);
                return;
            }
        };
        let total = info
            .total_bytes
            .filter(|&t| t > 0)
            .or_else(|| sub.total_bytes.filter(|&t| t > 0));
        let name = &sub.name;
        let (Some(used), Some(total)) = (info.used_bytes, total) else {
            let message = format!(
                "「{name}」响应缺少 subscription-userinfo 流量头，已保留上次已知基准继续累加本地代理流量，也可手动修改基准。"
            );
            if self.degrade_subscription_usage_to_local(
                id,
                "订阅响应未返回流量信息",
                now,
                info.expire_unix,
            ) {
                self.emit.toast(
                    ToastLevel::Error,
                    "订阅未返回用量信息，已转为本地估算",
                    Some(message),
                );
            }
            return;
        };
        let message = format!(
            "{name} 已用 {} / {}，后续代理流量将从此处实时叠加。",
            format_bytes(used),
            format_bytes(total)
        );
        self.sample_usage(UsageRefresh::Sample).await;
        if !self.edit_settings(|next| {
            if let Some(sub) = next.subscription_mut(id) {
                info.total_bytes = Some(total);
                set_usage_snapshot(sub, &info);
                sub.mark_updated("刚刚校准", now);
            }
            clear_calibration(next, id);
        }) {
            return;
        }
        self.accounting.anchor_synced_usage(id, &self.settings);
        self.publish_subscriptions();
        self.emit
            .toast(ToastLevel::Success, "已同步机场最新用量", Some(message));
        self.refresh_usage(UsageRefresh::Snapshot);
    }

    pub(super) async fn replace_subscription(
        &mut self,
        id: &str,
        name: String,
        replacement: PreparedImport,
    ) -> Result<(), String> {
        use subscription_commands::SourceChange;

        self.sample_usage(UsageRefresh::Sample).await;
        let was_remote = self.settings.subscription(id).ok_or("未找到对应订阅")?.kind
            == SubscriptionKind::Remote;
        let mut next = self.settings.clone();
        replacement.update_settings(&mut next, id, name, unix_now())?;
        let PreparedImport { source, body, .. } = replacement;
        let reset_at = if let ImportSource::Remote {
            url,
            info,
            downloaded_at_unix,
        } = source
        {
            let previous = if was_remote {
                self.remote_source(id).await?
            } else {
                None
            };
            let changed = previous.as_deref() != Some(&url);
            self.store_source(id, url).await?;
            if !self.commit_profile_refresh(id, &body, next).await {
                self.write_source(id, previous).await.map_err(|err| {
                    self.emit.import_error(
                        "恢复原订阅链接失败",
                        FormattedError::with_detail(
                            "订阅未保存，钥匙串中的链接可能已变更。请重新填写原订阅链接。",
                            err.to_string(),
                        ),
                    )
                })?;
                return Err("保存或应用订阅配置失败".into());
            }
            if changed {
                self.subscriptions.cancel_source_requests(id);
            }
            if !was_remote {
                let _ = std::fs::remove_file(self.dirs.profile_source_path(id));
            }
            info.used_bytes.is_none().then_some(downloaded_at_unix)
        } else {
            let path = if let ImportSource::File(path) = &source {
                Some(path.as_path())
            } else {
                None
            };
            let change = SourceChange::stage(&self.dirs, id, path)
                .map_err(|err| self.emit.source_error(err))?;
            let committed = self.commit_profile_refresh(id, &body, next).await;
            if committed && was_remote {
                self.remove_credential(id).await;
            }
            change.finish(&self.dirs, id, committed);
            if !committed {
                return Err("保存或应用订阅配置失败".into());
            }
            Some(unix_now())
        };
        if let Some(at) = reset_at {
            self.accounting.reset_subscription_calibration(id, at);
        } else {
            self.accounting.anchor_synced_usage(id, &self.settings);
        }
        self.subscription_updated();
        Ok(())
    }

    pub(super) fn subscription_updated(&mut self) {
        self.emit.success("订阅已更新");
        self.refresh_usage(UsageRefresh::Snapshot);
    }

    pub(super) fn degrade_subscription_usage_to_local(
        &mut self,
        subscription_id: &str,
        reason: &str,
        now_unix: u64,
        expire_unix: Option<u64>,
    ) -> bool {
        if !self.edit_settings(|next| {
            prepare_local_usage(subscription_id, reason, next, expire_unix);
        }) {
            return false;
        }
        self.accounting
            .apply_local_usage(subscription_id, &self.settings, now_unix);
        self.publish_subscriptions();
        self.refresh_usage(UsageRefresh::Snapshot);
        true
    }

    async fn read_local_yaml(
        &self,
        path: PathBuf,
        label: &str,
        refreshing: bool,
    ) -> Result<(Profile<'static>, usize), String> {
        let raw = read_local_profile_bounded(path, MAX_LOCAL_PROFILE_BYTES)
            .await
            .map_err(|err| {
                warn!(
                    source_label = %label, error_kind = ?err.kind(), refreshing,
                    "failed to read local profile"
                );
                let (title, summary) = local_read_failure(label, refreshing, err.kind());
                self.emit.toast(ToastLevel::Error, title, Some(summary));
                title.to_owned()
            })?;
        Profile::parse(raw).map_err(|err| {
            warn!(source_label = %label, refreshing, "local profile format unsupported");
            if refreshing {
                let title = "本地配置格式不受支持（已保留旧配置）";
                self.emit.toast(ToastLevel::Error, title, Some(format!(
                    "源文件「{label}」不是有效的 Clash / mihomo YAML 或节点链接，已保留旧副本生效。"
                )));
                return title.to_owned();
            }
            self.emit.error(
                "配置文件格式不受支持",
                FormattedError::with_detail(
                    format!("文件「{label}」不是有效的 Clash / mihomo YAML 或节点链接。"),
                    err.diagnostic_detail(),
                ),
            );
            "配置文件格式不受支持，仅支持 Clash / mihomo YAML 或节点链接".to_owned()
        })
    }

    pub(super) async fn sync_local_profile_from_source(
        &mut self,
        id: &str,
        trigger: LocalSyncTrigger,
    ) -> bool {
        let file_label = self
            .settings
            .subscription(id)
            .map(|s| s.source_label.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("profile.yaml");

        let Some(src_path) = read_local_profile_source(&self.dirs, id) else {
            warn!(
                subscription_id = %id,
                source_label = %file_label,
                "local profile has no recorded source path; keeping existing copy"
            );
            let (title, reason) = match trigger {
                LocalSyncTrigger::RefreshCard => (
                    "该本地配置未关联外部源文件",
                    "仅通过本地 YAML 文件导入的配置支持从源文件同步更新；当前副本继续生效。".into(),
                ),
                LocalSyncTrigger::ReloadConfig => (
                    "未找到本地源文件记录（已保留旧配置）",
                    format!(
                        "无法定位「{file_label}」的源文件路径，当前代理与旧副本继续生效；如需重新关联请重新导入。"
                    ),
                ),
            };
            self.emit.toast(ToastLevel::Error, title, Some(reason));
            return false;
        };
        let Ok((mut normalized, node_count)) =
            self.read_local_yaml(src_path, file_label, true).await
        else {
            return false;
        };
        if let Err(err) = self
            .validate_candidate_profile(&mut normalized, Some(id))
            .await
        {
            warn!(
                subscription_id = %id, source_label = %file_label,
                "local profile source failed core validation; keeping existing copy"
            );
            self.emit.error("本地配置校验失败（已保留旧配置）", err);
            return false;
        }
        let mut next = self.settings.clone();
        let Some(sub) = next.subscription_mut(id) else {
            return false;
        };
        sub.node_count = node_count;
        sub.has_local_source = true;
        sub.mark_updated("刚刚同步", unix_now());
        if !self
            .commit_profile_refresh(id, &normalized.into_yaml(), next)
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
        self.emit.success(title);
        true
    }

    pub(super) async fn prepare_local_profile(
        &self,
        kind: InputKind,
        source: String,
        id: Option<&str>,
    ) -> Result<PreparedImport, String> {
        let (file, (mut profile, node_count)) = if kind == InputKind::LocalPath {
            let src = resolve_local_source_path(&source);
            let file_name = local_file_label(&src);
            let parsed = self.read_local_yaml(src.clone(), &file_name, false).await?;
            (Some((src, file_name)), parsed)
        } else {
            let parsed = Profile::parse(source)
                .map_err(|e| self.emit.import_error("订阅内容解析失败", &e))?;
            (None, parsed)
        };
        let failure = match (file.is_some(), id.is_some()) {
            (true, true) => "本地配置校验失败（已保留原订阅）",
            (true, false) => "本地配置校验失败（未保存）",
            (false, true) => "节点配置校验失败（已保留原订阅）",
            (false, false) => "配置校验失败（未保存）",
        };
        let suggested_name = if file.is_none() && id.is_none() && node_count == 1 {
            profile.single_node_name()
        } else {
            None
        };
        self.validate_candidate_profile(&mut profile, id)
            .await
            .map_err(|err| self.emit.import_error(failure, err))?;
        Ok(PreparedImport::local(
            kind,
            file,
            profile.into_yaml(),
            node_count,
            suggested_name,
        ))
    }

    pub(super) async fn commit_profile_refresh(
        &mut self,
        id: &str,
        body: &str,
        mut next: AppSettings,
    ) -> bool {
        let path = self.dirs.profile_path(id);
        let previous = match if_present(std::fs::read(&path)) {
            Ok(bytes) => bytes,
            Err(err) => {
                self.emit
                    .error("读取原订阅失败", format_io_error("读取订阅文件", &err));
                return false;
            }
        };
        if let Some(overlay) = next
            .subscription_states
            .get_mut(id)
            .and_then(|state| state.rule_overlay.as_mut())
        {
            if previous.as_deref() != Some(body.as_bytes()) {
                overlay.finish_filtered_moves();
            }
            if overlay.has_insertions()
                && let Ok(source) = RuleSource::parse(Some(body))
            {
                overlay.refresh_fallback_anchors(&source.base);
            }
        }
        if let Err(err) = atomic_write_private(&path, body.as_bytes()) {
            self.emit
                .error("写入订阅文件失败", format_io_error("写入订阅文件", &err));
            return false;
        }

        let change = if self.settings.active_subscription_id.as_deref() == Some(id) {
            SettingsChange::RefreshProfile(body)
        } else {
            SettingsChange::Persist
        };
        let committed = self.commit_settings(next, change).await.is_some();
        if !committed && let Err(err) = restore_file(&path, previous.as_deref()) {
            self.emit
                .error("恢复原订阅失败", format_io_error("恢复订阅文件", &err));
        }
        self.publish_profile_commit(committed);
        committed
    }
}

fn local_read_failure(label: &str, refreshing: bool, kind: ErrorKind) -> (&'static str, String) {
    use ErrorKind::{InvalidData, NotFound, PermissionDenied};
    if refreshing {
        let (title, mut reason) = match kind {
            NotFound => (
                "本地源文件不存在（已保留旧配置）",
                format!("未找到源文件「{label}」（可能已被移动或删除），"),
            ),
            PermissionDenied => (
                "无权限读取本地源文件（已保留旧配置）",
                format!("无权读取源文件「{label}」，请检查文件权限；"),
            ),
            InvalidData => (
                "本地源文件体积过大或编码无效（已保留旧配置）",
                format!("源文件「{label}」超过 16 MiB 上限或不是有效 UTF-8 文本，"),
            ),
            _ => (
                "读取本地源文件失败（已保留旧配置）",
                format!("读取源文件「{label}」失败，"),
            ),
        };
        reason.push_str("当前代理与旧副本继续生效。");
        return (title, reason);
    }
    match kind {
        NotFound => (
            "本地配置文件不存在",
            format!("未找到配置文件「{label}」，请检查路径后重试。"),
        ),
        PermissionDenied => (
            "无权限读取本地配置文件",
            format!("无权读取配置文件「{label}」，请检查文件权限。"),
        ),
        InvalidData => (
            "本地配置文件体积过大或编码无效",
            format!("文件「{label}」超过 16 MiB 上限或不是有效 UTF-8 文本。"),
        ),
        _ => (
            "无法读取本地配置文件",
            format!("无法读取配置文件「{label}」，请确认文件格式与权限。"),
        ),
    }
}

fn expand_local_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    let unquoted = ['"', '\'']
        .into_iter()
        .find_map(|quote| trimmed.strip_prefix(quote)?.strip_suffix(quote))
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

fn safe_name(candidate: Option<&str>, fallback: &str) -> String {
    candidate
        .filter(|s| validate_subscription_name(s).is_ok())
        .unwrap_or(fallback)
        .to_owned()
}

pub(super) fn local_file_label(path: &Path) -> String {
    safe_name(
        path.file_name().and_then(|s| s.to_str()).map(str::trim),
        "profile.yaml",
    )
}

pub(super) fn next_subscription_id(prefix: &str, existing: &[SubscriptionMeta]) -> String {
    available_id(format!("{prefix}-{}", unix_now()), existing)
}

pub(super) use meowoo_model::settings::available_subscription_id as available_id;

pub(super) fn write_local_profile_source(dirs: &AppDirs, id: &str, src: &Path) -> io::Result<()> {
    let encoded = src.to_string_lossy();
    atomic_write_private(&dirs.profile_source_path(id), encoded.as_bytes())
}

pub(super) fn read_local_profile_source(dirs: &AppDirs, id: &str) -> Option<PathBuf> {
    let raw = std::fs::read_to_string(dirs.profile_source_path(id)).ok()?;
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

/// Redacts local app-support paths from `meow -t` validation output before surfacing it in UI toasts.
pub(super) fn sanitize_validation_error(err: &str, dirs: &AppDirs) -> String {
    const MAX_CHARS: usize = 240;
    let candidate = dirs.root.join("config.candidate.yaml");
    let cleaned = err
        .replace(candidate.to_string_lossy().as_ref(), "config.yaml")
        .replace(dirs.root.to_string_lossy().as_ref(), "<app-data>");
    let trimmed = cleaned.trim();
    match trimmed.char_indices().nth(MAX_CHARS) {
        Some((end, _)) => format!("{}…", &trimmed[..end]),
        None => trimmed.to_owned(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LocalSyncTrigger {
    ReloadConfig,
    RefreshCard,
}

fn prepare_local_usage(
    subscription_id: &str,
    reason: &str,
    settings: &mut AppSettings,
    expire_unix: Option<u64>,
) {
    let Some(sub) = settings.subscription_mut(subscription_id) else {
        return;
    };
    update_expiry(sub, expire_unix);
    sub.usage_sync_error = Some(reason.to_string());
    let last_total = sub.total_bytes.filter(|&total| total > 0);
    let cfg = settings.usage_estimate_mut(Some(subscription_id));
    if cfg.quota_bytes.is_none() {
        cfg.quota_bytes = last_total;
    }
}
