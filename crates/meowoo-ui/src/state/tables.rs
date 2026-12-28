use meowoo_model::{AppState, ConnectionEntry, ConnectionFilter, LogEntry, LogLevel, Page};
use rune::TextEdit;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

state_fields! {
    ConnectionsState {
        pub filter: ConnectionFilter = ConnectionFilter::All,
        pub search: TextEdit = TextEdit::new(""),
        pub paused: bool,
        pub selected_id: Option<String>,
        pub limit: usize = 120,
        pub confirm: Option<(Vec<String>, usize)>,
    }
}

impl ConnectionsState {
    pub(crate) fn selected<'a>(&self, app: &'a AppState) -> Option<&'a ConnectionEntry> {
        let id = self.selected_id.as_ref()?;
        app.connections.connections.iter().find(|c| &c.id == id)
    }

    pub(super) fn reconcile(&mut self, app: &AppState) {
        if self.selected(app).is_none() {
            self.selected_id = None;
        }
    }
}

state_fields! {
    LogsState {
        pub level: Option<LogLevel> = Some(LogLevel::Info),
        pub search: TextEdit = TextEdit::new(""),
        pub limit: usize = 150,
        pub expanded: Option<u64>,
        pub frozen: Option<VecDeque<LogEntry>>,
    }
}

const DEFAULT_QUERY: &str = "chatgpt.com";

state_fields! {
    DnsState {
        pub query: TextEdit = TextEdit::new(DEFAULT_QUERY),
        pub submitted: String = DEFAULT_QUERY.into(),
        pub search: TextEdit = TextEdit::new(""),
        pub limit: usize = crate::pages::dns::RECORD_PAGE_SIZE,
    }
}

pub(crate) struct PendingRule {
    pub request_id: u64,
    pub draft: String,
    pub subscription_id: Option<String>,
    pub submitted_at: Instant,
}

state_fields! {
    RulesState {
        pub policy: Option<String>,
        pub search: TextEdit = TextEdit::new(""),
        pub add_open: bool,
        pub draft: TextEdit = TextEdit::new(""),
        pub pending: Option<PendingRule>,
        pub limit: usize = 150,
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
