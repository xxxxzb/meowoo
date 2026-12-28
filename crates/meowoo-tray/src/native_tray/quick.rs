use tray_icon::menu::{CheckMenuItem, MenuId, Submenu};

use crate::{ProxyMenuSyncAction, TrayChoiceMenu, TrayQuickActions, TraySelection};

pub(super) struct Choices {
    pub(super) submenu: Submenu,
    pub(super) items: Vec<CheckMenuItem>,
}

pub(super) fn reset_children<T>(menu: &Submenu, handles: &mut Vec<T>, count: usize) {
    for i in (0..handles.len()).rev() {
        menu.remove_at(i);
    }
    handles.clear();
    handles.shrink_to(count);
    handles.reserve(count);
}

impl Choices {
    pub(super) fn new(submenu: Submenu, items: impl Iterator<Item = CheckMenuItem>) -> Self {
        let mut choices = Self {
            submenu,
            items: Vec::new(),
        };
        choices.replace(items);
        choices
    }

    fn replace(&mut self, items: impl Iterator<Item = CheckMenuItem>) {
        reset_children(&self.submenu, &mut self.items, items.size_hint().0);
        self.items
            .extend(items.take_while(|item| self.submenu.append(item).is_ok()));
    }

    pub(super) fn update_title(&self, prev: &str, next: &str) {
        if prev != next {
            self.submenu.set_text(next);
        }
    }

    pub(super) fn update_items<T>(
        &self,
        prev: &[T],
        next: &[T],
        force: bool,
        disable_selected: bool,
        row: fn(&T) -> (&str, bool),
    ) {
        debug_assert_eq!(self.items.len(), next.len());
        debug_assert_eq!(prev.len(), next.len());
        for ((item, old), new) in self.items.iter().zip(prev).zip(next) {
            let (old_label, old_selected) = row(old);
            let (label, selected) = row(new);
            if old_label != label {
                item.set_text(label);
            }
            if force || old_selected != selected {
                item.set_checked(selected);
                if disable_selected {
                    item.set_enabled(!selected);
                }
            }
        }
    }

    pub(super) fn sync(&mut self, prev: &TrayChoiceMenu, next: &TrayChoiceMenu, force: bool) {
        use ProxyMenuSyncAction::*;
        let (old, new) = (&prev.choices, &next.choices);
        self.update_title(&prev.title, &next.title);
        if old.is_empty() != new.is_empty() {
            self.submenu.set_enabled(!new.is_empty());
        }
        if self.items.len() != old.len() {
            return self.replace(next.items());
        }
        match ProxyMenuSyncAction::rows(old, new, force, |item| &item.target) {
            Noop => {}
            Rebuild => self.replace(next.items()),
            UpdateInPlace => self.update_items(old, new, force, true, |c| (&c.label, c.selected)),
        }
    }

    pub(super) fn selection(&self, id: &MenuId, data: &TrayChoiceMenu) -> Option<TraySelection> {
        let idx = self.items.iter().position(|item| item.id() == id)?;
        let choice = data.choices.get(idx)?;
        (!choice.selected).then(|| choice.target.clone())
    }
}

impl TrayChoiceMenu {
    pub(super) fn build(&self) -> Choices {
        let submenu = Submenu::new(&self.title, !self.choices.is_empty());
        Choices::new(submenu, self.items())
    }

    fn items(&self) -> impl Iterator<Item = CheckMenuItem> {
        self.choices
            .iter()
            .map(|c| CheckMenuItem::new(&c.label, !c.selected, c.selected, None))
    }
}

impl TrayQuickActions {
    pub(super) fn menus(&self) -> [&TrayChoiceMenu; 3] {
        [&self.subscriptions, &self.favorites, &self.recent]
    }
}
