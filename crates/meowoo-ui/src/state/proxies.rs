use meowoo_model::{AppState, OutboundMode, ProxyNode, ProxySort, RegionFilter, UiCommand};
use rune::TextEdit;

use super::UiState;
use crate::pages::proxies::NodeFilter;

state_fields! {
    pub(crate) struct ProxyState(group: Option<&ProxyNode>) {
        pub selected_group: Option<String> = group.map(|g| g.name.clone()),
        pub region: RegionFilter = RegionFilter::All,
        pub sort: ProxySort = ProxySort::ConfigOrder,
        pub search: TextEdit = TextEdit::new(""),
        pub node_filter: NodeFilter = NodeFilter::All,
        pub names_expanded: bool,
        pub focus_group: bool,
        pub drag: Option<GroupDrag>,
        pub drop_swallows_press: bool,
    }
}

impl ProxyState {
    pub(crate) fn demo(app: &AppState) -> Self {
        Self::init(
            app.proxy_page_group("自动选择")
                .or_else(|| app.default_proxy_group()),
        )
    }

    fn selected<'a>(&self, app: &'a AppState) -> Option<&'a ProxyNode> {
        self.selected_group
            .as_deref()
            .and_then(|name| app.proxy_page_group(name))
    }

    pub(crate) fn group<'a>(&self, app: &'a AppState) -> Option<&'a ProxyNode> {
        self.selected(app).or_else(|| app.default_proxy_group())
    }

    pub(super) fn reconcile(&mut self, app: &AppState, had_global: bool) {
        if !had_global && app.global_proxy_group().is_some() {
            self.selected_group = Some("GLOBAL".into());
        } else if self.selected(app).is_none() {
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
/// `GROUP_DRAG_SLOP`, then a drag carrying it from index `from` to `to`, rows `pitch` apart.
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
    pub(crate) fn test_proxy_action(&self, name: &str) -> impl Fn(&mut Self) + use<> {
        let group = name.to_owned();
        let subscription_id = self.app.settings.active_subscription_id.clone();
        move |st| {
            let app = &st.app;
            let nodes = || app.proxies.proxies.get(&group)?.all.as_ref();
            if app.testing_group.as_ref() != Some(&group)
                && app.core_status.is_running()
                && nodes().is_some_and(|list| !list.is_empty())
                && st.dispatch(UiCommand::TestGroupDelay {
                    subscription_id: subscription_id.clone(),
                    group: group.clone(),
                })
            {
                st.app.testing_group = Some(group.clone());
            }
        }
    }

    pub(crate) fn select_proxy_action(
        &self,
        group: &str,
        node: String,
    ) -> impl Fn(&mut Self) + use<> {
        let subscription_id = self.app.settings.active_subscription_id.clone();
        let group = group.to_owned();
        move |st| {
            st.dispatch(UiCommand::SelectProxy {
                subscription_id: subscription_id.clone(),
                group: group.clone(),
                node: node.clone(),
            });
        }
    }

    /// Moves the strategy group at `from` to `to` in the visible order and saves that order
    /// for the active subscription.
    pub fn move_proxy_group(&mut self, from: usize, to: usize) {
        let mut groups = self.app.ordered_groups();
        if from == to || from.max(to) >= groups.len() {
            return;
        }
        let moved = groups.remove(from);
        groups.insert(to, moved);
        self.dispatch(UiCommand::SetProxyGroupOrder {
            subscription_id: self.app.settings.active_subscription_id.clone(),
            order: groups.into_iter().map(|g| g.name.clone()).collect(),
        });
    }
}
