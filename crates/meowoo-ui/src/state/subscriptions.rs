use super::{UiState, next_request_id};
use meowoo_model::{AppState, Page, SubscriptionMeta, SubscriptionPreview, UiCommand};
use rune::TextEdit;
use std::collections::VecDeque;

use SubscriptionFormErrorField::{Name, Source};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubscriptionFormErrorField {
    Name,
    Source,
}

state_fields! {
    SubscriptionState {
        pub add_open: bool,
        pub importing: bool,
        pub import_error: Option<String>,
        pub name_edit: TextEdit = TextEdit::new(""),
        pub source_edit: TextEdit = TextEdit::new("").secure(),
        pub(super) request: Option<u64>,
        pub preview: Option<SubscriptionPreview>,
        pub imported_id: Option<String>,
        pub switch_pending: bool,
        pub proxy_pending: bool,
        pub more_id: Option<String>,
        pub delete_id: Option<String>,
        pub editing_id: Option<String>,
        pub edit_name: TextEdit = TextEdit::new(""),
        pub edit_source: TextEdit = TextEdit::new("").secure(),
        edit_loaded_source: Option<String>,
        pub edit_source_dirty: bool,
        pub edit_saving: bool,
        pub edit_error: Option<(SubscriptionFormErrorField, String)>,
        edit_session: u64,
        edit_inflight: VecDeque<(String, u64)>,
    }
}

impl SubscriptionState {
    pub(super) fn reconcile(&mut self, subscriptions: &[SubscriptionMeta], changed: bool) {
        let removed = |id: &String| !subscriptions.iter().any(|s| &s.id == id);
        if self.editing_id.as_ref().is_some_and(removed) {
            self.close_edit();
        }
        if changed {
            self.delete_id.take_if(|id| removed(id));
            self.more_id.take_if(|id| removed(id));
            self.imported_id.take_if(|id| removed(id));
        }
    }

    pub(super) fn finish_preview(
        &mut self,
        request_id: u64,
        result: Result<SubscriptionPreview, String>,
    ) -> bool {
        if self.request != Some(request_id) || self.preview.is_some() {
            return false;
        }
        self.importing = false;
        match result {
            Ok(preview) => self.preview = Some(preview),
            Err(error) => {
                self.request = None;
                self.import_error = Some(error);
            }
        }
        true
    }

    pub(super) fn finish_legacy_import(&mut self, app: &AppState, ok: bool, error: Option<String>) {
        self.importing = false;
        if ok {
            self.import_error = None;
        } else if app.page == Page::Proxies && !super::has_leaf_nodes(app) {
            self.import_error = error;
        }
    }

    pub(super) fn load_source(&mut self, id: &str, source: Option<String>) {
        if self.editing_id.as_deref() == Some(id) {
            if let Some(src) = source.as_ref().filter(|_| !self.edit_source_dirty) {
                self.edit_source.replace_text(src);
            }
            self.edit_loaded_source = source;
        }
    }

    pub(super) fn finish_edit(&mut self, id: &str, ok: bool, error: Option<String>) {
        let pending = &mut self.edit_inflight;
        let finished = pending
            .iter()
            .position(|(key, _)| key == id)
            .and_then(|index| pending.remove(index));
        if self.editing_id.as_deref() != Some(id)
            || finished.is_some_and(|(_, session)| session != self.edit_session)
        {
            return;
        }
        if ok {
            self.close_edit();
        } else {
            self.edit_saving = false;
            self.edit_error = error.map(|message| (Source, message));
        }
    }

    pub(crate) fn mark_source_edited(&mut self) {
        self.edit_source_dirty = true;
        self.edit_error = None;
    }

    pub(crate) fn close_edit(&mut self) {
        self.editing_id = None;
        self.edit_source.set_revealed(false);
        self.edit_name.clear();
        self.edit_source.clear();
        self.edit_loaded_source = None;
        self.edit_source_dirty = false;
        self.edit_saving = false;
        self.edit_error = None;
    }
}

impl UiState {
    pub(crate) fn submit_subscription_edit(&mut self) {
        let Some(id) = &self.subscriptions.editing_id else {
            return;
        };
        if self.subscriptions.edit_saving {
            return;
        }
        self.subscriptions.edit_source.set_revealed(false);
        let Some(existing) = self.subscription(id) else {
            return self.subscriptions.close_edit();
        };
        let form = &self.subscriptions;
        let name = form.edit_name.text.trim();
        let input = form.edit_source.text.trim();
        let source = (!input.is_empty() && form.edit_loaded_source.as_deref() != Some(input))
            .then_some(input);
        if let Err(message) = existing.validate_edit_name(name, source.is_some()) {
            self.subscriptions.edit_error = Some((Name, message.into()));
            return;
        }
        if let Some(source) = source
            && let Err(message) = meowoo_model::validate_subscription_input(source)
        {
            self.subscriptions.edit_error = Some((Source, message.into()));
            return;
        }
        if source.is_none() && name == existing.name {
            return self.subscriptions.close_edit();
        }
        let pending = source.map(|_| (id.clone(), form.edit_session));
        let command = UiCommand::EditSubscription {
            id: id.clone(),
            name: name.into(),
            source: source.map(str::to_owned),
        };
        self.subscriptions.edit_error = None;
        if !self.dispatch(command) {
            return;
        }
        if let Some(pending) = pending {
            self.subscriptions.edit_saving = true;
            self.subscriptions.edit_inflight.push_back(pending);
        } else {
            self.subscriptions.close_edit();
        }
    }

    pub(super) fn finish_subscription_import(
        &mut self,
        request_id: u64,
        result: Result<String, String>,
    ) -> bool {
        if self.subscriptions.request != Some(request_id) || !self.saving_subscription() {
            return false;
        }
        self.subscriptions.importing = false;
        match result {
            Ok(id) => {
                self.subscriptions.request = None;
                self.cancel_subscription_import();
                self.subscriptions.imported_id = Some(id);
            }
            Err(error) => self.subscriptions.import_error = Some(error),
        }
        true
    }

    pub(crate) fn saving_subscription(&self) -> bool {
        self.subscriptions.importing && self.subscriptions.preview.is_some()
    }

    pub(crate) fn invalidate_subscription_preview(&mut self) {
        self.discard_preview();
    }

    fn discard_preview(&mut self) -> Option<&mut SubscriptionState> {
        if self.saving_subscription() {
            return None;
        }
        if let Some(id) = self.subscriptions.request.take() {
            self.dispatch(UiCommand::DiscardSubscriptionPreview(id));
        }
        let form = &mut self.subscriptions;
        form.preview = None;
        form.importing = false;
        form.import_error = None;
        form.imported_id = None;
        form.switch_pending = false;
        form.proxy_pending = false;
        Some(form)
    }

    pub(crate) fn cancel_subscription_import(&mut self) {
        if let Some(form) = self.reset_import_source() {
            form.add_open = false;
            form.source_edit.clear();
            form.name_edit.clear();
        }
    }

    pub(crate) fn set_import_source(&mut self, source: &str) {
        if let Some(form) = self.reset_import_source() {
            form.source_edit.replace_text(source.trim());
        }
    }

    fn reset_import_source(&mut self) -> Option<&mut SubscriptionState> {
        let form = self.discard_preview()?;
        form.source_edit.set_revealed(false);
        Some(form)
    }

    pub(crate) fn preview_subscription(&mut self) {
        let form = &mut self.subscriptions;
        if form.importing || form.preview.is_some() {
            return;
        }
        form.source_edit.set_revealed(false);
        let source = form.source_edit.text.trim();
        if let Err(msg) = meowoo_model::validate_subscription_input(source) {
            form.import_error = Some(msg.into());
            return;
        }
        let request_id = next_request_id();
        let cmd = UiCommand::PreviewSubscription {
            request_id,
            source: source.to_owned(),
        };
        if self.submit_import_step(cmd) {
            self.subscriptions.request = Some(request_id);
        }
    }

    pub(crate) fn confirm_subscription(&mut self, activate: bool) {
        let form = &mut self.subscriptions;
        let (Some(request_id), Some(_), false) = (form.request, &form.preview, form.importing)
        else {
            return;
        };
        form.source_edit.set_revealed(false);
        let name = form.name_edit.text.trim();
        if meowoo_model::settings::subscription_name_contains_source(name) {
            form.import_error = Some("请将链接或配置粘贴到来源输入框。".into());
            return;
        }
        let command = UiCommand::ConfirmSubscription {
            request_id,
            name: name.to_owned(),
            activate,
        };
        self.submit_import_step(command);
    }

    fn submit_import_step(&mut self, cmd: UiCommand) -> bool {
        let submitted = self.dispatch(cmd);
        self.subscriptions.importing = submitted;
        self.subscriptions.import_error = (!submitted).then(|| "无法连接后台，请重试。".into());
        submitted
    }

    pub fn begin_subscription_edit(&mut self, sub: &SubscriptionMeta) {
        self.open_subscription_edit(&sub.id, &sub.name, sub.can_refresh());
    }

    pub(crate) fn open_subscription_edit(&mut self, id: &str, name: &str, load_source: bool) {
        if self.saving_subscription() {
            return;
        }
        let form = &mut self.subscriptions;
        form.add_open = false;
        form.source_edit.set_revealed(false);
        form.more_id = None;
        form.close_edit();
        form.edit_session = form.edit_session.wrapping_add(1);
        form.editing_id = Some(id.into());
        form.edit_name.replace_text(name);
        if load_source {
            self.dispatch(UiCommand::LoadSubscriptionSource(id.into()));
        }
    }
}
