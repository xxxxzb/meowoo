use meowoo_model::{AppState, OutboundMode, ProxyNode, ProxySort, RegionFilter, UiCommand};
use rune::TextEdit;

use super::UiState;
use crate::pages::proxies::NodeFilter;

pub(crate) struct ProxyState {
    pub selected_group: Option<String>,
    pub region: RegionFilter,
    pub sort: ProxySort,
    pub search: TextEdit,
    pub node_filter: NodeFilter,
    pub names_expanded: bool,
    pub focus_group: bool,
    pub drag: Option<GroupDrag>,
    pub drop_swallows_press: bool,
}

impl ProxyState {
    pub(super) fn new(group: Option<&ProxyNode>) -> Self {
        Self {
            selected_group: group.map(|g| g.name.clone()),
            region: RegionFilter::All,
            sort: ProxySort::ConfigOrder,
            search: TextEdit::new(""),
            node_filter: NodeFilter::All,
            names_expanded: false,
            focus_group: false,
            drag: None,
            drop_swallows_press: false,
        }
    }

    pub(crate) fn demo(app: &AppState) -> Self {
        Self::new(
            app.proxy_page_group("自动选择")
                .or_else(|| app.default_proxy_group()),
        )
    }

    pub(crate) fn group<'a>(&self, app: &'a AppState) -> Option<&'a ProxyNode> {
        self.selected_group
            .as_deref()
            .and_then(|name| app.proxy_page_group(name))
            .or_else(|| app.default_proxy_group())
    }

    pub(super) fn reconcile(&mut self, app: &AppState, had_global: bool) {
        if !had_global && app.global_proxy_group().is_some() {
            self.selected_group = Some("GLOBAL".into());
        } else if self
            .selected_group
            .as_deref()
            .and_then(|name| app.proxy_page_group(name))
            .is_none()
        {
            self.selected_group = app.default_proxy_group().map(|g| g.name.clone());
        }
    }

    pub(super) fn mode_changed(&mut self, app: &AppState, previous: OutboundMode) {
        if previous != app.mode
            && (app.mode == OutboundMode::Global
                || self.selected_group.as_deref() == Some("GLOBAL"))
        {
            self.selected_group = app.default_proxy_group().map(|g| g.name.clone());
            self.region = RegionFilter::All;
        }
    }
}

/// Points the pointer travels before a press on a group row becomes a drag.
const GROUP_DRAG_SLOP: f32 = 4.0;

/// A strategy group row held on the Proxies page: a press until it travels
/// [`GROUP_DRAG_SLOP`], then a drag carrying it from index `from` to `to`, rows `pitch` apart.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GroupDrag {
    pub from: usize,
    pub to: usize,
    pub dy: f32,
    pub pitch: f32,
    pub dragging: bool,
}

impl GroupDrag {
    #[must_use]
    pub fn press(index: usize) -> Self {
        Self {
            from: index,
            to: index,
            dy: 0.0,
            pitch: 1.0,
            dragging: false,
        }
    }

    /// The pointer is `dy` from the press; rows are `row_h` tall with `gap` between them.
    pub fn follow(&mut self, count: usize, dy: f32, row_h: f32, gap: f32) {
        if !self.dragging {
            if dy.abs() < GROUP_DRAG_SLOP {
                return;
            }
            self.dragging = true;
            self.pitch = (row_h + gap).max(1.0);
        }
        self.dy = dy;
        let max = count.saturating_sub(1) as f32;
        self.to = (self.from as f32 + (dy / self.pitch).round()).clamp(0.0, max) as usize;
    }

    /// How far row `index` sits from its place: the dragged row follows the pointer and the
    /// rows between its place and the target step toward the gap it left.
    #[must_use]
    pub fn shift(&self, index: usize) -> f32 {
        if !self.dragging {
            0.0
        } else if index == self.from {
            self.dy
        } else if self.from < index && index <= self.to {
            -self.pitch
        } else if self.to <= index && index < self.from {
            self.pitch
        } else {
            0.0
        }
    }
}

impl UiState {
    /// Moves the strategy group at `from` to `to` in the visible order and saves that order
    /// for the active subscription.
    pub fn move_proxy_group(&mut self, from: usize, to: usize) {
        let mut names: Vec<String> = self
            .app
            .ordered_groups()
            .iter()
            .map(|g| g.name.clone())
            .collect();
        if from == to || from >= names.len() || to >= names.len() {
            return;
        }
        let moved = names.remove(from);
        names.insert(to, moved);
        self.dispatch(UiCommand::SetProxyGroupOrder {
            subscription_id: self.app.settings.active_subscription_id.clone(),
            order: names,
        });
    }
}
