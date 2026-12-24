use meowoo_model::AppState;

#[derive(Default)]
pub(crate) struct TrayInputs<'a> {
    pub favorites: &'a [String],
    pub recent: &'a [String],
    pub privacy: bool,
    pub exit_pending: bool,
    pub exit_failed: bool,
}

impl<'a> TrayInputs<'a> {
    pub fn from_app(app: &'a AppState) -> Self {
        Self {
            favorites: app.settings.favorite_nodes(),
            recent: app.settings.recent_nodes(),
            privacy: app.settings.privacy_mode,
            exit_pending: app.exit_pending,
            exit_failed: app.exit_failed,
        }
    }
}
