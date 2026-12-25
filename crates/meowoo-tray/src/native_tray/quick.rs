use tray_icon::menu::{CheckMenuItem, Menu, MenuId, MenuItem, PredefinedMenuItem, Submenu};

use crate::quick_actions::{TrayChoiceMenu, TrayQuickActions, TraySelection};

pub(super) const MENU_CHECK_EXIT_ID: &str = "meowoo.tray.check-exit";
pub(super) const MENU_COPY_ADDRESS_ID: &str = "meowoo.tray.copy-address";
pub(super) const MENU_COPY_TERMINAL_ID: &str = "meowoo.tray.copy-terminal";

struct Choices {
    submenu: Submenu,
    items: Vec<CheckMenuItem>,
}

impl Choices {
    fn new(data: &TrayChoiceMenu) -> Self {
        let submenu = Submenu::new(&data.title, !data.choices.is_empty());
        let mut choices = Self {
            submenu,
            items: Vec::new(),
        };
        choices.rebuild(data);
        choices
    }

    fn rebuild(&mut self, data: &TrayChoiceMenu) {
        while self.submenu.remove_at(0).is_some() {}
        self.items.clear();
        for choice in &data.choices {
            let item = CheckMenuItem::new(&choice.label, !choice.selected, choice.selected, None);
            let _ = self.submenu.append(&item);
            self.items.push(item);
        }
    }

    fn sync(&mut self, prev: &TrayChoiceMenu, next: &TrayChoiceMenu, force: bool) {
        if prev.title != next.title {
            self.submenu.set_text(&next.title);
        }
        if prev.choices.is_empty() != next.choices.is_empty() {
            self.submenu.set_enabled(!next.choices.is_empty());
        }
        if !prev
            .choices
            .iter()
            .map(|c| &c.target)
            .eq(next.choices.iter().map(|c| &c.target))
        {
            self.rebuild(next);
            return;
        }
        for ((item, old), new) in self.items.iter().zip(&prev.choices).zip(&next.choices) {
            if old.label != new.label {
                item.set_text(&new.label);
            }
            if force || old.selected != new.selected {
                item.set_checked(new.selected);
                item.set_enabled(!new.selected);
            }
        }
    }

    fn selection(&self, id: &MenuId, data: &TrayChoiceMenu) -> Option<TraySelection> {
        let idx = self.items.iter().position(|item| item.id() == id)?;
        let choice = data.choices.get(idx)?;
        (!choice.selected).then(|| choice.target.clone())
    }
}

pub(super) struct QuickMenu {
    menu: Menu,
    subscriptions: Choices,
    exit: MenuItem,
    usage: MenuItem,
    budget: MenuItem,
    budget_index: usize,
    favorites: Choices,
    recent: Choices,
    check: MenuItem,
    copy_address: MenuItem,
    copy_terminal: MenuItem,
    last: TrayQuickActions,
}

impl QuickMenu {
    pub(super) fn install(menu: &Menu, data: TrayQuickActions) -> Self {
        let subscriptions = Choices::new(&data.subscriptions);
        let exit = MenuItem::new(&data.exit_line, false, None);
        let usage = MenuItem::new(&data.usage_line, false, None);
        let budget = MenuItem::new(data.budget.as_deref().unwrap_or_default(), false, None);
        let favorites = Choices::new(&data.favorites);
        let recent = Choices::new(&data.recent);
        let check = MenuItem::with_id(
            MENU_CHECK_EXIT_ID,
            &data.check_title,
            data.check_enabled,
            None,
        );
        let enabled = data.copy_port.is_some();
        let copy_address =
            MenuItem::with_id(MENU_COPY_ADDRESS_ID, "复制当前代理地址", enabled, None);
        let copy_terminal =
            MenuItem::with_id(MENU_COPY_TERMINAL_ID, "复制终端代理命令", enabled, None);

        let _ = menu.append_items(&[&subscriptions.submenu, &exit, &usage]);
        let budget_index = menu.items().len();
        if data.budget.is_some() {
            let _ = menu.append(&budget);
        }
        let _ = menu.append_items(&[
            &PredefinedMenuItem::separator(),
            &favorites.submenu,
            &recent.submenu,
            &check,
            &copy_address,
            &copy_terminal,
        ]);
        Self {
            menu: menu.clone(),
            subscriptions,
            exit,
            usage,
            budget,
            budget_index,
            favorites,
            recent,
            check,
            copy_address,
            copy_terminal,
            last: data,
        }
    }

    pub(super) fn selection(&self, id: &MenuId) -> Option<TraySelection> {
        self.subscriptions
            .selection(id, &self.last.subscriptions)
            .or_else(|| self.favorites.selection(id, &self.last.favorites))
            .or_else(|| self.recent.selection(id, &self.last.recent))
    }

    pub(super) fn sync(&mut self, next: TrayQuickActions, force: bool) {
        let prev = &self.last;
        if !force && prev == &next {
            return;
        }
        self.subscriptions
            .sync(&prev.subscriptions, &next.subscriptions, force);
        self.favorites.sync(&prev.favorites, &next.favorites, force);
        self.recent.sync(&prev.recent, &next.recent, force);
        if prev.exit_line != next.exit_line {
            self.exit.set_text(&next.exit_line);
        }
        if prev.usage_line != next.usage_line {
            self.usage.set_text(&next.usage_line);
        }
        if prev.budget != next.budget {
            if let Some(label) = &next.budget {
                self.budget.set_text(label);
                if prev.budget.is_none() {
                    let _ = self.menu.insert(&self.budget, self.budget_index);
                }
            } else {
                let _ = self.menu.remove(&self.budget);
            }
        }
        if prev.check_title != next.check_title {
            self.check.set_text(&next.check_title);
        }
        if prev.check_enabled != next.check_enabled {
            self.check.set_enabled(next.check_enabled);
        }
        if prev.copy_port.is_some() != next.copy_port.is_some() {
            self.copy_address.set_enabled(next.copy_port.is_some());
            self.copy_terminal.set_enabled(next.copy_port.is_some());
        }
        self.last = next;
    }
}
