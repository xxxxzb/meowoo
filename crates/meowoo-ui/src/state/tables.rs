use meowoo_model::{AppState, ConnectionFilter, LogEntry, LogLevel, Page};
use rune::TextEdit;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub(crate) struct ConnectionsState {
    pub filter: ConnectionFilter,
    pub search: TextEdit,
    pub paused: bool,
    pub selected_id: Option<String>,
    pub limit: usize,
    pub confirm: Option<(Vec<String>, usize)>,
}

impl Default for ConnectionsState {
    fn default() -> Self {
        Self {
            filter: ConnectionFilter::All,
            search: TextEdit::new(""),
            paused: false,
            selected_id: None,
            limit: 120,
            confirm: None,
        }
    }
}

impl ConnectionsState {
    pub(super) fn reconcile(&mut self, app: &AppState) {
        if let Some(id) = &self.selected_id
            && !app.connections.connections.iter().any(|c| &c.id == id)
        {
            self.selected_id = None;
        }
    }
}

pub(crate) struct LogsState {
    pub level: Option<LogLevel>,
    pub search: TextEdit,
    pub limit: usize,
    pub expanded: Option<u64>,
    pub frozen: Option<VecDeque<LogEntry>>,
}

impl Default for LogsState {
    fn default() -> Self {
        Self {
            level: Some(LogLevel::Info),
            search: TextEdit::new(""),
            limit: 150,
            expanded: None,
            frozen: None,
        }
    }
}

pub(crate) struct DnsState {
    pub query: TextEdit,
    pub submitted: String,
    pub search: TextEdit,
    pub limit: usize,
}

impl Default for DnsState {
    fn default() -> Self {
        let submitted = String::from("chatgpt.com");
        Self {
            query: TextEdit::new(&submitted),
            submitted,
            search: TextEdit::new(""),
            limit: crate::pages::dns::RECORD_PAGE_SIZE,
        }
    }
}

pub(crate) struct PendingRule {
    pub request_id: u64,
    pub draft: String,
    pub subscription_id: Option<String>,
    pub submitted_at: Instant,
}

pub(crate) struct RulesState {
    pub policy: Option<String>,
    pub search: TextEdit,
    pub add_open: bool,
    pub draft: TextEdit,
    pub pending: Option<PendingRule>,
    pub limit: usize,
}

impl Default for RulesState {
    fn default() -> Self {
        Self {
            policy: None,
            search: TextEdit::new(""),
            add_open: false,
            draft: TextEdit::new(""),
            pending: None,
            limit: 150,
        }
    }
}

impl RulesState {
    pub(crate) fn focus(&mut self, query: &str) {
        self.policy = None;
        self.search.replace_text(query);
    }

    pub(super) fn acknowledge(&mut self, app: &AppState, request_id: u64, index: Option<usize>) {
        if let Some(pending) = self.pending.take_if(|p| p.request_id == request_id) {
            self.finish_save(app, pending, index);
        }
    }

    pub(super) fn expire_pending(&mut self, app: &AppState) -> bool {
        let Some(pending) = self
            .pending
            .take_if(|p| p.submitted_at.elapsed() >= Duration::from_secs(30))
        else {
            return false;
        };
        self.finish_save(app, pending, None);
        true
    }

    fn finish_save(&mut self, app: &AppState, pending: PendingRule, index: Option<usize>) {
        if pending.subscription_id != app.settings.active_subscription_id
            || !self.draft.text.is_empty()
        {
            return;
        }
        match index {
            Some(i) if app.page == Page::Rules && !self.add_open => {
                self.focus(&format!("#{}", i + 1))
            }
            None => {
                self.draft.replace_text(pending.draft);
                self.add_open = true;
            }
            _ => {}
        }
    }
}
