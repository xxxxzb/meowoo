use meowoo_model::format::format_bytes;
use meowoo_model::{AppState, ResolvedUsageView, UiCommand};

#[derive(Default)]
pub(crate) struct TrayInputs<'a> {
    pub favorites: &'a [String],
    pub recent: &'a [String],
    pub privacy: bool,
    pub exit_pending: bool,
    pub exit_failed: bool,
}

impl<'a> TrayInputs<'a> {
    pub fn from_app(_app: &'a AppState) -> Self {
        // TODO(integration): read settings.favorite_nodes(), settings.recent_nodes(),
        // settings.privacy_mode, app.exit_pending and app.exit_failed.
        Self::default()
    }
}

#[must_use]
pub fn refresh_exit_command() -> Option<UiCommand> {
    // TODO(integration): return Some(UiCommand::RefreshExit).
    None
}

pub(crate) fn budget_label(usage: &ResolvedUsageView) -> Option<String> {
    // TODO(integration): replace with usage.budget_label().
    let remaining = usage.remaining_bytes?;
    if remaining == 0 || usage.elapsed_days == 0 {
        return None;
    }
    let days = usage.days_remaining;
    if days == 0 {
        return Some("本周期最后一天".into());
    }
    let daily = format_bytes(remaining / u64::from(days));
    Some(format!("余下 {days} 天 · 每天约可用 {daily}"))
}
