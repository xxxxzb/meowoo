use super::{UiState, next_request_id};
use meowoo_model::{
    AppState, Page, SubscriptionKind, SubscriptionMeta, SubscriptionPreview, UiCommand,
};
use rune::TextEdit;
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubscriptionFormErrorField {
    Name,
    Source,
}

pub(crate) struct SubscriptionState {
    pub add_open: bool,
    pub importing: bool,
    pub import_error: Option<String>,
    pub name_edit: TextEdit,
    pub source_edit: TextEdit,
    pub(super) request: Option<u64>,
    pub preview: Option<SubscriptionPreview>,
    pub imported_id: Option<String>,
    pub switch_pending: bool,
    pub proxy_pending: bool,
    pub more_id: Option<String>,
    pub delete_id: Option<String>,
    pub editing_id: Option<String>,
    pub edit_name: TextEdit,
    pub edit_source: TextEdit,
    pub edit_loaded_source: Option<String>,
    pub edit_source_dirty: bool,
    pub edit_saving: bool,
    pub edit_error: Option<String>,
    pub edit_error_field: Option<SubscriptionFormErrorField>,
    edit_session: u64,
    pub edit_active_session: Option<u64>,
    pub edit_inflight: VecDeque<(String, u64)>,
}

impl Default for SubscriptionState {
    fn default() -> Self {
        Self {
            add_open: false,
            importing: false,
            import_error: None,
            name_edit: TextEdit::new(""),
            source_edit: TextEdit::new("").secure(),
            request: None,
            preview: None,
            imported_id: None,
            switch_pending: false,
            proxy_pending: false,
            more_id: None,
            delete_id: None,
            editing_id: None,
            edit_name: TextEdit::new(""),
            edit_source: TextEdit::new("").secure(),
            edit_loaded_source: None,
            edit_source_dirty: false,
            edit_saving: false,
            edit_error: None,
            edit_error_field: None,
            edit_session: 0,
            edit_active_session: None,
            edit_inflight: VecDeque::new(),
        }
    }
}

impl SubscriptionState {
    pub(super) fn reconcile(&mut self, subscriptions: &[SubscriptionMeta], changed: bool) {
        let removed = |id: &String| !subscriptions.iter().any(|s| &s.id == id);
        if self.editing_id.as_ref().is_some_and(removed) {
            self.close_edit();
        }
        if changed {
            for opened in [
                &mut self.delete_id,
                &mut self.more_id,
                &mut self.imported_id,
            ] {
                if opened.as_ref().is_some_and(removed) {
                    *opened = None;
                }
            }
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
        } else if app.page == Page::Proxies && app.proxies.leaf_node_count() == 0 {
            self.import_error = error;
        }
    }

    pub(super) fn load_source(&mut self, id: &str, source: Option<String>) {
        if self.editing_id.as_deref() == Some(id) {
            if !self.edit_source_dirty
                && let Some(src) = &source
            {
                self.edit_source.replace_text(src);
            }
            self.edit_loaded_source = source;
        }
    }

    pub(super) fn finish_edit(&mut self, id: &str, ok: bool, error: Option<String>) {
        let finished_session = self
            .edit_inflight
            .iter()
            .position(|(eid, _)| eid == id)
            .and_then(|pos| self.edit_inflight.remove(pos))
            .map(|(_, session)| session);
        let matches_active = self.editing_id.as_deref() == Some(id)
            && (finished_session.is_none() || finished_session == self.edit_active_session);
        if matches_active {
            self.edit_saving = false;
            if ok {
                self.close_edit();
            } else {
                self.edit_error_field = Some(SubscriptionFormErrorField::Source);
                self.edit_error = error;
            }
        }
    }

    pub(crate) fn close_edit(&mut self) {
        self.editing_id = None;
        self.edit_active_session = None;
        self.edit_source.set_revealed(false);
        self.edit_name.clear();
        self.edit_source.clear();
        self.edit_loaded_source = None;
        self.edit_source_dirty = false;
        self.edit_saving = false;
        self.edit_error = None;
        self.edit_error_field = None;
    }
}

impl UiState {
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
        if self.saving_subscription() {
            return;
        }
        if let Some(id) = self.subscriptions.request.take() {
            self.dispatch(UiCommand::DiscardSubscriptionPreview(id));
        }
        self.subscriptions.preview = None;
        self.subscriptions.importing = false;
        self.subscriptions.import_error = None;
        self.subscriptions.imported_id = None;
        self.subscriptions.switch_pending = false;
        self.subscriptions.proxy_pending = false;
    }

    pub(crate) fn cancel_subscription_import(&mut self) {
        if self.saving_subscription() {
            return;
        }
        self.invalidate_subscription_preview();
        self.subscriptions.add_open = false;
        self.subscriptions.source_edit.set_revealed(false);
        self.subscriptions.source_edit.clear();
        self.subscriptions.name_edit.clear();
    }

    pub(crate) fn set_import_source(&mut self, source: &str) {
        if self.saving_subscription() {
            return;
        }
        self.invalidate_subscription_preview();
        self.subscriptions.source_edit.set_revealed(false);
        self.subscriptions.source_edit.replace_text(source.trim());
    }

    pub(crate) fn preview_subscription(&mut self) {
        if self.subscriptions.importing || self.subscriptions.preview.is_some() {
            return;
        }
        self.subscriptions.source_edit.set_revealed(false);
        let source = self.subscriptions.source_edit.text.trim();
        if let Err(msg) = meowoo_model::validate_subscription_input(source) {
            self.subscriptions.import_error = Some(msg.into());
            return;
        }
        let request_id = next_request_id();
        let source = source.to_owned();
        if self.dispatch(UiCommand::PreviewSubscription { request_id, source }) {
            self.subscriptions.importing = true;
            self.subscriptions.import_error = None;
            self.subscriptions.request = Some(request_id);
        } else {
            self.subscriptions.import_error = Some("无法连接后台，请重试。".into());
        }
    }

    pub(crate) fn confirm_subscription(&mut self, activate: bool) {
        let Some(request_id) = self.subscriptions.request else {
            return;
        };
        if self.subscriptions.importing || self.subscriptions.preview.is_none() {
            return;
        }
        self.subscriptions.source_edit.set_revealed(false);
        let name = self.subscriptions.name_edit.text.trim().to_owned();
        if meowoo_model::settings::subscription_name_contains_source(&name) {
            self.subscriptions.import_error = Some("请将链接或配置粘贴到来源输入框。".into());
            return;
        }
        if self.dispatch(UiCommand::ConfirmSubscription {
            request_id,
            name,
            activate,
        }) {
            self.subscriptions.import_error = None;
            self.subscriptions.importing = true;
        } else {
            self.subscriptions.import_error = Some("无法连接后台，请重试。".into());
        }
    }

    pub fn begin_subscription_edit(&mut self, sub: &SubscriptionMeta) {
        if self.saving_subscription() {
            return;
        }
        self.subscriptions.add_open = false;
        self.subscriptions.source_edit.set_revealed(false);
        self.subscriptions.more_id = None;
        self.subscriptions.close_edit();
        let form = &mut self.subscriptions;
        form.edit_session = form.edit_session.wrapping_add(1);
        form.edit_active_session = Some(form.edit_session);
        form.editing_id = Some(sub.id.clone());
        form.edit_name.replace_text(&sub.name);
        if sub.kind == SubscriptionKind::Remote || sub.has_local_source {
            self.dispatch(UiCommand::LoadSubscriptionSource(sub.id.clone()));
        }
    }
}
